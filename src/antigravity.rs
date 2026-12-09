//! Antigravity keeps one SQLite database per conversation, named by its id,
//! under `~/.gemini/antigravity*/conversations/`. Usage lives in protobuf
//! blobs: each `steps.metadata` row carries the model call that produced the
//! step and when; `gen_metadata` rows repeat most of those calls undated and
//! name the model behind each numeric model id. Field numbers follow ccusage's
//! reverse-engineered schema.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};

use crate::agg::{Query, Report};
use crate::model::{Agent, Tokens, UsageRow};
use crate::time::local_day;
use crate::util::{file_stem, find_files, home};

/// Any SQLite error or undecodable blob: the database's usage is missing, and
/// the footer says so.
struct Unreadable;

impl From<rusqlite::Error> for Unreadable {
    fn from(_: rusqlite::Error) -> Self {
        Unreadable
    }
}

fn varint(b: &mut &[u8]) -> Result<u64, Unreadable> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = b.split_first().ok_or(Unreadable)?;
        *b = rest;
        v |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err(Unreadable)
}

enum Wire<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

/// The top-level fields of one protobuf message; nested messages stay bytes.
struct Msg<'a>(Vec<(u64, Wire<'a>)>);

impl<'a> Msg<'a> {
    fn decode(mut b: &'a [u8]) -> Result<Self, Unreadable> {
        let mut fields = Vec::new();
        while !b.is_empty() {
            let tag = varint(&mut b)?;
            let wire = match tag & 7 {
                0 => Wire::Varint(varint(&mut b)?),
                2 => {
                    let n = usize::try_from(varint(&mut b)?).map_err(|_| Unreadable)?;
                    let bytes = b.get(..n).ok_or(Unreadable)?;
                    b = &b[n..];
                    Wire::Bytes(bytes)
                }
                1 | 5 => {
                    let n = if tag & 7 == 1 { 8 } else { 4 };
                    b = b.get(n..).ok_or(Unreadable)?;
                    Wire::Fixed
                }
                _ => return Err(Unreadable),
            };
            fields.push((tag >> 3, wire));
        }
        Ok(Msg(fields))
    }

    fn uint(&self, n: u64) -> u64 {
        self.0
            .iter()
            .rev()
            .find_map(|(f, w)| match w {
                Wire::Varint(v) if *f == n => Some(*v),
                _ => None,
            })
            .unwrap_or(0)
    }

    fn all(&self, n: u64) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.0.iter().filter_map(move |(f, w)| match w {
            Wire::Bytes(b) if *f == n => Some(*b),
            _ => None,
        })
    }

    fn msg(&self, n: u64) -> Result<Option<Msg<'a>>, Unreadable> {
        self.all(n).next().map(Msg::decode).transpose()
    }

    fn text(&self, n: u64) -> Option<&'a str> {
        self.all(n)
            .next()
            .and_then(|b| std::str::from_utf8(b).ok())
            .filter(|s| !s.trim().is_empty())
    }
}

/// A `google.protobuf.Timestamp`, in Unix milliseconds.
fn timestamp_ms(m: Option<Msg>) -> Option<i64> {
    let m = m?;
    let secs = i64::try_from(m.uint(1)).ok().filter(|s| *s > 0)?;
    Some(secs * 1000 + (m.uint(2) / 1_000_000) as i64)
}

struct Call {
    /// The response id, which the same call keeps across tables, retries and
    /// backup copies of the database.
    key: Option<String>,
    at_ms: Option<i64>,
    model_id: u64,
    tokens: Tokens,
}

