use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use memchr::memmem::Finder;
use rayon::prelude::*;

use crate::agg::{Query, Report};
use crate::json::P;
use crate::model::{Agent, ServiceTier, Tokens, UsageRow};
use crate::pricing::tiered_model;
use crate::time::{parse_ts, Day};
use crate::util::{basename, file_stem, find_files, home, lines, map_file};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
struct RawUsage {
    input: u64,
    cached: u64,
    output: u64,
}

#[derive(Default)]
struct Extract {
    typ: Option<String>,
    timestamp: Option<String>,
    payload_type: Option<String>,
    model: Option<String>,
    cwd: Option<String>,
    service_tier: Option<String>,
    session_id: Option<String>,
    has_fork_parent: bool,
    total: Option<RawUsage>,
    last: Option<RawUsage>,
}

fn parse_raw(p: &mut P) -> Option<RawUsage> {
    if !p.enter_obj() {
        return None;
    }
    let mut u = RawUsage::default();
    while let Some(k) = p.obj_next() {
        match k {
            b"input_tokens" => u.input = p.u64().unwrap_or(0),
            b"cached_input_tokens" => u.cached = p.u64().unwrap_or(0),
            b"output_tokens" => u.output = p.u64().unwrap_or(0),
            _ => p.skip(),
        }
    }
    Some(u)
}

fn parse_info(p: &mut P, e: &mut Extract) {
    if !p.enter_obj() {
        return;
    }
    while let Some(k) = p.obj_next() {
        match k {
            b"total_token_usage" => e.total = parse_raw(p),
            b"last_token_usage" => e.last = parse_raw(p),
            _ => p.skip(),
        }
    }
}

fn parse_thread_settings(p: &mut P, e: &mut Extract) {
    if !p.enter_obj() {
        return;
    }
    while let Some(k) = p.obj_next() {
        match k {
            b"service_tier" => e.service_tier = p.str_opt(),
            _ => p.skip(),
        }
    }
}

fn parse_payload(p: &mut P, e: &mut Extract) {
    if !p.enter_obj() {
        return;
    }
    while let Some(k) = p.obj_next() {
        match k {
            b"id" => e.session_id = p.str_opt(),
            b"type" => e.payload_type = p.str_opt(),
            b"model" => e.model = p.str_opt(),
            b"cwd" => e.cwd = p.str_opt(),
            b"forked_from_id" => e.has_fork_parent = p.str_opt().is_some(),
            b"thread_settings" => parse_thread_settings(p, e),
            b"info" => parse_info(p, e),
            _ => p.skip(),
        }
    }
}

fn codex_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".codex")))
}

/// For events that never recorded a tier. `[profiles.*]` tiers are ignored
/// because the log doesn't say which profile was active. This reads today's
/// config, so changing it re-prices old events that carry no tier.
fn configured_service_tier() -> ServiceTier {
    codex_home()
        .and_then(|base| fs::read_to_string(base.join("config.toml")).ok())
        .map_or(ServiceTier::Standard, |c| service_tier_from_config(&c))
}

fn service_tier_from_config(config: &str) -> ServiceTier {
    for line in config.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.starts_with('[') {
            break; // keys below the first section header are not top-level
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "service_tier" {
            return ServiceTier::from_name(value.trim().trim_matches(['"', '\'']));
        }
    }
    ServiceTier::Standard
}

fn parse_line(bytes: &[u8]) -> Option<Extract> {
    let mut p = P::new(bytes);
    let mut e = Extract::default();
    if !p.enter_obj() {
        return None;
    }
    while let Some(k) = p.obj_next() {
        match k {
            b"type" => e.typ = p.str_opt(),
            b"timestamp" => e.timestamp = p.str_opt(),
            b"payload" => parse_payload(&mut p, &mut e),
            _ => p.skip(),
        }
    }
    Some(e)
}

fn codex_dirs() -> Vec<PathBuf> {
    match codex_home() {
        Some(b) => [b.join("sessions"), b.join("archived_sessions")]
            .into_iter()
            .filter(|p| p.is_dir())
            .collect(),
        None => Vec::new(),
    }
}

