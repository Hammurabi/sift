//! Each CLI invocation reads fresh process settings. No model server required.
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

fn run(cwd: &Path, args: &[&str], settings: &[(&str, &str)]) -> Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sift"));
    for key in std::env::vars_os().map(|(k, _)| k) {
        if key.to_string_lossy().starts_with("SIFT_") {
            cmd.env_remove(key);
        }
    }
    let output = cmd.current_dir(cwd).args(["--dir", "db"]).args(args)
        .envs(settings.iter().copied()).output().unwrap();
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn adaptive_codes_survive_pack_and_rerank_limits_candidates() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    let input = vec![1.; 512];
    let rows = [
        ("clay", "Clay samples from the alluvial plain", 0.4),
        ("sun", "Photovoltaic panels in the desert", 0.6),
        ("wind", "Wind turbines off the coast", 0.9),
    ];
    let batch = rows.iter().map(|(slug, text, quality)| json!({
        "url": format!("https://example.org/{slug}"), "text": text,
        "embedding": input, "quality": quality
    }).to_string()).collect::<Vec<_>>().join("\n");
    fs::write(cwd.join("vectors.jsonl"), batch).unwrap();
    let adaptive = ("SIFT_VECTOR_BITS", "adaptive");
    assert_eq!(run(cwd, &["import", "vectors.jsonl"], &[adaptive])["indexed"], 3);
    run(cwd, &["pack"], &[adaptive]);
    assert_eq!(run(cwd, &["check"], &[])["integrity"], "ok");
    let db = Connection::open(cwd.join("db/sift.sqlite3")).unwrap();
    let lengths: String = db.query_row(
        "SELECT group_concat(length(code) ORDER BY length(code)) FROM vector_codes",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(lengths, "16,32,64");
    drop(db);

    let v = serde_json::to_string(&input).unwrap();
    let search = ["search", "clay", "--vector", &v];
    let hybrid = run(cwd, &search, &[adaptive]);
    assert_eq!(hybrid["results"].as_array().unwrap().len(), 3);
    let settings = [adaptive, ("SIFT_VECTOR_MODE", "rerank"), ("SIFT_VECTOR_METRIC", "hamming")];
    let ranked = run(cwd, &search, &settings);
    assert_eq!(ranked["results"].as_array().unwrap().len(), 1);
    assert_eq!(ranked["semantic"], true);
    let semantic = run(cwd, &["search", "", "--vector", &v], &settings);
    assert_eq!(semantic["results"].as_array().unwrap().len(), 3);
}

#[test]
fn quality_floor_skips_service_and_preserves_explicit_short_codes() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    let keep = json!({
        "url": "https://example.org/a", "text": "Thermal energy",
        "embedding": vec![1.; 128], "quality": 0.1
    });
    let skip = json!({
        "url": "https://example.org/b", "text": "Coastal engineering", "quality": 0.2
    });
    fs::write(cwd.join("vectors.jsonl"), format!("{keep}\n{skip}")).unwrap();
    // A malformed URL would fail import if the service were called.
    let settings = [("SIFT_EMBED_URL", "invalid"), ("SIFT_EMBED_MIN_QUALITY", "0.5")];
    assert_eq!(run(cwd, &["import", "vectors.jsonl"], &settings)["indexed"], 2);
    assert_eq!(run(cwd, &["stats"], &[])["vectors"], 1);
    assert_eq!(run(cwd, &["check"], &[])["integrity"], "ok");
}
