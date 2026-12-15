//! Store identity is selected once, before opening SQLite. A worker inherits
//! that decision rather than trusting whatever is mounted when it starts.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, process::Command, sync::OnceLock};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

const WORKER_PIN: &str = "SIFT_WORKER_LOCATION";
static STORE: OnceLock<Guard> = OnceLock::new();

#[derive(Serialize, Deserialize, PartialEq)]
struct Pin {
    #[cfg(unix)]
    directory: (u64, u64),
    #[cfg(unix)]
    database: Option<(u64, u64)>,
    identity: Option<String>,
}

struct Guard {
    pin: Pin,
    // Keep an ordinary unmount from detaching the running service's volume.
    // A lazy detach or a replacement mount still requires pathname checks.
    #[cfg(unix)]
    _directory: fs::File,
}

impl Pin {
    fn capture(dir: &Path, mount: Option<&Path>, identity: Option<&str>) -> Result<Self> {
        let root = dir.metadata();
        crate::volume::verify_location(dir, mount, identity)?;
        let root = root?;
        ensure!(root.is_dir(), "expected an existing store directory");
        let database = if identity.is_some() {
            let db = dir.join(crate::store::DB).symlink_metadata()
                .context("--store-id requires an initialized store")?;
            ensure!(db.is_file() && db.len() > 0, "missing or invalid SIFT database");
            #[cfg(unix)]
            ensure!(db.dev() == root.dev(), "database outside the SIFT volume");
            Some(db)
        } else {
            None
        };
        #[cfg(not(unix))]
        let _ = database;
        Ok(Self {
            #[cfg(unix)]
            directory: (root.dev(), root.ino()),
            #[cfg(unix)]
            database: database.map(|db| (db.dev(), db.ino())),
            identity: identity.map(str::to_owned),
        })
    }

    fn check(&self, dir: &Path) -> Result<()> {
        let current = Self::capture(dir, None, self.identity.as_deref())?;
        ensure!(*self == current, "SIFT volume or database replaced, restart required");
        Ok(())
    }

    fn install(self, dir: &Path) -> Result<()> {
        #[cfg(unix)]
        let handle = fs::File::open(dir)?;
        #[cfg(unix)]
        {
            let root = handle.metadata()?;
            ensure!((root.dev(), root.ino()) == self.directory, "SIFT directory replaced");
        }
        self.check(dir)?;
        let guard = Guard {
            pin: self,
            #[cfg(unix)]
            _directory: handle,
        };
        if let Err(other) = STORE.set(guard) {
            ensure!(STORE.get().is_some_and(|g| g.pin == other.pin), "conflicting SIFT locations");
        }
        Ok(())
    }
}

pub fn pin(dir: &Path, mount: Option<&Path>, identity: Option<&str>) -> Result<()> {
    if mount.is_some() || identity.is_some() {
        Pin::capture(dir, mount, identity)?.install(dir)?;
    }
    Ok(())
}

pub(crate) fn requires_existing() -> bool {
    STORE.get().is_some_and(|guard| guard.pin.identity.is_some())
}

pub(crate) fn recheck(dir: &Path) -> Result<()> {
    if let Some(guard) = STORE.get() {
        guard.pin.check(dir)?;
    }
    Ok(())
}

pub(super) fn pass_to_worker(cmd: &mut Command, dir: &Path) -> Result<()> {
    if let Some(guard) = STORE.get() {
        guard.pin.check(dir)?;
        cmd.env(WORKER_PIN, serde_json::to_string(&guard.pin)?);
    }
    Ok(())
}

pub(super) fn inherit(dir: &Path) -> Result<()> {
    if let Some(value) = std::env::var_os(WORKER_PIN) {
        let value = value.to_str().context("invalid worker store identity")?;
        serde_json::from_str::<Pin>(value)?.install(dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_never_initializes_or_accepts_an_empty_database() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let db = dir.join(crate::store::DB);
        fs::write(dir.join("sift.id"), "original\n")?;
        let capture = || Pin::capture(dir, None, Some("original"));
        assert!(capture().is_err() && !db.exists());
        fs::write(&db, b"")?;
        assert!(capture().is_err());
        fs::write(&db, b"existing")?;
        let pin = capture()?;
        pin.check(dir)?;
        fs::write(dir.join("sift.id"), "replacement")?;
        assert!(pin.check(dir).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn worker_rejects_replaced_database_or_directory_even_with_same_token() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("store");
        fs::create_dir(&dir)?;
        let db = dir.join(crate::store::DB);
        fs::write(&db, b"existing")?;
        fs::write(dir.join("sift.id"), "original")?;
        let parent = Pin::capture(&dir, None, Some("original"))?;
        let worker: Pin = serde_json::from_str(&serde_json::to_string(&parent)?)?;
        worker.check(&dir)?;
        let old = tmp.path().join("old.sqlite3");
        fs::rename(&db, &old)?;
        fs::write(&db, b"replacement")?;
        assert!(worker.check(&dir).is_err());
        fs::remove_file(&db)?;
        std::os::unix::fs::symlink(&old, &db)?;
        assert!(worker.check(&dir).is_err());
        fs::rename(&dir, tmp.path().join("previous"))?;
        fs::create_dir(&dir)?;
        fs::rename(&old, &db)?;
        fs::write(dir.join("sift.id"), "original")?;
        assert!(worker.check(&dir).is_err());
        Ok(())
    }
}