/// Extract the trailing UUID from a `rollout-<ts>-<uuid>.jsonl` filename.
fn uuid_from_name(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let parts: Vec<&str> = stem.split('-').collect();
    let n = parts.len();
    if n >= 5 {
        let tail = &parts[n - 5..];
        let ok = tail[0].len() == 8
            && tail[1].len() == 4
            && tail[2].len() == 4
            && tail[3].len() == 4
            && tail[4].len() == 12
            && tail
                .iter()
                .all(|g| g.bytes().all(|b| b.is_ascii_hexdigit()));
        if ok {
            return Some(tail.join("-"));
        }
    }
    None
}

fn session_id_of(path: &Path) -> String {
    uuid_from_name(path).unwrap_or_else(|| file_stem(path))
}

fn delta(cur: RawUsage, prev: Option<RawUsage>) -> RawUsage {
    match prev {
        None => cur,
        Some(p) => RawUsage {
            input: cur.input.saturating_sub(p.input),
            cached: cur.cached.saturating_sub(p.cached),
            output: cur.output.saturating_sub(p.output),
        },
    }
}

/// Matches ccusage.
fn event_usage(
    total: Option<RawUsage>,
    last: Option<RawUsage>,
    prev_total: &mut Option<RawUsage>,
) -> RawUsage {
    let moved = total.is_none_or(|t| *prev_total != Some(t));
    let usage = last
        .filter(|_| moved)
        .or_else(|| total.map(|t| delta(t, *prev_total)))
        .unwrap_or_default();
    if let Some(t) = total {
        *prev_total = Some(t);
    }
    usage
}

/// Forking or resuming rewrites the parent's records as one burst tens of
/// milliseconds long; the session's own first turn follows a pause of seconds.
/// ccusage uses the same cutoff.
const REPLAY_BURST_GAP_MS: i64 = 1_000;

/// Message bodies and compaction summaries make up most of a rollout; their
/// `type` sits in the first bytes, so they skip the full-line scan.
fn wanted_line(line: &[u8]) -> bool {
    // Built once: `memmem::find` would set up a searcher per call.
    static SKIP: LazyLock<[Finder; 2]> = LazyLock::new(|| {
        [
            b"\"type\":\"response_item\"".as_slice(),
            b"\"type\":\"compacted\"",
        ]
        .map(Finder::new)
    });
    static WANT: LazyLock<[Finder; 4]> = LazyLock::new(|| {
        [
            b"\"token_count\"".as_slice(),
            b"\"turn_context\"",
            b"\"thread_settings_applied\"",
            b"\"session_meta\"",
        ]
        .map(Finder::new)
    });
    let head = &line[..line.len().min(96)];
    !SKIP.iter().any(|f| f.find(head).is_some()) && WANT.iter().any(|f| f.find(line).is_some())
}

struct Snapshot {
    at_ms: i64,
    date: Day,
    total: Option<RawUsage>,
    last: Option<RawUsage>,
    replayed: bool,
    model: String,
    project: String,
}

fn snapshots(data: &[u8], fallback_tier: ServiceTier) -> impl Iterator<Item = Snapshot> + '_ {
    let mut model: Option<String> = None;
    let mut service_tier = fallback_tier;
    let mut seen_meta = false;
    let mut own_session_id = None;
    let mut replay_burst_last_ms: Option<i64> = None;
    let mut project = String::new();
    lines(data)
        .filter(|line| wanted_line(line))
        .filter_map(move |line| {
            let e = parse_line(line)?;
            if e.typ.as_deref() == Some("session_meta") {
                if (!seen_meta && e.has_fork_parent)
                    || (seen_meta && e.session_id != own_session_id)
                {
                    if let Some((ms, _)) = e.timestamp.as_deref().and_then(parse_ts) {
                        replay_burst_last_ms = Some(ms);
                    }
                }
                if !seen_meta {
                    own_session_id = e.session_id;
                }
                seen_meta = true;
                return None;
            }
            if e.typ.as_deref() == Some("turn_context") {
                if let Some(m) = e.model {
                    model = Some(m);
                }
                if let Some(cw) = e.cwd {
                    project = basename(&cw);
                }
                return None;
            }
            if e.typ.as_deref() == Some("event_msg")
                && e.payload_type.as_deref() == Some("thread_settings_applied")
            {
                if let Some(tier) = e.service_tier {
                    service_tier = ServiceTier::from_name(&tier);
                }
                return None;
            }
            if e.typ.as_deref() != Some("event_msg")
                || e.payload_type.as_deref() != Some("token_count")
            {
                return None;
            }
            let (at_ms, date) = parse_ts(e.timestamp.as_deref()?)?;
            let replayed =
                replay_burst_last_ms.is_some_and(|prev| at_ms - prev <= REPLAY_BURST_GAP_MS);
            replay_burst_last_ms = replayed.then_some(at_ms);
            if e.total.is_none() && e.last.is_none() {
                return None;
            }
            Some(Snapshot {
                at_ms,
                date,
                total: e.total,
                last: e.last,
                replayed,
                model: tiered_model(
                    model.clone().unwrap_or_else(|| "unknown".to_string()),
                    service_tier,
                ),
                project: project.clone(),
            })
        })
}

