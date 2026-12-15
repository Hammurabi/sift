//! Nested binary prefixes for both learned and training-free projections.
use super::{model_for_db, pack, rotate, score, score_table, setting, validate, FORMAT};
use anyhow::{anyhow, ensure, Context, Result};
use serde::Deserialize;
use std::{fs::File, io::Read, sync::OnceLock};

// dim is always the INPUT width. The codec binds one fixed (f) or maximum
// adaptive (a) prefix width and the exact projection artifact.
pub(crate) const CHECK_SQL: &str =
    "SELECT 1 FROM vector_codes JOIN vector_meta ON singleton=1
     WHERE NOT (
        (format='sift-hadamard2-msb-v1' AND 8*length(code)=dim)
        OR (format GLOB 'sift-sign-v2:[af]???:?*'
            AND substr(format,15,3) IN ('128','256','512')
            AND CAST(substr(format,15,3) AS INTEGER)<=dim
            AND length(code) IN (16,32,64)
            AND (8*length(code)=CAST(substr(format,15,3) AS INTEGER)
                 OR (substr(format,14,1)='a'
                     AND 8*length(code)<CAST(substr(format,15,3) AS INTEGER)))))
     LIMIT 1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Projection {
    format: String,
    model: String,
    mean: Vec<f64>,
    rows: Vec<Vec<f64>>,
}

impl Projection {
    fn read(data: &[u8], model: &str) -> Result<Self> {
        let p: Self = serde_json::from_slice(data).context("invalid projection JSON")?;
        ensure!(p.format == "sift-pca-itq-v1", "unknown projection format");
        ensure!(p.model == model, "projection model mismatch");
        let dim = p.mean.len();
        ensure!(
            matches!(dim, 128 | 256 | 512)
                && matches!(p.rows.len(), 128 | 256 | 512)
                && p.rows.len() <= dim
                && p.mean.iter().all(|x| x.is_finite() && x.abs() <= 1.000001)
                && p.rows.iter().all(|row| row.len() == dim
                    && (row.iter().map(|x| x * x).sum::<f64>() - 1.).abs() < 1e-4),
            "invalid projection dimensions or coefficients"
        );
        Ok(p)
    }
}

#[derive(Default)]
pub(super) struct Geometry {
    bits: Option<usize>,
    adaptive: bool,
    learned: Option<(Projection, blake3::Hash)>,
    hamming: bool,
}

