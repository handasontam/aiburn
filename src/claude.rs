use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::agg::{Query, Report};
use crate::json::{contains, P};
use crate::model::{Agent, ServiceTier, Tokens, UsageRow};
use crate::pricing::tiered_model;
use crate::time::parse_ts;
use crate::util::{basename, file_stem, find_files, for_each_line, home};

#[derive(Default)]
struct Extract {
    typ: Option<String>,
    timestamp: Option<String>,
    request_id: Option<String>,
    session_id: Option<String>,
    cwd: Option<String>,
    msg_id: Option<String>,
    model: Option<String>,
    input: u64,
    output: u64,
    cache_creation_flat: u64,
    cache_5m: u64,
    cache_1h: u64,
    cache_read: u64,
    speed: ServiceTier,
    has_usage: bool,
}

fn parse_usage(p: &mut P, e: &mut Extract) {
    e.has_usage = true;
    if !p.enter_obj() {
        return;
    }
    while let Some(k) = p.obj_next() {
        match k {
            "input_tokens" => e.input = p.u64().unwrap_or(0),
            "output_tokens" => e.output = p.u64().unwrap_or(0),
            "cache_creation_input_tokens" => e.cache_creation_flat = p.u64().unwrap_or(0),
            "cache_read_input_tokens" => e.cache_read = p.u64().unwrap_or(0),
            "speed" => e.speed = ServiceTier::from_name(&p.str_opt().unwrap_or_default()),
            "cache_creation" => {
                if p.enter_obj() {
                    while let Some(kk) = p.obj_next() {
                        match kk {
                            "ephemeral_5m_input_tokens" => e.cache_5m = p.u64().unwrap_or(0),
                            "ephemeral_1h_input_tokens" => e.cache_1h = p.u64().unwrap_or(0),
                            _ => p.skip(),
                        }
                    }
                }
            }
            _ => p.skip(),
        }
    }
}

fn parse_message(p: &mut P, e: &mut Extract) {
    if !p.enter_obj() {
        return;
    }
    while let Some(k) = p.obj_next() {
        match k {
            "id" => e.msg_id = p.str_opt(),
            "model" => e.model = p.str_opt(),
            "usage" => parse_usage(p, e),
            _ => p.skip(),
        }
    }
}

fn parse_line(bytes: &[u8]) -> Option<Extract> {
    let mut p = P::new(bytes);
    let mut e = Extract::default();
    if !p.enter_obj() {
        return None;
    }
    while let Some(k) = p.obj_next() {
        match k {
            "type" => e.typ = p.str_opt(),
            "timestamp" => e.timestamp = p.str_opt(),
            "requestId" => e.request_id = p.str_opt(),
            "sessionId" => e.session_id = p.str_opt(),
            "cwd" => e.cwd = p.str_opt(),
            "message" => parse_message(&mut p, &mut e),
            _ => p.skip(),
        }
    }
    Some(e)
}

struct Parsed {
    keyed: HashMap<String, UsageRow>,
    keyless: Vec<UsageRow>,
    unreadable: bool,
}

/// A streamed message is logged once per chunk under the same (message id,
/// request id) with constant input and growing output; the largest is final.
fn keep_largest(keyed: &mut HashMap<String, UsageRow>, key: String, row: UsageRow) {
    match keyed.entry(key) {
        Entry::Occupied(mut e) if e.get().tokens.output < row.tokens.output => {
            e.insert(row);
        }
        Entry::Occupied(_) => {}
        Entry::Vacant(e) => {
            e.insert(row);
        }
    }
}

fn claude_dirs() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(env) = std::env::var("CLAUDE_CONFIG_DIR") {
        for p in env.split(',') {
            candidates.push(Path::new(p.trim()).join("projects"));
        }
    }
    if let Some(h) = home() {
        candidates.push(h.join(".claude").join("projects"));
        candidates.push(h.join(".config").join("claude").join("projects"));
    }
    let mut seen = std::collections::HashSet::new();
    candidates
        .into_iter()
        .filter(|p| seen.insert(p.clone()) && p.is_dir())
        .collect()
}

/// Claude names folders like `-Users-me-code-foo`.
fn project_from_folder(path: &Path) -> String {
    let folder = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    folder
        .split('-')
        .rfind(|s| !s.is_empty())
        .unwrap_or(folder)
        .to_string()
}