fn build_report(
    paths: &[PathBuf],
    session_id: &str,
    q: &Query,
    fallback_tier: ServiceTier,
) -> Report {
    let mut report = Report::default();
    let mut prev_total = None;
    let mut record = |s: Snapshot| {
        // Replayed snapshots still advance the baseline for the next delta.
        let last = event_usage(s.total, s.last, &mut prev_total);
        if s.replayed || (last.input == 0 && last.output == 0) {
            return;
        }
        let cached = last.cached.min(last.input);
        report.add(
            q,
            UsageRow {
                agent: Agent::Codex,
                at_ms: s.at_ms,
                date: s.date,
                session_id: session_id.to_string(),
                project: s.project,
                model: s.model,
                tokens: Tokens {
                    input: last.input - cached,
                    output: last.output,
                    cache_read: cached,
                    ..Default::default()
                },
            },
        );
    };

    // A live rollout and its archive can overlap without either being complete.
    // Merge before differencing counters. Only multi-file sessions need buffering.
    let mut sources = HashMap::new();
    let mut merged = Vec::new();
    let mut unreadable = 0;
    for (source, path) in paths.iter().enumerate() {
        let Ok(data) = map_file(path) else {
            unreadable += 1;
            continue;
        };
        let events = snapshots(&data, fallback_tier);
        if paths.len() == 1 {
            events.for_each(&mut record);
        } else {
            merged.extend(events.filter(|s| {
                // Keep repetitions within a file. Live context wins on overlap.
                let key = (s.at_ms, s.total, s.last);
                *sources.entry(key).or_insert(source) == source
            }));
        }
    }
    merged.sort_by_key(|s| s.at_ms);
    merged.into_iter().for_each(record);
    report.footer.scanned_files = paths.len();
    report.footer.unreadable_files = unreadable;
    report
}

