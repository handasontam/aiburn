mod agg;
mod antigravity;
mod chart;
mod claude;
mod codex;
mod json;
mod model;
mod pricing;
mod time;
mod util;

use std::collections::BTreeSet;
use std::io::{IsTerminal, Write};
use std::time::Instant;

use agg::{Command, Group, Query, Report};
use model::Agent;
use time::Day;
use util::{commas, cost, human, render_table, Paint};

const HELP: &str = "aiburn — fast Claude Code, Codex + Antigravity usage & cost

Usage:
  aiburn [command] [options]

Commands:
  daily      Per-day usage and cost (default)
  monthly    Per-month usage and cost
  session    Per-session usage and cost

Options:
  --since <YYYY-MM-DD>   Only include usage on/after this date
  --until <YYYY-MM-DD>   Only include usage on/before this date
  --claude               Only Claude Code (agent flags combine)
  --codex                Only Codex
  --antigravity          Only Antigravity
  --all                  Show every session (session view; default: top 25)
  --exact                Full token counts instead of K/M/B/T
  --json                 Emit JSON instead of a table
  -h, --help             Show this help
  -v, --version          Show version";

const SESSION_LIMIT: usize = 25;

struct Options {
    command: Command,
    json: bool,
    all: bool,
    exact: bool,
    /// Empty means every agent.
    agents: BTreeSet<Agent>,
    since: Option<Day>,
    until: Option<Day>,
}

fn parse_args() -> Result<Options, i32> {
    let mut o = Options {
        command: Command::Daily,
        json: false,
        all: false,
        exact: false,
        agents: BTreeSet::new(),
        since: None,
        until: None,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "daily" => o.command = Command::Daily,
            "monthly" => o.command = Command::Monthly,
            "session" => o.command = Command::Session,
            "--json" => o.json = true,
            "--all" => o.all = true,
            "--exact" => o.exact = true,
            "--since" => {
                i += 1;
                o.since = Some(date_arg(a, args.get(i))?);
            }
            "--until" => {
                i += 1;
                o.until = Some(date_arg(a, args.get(i))?);
            }
            "-h" | "--help" => {
                println!("{HELP}");
                return Err(0);
            }
            "-v" | "--version" => {
                println!("{}", env!("CARGO_PKG_VERSION"));
                return Err(0);
            }
            _ => match a.strip_prefix("--").and_then(Agent::parse) {
                Some(agent) => {
                    o.agents.insert(agent);
                }
                None => {
                    eprintln!("aiburn: unknown argument \"{a}\"\n\n{HELP}");
                    return Err(1);
                }
            },
        }
        i += 1;
    }
    Ok(o)
}

fn date_arg(flag: &str, value: Option<&String>) -> Result<Day, i32> {
    value.and_then(|v| Day::parse(v)).ok_or_else(|| {
        eprintln!("aiburn: {flag} expects a date as YYYY-MM-DD");
        1
    })
}

fn short_model(m: &str) -> String {
    let m = m.strip_prefix("claude-").unwrap_or(m);
    match m.rsplit_once('-') {
        Some((head, tail)) if tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_digit()) => {
            head.to_string()
        }
        _ => m.to_string(),
    }
}

fn tok(n: u64, exact: bool) -> String {
    if exact {
        commas(n)
    } else {
        human(n)
    }
}

