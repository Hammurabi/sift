//! Exercise the real CLI in fresh processes. Every fixture and database lives
//! below a temporary working directory. Never inherit configured model URLs.
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

#[test]
fn small_store_stops_cleanly_and_accepts_writes_after_removal() {
    use std::io::{BufWriter, Write};
    const BUDGET: u64 = 16 * 1024 * 1024;
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    ok(cwd, &["--dir", "db", "--budget-bytes", &BUDGET.to_string(), "init"]);

    // High-entropy punctuation occupies compressed storage without creating
    // millions of artificial dictionary terms. Stop based on actual outcomes.
    let alphabet = b"!#$%&()*+,-./:;<=>?@[]^_{|}~";
    let mut noise = vec![0_u8; 256 * 1024];
    let mut stream = blake3::Hasher::new().update(b"sift-pressure-v1").finalize_xof();
    let mut fixture = BufWriter::new(fs::File::create(cwd.join("pressure.jsonl")).unwrap());
    for i in 0..96 {
        stream.fill(&mut noise);
        for b in &mut noise {
            *b = alphabet[*b as usize % alphabet.len()];
        }
        let row = json!({
            "url":format!("https://example.org/load/{i}"),
            "title":"Pressure specimen",
            "tier":"full",
            "text":format!("pressuretoken {i} {}", std::str::from_utf8(&noise).unwrap())
        });
        serde_json::to_writer(&mut fixture, &row).unwrap();
        writeln!(fixture).unwrap();
    }
    fixture.flush().unwrap();
    drop(fixture);
    let report = ok(cwd, &["--dir", "db", "import", "pressure.jsonl"]);
    assert_eq!(report["stop"], "store full", "{report}");
    assert!(report["full"].as_u64().unwrap() > 0);
    let verify = || {
        assert_eq!(ok(cwd, &["--dir", "db", "check"])["integrity"], "ok");
        let stats = ok(cwd, &["--dir", "db", "stats"]);
        assert_eq!(stats["budget_bytes"], BUDGET);
        assert!(stats["bytes"].as_u64().unwrap() <= BUDGET);
        assert!(
            stats["database_used_bytes"].as_u64().unwrap()
                <= stats["database_limit_bytes"].as_u64().unwrap()
        );
        stats["documents"].as_u64().unwrap()
    };
    let count = verify();
    assert!(count > 0);
    let results = hits(cwd, "db", "pressuretoken");
    let victim = results[0]["url"].as_str().unwrap();
    assert_eq!(ok(cwd, &["--dir", "db", "remove", victim])["removed"], true);
    assert_eq!(ok(cwd, &["--dir", "db", "maintain"])["documents"], count - 1);
    let url = "https://example.org/resumed";
    let next = json!({"url":url, "text":"resumedtoken admission after removal"});
    assert_eq!(load(cwd, "db", &[next])["indexed"], 1);
    assert_eq!(hits(cwd, "db", "resumedtoken")[0]["url"], url);
    assert_eq!(verify(), count);
}

#[test]
fn vector_space_mismatch_rolls_back_the_entire_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    let url = "https://example.org/matrix";
    let row = |text: &str, size: usize| {
        json!({
            "url":url,"text":text,"embedding":vec![1.0;size]
        })
    };
    assert_eq!(load(cwd, "db", &[row("Original clay", 256)])["indexed"], 1);
    let rows = [
        row("Overwritten basalt", 256),
        json!({
            "url":"https://example.org/wrong-dim","text":"Wrong vector","embedding":vec![1.0;512]
        }),
    ];
    fs::write(
        cwd.join("batch.jsonl"),
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    rejected(cwd, &["--dir", "db", "import", "batch.jsonl"], "mismatch");
    assert_eq!(hits(cwd, "db", "clay").as_array().unwrap().len(), 1);
    assert_eq!(hits(cwd, "db", "basalt"), json!([]));
    assert_eq!(ok(cwd, &["--dir", "db", "stats"])["vectors"], 1);
    assert_eq!(ok(cwd, &["--dir", "db", "check"])["integrity"], "ok");
    assert!(rusqlite::version_number() >= 3_051_003);
}