fn parse_file(path: &Path) -> Parsed {
    let folder_project = project_from_folder(path);
    let stem = file_stem(path);
    let mut out = Parsed {
        keyed: HashMap::new(),
        keyless: Vec::new(),
        unreadable: false,
    };

    let read = for_each_line(path, |line| {
        if !contains(line, b"\"input_tokens\"") {
            return;
        }
        let Some(e) = parse_line(line) else { return };
        if e.typ.as_deref() != Some("assistant") || !e.has_usage {
            return;
        }
        let model = match e.model {
            Some(m) if m != "<synthetic>" => tiered_model(m, e.speed),
            _ => return,
        };
        let Some(ts) = e.timestamp else { return };
        let Some((ts_ms, date)) = parse_ts(&ts) else {
            return;
        };

        // Older logs have only the flat field, which is all 5-minute writes.
        let (cw5, cw1h) = if e.cache_5m != 0 || e.cache_1h != 0 {
            (e.cache_5m, e.cache_1h)
        } else {
            (e.cache_creation_flat, 0)
        };
        let tokens = Tokens {
            input: e.input,
            output: e.output,
            cache_write_5m: cw5,
            cache_write_1h: cw1h,
            cache_read: e.cache_read,
        };
        let row = UsageRow {
            agent: Agent::Claude,
            at_ms: ts_ms,
            date,
            session_id: e.session_id.unwrap_or_else(|| stem.clone()),
            project: e
                .cwd
                .as_deref()
                .map(basename)
                .unwrap_or_else(|| folder_project.clone()),
            model,
            tokens,
        };

        match (e.msg_id, e.request_id) {
            (Some(id), Some(req)) => keep_largest(&mut out.keyed, format!("{id}::{req}"), row),
            _ => out.keyless.push(row),
        }
    });
    out.unreadable = read.is_err();
    out
}

pub fn load(q: &Query) -> Report {
    let files: Vec<PathBuf> = claude_dirs()
        .iter()
        .flat_map(|d| find_files(d, &["jsonl"]))
        .collect();
    let partials: Vec<Parsed> = files.par_iter().map(|f| parse_file(f)).collect();
    // Resumed sessions can re-log the same message in another file.
    let mut keyed: HashMap<String, UsageRow> = HashMap::new();
    let mut report = Report::default();
    report.footer.scanned_files = files.len();
    for p in partials {
        report.footer.unreadable_files += p.unreadable as usize;
        for (k, row) in p.keyed {
            keep_largest(&mut keyed, k, row);
        }
        for row in p.keyless {
            report.add(q, row);
        }
    }
    for row in keyed.into_values() {
        report.add(q, row);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(msg_id: &str, req: &str, output: u64) -> String {
        let id = if msg_id.is_empty() {
            String::new()
        } else {
            format!(r#""id":"{msg_id}","#)
        };
        let req = if req.is_empty() {
            String::new()
        } else {
            format!(r#""requestId":"{req}","#)
        };
        format!(
            r#"{{"type":"assistant","timestamp":"2026-01-01T00:00:00.000Z",{req}"sessionId":"s","message":{{{id}"model":"claude-opus-5","usage":{{"input_tokens":100,"output_tokens":{output},"cache_read_input_tokens":40}}}}}}"#
        )
    }

    #[test]
    fn streamed_snapshots_keep_the_largest_output() {
        // One message is logged once per streamed chunk under the same
        // (message id, request id) with output growing; summing would
        // over-count every Claude reply. Snapshots are deliberately out of
        // order here so "largest" is distinguishable from "last". Rows
        // without ids are never deduped.
        let path = std::env::temp_dir().join("aiburn-test-claude-dedup.jsonl");
        let lines = [
            assistant("m1", "r1", 10),
            assistant("m1", "r1", 120),
            assistant("m1", "r1", 50),
            assistant("", "", 7),
        ];
        std::fs::write(&path, lines.join("\n")).unwrap();
        let parsed = parse_file(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(parsed.keyed.len(), 1);
        assert_eq!(parsed.keyed["m1::r1"].tokens.output, 120);
        assert_eq!(parsed.keyless.len(), 1);
    }
}