fn models_cell(g: &Group) -> String {
    let names: Vec<String> = g.models.iter().map(|m| short_model(m)).collect();
    let full = names.join(", ");
    if full.chars().count() <= 40 {
        return full;
    }
    let mut out = String::new();
    let mut shown = 0;
    for n in &names {
        let piece_len = n.chars().count() + if out.is_empty() { 0 } else { 2 };
        if out.chars().count() + piece_len > 34 {
            break;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(n);
        shown += 1;
    }
    match names.len() - shown {
        0 => out,
        rest => format!("{out}, +{rest}"),
    }
}

fn render_period(groups: &[&Group], label: &str, exact: bool, paint: &Paint) -> String {
    let mut rows: Vec<Vec<String>> = Vec::with_capacity(groups.len());
    let mut prev_period = "";
    let mut prev_agent = None;
    for g in groups {
        let same_period = g.period == prev_period;
        let period_cell = if same_period {
            String::new()
        } else {
            g.period.clone()
        };
        let agent_cell = if same_period && prev_agent == Some(g.agent) {
            String::new()
        } else {
            g.agent.as_str().to_string()
        };
        prev_period = &g.period;
        prev_agent = Some(g.agent);
        rows.push(vec![
            period_cell,
            agent_cell,
            models_cell(g),
            tok(g.input, exact),
            tok(g.output, exact),
            tok(g.cache, exact),
            cost(g.cost),
        ]);
    }
    let (mut ti, mut to, mut tc, mut tcost) = (0u64, 0u64, 0u64, 0.0);
    for g in groups {
        ti += g.input;
        to += g.output;
        tc += g.cache;
        tcost += g.cost;
    }
    let total = vec![
        "TOTAL".to_string(),
        String::new(),
        String::new(),
        tok(ti, exact),
        tok(to, exact),
        tok(tc, exact),
        cost(tcost),
    ];
    render_table(
        &[label, "Agent", "Models", "Input", "Output", "Cache", "Cost"],
        &rows,
        &['l', 'l', 'l', 'r', 'r', 'r', 'r'],
        Some(&total),
        paint,
    )
}

fn render_session(
    groups: &[&Group],
    all: bool,
    exact: bool,
    paint: &Paint,
) -> (String, Option<String>) {
    let shown: &[&Group] = if all || groups.len() <= SESSION_LIMIT {
        groups
    } else {
        &groups[..SESSION_LIMIT]
    };
    let rows: Vec<Vec<String>> = shown
        .iter()
        .map(|g| {
            let models = models_cell(g);
            vec![
                g.last_date.as_str().to_string(),
                g.agent.as_str().to_string(),
                if g.project.is_empty() {
                    "–".to_string()
                } else {
                    g.project.clone()
                },
                models,
                tok(g.tokens(), exact),
                cost(g.cost),
            ]
        })
        .collect();
    let table = render_table(
        &[
            "Last active",
            "Agent",
            "Project",
            "Models",
            "Tokens",
            "Cost",
        ],
        &rows,
        &['l', 'l', 'l', 'l', 'r', 'r'],
        None,
        paint,
    );
    let note = if all || groups.len() <= SESSION_LIMIT {
        None
    } else {
        Some(format!(
            "Showing {SESSION_LIMIT} of {} sessions (most recent). Use --all to list them all.",
            groups.len()
        ))
    };
    (table, note)
}

fn render_footer(
    report: &Report,
    agents: &[Agent],
    exact: bool,
    elapsed_ms: u128,
    paint: &Paint,
) -> String {
    let f = &report.footer;
    let width = agents.iter().map(|a| a.name().len()).max().unwrap_or(0);
    let mut lines = vec![String::new()];
    let mut total = 0.0;
    for &a in agents {
        let (c, t) = report.agent_total(a);
        total += c;
        lines.push(format!(
            "{}  {:>11}   {} tokens",
            paint.agent(a, &format!("{:<width$}", a.name())),
            cost(c),
            tok(t, exact)
        ));
    }
    lines.push(format!(
        "{}  {}",
        paint.bold(&format!("{:<width$}", "Total")),
        paint.bold(&format!("{:>11}", cost(total)))
    ));
    if f.unpriced_tokens > 0 {
        lines.push(paint.yellow(&format!(
            "\n! {} tokens had no known pricing ({}); excluded from cost.",
            tok(f.unpriced_tokens, exact),
            f.unpriced_models.iter().map(String::as_str).collect::<Vec<_>>().join(", ")
        )));
    }
    if f.unreadable_files > 0 {
        lines.push(paint.yellow(&format!("\n{}", unreadable_note(f.unreadable_files))));
    }
    lines.push(paint.dim(&format!(
        "\nScanned {} files in {elapsed_ms}ms",
        f.scanned_files
    )));
    lines.join("\n")
}

fn unreadable_note(files: usize) -> String {
    format!("! {files} files could not be read; their usage is missing.")
}

fn json_report(command: &str, groups: &[&Group]) -> String {
    let esc = json::escape;
    let arr = |v: &BTreeSet<String>| {
        v.iter()
            .map(|s| format!("\"{}\"", esc(s)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = String::new();
    out.push_str(&format!(
        "{{\n  \"command\": \"{command}\",\n  \"groups\": [\n"
    ));
    let items: Vec<String> = groups
        .iter()
        .map(|g| {
            format!(
                "    {{\n      \"period\": \"{}\",\n      \"agent\": \"{}\",\n      \"project\": \"{}\",\n      \"models\": [{}],\n      \"input\": {},\n      \"output\": {},\n      \"cache\": {},\n      \"cost\": {:.6},\n      \"lastActive\": \"{}\"\n    }}",
                esc(&g.period),
                g.agent.as_str(),
                esc(&g.project),
                arr(&g.models),
                g.input,
                g.output,
                g.cache,
                g.cost,
                time::iso_from_ms(g.last_ts)
            )
        })
        .collect();
    out.push_str(&items.join(",\n"));
    out.push_str("\n  ]\n}");
    out
}

fn run() -> i32 {
    let o = match parse_args() {
        Ok(o) => o,
        Err(code) => return code,
    };
    let query = Query {
        command: o.command,
        since: o.since,
        until: o.until,
    };

    let t0 = Instant::now();
    let selected: Vec<Agent> = if o.agents.is_empty() {
        Agent::ALL.to_vec()
    } else {
        o.agents.iter().copied().collect()
    };
    // One OS thread per agent, so each agent's per-file jobs enter the rayon
    // pool from outside it; nested under a parallel loop over agents, the
    // default run took ~25 ms longer than Claude alone.
    let report = std::thread::scope(|s| {
        let loads: Vec<_> = selected
            .iter()
            .map(|&a| {
                let query = &query;
                s.spawn(move || load(a, query))
            })
            .collect();
        loads
            .into_iter()
            .map(|h| h.join().expect("loaders don't panic"))
            .fold(Report::default(), Report::merged)
    });
    let elapsed = t0.elapsed().as_millis();

    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if report.groups.is_empty() {
        let _ = writeln!(out, "No usage found.");
        if report.footer.unreadable_files > 0 {
            let _ = writeln!(out, "{}", unreadable_note(report.footer.unreadable_files));
        }
        return 0;
    }

    let groups = report.sorted_groups(o.command);

    if o.json {
        let command = match o.command {
            Command::Daily => "daily",
            Command::Monthly => "monthly",
            Command::Session => "session",
        };
        let _ = writeln!(out, "{}", json_report(command, &groups));
        return 0;
    }

    let tty = out.is_terminal();
    let paint = Paint::new(tty && std::env::var_os("NO_COLOR").is_none());
    let used: Vec<Agent> = Agent::ALL
        .into_iter()
        .filter(|a| report.groups.values().any(|g| g.agent == *a))
        .collect();
    let names: Vec<&str> = used.iter().map(|a| a.name()).collect();
    let _ = writeln!(
        out,
        "{}",
        paint.dim(&format!("aiburn · {} usage\n", names.join(" + ")))
    );
    match o.command {
        Command::Session => {
            let (table, note) = render_session(&groups, o.all, o.exact, &paint);
            let _ = writeln!(out, "{table}");
            if let Some(n) = note {
                let _ = writeln!(out, "{}", paint.dim(&format!("\n{n}")));
            }
        }
        cmd => {
            let label = if cmd == Command::Monthly {
                "Month"
            } else {
                "Date"
            };
            let table = render_period(&groups, label, o.exact, &paint);
            let _ = writeln!(out, "{table}");
            // As wide as the table, so it reads as part of it.
            let cols = util::term_cols()
                .unwrap_or(80)
                .min(util::display_width(&table));
            if let Some(c) = (cmd == Command::Daily && tty)
                .then(|| chart::daily(&groups, cols, &paint))
                .flatten()
            {
                let _ = writeln!(out, "\n{c}");
            }
        }
    }
    let _ = writeln!(
        out,
        "{}",
        render_footer(&report, &used, o.exact, elapsed, &paint)
    );
    0
}

fn load(agent: Agent, q: &Query) -> Report {
    match agent {
        Agent::Claude => claude::load(q),
        Agent::Codex => codex::load(q),
        Agent::Antigravity => antigravity::load(q),
    }
}

/// Claude's rows own their strings until dedup picks one per message; the
/// default allocator spent ~5 ms more freeing them after the last file parsed.
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    std::process::exit(run());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_flags_reject_anything_but_a_calendar_date() {
        let ok = |v: &str| date_arg("--since", Some(&v.to_string())).is_ok();
        assert!(ok("2026-01-02"));
        // A missing value used to become "no filter"; a word or a short form
        // used to be string-compared and filter everything or nothing.
        assert!(date_arg("--since", None).is_err());
        assert!(!ok("july"));
        assert!(!ok("2026-1-2"));
        assert!(!ok("--codex"));
    }

    #[test]
    fn readme_usage_matches_help() {
        let usage = &HELP[HELP.find("Commands:").unwrap()..];
        assert!(include_str!("../README.md").contains(usage));
        for a in Agent::ALL {
            assert!(HELP.contains(&format!("--{} ", a.as_str())), "{a:?}");
        }
    }

    #[test]
    fn short_model_drops_vendor_and_date_only() {
        assert_eq!(short_model("claude-opus-4-8-20260101"), "opus-4-8");
        assert_eq!(short_model("claude-haiku-4-5"), "haiku-4-5");
        assert_eq!(short_model("gpt-5.5"), "gpt-5.5");
    }
}