impl Geometry {
    pub(super) fn get() -> Result<&'static Self> {
        // Configuration is immutable during a process lifetime. The matrix
        // is parsed once, even when multiple readers start simultaneously.
        static CONFIG: OnceLock<Result<Geometry, String>> = OnceLock::new();
        CONFIG
            .get_or_init(|| Self::load().map_err(|e| format!("{e:#}")))
            .as_ref()
            .map_err(|e| anyhow!("{e}"))
    }

    fn load() -> Result<Self> {
        let mut g = Self::default();
        match setting("SIFT_VECTOR_BITS")?.as_deref() {
            None => {}
            Some("adaptive") => g.adaptive = true,
            Some(s @ ("128" | "256" | "512")) => g.bits = Some(s.parse()?),
            _ => anyhow::bail!("SIFT_VECTOR_BITS must be 128, 256, 512 or adaptive"),
        }
        g.hamming = match setting("SIFT_VECTOR_METRIC")?.as_deref() {
            None | Some("asymmetric") => false,
            Some("hamming") => true,
            _ => anyhow::bail!("SIFT_VECTOR_METRIC must be asymmetric or hamming"),
        };
        if let Some(path) = setting("SIFT_VECTOR_PROJECTION")? {
            const MAX: u64 = 16 * 1024 * 1024;
            let mut bytes = Vec::new();
            File::open(path).context("open SIFT_VECTOR_PROJECTION")?
                .take(MAX + 1).read_to_end(&mut bytes)?;
            ensure!(bytes.len() as u64 <= MAX, "projection exceeds 16 MiB");
            let p = Projection::read(&bytes, &model_for_db()?)?;
            g.learned = Some((p, blake3::hash(&bytes)));
        }
        Ok(g)
    }

    fn width(&self, dim: usize) -> Result<usize> {
        ensure!(matches!(dim, 128 | 256 | 512), "invalid vector dimension");
        let max = if let Some((p, _)) = &self.learned {
            ensure!(p.mean.len() == dim, "projection input dimension mismatch");
            p.rows.len()
        } else {
            dim
        };
        let bits = self.bits.unwrap_or(max);
        ensure!(bits <= max, "requested code wider than projection");
        Ok(bits)
    }

    fn retained(&self, dim: usize, quality: f64) -> Result<usize> {
        let max = self.width(dim)?;
        if !self.adaptive {
            return Ok(max);
        }
        let target = if quality < 0.55 { 128 } else if quality < 0.80 { 256 } else { 512 };
        Ok(max.min(target))
    }

    pub(super) fn format(&self, dim: usize) -> Result<String> {
        let bits = self.width(dim)?;
        if self.learned.is_none() && !self.adaptive && bits == dim {
            return Ok(FORMAT.into());
        }
        let kind = if self.adaptive { 'a' } else { 'f' };
        let transform = self.learned.as_ref().map_or_else(
            || "hadamard2".to_string(),
            |(_, hash)| hash.to_string(),
        );
        Ok(format!("sift-sign-v2:{kind}{bits}:{transform}"))
    }

    fn prefix(&self, v: &[f32], bits: usize) -> Result<Vec<f64>> {
        if let Some((p, _)) = &self.learned {
            validate(v)?;
            let mut x = v.iter().copied().map(f64::from).collect::<Vec<_>>();
            normalize(&mut x)?;
            for (x, mean) in x.iter_mut().zip(&p.mean) {
                *x -= mean;
            }
            Ok(p.rows[..bits].iter().map(|row| {
                row.iter().zip(&x).map(|(w, x)| w * x).sum::<f64>()
            }).collect())
        } else {
            let mut x = rotate(v)?;
            x.truncate(bits);
            Ok(x)
        }
    }

    pub(super) fn project(&self, v: &[f32]) -> Result<Vec<f64>> {
        let bits = self.width(v.len())?;
        let mut x = self.prefix(v, bits)?;
        if self.learned.is_some() || bits < v.len() {
            normalize(&mut x)?;
        }
        Ok(x)
    }

    pub(super) fn encode(&self, v: &[f32], quality: f64) -> Result<Vec<u8>> {
        let x = self.prefix(v, self.retained(v.len(), quality)?)?;
        ensure!(x.iter().any(|&y| y != 0.0), "zero document projection");
        Ok(pack(&x))
    }
}

fn norm(x: &[f64]) -> f64 {
    x.iter().map(|y| y * y).sum::<f64>().sqrt()
}

fn normalize(x: &mut [f64]) -> Result<()> {
    let n = norm(x);
    ensure!(n.is_finite() && n > 0., "zero or invalid projection");
    for y in x { *y /= n; }
    Ok(())
}

pub(crate) fn payload_bytes(dim: usize, quality: f64) -> Result<usize> {
    Ok(Geometry::get()?.retained(dim, quality)? / 8)
}

pub(crate) fn signature(h: &mut blake3::Hasher) {
    match Geometry::get() {
        Ok(g) => {
            if g.bits.is_some() || g.adaptive || g.learned.is_some() {
                h.update(b"\0sift-sign-v2");
                h.update(&[u8::from(g.adaptive), (g.bits.unwrap_or_default() / 8) as u8]);
                if let Some((_, hash)) = &g.learned {
                    h.update(hash.as_bytes());
                }
            }
        }
        // Invalidate the unchanged-row shortcut. payload_bytes returns the
        // configuration error before the store can accept this document.
        Err(_) => { h.update(b"\0invalid-vector-config"); }
    }
}

pub(crate) fn should_embed(quality: f64) -> Result<bool> {
    let Some(raw) = setting("SIFT_EMBED_MIN_QUALITY")? else { return Ok(true) };
    let floor = raw.parse::<f64>().context("invalid SIFT_EMBED_MIN_QUALITY")?;
    ensure!((0.0..=1.0).contains(&floor), "SIFT_EMBED_MIN_QUALITY outside [0,1]");
    Ok(quality >= floor)
}