fn run(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sift"))
        .current_dir(cwd)
        .args(args)
        .env_remove("SIFT_EMBED_URL")
        .env_remove("SIFT_EMBED_MODEL")
        .env_remove("SIFT_EMBED_DIM")
        .env_remove("SIFT_RERANK_URL")
        .output()
        .expect("start sift")
}

fn ok(cwd: &Path, args: &[&str]) -> Value {
    let output = run(cwd, args);
    assert!(
        output.status.success(),
        "sift {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "sift {args:?} did not emit JSON ({e}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn rejected(cwd: &Path, args: &[&str], message: &str) {
    let output = run(cwd, args);
    assert!(
        !output.status.success(),
        "unexpected success: sift {args:?}"
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains(message), "sift {args:?}: {error}");
}

fn load(cwd: &Path, dir: &str, rows: &[Value]) -> Value {
    let data = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    // Deliberately leave the last line unterminated.
    fs::write(cwd.join("fixture.jsonl"), data).unwrap();
    ok(cwd, &["--dir", dir, "import", "fixture.jsonl"])
}

fn hits(cwd: &Path, dir: &str, q: &str) -> Value {
    let answer = ok(cwd, &["--dir", dir, "search", q, "--lexical"]);
    assert!(answer["results"].is_array(), "{answer}");
    answer["results"].clone()
}

#[test]
fn explicit_directory_required_and_global_on_either_side() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    rejected(cwd, &["init"], "--dir");
    rejected(cwd, &["stats"], "--dir");
    rejected(cwd, &["search", "quartz"], "--dir");
    assert_eq!(fs::read_dir(cwd).unwrap().count(), 0);

    let stats = ok(cwd, &["init", "--dir", "first store"]);
    assert_eq!(stats["budget_bytes"], 1_000_000_000_000_u64);
    assert_eq!(stats["documents"], 0);
    let stats = ok(cwd, &["--dir", "first store", "stats"]);
    assert_eq!(stats["documents"], 0);
    assert!(cwd.join("first store/sift.sqlite3").is_file());
    assert!(!cwd.join("sift.sqlite3").exists());
}

#[test]
fn budget_is_persistent_and_invalid_changes_do_not_replace_it() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    for bytes in ["16777216", "2000000000000", "2000000000001", "3000000000000"] {
        ok(cwd, &["init", "--dir", "db", "--budget-bytes", bytes]);
        let expected = bytes.parse::<u64>().unwrap();
        let stats = ok(cwd, &["--dir", "db", "stats"]);
        assert_eq!(stats["budget_bytes"], expected);
        assert!(stats["database_limit_bytes"].as_u64().unwrap() < expected);
        assert!(stats["bytes"].as_u64().unwrap() <= expected);
    }
    for bytes in ["16777215", "18446744073709551615"] {
        rejected(
            cwd,
            &["--dir", "db", "--budget-bytes", bytes, "init"],
            "budget",
        );
    }
    let stats = ok(cwd, &["stats", "--dir", "db"]);
    assert_eq!(stats["budget_bytes"], 3_000_000_000_000_u64);
}

#[test]
fn compact_search_preserves_positions_and_separates_stores() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    let url = "https://docs.example.org/crystals";
    let text = format!("{} a quartz lattice forms", "observation ".repeat(200));
    let rows = [
        json!({"url":url, "title":"Field notes", "text":text, "description":"Short abstract",
               "tier":"compact", "lang":"en"}),
        json!({"url":"https://example.org/other", "title":"Other specimen",
               "text":"A quartz crystal lattice forms.", "lang":"en"}),
        json!({"url":"https://notexample.org/notes", "title":"Glass",
               "text":"Another quartz lattice appears.", "lang":"fr"}),
    ];
    assert_eq!(load(cwd, "a", &rows)["indexed"], 3);
    let matched = hits(cwd, "a", "\"quartz lattice\" site:example.org");
    assert_eq!(matched.as_array().unwrap().len(), 1);
    assert_eq!(matched[0]["url"], url);
    assert_eq!(matched[0]["tier"], "compact");
    assert_eq!(matched[0]["snippet"], "Short abstract");
    assert_eq!(
        hits(cwd, "a", "quartz -crystal lang:fr")[0]["title"],
        "Glass"
    );

    let different = json!({"url":url,"title":"Other store", "text":"Obsidian specimens."});
    assert_eq!(load(cwd, "b", &[different])["indexed"], 1);
    assert_eq!(hits(cwd, "b", "quartz"), json!([]));
    assert_eq!(hits(cwd, "a", "obsidian"), json!([]));
    assert_eq!(hits(cwd, "b", "obsidian")[0]["title"], "Other store");
    assert_eq!(ok(cwd, &["--dir", "a", "maintain"])["documents"], 3);
    assert_eq!(ok(cwd, &["--dir", "a", "check"])["integrity"], "ok");
    assert_eq!(
        hits(cwd, "a", "\"quartz lattice\" tier:compact")[0]["url"],
        url
    );
}

