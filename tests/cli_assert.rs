use std::path::PathBuf;
use std::process::Command;

use genai_top::model::{CostBreakdown, NormalizedSpan, PriceStatus, SpanKind};
use genai_top::store::{Store, StoreConfig};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_genai-top"))
}

/// Creates a test TempDir inside `target/test-tmp` (never in `/tmp`).
fn project_tempdir() -> tempfile::TempDir {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::TempDir::new_in(&base).unwrap()
}

#[test]
fn demo_seeding_and_assert_pass_and_all_violations() {
    let dir = project_tempdir();
    let db_path = dir.path().join("demo.db");

    // 1. Seed demo DB headlessly
    let out = bin()
        .args(["demo", "--headless", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "demo --headless failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Passing assert across human, json, markdown formats
    let pass_human = bin()
        .args([
            "assert",
            "--db",
            db_path.to_str().unwrap(),
            "--all",
            "--max-usd",
            "10.0",
            "--min-cache-hit",
            "10%",
            "--max-tokens",
            "1000000",
            "--max-tool-calls",
            "50",
            "--max-duration-ms",
            "60000",
            "--max-errors",
            "5",
            "--fail-on-unpriced",
        ])
        .output()
        .unwrap();
    assert_eq!(pass_human.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&pass_human.stdout).contains("PASS"));

    let pass_json = bin()
        .args([
            "assert",
            "--db",
            db_path.to_str().unwrap(),
            "--all",
            "--max-usd",
            "10.0",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(pass_json.status.code(), Some(0));
    let j: serde_json::Value = serde_json::from_slice(&pass_json.stdout).unwrap();
    assert_eq!(j["passed"], true);

    let pass_md = bin()
        .args([
            "assert",
            "--db",
            db_path.to_str().unwrap(),
            "--all",
            "--max-usd",
            "10.0",
            "--format",
            "markdown",
        ])
        .output()
        .unwrap();
    assert_eq!(pass_md.status.code(), Some(0));
    let md = String::from_utf8_lossy(&pass_md.stdout);
    assert!(md.contains("| Status | Rule |"));
    assert!(md.contains("**PASS**"));

    // 3. Every threshold violation exits with code 1
    let violation_cases: &[&[&str]] = &[
        &["--all", "--max-usd", "0.0001"],
        &["--all", "--min-cache-hit", "0.99"],
        &["--all", "--max-tokens", "10"],
        &["--all", "--max-tool-calls", "1"],
        &["--all", "--max-duration-ms", "10"],
        &["--all", "--max-errors", "0"],
    ];
    for flags in violation_cases {
        let mut cmd = bin();
        cmd.args(["assert", "--db", db_path.to_str().unwrap()])
            .args(*flags);
        let res = cmd.output().unwrap();
        assert_eq!(
            res.status.code(),
            Some(1),
            "expected exit 1 for flags {:?}, got {:?}, stdout={}, stderr={}",
            flags,
            res.status.code(),
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr),
        );
    }

    // 4. --fail-on-unpriced violation (exit 1) + 0-input trace --min-cache-hit violation (exit 1)
    let store = Store::open(StoreConfig::file(db_path.clone())).unwrap();
    let unpriced = NormalizedSpan {
        trace_id: "dddd0000000000000000000000000001".into(),
        span_id: "dddd000000000001".into(),
        name: "chat unknown-model".into(),
        span_kind: SpanKind::LlmChat,
        effective_model: Some("unknown-custom-model".into()),
        input_tokens: 100,
        uncached_input_tokens: 100,
        output_tokens: 50,
        start_time_ns: 1_780_000_000_000_000_000,
        end_time_ns: 1_780_000_000_100_000_000,
        duration_ms: 100.0,
        cost: CostBreakdown {
            price_status: PriceStatus::Unpriced,
            ..Default::default()
        },
        ingested_at_ns: 1_780_000_000_000_000_000,
        ..Default::default()
    };
    let zero_input = NormalizedSpan {
        trace_id: "dddd0000000000000000000000000002".into(),
        span_id: "dddd000000000002".into(),
        name: "tool-only trace".into(),
        span_kind: SpanKind::ToolCall,
        tool_name: Some("ping".into()),
        start_time_ns: 1_780_000_001_000_000_000,
        end_time_ns: 1_780_000_001_050_000_000,
        duration_ms: 50.0,
        ingested_at_ns: 1_780_000_001_000_000_000,
        ..Default::default()
    };
    store.ingest_blocking(vec![unpriced, zero_input]).unwrap();
    store.shutdown();

    let unpriced_fail = bin()
        .args([
            "assert",
            "--db",
            db_path.to_str().unwrap(),
            "--trace",
            "dddd0000000000000000000000000001",
            "--fail-on-unpriced",
        ])
        .output()
        .unwrap();
    assert_eq!(unpriced_fail.status.code(), Some(1));

    let zero_in_fail = bin()
        .args([
            "assert",
            "--db",
            db_path.to_str().unwrap(),
            "--trace",
            "dddd0000000000000000000000000002",
            "--min-cache-hit",
            "0.1",
        ])
        .output()
        .unwrap();
    assert_eq!(zero_in_fail.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&zero_in_fail.stdout).contains("0 input tokens"),
        "expected 0 input tokens message, got {}",
        String::from_utf8_lossy(&zero_in_fail.stdout)
    );

    // 5. Ambiguous trace prefix (`dddd` matches two traces) -> exit 2
    let ambig = bin()
        .args([
            "assert",
            "--db",
            db_path.to_str().unwrap(),
            "--trace",
            "dddd",
            "--max-usd",
            "1.0",
        ])
        .output()
        .unwrap();
    assert_eq!(ambig.status.code(), Some(2));
}

#[test]
fn assert_operational_errors_return_exit_2() {
    let dir = project_tempdir();

    // 1. Missing DB file -> exit 2
    let missing_db = dir.path().join("does-not-exist.db");
    let res = bin()
        .args([
            "assert",
            "--db",
            missing_db.to_str().unwrap(),
            "--all",
            "--max-usd",
            "1.0",
        ])
        .output()
        .unwrap();
    assert_eq!(res.status.code(), Some(2));

    // 2. Empty DB with --all -> exit 2
    let empty_db = dir.path().join("empty.db");
    let store = Store::open(StoreConfig::file(empty_db.clone())).unwrap();
    store.shutdown();

    let empty_all = bin()
        .args([
            "assert",
            "--db",
            empty_db.to_str().unwrap(),
            "--all",
            "--max-usd",
            "1.0",
        ])
        .output()
        .unwrap();
    assert_eq!(empty_all.status.code(), Some(2));

    // 3. Zero thresholds -> exit 2
    let zero_rules = bin()
        .args(["assert", "--db", empty_db.to_str().unwrap(), "--all"])
        .output()
        .unwrap();
    assert_eq!(zero_rules.status.code(), Some(2));

    // 4. Invalid ratio -> exit 2
    let bad_ratio = bin()
        .args([
            "assert",
            "--db",
            empty_db.to_str().unwrap(),
            "--all",
            "--min-cache-hit",
            "1.5",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_ratio.status.code(), Some(2));

    // 5. Nonexistent trace -> exit 2
    let not_found = bin()
        .args([
            "assert",
            "--db",
            empty_db.to_str().unwrap(),
            "--trace",
            "deadbeef",
            "--max-usd",
            "1.0",
        ])
        .output()
        .unwrap();
    assert_eq!(not_found.status.code(), Some(2));
}