pub(crate) fn rerank_only() -> Result<bool> {
    match setting("SIFT_VECTOR_MODE")?.as_deref() {
        None | Some("hybrid") => Ok(false),
        Some("rerank") => Ok(true),
        _ => anyhow::bail!("SIFT_VECTOR_MODE must be hybrid or rerank"),
    }
}

pub(super) struct Scorer {
    bytes: usize,
    adaptive: bool,
    // One table per byte for all nested widths. Smaller widths need a
    // correction because the norm of a prefix need not be one.
    scale: [f64; 3],
    tables: Vec<[f64; 256]>,
    query: Vec<u8>,
}

impl Scorer {
    pub(super) fn new(x: &[f64], g: &Geometry) -> Result<Self> {
        ensure!(matches!(x.len(), 128 | 256 | 512), "invalid query width");
        let mut scale = [1.; 3];
        if g.adaptive {
            for (i, bits) in [128, 256].into_iter().enumerate() {
                if bits < x.len() {
                    let n = norm(&x[..bits]);
                    scale[i] = if n > 0. { (x.len() as f64 / bits as f64).sqrt() / n } else { 0. };
                }
            }
        }
        let (tables, query) = if g.hamming {
            (Vec::new(), pack(x))
        } else {
            (score_table(x), Vec::new())
        };
        Ok(Self { bytes: x.len()/8, adaptive: g.adaptive, scale, tables, query })
    }

