//! Exercise writer settings in separate processes to isolate global state.
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

fn run(cwd: &Path, name: &str, args: &[&str], settings: &[(&str, &str)]) -> Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sift"));
    for key in std::env::vars_os().map(|(k, _)| k) {
        if key.to_string_lossy().starts_with("SIFT_") { cmd.env_remove(key); }
    }
    let out = cmd.current_dir(cwd).args(["--dir", name]).args(args)
        .envs(settings.iter().copied()).output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn rows(reply: &Value) -> Vec<(i64, f64)> {
    reply["results"].as_array().unwrap().iter().map(|row|
        (row["id"].as_i64().unwrap(), row["score"].as_f64().unwrap())).collect()
}

#[test]
fn full_lexical_budget_preserves_scores_and_negative_and_phrase_queries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let data = (0..16).map(|i| json!({
        "url": format!("https://example.org/research/topic{i}"),
        // Freeze the age factor across processes, even at a second boundary.
        "title":"origin survey", "timestamp": 4_102_444_800_i64,
        "text": format!("origin survey tide reading data collected during summer at shore {} {} coast station {}",
                        "tide ".repeat(200+i), i, if i%2 == 0 {"north"} else {"south"})
    }).to_string()).collect::<Vec<_>>().join("\n");
    fs::write(root.join("pages"), data).unwrap();
    let full = [("SIFT_IMPACT_POSTINGS_BYTES", "0")];
    let import = ["import", "pages"];
    run(root, "teacher", &import, &[]);
    run(root, "student", &["--impact", "--display-budget-bytes", "64", "import", "pages"], &full);
    let db = Connection::open(root.join("student/sift.sqlite3")).unwrap();
    assert_eq!(db.query_row("SELECT count(*) FROM docs WHERE discovery=0 AND tier='passage'",
        [], |r| r.get::<_, i64>(0)).unwrap(), 16);
    drop(db);
    for packed in [false, true] {
        if packed {
            for name in ["teacher", "student"] { run(root, name, &["pack"], &[]); }
        }
        for q in ["origin", "\"coast station\"", "origin -north", "tide -north", "inurl:research",
                  "intitle:survey", "north OR south"] {
            let args = ["search", q, "--lexical"];
            let reference = rows(&run(root, "teacher", &args, &[]));
            assert!(!reference.is_empty());
            assert_eq!(rows(&run(root, "student", &args, &[])), reference, "{q}");
        }
        // Tide is present in every evidence window. North only occurs outside
        // the retained passage, so its exclusion must rely on full postings.
        let args = ["search", "tide -north", "--lexical", "--evidence-only"];
        let verified = run(root, "student", &args, &[]);
        assert_eq!(rows(&verified).len(), 8, "packed={packed}, {verified}");
        assert!(rows(&verified).iter().all(|(id, _)| id % 2 == 0));
        let tail = ["search", "\"coast station\"", "--lexical", "--evidence-only"];
        assert!(rows(&run(root, "student", &tail, &[])).is_empty());
    }
}

#[test]
fn impact_does_not_verify_words_cut_at_display_or_sample_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // All titles match. Only one body contains the complete word. The first
    // two boundaries fall just after "solar" inside a longer token.
    let docs = [
        ("display", format!("{}solarization", "-".repeat(123))),
        ("sample", format!("{} solarization", "-".repeat(32_762))),
        ("whole", format!("{} solar then", "-".repeat(32_762))),
    ];
    let data = docs.into_iter().map(|(name, body)| json!({
        "url": format!("https://example.org/{name}"), "title":"solar", "text":body
    }).to_string()).collect::<Vec<_>>().join("\n");
    fs::write(root.join("pages"), data).unwrap();
    run(root, "index", &["--impact", "--display-budget-bytes", "64", "import", "pages"],
        &[("SIFT_IMPACT_POSTINGS_BYTES", "0")]);
    for packed in [false, true] {
        if packed { run(root, "index", &["pack"], &[]); }
        let all = run(root, "index", &["search", "\"solar\"", "--lexical", "--evidence"], &[]);
        assert_eq!(rows(&all).len(), 3);
        for hit in all["results"].as_array().unwrap() {
            assert_eq!(hit["evidence"]["exact_phrase_verified"],
                       hit["url"] == "https://example.org/whole", "{hit}");
        }
        let strict = run(root, "index", &["search", "\"solar\"", "--lexical", "--evidence-only"], &[]);
        assert_eq!(rows(&strict).len(), 1);
        assert_eq!(strict["results"][0]["url"], "https://example.org/whole");
    }
}

#[test]
fn impact_selects_real_terms_and_invalidates_signatures_on_retraining() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let body = format!("orbital research {} AX-7942 ion",
        (0..300).map(|i| format!("measurement{i} ")).collect::<String>());
    let doc = json!({"url":"https://example.org/study/deep", "title":"Source",
                     "timestamp":1790000000, "text":body});
    fs::write(root.join("pages"), doc.to_string()).unwrap();
    let args = ["--impact", "--premium-percent", "0", "import", "pages", "--direct-pack"];
    let result = run(root, "index", &args, &[]);
    assert_eq!(result["indexed"], 1);
    let query = ["search", "ion", "--lexical"];
    assert!(rows(&run(root, "index", &query, &[])).is_empty());
    let settings = [("SIFT_IMPACT_MODEL", "model.json"), ("SIFT_IMPACT_POSTINGS_BYTES", "64")];
    let put_model = |weight| {
        let file = json!({"version":1,"terms":{"ion":weight}});
        fs::write(root.join("model.json"), file.to_string()).unwrap();
        run(root, "index", &args, &settings);
        let db = Connection::open(root.join("index/sift.sqlite3")).unwrap();
        db.query_row("SELECT signature FROM docs", [], |r| r.get::<_,Vec<u8>>(0)).unwrap()
    };
    let stamp = put_model(255);
    assert_eq!(rows(&run(root, "index", &query, &[])).len(), 1);
    assert_eq!(stamp, put_model(255));
    assert_ne!(stamp, put_model(224));
    assert_eq!(rows(&run(root, "index", &["search", "inurl:deep", "--lexical"], &[])).len(), 1);
    assert_eq!(run(root, "index", &["check"], &[])["integrity"], "ok");
}