/// Appends the usage in field `usage` and in each retry under `retries`.
/// A retry that only mirrors the primary attempt shares its key.
fn push_calls(
    m: &Msg,
    usage: u64,
    retries: u64,
    at_ms: Option<i64>,
    out: &mut Vec<Call>,
) -> Result<(), Unreadable> {
    let retried = m.all(retries).map(|r| Msg::decode(r)?.msg(2));
    for u in std::iter::once(m.msg(usage)).chain(retried) {
        let Some(u) = u? else { continue };
        let reasoning = u.uint(9);
        out.push(Call {
            key: [11, 12, 7]
                .into_iter()
                .find_map(|n| u.text(n))
                .map(String::from),
            at_ms,
            model_id: u.uint(1),
            tokens: Tokens {
                // Fresh input: cache reads are counted apart.
                input: u.uint(2),
                // Total output, including reasoning; older rows may only
                // carry the visible and reasoning parts.
                output: u.uint(3).max(u.uint(10) + reasoning),
                cache_write_5m: u.uint(4),
                cache_read: u.uint(5),
                ..Default::default()
            },
        });
    }
    Ok(())
}

/// `Gemini 4 Neon (XHigh)` and `gemini-4-neon` are one model; the effort level
/// does not change its price.
fn model_slug(name: &str) -> String {
    let base = name.split(" (").next().unwrap_or(name).trim();
    base.to_ascii_lowercase().replace(' ', "-")
}

fn read_db(path: &Path) -> Result<Vec<(Option<String>, UsageRow)>, Unreadable> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // Mapped pages instead of one read() per 4 KB page: while the JSONL
    // scanners saturate the kernel, page reads made this ~20x slower.
    db.pragma_update(None, "mmap_size", 1i64 << 30)?;
    let tables: HashSet<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let blobs = |table: &str, column: &str| -> Result<Vec<Vec<u8>>, Unreadable> {
        if !tables.contains(table) {
            return Ok(Vec::new());
        }
        let sql = format!("SELECT {column} FROM {table} WHERE {column} IS NOT NULL ORDER BY rowid");
        let rows = db
            .prepare(&sql)?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    };

    let mut calls = Vec::new();
    for b in blobs("steps", "metadata")? {
        let step = Msg::decode(&b)?;
        let at_ms = timestamp_ms(step.msg(8)?.or(step.msg(1)?));
        push_calls(&step, 9, 28, at_ms, &mut calls)?;
    }
    let mut models: HashMap<u64, String> = HashMap::new();
    for b in blobs("gen_metadata", "data")? {
        let Some(chat) = Msg::decode(&b)?.msg(1)? else {
            continue;
        };
        if let Some(name) = chat.text(19).or(chat.text(21)) {
            models.insert(chat.uint(3), model_slug(name));
        }
        let at_ms = match chat.msg(9)? {
            Some(info) => timestamp_ms(info.msg(4)?),
            None => None,
        };
        push_calls(&chat, 4, 17, at_ms, &mut calls)?;
    }
    // When the conversation started: the date for calls logged undated.
    let mut started = None;
    if let Some(b) = blobs("trajectory_metadata_blob", "data")?.first() {
        started = timestamp_ms(Msg::decode(b)?.msg(2)?);
    }

    let session_id = file_stem(path);
    Ok(calls
        .into_iter()
        .filter(|c| c.tokens.total() > 0)
        .filter_map(|c| {
            let at_ms = c.at_ms.or(started)?;
            let model = models
                .get(&c.model_id)
                .cloned()
                .unwrap_or_else(|| format!("antigravity-model-{}", c.model_id));
            let row = UsageRow {
                agent: Agent::Antigravity,
                at_ms,
                date: local_day(at_ms),
                session_id: session_id.clone(),
                project: String::new(),
                model,
                tokens: c.tokens,
            };
            Some((c.key, row))
        })
        .collect())
}

/// Live roots first: a call found again in a backup copy is skipped.
fn conversation_dirs() -> Vec<PathBuf> {
    let Some(h) = home() else {
        return Vec::new();
    };
    let gemini = h.join(".gemini");
    [
        gemini.join("antigravity"),
        gemini.join("antigravity-cli"),
        gemini.join("antigravity-ide"),
        gemini.join("antigravity-acp"),
        h.join(".config").join("antigravity"),
        gemini.join("antigravity-backup"),
    ]
    .into_iter()
    .map(|d| d.join("conversations"))
    .collect()
}