    #[inline]
    pub(super) fn score(&self, code: &[u8]) -> Result<f64> {
        let n = code.len();
        // Keep the default fixed-width scoring loop unchanged.
        if n == self.bytes && self.query.is_empty() {
            return score(&self.tables, code);
        }
        ensure!(
            n == self.bytes || (self.adaptive && n < self.bytes && matches!(n, 16 | 32)),
            "corrupt vector code length"
        );
        let scale = self.scale[n.trailing_zeros() as usize - 4];
        if scale == 0. { return Ok(0.); }
        if !self.query.is_empty() {
            let distance: u32 = self.query.chunks_exact(8).zip(code.chunks_exact(8))
                .map(|(q, d)| {
                    let q = u64::from_ne_bytes(q.try_into().unwrap());
                    let d = u64::from_ne_bytes(d.try_into().unwrap());
                    (q ^ d).count_ones()
                })
                .sum();
            return Ok(1.0 - 2.0 * f64::from(distance) / (8 * n) as f64);
        }
        Ok((score(&self.tables[..n], code)? * scale).clamp(-1.0, 1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{init, retrieve, write_code};
    use rusqlite::Connection;

    #[test]
    fn mixed_prefix_scores_match_brute_force() -> Result<()> {
        let mut g = Geometry { adaptive: true, ..Default::default() };
        let v = (0..512).map(|i| (i % 17) as f32 - 7.).collect::<Vec<_>>();
        let x = g.project(&v)?;
        let scorer = Scorer::new(&x, &g)?;
        assert!(scorer.score(&[0; 24]).is_err());
        g.hamming = true;
        let hamming = Scorer::new(&x, &g)?;
        let d = (0..512).map(|i| (i % 13) as f32 - 4.).collect::<Vec<_>>();
        let y = g.project(&d)?;
        for (q, bits) in [(0.54, 128), (0.55, 256), (0.80, 512)] {
            let code = g.encode(&d, q)?;
            assert_eq!(code.len() * 8, bits);
            let expected = x[..bits].iter().zip(&y)
                .map(|(&a, &b)| if b >= 0. { a } else { -a })
                .sum::<f64>() / (norm(&x[..bits]) * (bits as f64).sqrt());
            assert!((scorer.score(&code)? - expected).abs() < 1e-10);
            let diff = x[..bits].iter().zip(&y)
                .filter(|&(&a, &b)| (a >= 0.) != (b >= 0.)).count();
            assert_eq!(hamming.score(&code)?, 1. - 2. * diff as f64 / bits as f64);
        }
        Ok(())
    }

    #[test]
    fn adaptive_sqlite_integrity_and_old_schema_upgrade() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE docs(id INTEGER PRIMARY KEY);
             INSERT INTO docs VALUES(1),(2),(3);
             CREATE TABLE vector_codes(id INTEGER PRIMARY KEY, code BLOB CHECK(length(code) IN (32,64)));
             CREATE TABLE vector_meta(singleton INTEGER PRIMARY KEY, dim INTEGER CHECK(dim IN (256,512)));",
        )?;
        init(&db)?;
        let g = Geometry { adaptive: true, ..Default::default() };
        let v = [1.; 512];
        for (id, quality) in [(1, 0.2), (2, 0.6), (3, 0.9)] {
            write_code(&db, id, &v, quality, &g)?;
        }
        init(&db)?;
        assert_eq!(retrieve(&db, &v, 3, false, &g)?.len(), 3);
        assert!(!db.prepare(CHECK_SQL)?.exists([])?);
        assert!(retrieve(&db, &v, 3, false, &Geometry::default()).is_err());
        db.execute("UPDATE vector_meta SET format='sift-sign-v2:f128:hadamard2'", [])?;
        assert!(db.prepare(CHECK_SQL)?.exists([])?);
        Ok(())
    }

    #[test]
    fn populated_legacy_store_keeps_codes_and_binding() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE docs(id INTEGER PRIMARY KEY);
             INSERT INTO docs VALUES(1);
             CREATE TABLE vector_codes(id INTEGER PRIMARY KEY, code BLOB CHECK(length(code) IN (32,64)));
             CREATE TABLE vector_meta(singleton INTEGER PRIMARY KEY, model TEXT,
                dim INTEGER CHECK(dim IN (256,512)), format TEXT, population INTEGER);
             INSERT INTO vector_meta VALUES(1, 'manual', 256, 'sift-hadamard2-msb-v1', 1);",
        )?;
        let v = [1.; 256];
        let code = pack(&rotate(&v)?);
        db.execute("INSERT INTO vector_codes VALUES(1,?)", [&code])?;
        init(&db)?;
        let g = Geometry::default();
        assert_eq!(retrieve(&db, &v, 1, false, &g)?[0].0, 1);
        let narrower = Geometry { bits: Some(128), ..Default::default() };
        assert!(write_code(&db, 1, &v, 0.5, &narrower).is_err());
        assert_eq!(db.query_row("SELECT code FROM vector_codes", [], |r| r.get::<_, Vec<u8>>(0))?, code);
        assert!(!db.prepare(CHECK_SQL)?.exists([])?);
        db.execute("DELETE FROM vector_codes", [])?;
        init(&db)?;
        assert!(retrieve(&db, &v, 1, false, &narrower).is_err());
        Ok(())
    }

    #[test]
    fn learned_projection_binds_input_model_and_bytes() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE docs(id INTEGER PRIMARY KEY); INSERT INTO docs VALUES(1);")?;
        init(&db)?;
        let rows = (0..128).map(|i| {
            let mut row = vec![0.; 256];
            row[i] = 1.;
            row
        }).collect::<Vec<_>>();
        let artifact = serde_json::to_vec(&serde_json::json!({
            "format": "sift-pca-itq-v1", "model": "test",
            "mean": vec![0.; 256], "rows": rows
        }))?;
        assert!(Projection::read(&artifact, "other").is_err());
        assert!(Projection::read(b"{}", "test").is_err());
        let mut g = Geometry {
            learned: Some((Projection::read(&artifact, "test")?, blake3::hash(&artifact))),
            ..Default::default()
        };
        let mut v = [1.; 256];
        v[0] = -1.;
        v[7] = -1.;
        let code = g.encode(&v, 0.)?;
        assert_eq!(code.len(), 16);
        assert_eq!(code[0], 0x7e);
        assert!(g.project(&[1.; 128]).is_err());
        write_code(&db, 1, &v, 0., &g)?;
        assert!(!db.prepare(CHECK_SQL)?.exists([])?);
        assert!(retrieve(&db, &v, 3, false, &g)?[0].1 > 0.9999);
        g.learned.as_mut().unwrap().1 = blake3::hash(b"changed");
        assert!(retrieve(&db, &v, 3, false, &g).is_err());
        Ok(())
    }
}
