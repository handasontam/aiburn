//! Gemini CLI writes `~/.gemini/tmp/<project>/chats/` as one JSON document per
//! session (`{"sessionId", "messages": [...]}`) or, in newer versions, JSONL:
//! a header line with `sessionId`, then one line per message, where a message
//! can be logged again under the same `id` as it updates.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::agg::{Query, Report};
use crate::json::P;
use crate::model::{Agent, Tokens, UsageRow};
use crate::time::parse_ts;
use crate::util::{file_stem, find_files, home};

/// Counts as Gemini reports them: `input` includes `cached`, while `thoughts`
/// and `tool` are counted apart from `output` and `input`.
#[derive(Default)]
struct RawTokens {
    input: u64,
    output: u64,
    cached: u64,
    thoughts: u64,
    tool: u64,
}

impl RawTokens {
    fn billed(&self) -> Tokens {
        let cached = self.cached.min(self.input);
        Tokens {
            input: self.input - cached + self.tool,
            output: self.output + self.thoughts,
            cache_read: cached,
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct Record {
    session_id: Option<String>,
    id: Option<String>,
    typ: Option<String>,
    timestamp: Option<String>,
    model: Option<String>,
    tokens: Option<RawTokens>,
}

fn parse_tokens(p: &mut P) -> Option<RawTokens> {
    if !p.enter_obj() {
        return None;
    }
    let mut t = RawTokens::default();
    while let Some(k) = p.obj_next() {
        match k {
            "input" => t.input = p.u64().unwrap_or(0),
            "output" => t.output = p.u64().unwrap_or(0),
            "cached" => t.cached = p.u64().unwrap_or(0),
            "thoughts" => t.thoughts = p.u64().unwrap_or(0),
            "tool" => t.tool = p.u64().unwrap_or(0),
            _ => p.skip(),
        }
    }
    Some(t)
}

/// One object; the elements of a session document's `messages` are appended
/// to `out` as records of their own.
fn parse_record(p: &mut P, out: &mut Vec<Record>) -> Record {
    let mut r = Record::default();
    if !p.enter_obj() {
        return r;
    }
    while let Some(k) = p.obj_next() {
        match k {
            "sessionId" => r.session_id = p.str_opt(),
            "id" => r.id = p.str_opt(),
            "type" => r.typ = p.str_opt(),
            "timestamp" => r.timestamp = p.str_opt(),
            "model" => r.model = p.str_opt(),
            "tokens" => r.tokens = parse_tokens(p),
            "messages" => {
                if p.enter_arr() {
                    while p.arr_next() {
                        let m = parse_record(p, out);
                        out.push(m);
                    }
                }
            }
            _ => p.skip(),
        }
    }
    r
}

/// Older Gemini CLI names project folders by a SHA-256 of the path, which
/// can't be reversed; newer ones use the folder's name.
fn project_of(path: &Path) -> String {
    let name = path
        .parent()
        .filter(|chats| chats.ends_with("chats"))
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let hashed = name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit());
    if hashed {
        String::new()
    } else {
        name.to_string()
    }
}

fn file_report(path: &Path, q: &Query) -> Report {
    let mut report = Report::default();
    let Ok(bytes) = std::fs::read(path) else {
        report.footer.unreadable_files = 1;
        return report;
    };
    let documents: Vec<&[u8]> = if path.extension().is_some_and(|e| e == "jsonl") {
        bytes.split(|&b| b == b'\n').collect()
    } else {
        vec![&bytes]
    };
    let mut records = Vec::new();
    for doc in documents {
        let r = parse_record(&mut P::new(doc), &mut records);
        records.push(r);
    }

    let session_id = records
        .iter()
        .rev()
        .find_map(|r| r.session_id.clone())
        .unwrap_or_else(|| file_stem(path));
    let project = project_of(path);
    let mut model = None;
    let mut rows: Vec<UsageRow> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for r in records {
        if r.model.is_some() {
            model = r.model.clone();
        }
        let (Some(tokens), Some(ts)) = (&r.tokens, &r.timestamp) else {
            continue;
        };
        if r.typ.as_deref() != Some("gemini") {
            continue;
        }
        let Some((at_ms, date)) = parse_ts(ts) else {
            continue;
        };
        let row = UsageRow {
            agent: Agent::Gemini,
            at_ms,
            date,
            session_id: session_id.clone(),
            project: project.clone(),
            model: model.clone().unwrap_or_else(|| "unknown".to_string()),
            tokens: tokens.billed(),
        };
        match r.id.map(|id| by_id.entry(id)) {
            Some(Entry::Occupied(e)) => rows[*e.get()] = row,
            Some(Entry::Vacant(e)) => {
                e.insert(rows.len());
                rows.push(row);
            }
            None => rows.push(row),
        }
    }
    for row in rows {
        report.add(q, row);
    }
    report
}

pub fn load(q: &Query) -> Report {
    let files: Vec<PathBuf> = home()
        .map(|h| find_files(&h.join(".gemini").join("tmp"), &["json", "jsonl"]))
        .unwrap_or_default();
    let mut report = files
        .par_iter()
        .map(|f| file_report(f, q))
        .reduce(Report::default, Report::merged);
    report.footer.scanned_files = files.len();
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agg::Command;

    fn run(name: &str, body: &str) -> Report {
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, body).unwrap();
        let q = Query {
            command: Command::Daily,
            since: None,
            until: None,
        };
        let report = file_report(&path, &q);
        let _ = std::fs::remove_file(&path);
        report
    }

    const TOKENS: &str =
        r#"{"input":13464,"output":505,"cached":2842,"thoughts":1936,"tool":7,"total":15912}"#;

    #[test]
    fn cached_leaves_input_and_thoughts_join_output() {
        // `input` already contains the cached prompt and `output` leaves out
        // thinking; counting either as logged double-bills the prompt or
        // drops most of the output.
        let doc = format!(
            r#"{{"sessionId":"s","messages":[
              {{"id":"u","type":"user","timestamp":"2026-01-30T06:47:16.022Z","content":"hi"}},
              {{"id":"g","type":"gemini","timestamp":"2026-01-30T06:47:55.243Z","content":"x",
                "tokens":{TOKENS},"model":"gemini-3-pro-preview"}}
            ]}}"#
        );
        let report = run("aiburn-test-gemini.json", &doc);
        let g = report.groups.values().next().unwrap();
        assert_eq!(report.groups.len(), 1);
        assert_eq!((g.input, g.cache, g.output), (10_629, 2_842, 2_441));
    }

    #[test]
    fn jsonl_keeps_the_last_record_per_message_id() {
        let line = |output: u64| {
            format!(
                r#"{{"id":"g","type":"gemini","timestamp":"2026-05-17T11:07:32.000Z","model":"gemini-3-flash-preview","tokens":{{"input":10,"output":{output}}}}}"#
            )
        };
        let body = [
            r#"{"sessionId":"s","startTime":"2026-05-17T11:07:00.000Z"}"#.to_string(),
            line(5),
            line(9),
        ]
        .join("\n");
        let report = run("aiburn-test-gemini.jsonl", &body);
        assert_eq!(report.agent_total(Agent::Gemini).1, 19);
    }
}
