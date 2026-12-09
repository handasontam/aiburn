use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::hash::{BuildHasher, Hash};
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap};

use crate::agg::{Query, Report};
use crate::json::P;
use crate::model::{Agent, ServiceTier, Tokens, UsageRow};
use crate::pricing::tiered_model;
use crate::time::{local_day, utc_ms};
use crate::util::{basename, file_stem, home, lines_containing, map_file, map_files};

/// One line's fields, borrowed from the mapped file.
#[derive(Default)]
struct Extract<'a> {
    typ: Option<Cow<'a, str>>,
    timestamp: Option<Cow<'a, str>>,
    request_id: Option<Cow<'a, str>>,
    session_id: Option<Cow<'a, str>>,
    cwd: Option<Cow<'a, str>>,
    msg_id: Option<Cow<'a, str>>,
    model: Option<Cow<'a, str>>,
    input: u64,
    output: u64,
    cache_creation_flat: u64,
    cache_5m: u64,
    cache_1h: u64,
    cache_read: u64,
    speed: ServiceTier,
    has_usage: bool,
}

fn parse_usage<'a>(p: &mut P<'a>, e: &mut Extract<'a>) {
    e.has_usage = true;
    if !p.enter_obj() {
        return;
    }
    while let Some(k) = p.obj_next() {
        match k {
            b"input_tokens" => e.input = p.u64().unwrap_or(0),
            b"output_tokens" => e.output = p.u64().unwrap_or(0),
            b"cache_creation_input_tokens" => e.cache_creation_flat = p.u64().unwrap_or(0),
            b"cache_read_input_tokens" => e.cache_read = p.u64().unwrap_or(0),
            b"speed" => e.speed = ServiceTier::from_name(&p.str_ref().unwrap_or_default()),
            b"cache_creation" => {
                if p.enter_obj() {
                    while let Some(kk) = p.obj_next() {
                        match kk {
                            b"ephemeral_5m_input_tokens" => e.cache_5m = p.u64().unwrap_or(0),
                            b"ephemeral_1h_input_tokens" => e.cache_1h = p.u64().unwrap_or(0),
                            _ => p.skip(),
                        }
                    }
                }
            }
            _ => p.skip(),
        }
    }
}

fn parse_message<'a>(p: &mut P<'a>, e: &mut Extract<'a>) {
    if !p.enter_obj() {
        return;
    }
    while let Some(k) = p.obj_next() {
        match k {
            b"id" => e.msg_id = p.str_ref(),
            b"model" => e.model = p.str_ref(),
            b"usage" => parse_usage(p, e),
            _ => p.skip(),
        }
    }
}

fn parse_line(bytes: &[u8]) -> Option<Extract<'_>> {
    let mut p = P::new(bytes);
    let mut e = Extract::default();
    if !p.enter_obj() {
        return None;
    }
    while let Some(k) = p.obj_next() {
        match k {
            b"type" => e.typ = p.str_ref(),
            b"timestamp" => e.timestamp = p.str_ref(),
            b"requestId" => e.request_id = p.str_ref(),
            b"sessionId" => e.session_id = p.str_ref(),
            b"cwd" => e.cwd = p.str_ref(),
            b"message" => parse_message(&mut p, &mut e),
            _ => p.skip(),
        }
    }
    Some(e)
}

/// A line that passed the filters, still borrowing the file. Most are
/// streamed duplicates, so owned rows are built only for the survivors.
struct Usage<'a> {
    at_ms: i64,
    session_id: Option<Cow<'a, str>>,
    cwd: Option<Cow<'a, str>>,
    model: Cow<'a, str>,
    speed: ServiceTier,
    tokens: Tokens,
}

type Key<'a> = (Cow<'a, str>, Cow<'a, str>);

/// (message id, request id), owned once a row outlives its file's mapping.
type Id = (String, String);

/// Rows are split by id hash, so dedup across files runs a shard per thread.
/// Merging per-file maps pairwise instead left the largest merges to run
/// alone, ~25 ms after the last file was parsed.
const SHARDS: usize = 16;

fn shard(id: &Id) -> usize {
    (FxBuildHasher.hash_one(id) % SHARDS as u64) as usize
}

#[derive(Default)]
struct Parsed {
    shards: [Vec<(Id, UsageRow)>; SHARDS],
    keyless: Vec<UsageRow>,
    unreadable: bool,
}