pub fn load(q: &Query) -> Report {
    let files: Vec<PathBuf> = conversation_dirs()
        .iter()
        .flat_map(|d| find_files(d, &["db"]))
        .collect();
    fold(&files, q)
}

fn fold(files: &[PathBuf], q: &Query) -> Report {
    let parsed: Vec<_> = files.par_iter().map(|f| read_db(f)).collect();
    let mut report = Report::default();
    report.footer.scanned_files = files.len();
    let mut seen = HashSet::new();
    for db in parsed {
        let Ok(rows) = db else {
            report.footer.unreadable_files += 1;
            continue;
        };
        for (key, row) in rows {
            if key.is_none_or(|k| seen.insert(k)) {
                report.add(q, row);
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agg::Command;

    fn varint_bytes(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while v >= 0x80 {
            out.push(v as u8 | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
        out
    }

    fn uint(n: u64, v: u64) -> Vec<u8> {
        [varint_bytes(n << 3), varint_bytes(v)].concat()
    }

    fn field(n: u64, b: &[u8]) -> Vec<u8> {
        [
            varint_bytes(n << 3 | 2),
            varint_bytes(b.len() as u64),
            b.to_vec(),
        ]
        .concat()
    }

    fn usage(response_id: &str, input: u64) -> Vec<u8> {
        [
            uint(1, 7),
            uint(2, input),
            uint(3, 50),
            uint(5, 1_000),
            uint(9, 10),
            uint(10, 40),
            field(11, response_id.as_bytes()),
        ]
        .concat()
    }

    #[test]
    fn each_call_counts_once_with_its_named_model() {
        // A step logs its call plus a mirrored retry, and gen_metadata logs it
        // again: one call. A call only gen_metadata has is still counted, at
        // the conversation's start. The model is named only by gen_metadata.
        let path = std::env::temp_dir().join("aiburn-test-antigravity.db");
        let _ = std::fs::remove_file(&path);
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE steps (idx integer PRIMARY KEY, metadata blob);
             CREATE TABLE gen_metadata (idx integer PRIMARY KEY, data blob);
             CREATE TABLE trajectory_metadata_blob (id text PRIMARY KEY, data blob);",
        )
        .unwrap();
        let step = [
            field(8, &uint(1, 1_796_622_801)),
            field(9, &usage("r1", 100)),
            field(28, &field(2, &usage("r1", 100))),
        ]
        .concat();
        let generation = |response_id: &str, name: &str| {
            let chat = [
                uint(3, 7),
                field(4, &usage(response_id, 200)),
                field(19, name.as_bytes()),
            ]
            .concat();
            field(1, &chat)
        };
        let insert = |sql: &str, blob: Vec<u8>| db.execute(sql, [blob]).unwrap();
        insert("INSERT INTO steps VALUES (0, ?1)", step);
        insert(
            "INSERT INTO gen_metadata VALUES (0, ?1)",
            generation("r1", "gemini-4-neon"),
        );
        insert(
            "INSERT INTO gen_metadata VALUES (1, ?1)",
            generation("r2", "Gemini 4 Neon (XHigh)"),
        );
        insert(
            "INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)",
            field(2, &uint(1, 1_796_600_000)),
        );
        drop(db);

        let q = Query {
            command: Command::Session,
            since: None,
            until: None,
        };
        let report = fold(std::slice::from_ref(&path), &q);
        let _ = std::fs::remove_file(&path);
        assert_eq!(report.footer.unreadable_files, 0);
        let g = report.groups.values().next().unwrap();
        assert_eq!((g.input, g.output, g.cache), (300, 100, 2_000));
        assert_eq!(g.models.iter().collect::<Vec<_>>(), ["gemini-4-neon"]);
        assert_eq!(g.last_ts, 1_796_622_801_000);
    }
}
