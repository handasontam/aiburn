use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{json, Value};
use tempfile::tempdir;

fn cli(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aiburn"));
    cmd.env("HOME", home)
        .env("CODEX_HOME", home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("TZ", "UTC");
    cmd
}

fn report(home: &Path, args: &[&str]) -> Value {
    let out = cli(home).arg("--json").args(args).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn rollout(home: &Path, path: &str, turns: &[(&str, &str, u64)]) {
    let path = home.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut log = String::new();
    for (day, model, input) in turns {
        let timestamp = format!("{day}T12:00:00Z");
        let context = json!({"type":"turn_context", "payload":{"model":model}});
        let usage = json!({"type":"event_msg", "timestamp":timestamp, "payload":{
            "type":"token_count", "info":{"last_token_usage":{"input_tokens":input}}
        }});
        log.push_str(&format!("{context}\n{usage}\n"));
    }
    fs::write(path, log).unwrap();
}

#[test]
fn sol_promotion_survives_model_spelling_and_snapshot_dates() {
    let home = tempdir().unwrap();
    let names = ["gpt-5.6-sol", "gpt-5-6-sol", "gpt-5.6-sol-20260901"];
    rollout(
        home.path(),
        "sessions/sol.jsonl",
        &names.map(|m| ("2026-09-15", m, 100_000)),
    );
    let result = report(home.path(), &["--codex"]);
    let groups = result["groups"].as_array().unwrap();
    assert_eq!(groups.len(), names.len());
    for name in names {
        let group = groups.iter().find(|g| g["models"][0] == name).unwrap();
        assert_eq!(group["cost"], 0.4, "{name}");
    }
}

#[test]
fn codex_counts_shared_history_once_and_keeps_both_tails() {
    let home = tempdir().unwrap();
    let first = ("2026-09-15", "gpt-5.6-sol", 100);
    let live = ("2026-09-16", "gpt-5.6-sol", 200);
    let archived = ("2026-09-17", "gpt-5.6-sol", 400);
    rollout(home.path(), "sessions/run.jsonl", &[first, live]);
    rollout(
        home.path(),
        "archived_sessions/run.jsonl",
        &[first, archived],
    );
    let result = report(home.path(), &["session", "--codex"]);
    assert_eq!(result["groups"].as_array().unwrap().len(), 1);
    assert_eq!(result["groups"][0]["input"], 700);
    let filtered = report(
        home.path(),
        &["--since", "2026-09-16", "--until", "2026-09-16"],
    );
    assert_eq!(filtered["groups"][0]["input"], 200);
}

#[test]
fn json_reports_missing_usage_even_when_no_groups_remain() {
    let home = tempdir().unwrap();
    let dir = home.path().join(".gemini/antigravity/conversations");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("bad.db"), "not a database").unwrap();
    let empty = report(home.path(), &["monthly"]);
    assert_eq!(empty["command"], "monthly");
    assert_eq!(empty["groups"], json!([]));
    assert_eq!(empty["warnings"]["unreadableFiles"], 1);

    let model = "unknown\"model";
    rollout(
        home.path(),
        "sessions/run.jsonl",
        &[("2024-02-29", model, 123)],
    );
    let result = report(home.path(), &["--since", "2024-02-29"]);
    assert_eq!(
        result["warnings"],
        json!({
            "unreadableFiles": 1, "unpricedTokens": 123, "unpricedModels": [model]
        })
    );
}

#[test]
fn impossible_calendar_dates_are_usage_errors() {
    let home = tempdir().unwrap();
    for (flag, day) in [("--since", "2026-02-29"), ("--until", "2026-04-31")] {
        let out = cli(home.path()).args([flag, day]).output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(flag));
    }
}