/// A streamed message is logged once per chunk under the same (message id,
/// request id) with constant input and growing output; the largest is final.
fn keep_largest<K: Eq + Hash, V>(
    keyed: &mut FxHashMap<K, V>,
    key: K,
    v: V,
    output: impl Fn(&V) -> u64,
) {
    match keyed.entry(key) {
        Entry::Occupied(mut e) if output(e.get()) < output(&v) => {
            e.insert(v);
        }
        Entry::Occupied(_) => {}
        Entry::Vacant(e) => {
            e.insert(v);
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

/// A file's usage lines, deduped.
#[derive(Default)]
struct Scan<'a> {
    keyed: FxHashMap<Key<'a>, Usage<'a>>,
    keyless: Vec<Usage<'a>>,
}

fn scan(data: &[u8]) -> Scan<'_> {
    let needle = memchr::memmem::Finder::new(b"\"input_tokens\"");
    let mut out = Scan::default();
    for line in lines_containing(data, &needle) {
        let Some(e) = parse_line(line) else { continue };
        if e.typ.as_deref() != Some("assistant") || !e.has_usage {
            continue;
        }
        let model = match e.model {
            Some(m) if m != "<synthetic>" => m,
            _ => continue,
        };
        let Some(at_ms) = e.timestamp.as_deref().and_then(utc_ms) else {
            continue;
        };
        // Older logs have only the flat field, which is all 5-minute writes.
        let (cw5, cw1h) = if e.cache_5m != 0 || e.cache_1h != 0 {
            (e.cache_5m, e.cache_1h)
        } else {
            (e.cache_creation_flat, 0)
        };
        let usage = Usage {
            at_ms,
            session_id: e.session_id,
            cwd: e.cwd,
            model,
            speed: e.speed,
            tokens: Tokens {
                input: e.input,
                output: e.output,
                cache_write_5m: cw5,
                cache_write_1h: cw1h,
                cache_read: e.cache_read,
            },
        };
        match (e.msg_id, e.request_id) {
            (Some(id), Some(req)) => {
                keep_largest(&mut out.keyed, (id, req), usage, |u| u.tokens.output)
            }
            _ => out.keyless.push(usage),
        }
    }
    out
}

fn parse_file(path: &Path) -> Parsed {
    let Ok(data) = map_file(path) else {
        return Parsed {
            unreadable: true,
            ..Parsed::default()
        };
    };
    let Scan { keyed, keyless } = scan(&data);

    let folder_project = project_from_folder(path);
    let stem = file_stem(path);
    let row = |u: Usage| UsageRow {
        agent: Agent::Claude,
        at_ms: u.at_ms,
        date: local_day(u.at_ms),
        session_id: u.session_id.map_or_else(|| stem.clone(), Cow::into_owned),
        project: u
            .cwd
            .as_deref()
            .map(basename)
            .unwrap_or_else(|| folder_project.clone()),
        model: tiered_model(u.model.into_owned(), u.speed),
        tokens: u.tokens,
    };
    let mut parsed = Parsed {
        keyless: keyless.into_iter().map(row).collect(),
        ..Parsed::default()
    };
    for ((id, req), u) in keyed {
        let id = (id.into_owned(), req.into_owned());
        parsed.shards[shard(&id)].push((id, row(u)));
    }
    parsed
}

pub fn load(q: &Query) -> Report {
    let parsed: Vec<Parsed> = claude_dirs()
        .iter()
        .flat_map(|d| map_files(d, "jsonl", &parse_file))
        .collect();
    let scanned = parsed.len();
    let mut shards: [Vec<Vec<(Id, UsageRow)>>; SHARDS] = Default::default();
    let mut keyless = Vec::new();
    let mut unreadable = 0;
    for p in parsed {
        unreadable += p.unreadable as usize;
        keyless.extend(p.keyless);
        for (files, rows) in shards.iter_mut().zip(p.shards) {
            files.push(rows);
        }
    }
    // Resumed sessions can re-log a message in another file. Each shard
    // dedups across files in file order, so ties keep the earlier file.
    let mut report = shards
        .into_par_iter()
        .flat_map_iter(|files| {
            let mut keyed = FxHashMap::default();
            for (id, row) in files.into_iter().flatten() {
                keep_largest(&mut keyed, id, row, |r| r.tokens.output);
            }
            keyed.into_values()
        })
        .chain(keyless)
        .fold(Report::default, |mut r, row| {
            r.add(q, row);
            r
        })
        .reduce(Report::default, Report::merged);
    report.footer.scanned_files = scanned;
    report.footer.unreadable_files = unreadable;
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
        let keyed: Vec<_> = parsed.shards.iter().flatten().collect();
        assert_eq!(keyed.len(), 1);
        assert_eq!(keyed[0].0, ("m1".to_string(), "r1".to_string()));
        assert_eq!(keyed[0].1.tokens.output, 120);
        assert_eq!(parsed.keyless.len(), 1);
    }
}