#[test]
fn newer_capture_replaces_postings_and_older_replay_cannot_undo_it() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    let url = "https://example.org/observations";
    let old = json!({"url":format!("{url}#old"),"timestamp":100,"text":"Feldspar samples"});
    let alias =
        json!({"url":"https://example.org/copy","timestamp":110,"text":" Feldspar  samples\n"});
    let newer = json!({"url":url,"timestamp":200,"text":"Apatite samples"});
    let results = load(cwd, "db", &[old.clone(), alias]);
    assert_eq!(results["indexed"], 1);
    assert_eq!(results["duplicate"], 1);
    assert_eq!(hits(cwd, "db", "feldspar")[0]["url"], url);
    assert_eq!(load(cwd, "db", &[newer])["updated"], 1);
    assert_eq!(load(cwd, "db", &[old])["duplicate"], 1);
    assert_eq!(hits(cwd, "db", "feldspar"), json!([]));
    assert_eq!(hits(cwd, "db", "apatite")[0]["timestamp"], 200);
    assert_eq!(ok(cwd, &["--dir", "db", "stats"])["documents"], 1);
    assert_eq!(ok(cwd, &["--dir", "db", "check"])["integrity"], "ok");
}

#[test]
fn removal_purges_suggestions_and_prevents_reentry_until_unblocked() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    let url = "https://example.org/specimen";
    let rows = [json!({"url":url, "text":"Tourmaline deposits"})];
    let suggest = || ok(cwd, &["--dir", "db", "suggest", "tourm"])["suggestions"].clone();
    assert_eq!(load(cwd, "db", &rows)["indexed"], 1);
    assert_eq!(suggest(), json!(["tourmaline"]));
    let removed = ok(cwd, &["--dir", "db", "remove", &format!("{url}#section")]);
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["blocked"], true);
    assert_eq!(load(cwd, "db", &rows)["blocked"], 1);
    assert_eq!(hits(cwd, "db", "tourmaline"), json!([]));
    assert_eq!(suggest(), json!([]));
    assert_eq!(ok(cwd, &["--dir", "db", "stats"])["blocked"], 1);
    assert_eq!(ok(cwd, &["--dir", "db", "check"])["integrity"], "ok");
    assert_eq!(ok(cwd, &["--dir", "db", "unblock", url])["unblocked"], true);
    assert_eq!(hits(cwd, "db", "tourmaline"), json!([]));
    assert_eq!(load(cwd, "db", &rows)["indexed"], 1);
    assert_eq!(hits(cwd, "db", "tourmaline")[0]["url"], url);
}
