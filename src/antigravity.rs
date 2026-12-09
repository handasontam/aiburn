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

/// What a logged model name says.
enum Name {
    /// A model name as reported, e.g. `gemini-4-neon`.
    Real(String),
    /// `model_placeholder_m<N>`: stands for model id 1000 + N.
    Placeholder(u64),
}

/// `Gemini 4 Neon (XHigh)` and `gemini-4-neon` are one model; the effort level
/// does not change its price. Exceptions are ccusage's, matched before spaces
/// become dashes because `Gemini 3 Flash` is 3.6 Flash but `gemini-3-flash`
/// is 3 Flash.
fn read_name(raw: &str) -> Name {
    let lower = raw.to_ascii_lowercase();
    let base = lower.split('(').next().unwrap_or("").trim();
    if let Some(n) = base
        .strip_prefix("model_placeholder_m")
        .and_then(|n| n.parse::<u64>().ok())
    {
        return Name::Placeholder(1000 + n);
    }
    let known = match base {
        "gemini 3 flash" => "gemini-3.6-flash",
        // Without these the prefix rule would bill 3 Flash, a third the rate.
        "gemini-3-flash-agent"
        | "gemini-3-flash-agent-a"
        | "gemini-3-flash-agent-b"
        | "gemini-3-flash-a"
        | "gemini-3-flash-b" => "gemini-3.5-flash",
        "gemini-pro-default" | "gemini-pro-agent" => "gemini-3.1-pro",
        "model_openai_gpt_oss_120b_medium" => "gpt-oss-120b",
        _ => return Name::Real(base.replace(' ', "-")),
    };
    Name::Real(known.to_string())
}

/// Models a conversation may bill without ever naming, by id, from ccusage's
/// reverse-engineered map.
fn known_model(id: u64) -> Option<&'static str> {
    Some(match id {
        246 => "gemini-2.5-pro",
        312 | 313 | 329 => "gemini-2.5-flash",
        330 => "gemini-2.5-flash-lite",
        281 | 282 => "claude-sonnet-4",
        290 | 291 => "claude-opus-4",
        333 | 334 => "claude-sonnet-4-5",
        340 | 341 => "claude-haiku-4-5",
        342 => "gpt-oss-120b",
        1016 | 1036 | 1037 => "gemini-3.1-pro",
        1018 | 1047 | 1084 => "gemini-3-flash",
        1020 | 1132 | 1133 | 1187 => "gemini-3.5-flash",
        1026 => "claude-opus-4-6",
        1035 => "claude-sonnet-4-6",
        1050 => "gemini-3.1-flash-lite",
        1071..=1073 => "gemini-3.6-flash",
        1298..=1300 => "gemini-3.7-flash",
        1318..=1320 => "gemini-3.8-flash",
        1402 => "claude-opus-5-5",
        1417..=1419 => "gemini-4-argon",
        _ => return None,
    })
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
        if let Some(raw) = chat.text(19).or(chat.text(21)) {
            let id = chat.uint(3);
            match read_name(raw) {
                Name::Real(name) => {
                    models.insert(id, name);
                }
                // A real name for the same id wins, whichever row comes first.
                Name::Placeholder(p) => {
                    if let Some(name) = known_model(p) {
                        models.entry(id).or_insert_with(|| name.to_string());
                    }
                }
            }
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
            let model = match models.get(&c.model_id) {
                Some(name) => name.clone(),
                None => known_model(c.model_id).map_or_else(
                    || format!("antigravity-model-{}", c.model_id),
                    str::to_string,
                ),
            };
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
        .flat_map(|d| find_files(d, "db"))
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
    use crate::pricing::cost_for;

    fn price(name: &str) -> Option<f64> {
        let t = Tokens {
            input: 1_000_000,
            output: 1_000_000,
            ..Default::default()
        };
        cost_for(name, &t, 0)
    }

    fn name_of(raw: &str) -> String {
        match read_name(raw) {
            Name::Real(name) => name,
            Name::Placeholder(id) => known_model(id).expect(raw).to_string(),
        }
    }

    #[test]
    fn every_spelling_of_a_model_bills_its_rate() {
        // (id, placeholder, display name, priced as); ids and placeholders
        // from ccusage's map.
        let cases = [
            (
                1318,
                Some("model_placeholder_m318"),
                "Gemini 3.8 Flash (High)",
                "gemini-3.8-flash",
            ),
            (
                1073,
                Some("model_placeholder_m73"),
                "Gemini 3.6 Flash (Low)",
                "gemini-3.6-flash",
            ),
            (
                1417,
                Some("model_placeholder_m417"),
                "Gemini 4 Argon",
                "gemini-4-argon",
            ),
            (
                1050,
                Some("model_placeholder_m50"),
                "Gemini 3.1 Flash Lite",
                "gemini-3.1-flash-lite",
            ),
            (
                1036,
                Some("model_placeholder_m36"),
                "Gemini 3.1 Pro (High)",
                "gemini-3.1-pro-preview",
            ),
            (
                1402,
                Some("model_placeholder_m402"),
                "Claude Opus 5.5",
                "claude-opus-5-5",
            ),
            (
                333,
                None,
                "Claude Sonnet 4.5 (Thinking)",
                "claude-sonnet-4-5",
            ),
        ];
        for (id, placeholder, display, priced_as) in cases {
            let want = price(priced_as);
            assert!(want.is_some(), "{priced_as}");
            assert_eq!(price(known_model(id).unwrap()), want, "{id}");
            for raw in placeholder.into_iter().chain([display]) {
                assert_eq!(price(&name_of(raw)), want, "{raw}");
            }
        }
        for (raw, priced_as) in [
            ("Gemini 3 Flash", "gemini-3.6-flash"),
            ("gemini-3-flash", "gemini-3-flash-preview"),
            ("gemini-3-flash-agent-b", "gemini-3.5-flash"),
            ("gemini-pro-agent", "gemini-3.1-pro-preview"),
            ("Gemini 3 Pro (High)", "gemini-3-pro-preview"),
        ] {
            assert_eq!(price(&name_of(raw)), price(priced_as), "{raw}");
        }
        // A typo in the id map would surface as an unpriced row.
        for id in 0..2000 {
            if let Some(name) = known_model(id) {
                assert!(
                    price(name).is_some() || name == "gpt-oss-120b",
                    "{id} {name}"
                );
            }
        }
    }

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
        // the conversation's start. The model is named only by gen_metadata,
        // and a placeholder logged later for the same id does not rename it.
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
            "INSERT INTO gen_metadata VALUES (2, ?1)",
            generation("r1", "model_placeholder_m417"),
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