pub fn load(q: &Query) -> Report {
    let mut sessions: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for dir in codex_dirs() {
        for path in find_files(&dir, "jsonl") {
            sessions.entry(session_id_of(&path)).or_default().push(path);
        }
    }
    let fallback_tier = configured_service_tier();
    sessions
        .into_par_iter()
        .map(|(sid, paths)| build_report(&paths, &sid, q, fallback_tier))
        .reduce(Report::default, Report::merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agg::Command;

    #[test]
    fn config_tier_reads_top_level_key() {
        assert_eq!(
            service_tier_from_config("service_tier = \"fast\""),
            ServiceTier::Fast
        );
        assert_eq!(
            service_tier_from_config("service_tier = 'priority'"),
            ServiceTier::Fast
        );
        assert_eq!(
            service_tier_from_config("service_tier = \"default\""),
            ServiceTier::Standard
        );
        assert_eq!(
            service_tier_from_config("model = \"gpt-5.6\""),
            ServiceTier::Standard
        );
    }

    #[test]
    fn config_tier_strips_inline_comments() {
        assert_eq!(
            service_tier_from_config("service_tier = \"fast\"  # premium"),
            ServiceTier::Fast
        );
    }

    #[test]
    fn config_tier_ignores_sectioned_keys() {
        assert_eq!(
            service_tier_from_config("[profiles.speedy]\nservice_tier = \"fast\""),
            ServiceTier::Standard
        );
    }

    fn raw(input: u64, cached: u64, output: u64) -> RawUsage {
        RawUsage {
            input,
            cached,
            output,
        }
    }

    #[test]
    fn event_usage_prefers_recorded_last_when_totals_move() {
        // A counter reset dips the totals, but the recorded per-turn usage
        // still counts and the baseline follows the new epoch.
        let mut prev = Some(raw(500_000, 0, 20_000));
        let got = event_usage(
            Some(raw(12_000, 0, 300)),
            Some(raw(12_000, 0, 300)),
            &mut prev,
        );
        assert_eq!(got, raw(12_000, 0, 300));
        assert_eq!(prev, Some(raw(12_000, 0, 300)));
    }

    #[test]
    fn event_usage_skips_reemitted_snapshots() {
        let mut prev = Some(raw(1_000, 0, 50));
        let got = event_usage(Some(raw(1_000, 0, 50)), Some(raw(1_000, 0, 50)), &mut prev);
        assert_eq!(got, RawUsage::default());
    }

    #[test]
    fn event_usage_falls_back_to_delta_without_last() {
        let mut prev = Some(raw(900, 100, 40));
        let got = event_usage(Some(raw(1_000, 100, 50)), None, &mut prev);
        assert_eq!(got, raw(100, 0, 10));
    }

    fn run(name: &str, lines: &[&str]) -> Report {
        let path = std::env::temp_dir().join(format!("aiburn-test-{name}.jsonl"));
        std::fs::write(&path, lines.join("\n")).unwrap();
        let q = Query {
            command: Command::Daily,
            since: None,
            until: None,
        };
        let report = build_report(
            std::slice::from_ref(&path),
            &session_id_of(&path),
            &q,
            ServiceTier::Standard,
        );
        let _ = std::fs::remove_file(&path);
        report
    }

    fn token_count(ts: &str, total: (u64, u64, u64), last: (u64, u64, u64)) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{},"cached_input_tokens":{},"output_tokens":{}}},"last_token_usage":{{"input_tokens":{},"cached_input_tokens":{},"output_tokens":{}}}}}}}}}"#,
            total.0, total.1, total.2, last.0, last.1, last.2
        )
    }

    #[test]
    fn replayed_history_is_absorbed() {
        // Fork/resume shape: own session_meta, then the parent's replayed
        // session_meta, turn_context, and a dense token burst — all stamped
        // at the rewrite instant — then the session's own turn after a real
        // pause. Only the own turn may be counted.
        let burst1 = token_count("2026-01-01T00:00:10.002Z", (1_000, 0, 50), (1_000, 0, 50));
        let burst2 = token_count("2026-01-01T00:00:10.003Z", (3_000, 0, 150), (2_000, 0, 100));
        let own = token_count("2026-01-01T00:00:20.000Z", (3_400, 0, 170), (400, 0, 20));
        let report = run(
            "replay",
            &[
                r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"id":"child"}}"#,
                r#"{"timestamp":"2026-01-01T00:00:10.000Z","type":"session_meta","payload":{"id":"parent"}}"#,
                r#"{"timestamp":"2026-01-01T00:00:10.001Z","type":"turn_context","payload":{"model":"gpt-5.2","cwd":"/p"}}"#,
                &burst1,
                &burst2,
                &own,
            ],
        );
        assert_eq!(report.agent_total(Agent::Codex).1, 420);
    }

    #[test]
    fn fork_marker_absorbs_history_before_parent_metadata() {
        // Observed forks begin with token history, then copy the parent's
        // metadata. The first replay also crosses a wall-clock second.
        let burst = token_count(
            "2026-01-01T00:00:11.001Z",
            (1_000, 500, 50),
            (1_000, 500, 50),
        );
        let duplicate = token_count(
            "2026-01-01T00:00:20.000Z",
            (1_000, 500, 50),
            (1_000, 500, 50),
        );
        let own = token_count("2026-01-01T00:00:20.100Z", (1_400, 600, 70), (400, 100, 20));
        for parent_metadata in [false, true] {
            let mut lines = vec![
                r#"{"timestamp":"2026-01-01T00:00:10.999Z","type":"session_meta","payload":{"id":"child","forked_from_id":"parent"}}"#,
                &burst,
            ];
            if parent_metadata {
                lines.push(r#"{"timestamp":"2026-01-01T00:00:11.002Z","type":"session_meta","payload":{"id":"parent"}}"#);
            }
            lines.extend([
                r#"{"timestamp":"2026-01-01T00:00:19.000Z","type":"turn_context","payload":{"model":"gpt-5.2"}}"#,
                &duplicate,
                &own,
            ]);
            let report = run("fork-leading-history", &lines);
            assert_eq!(report.agent_total(Agent::Codex).1, 420);
            assert_eq!(report.groups.len(), 1);
            let g = report.groups.values().next().unwrap();
            assert_eq!((g.input, g.cache, g.output), (300, 100, 20));
        }
    }

    #[test]
    fn fork_without_replayed_usage_keeps_its_first_turn() {
        let own = token_count("2026-01-01T00:00:20.000Z", (400, 100, 20), (400, 100, 20));
        let report = run(
            "fork-no-history",
            &[
                r#"{"timestamp":"2026-01-01T00:00:10.000Z","type":"session_meta","payload":{"id":"child","forked_from_id":"parent"}}"#,
                r#"{"timestamp":"2026-01-01T00:00:19.000Z","type":"turn_context","payload":{"model":"gpt-5.2"}}"#,
                &own,
            ],
        );
        assert_eq!(report.agent_total(Agent::Codex).1, 420);
    }

    #[test]
    fn same_session_resume_keeps_requests_within_the_replay_gap() {
        let first = token_count(
            "2026-01-01T00:00:05.000Z",
            (1_000, 500, 50),
            (1_000, 500, 50),
        );
        let resumed = token_count("2026-01-01T00:00:10.800Z", (1_400, 600, 70), (400, 100, 20));
        let report = run(
            "resume",
            &[
                r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"id":"solo"}}"#,
                r#"{"timestamp":"2026-01-01T00:00:01.000Z","type":"turn_context","payload":{"model":"gpt-5.2"}}"#,
                &first,
                r#"{"timestamp":"2026-01-01T00:00:10.000Z","type":"session_meta","payload":{"id":"solo"}}"#,
                &resumed,
            ],
        );
        assert_eq!(report.agent_total(Agent::Codex).1, 1_470);
    }

    #[test]
    fn cumulative_deltas_span_archived_and_live_files_before_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live.jsonl");
        let archive = dir.path().join("archive.jsonl");
        let total = |ts, input| {
            format!(
                r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{input}}}}}}}}}"#
            )
        };
        fs::write(&archive, total("2026-01-01T12:00:00Z", 100)).unwrap();
        fs::write(&live, total("2026-01-05T12:00:00Z", 350)).unwrap();
        let q = Query {
            command: Command::Daily,
            since: Day::parse("2026-01-03"),
            until: None,
        };
        let report = build_report(&[live, archive], "run", &q, ServiceTier::Standard);
        assert_eq!(report.agent_total(Agent::Codex).1, 250);
    }

    #[test]
    fn unreadable_file_is_counted_not_ignored() {
        let path = std::env::temp_dir().join("aiburn-test-does-not-exist.jsonl");
        let q = Query {
            command: Command::Daily,
            since: None,
            until: None,
        };
        let report = build_report(&[path], "x", &q, ServiceTier::Standard);
        assert_eq!(report.footer.unreadable_files, 1);
    }

    #[test]
    fn plain_rollout_counts_every_turn() {
        // Two turns 100ms apart with no second session_meta: the burst gap
        // must not apply, or dense real turns would be swallowed as replay.
        // Codex's `input_tokens` includes the cached portion, so the second
        // turn's 500 cached tokens move from input to cache, not both.
        let t1 = token_count("2026-01-01T00:00:10.000Z", (1_000, 0, 50), (1_000, 0, 50));
        let t2 = token_count(
            "2026-01-01T00:00:10.100Z",
            (3_000, 500, 150),
            (2_000, 500, 100),
        );
        let report = run(
            "plain",
            &[
                r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"id":"solo"}}"#,
                r#"{"timestamp":"2026-01-01T00:00:05.000Z","type":"turn_context","payload":{"model":"gpt-5.2","cwd":"/p"}}"#,
                &t1,
                &t2,
            ],
        );
        assert_eq!(report.agent_total(Agent::Codex).1, 3_150);
        let g = report.groups.values().next().unwrap();
        assert_eq!((g.input, g.cache, g.output), (2_500, 500, 150));
    }
}
