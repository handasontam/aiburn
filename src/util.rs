use std::fs::{self, File};
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::model::Agent;

/// Files under `root`, recursively, with extension `ext`.
pub fn find_files(root: &Path, ext: &str) -> Vec<PathBuf> {
    map_files(root, ext, &Path::to_path_buf)
}

/// `f` of every file under `root` with extension `ext`, run while the walk
/// goes on (listing ~700 directories first took 5 ms before any file was
/// read). Subdirectories come last-first, the order of the serial stack walk
/// this replaced: a message re-logged in two files is credited to the first.
pub fn map_files<T: Send>(root: &Path, ext: &str, f: &(impl Fn(&Path) -> T + Sync)) -> Vec<T> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => dirs.push(path),
            Ok(ft) if ft.is_file() && path.extension().is_some_and(|e| e == ext) => {
                files.push(path);
            }
            _ => {}
        }
    }
    let (mut here, below) = rayon::join(
        || files.par_iter().map(|p| f(p)).collect::<Vec<T>>(),
        || {
            dirs.par_iter()
                .rev()
                .flat_map_iter(|d| map_files(d, ext, f))
                .collect::<Vec<T>>()
        },
    );
    here.extend(below);
    here
}

/// Every line of `data`, newline included.
pub fn lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut pos = 0;
    std::iter::from_fn(move || {
        let rest = data.get(pos..).filter(|r| !r.is_empty())?;
        let len = memchr::memchr(b'\n', rest).map_or(rest.len(), |i| i + 1);
        pos += len;
        Some(&rest[..len])
    })
}

/// The file's bytes, mapped rather than read. Over 4 GB of logs, mapping with
/// a read-ahead hint costs ~1/3 less CPU than `read()` into a buffer, which
/// copies every byte and was the largest cost in profiles. Logs are only
/// appended to: truncating one while it is mapped would crash with SIGBUS.
pub fn map_file(path: &Path) -> std::io::Result<memmap2::Mmap> {
    let file = File::open(path)?;
    // SAFETY: see above; the mapping is read-only and dropped after the scan.
    let map = unsafe { memmap2::Mmap::map(&file)? };
    let _ = map.advise(memmap2::Advice::WillNeed);
    Ok(map)
}

/// Lines of `data` containing `needle`, newline included. Only the SIMD
/// search touches the bytes of other lines.
pub fn lines_containing<'a, 'n>(
    data: &'a [u8],
    needle: &'n memchr::memmem::Finder<'n>,
) -> impl Iterator<Item = &'a [u8]> + use<'a, 'n> {
    let mut pos = 0;
    std::iter::from_fn(move || {
        let hit = pos + needle.find(&data[pos..])?;
        let start = memchr::memrchr(b'\n', &data[pos..hit]).map_or(pos, |i| pos + i + 1);
        pos = memchr::memchr(b'\n', &data[hit..]).map_or(data.len(), |i| hit + i + 1);
        Some(&data[start..pos])
    })
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub fn basename(p: &str) -> String {
    // Bytes, not a char pattern: this runs once per Claude row.
    let start = p.bytes().rposition(|b| b == b'/' || b == b'\\');
    p[start.map_or(0, |i| i + 1)..].to_string()
}

pub fn file_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

pub fn commas(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

pub fn human(n: u64) -> String {
    let f = n as f64;
    let (v, suffix) = if f >= 1e12 {
        (f / 1e12, "T")
    } else if f >= 1e9 {
        (f / 1e9, "B")
    } else if f >= 1e6 {
        (f / 1e6, "M")
    } else if f >= 1e3 {
        (f / 1e3, "K")
    } else {
        return n.to_string();
    };
    let s = if v >= 100.0 {
        format!("{v:.0}")
    } else if v >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    };
    format!("{s}{suffix}")
}

pub fn cost(f: f64) -> String {
    let neg = f < 0.0;
    let cents = (f.abs() * 100.0).round() as u64;
    format!(
        "{}${}.{:02}",
        if neg { "-" } else { "" },
        commas(cents / 100),
        cents % 100
    )
}

pub struct Paint {
    on: bool,
}

impl Paint {
    pub fn new(on: bool) -> Self {
        Paint { on }
    }
    fn wrap(&self, code: &str, s: &str) -> String {
        if self.on {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn bold(&self, s: &str) -> String {
        self.wrap("1", s)
    }
    pub fn dim(&self, s: &str) -> String {
        self.wrap("2", s)
    }
    pub fn agent(&self, agent: Agent, s: &str) -> String {
        self.wrap(&Self::fg(agent).to_string(), s)
    }
    /// `s` in `agent`'s colour on `bg`'s colour.
    pub fn agent_on(&self, agent: Agent, bg: Agent, s: &str) -> String {
        self.wrap(&format!("{};{}", Self::fg(agent), Self::fg(bg) + 10), s)
    }
    pub fn is_on(&self) -> bool {
        self.on
    }
    fn fg(agent: Agent) -> u8 {
        match agent {
            Agent::Claude => 36,
            Agent::Codex => 32,
            Agent::Antigravity => 35,
        }
    }
    pub fn yellow(&self, s: &str) -> String {
        self.wrap("33", s)
    }
}

/// Width of the terminal on stdout, if it is one and reports a width.
pub fn term_cols() -> Option<usize> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ as _, &mut ws) } == 0;
    (ok && ws.ws_col > 0).then_some(ws.ws_col as usize)
}

/// Columns the widest line of `s` takes on screen, ignoring colour codes.
pub fn display_width(s: &str) -> usize {
    s.lines()
        .map(|l| {
            let mut in_code = false;
            l.chars()
                .filter(|&c| {
                    let shown = !in_code && c != '\x1b';
                    in_code = (in_code || c == '\x1b') && c != 'm';
                    shown
                })
                .count()
        })
        .max()
        .unwrap_or(0)
}

pub fn render_table(
    headers: &[&str],
    rows: &[Vec<String>],
    aligns: &[char],
    total: Option<&[String]>,
    paint: &Paint,
) -> String {
    let ncol = headers.len();
    let mut widths = vec![0usize; ncol];
    let mut consider = |r: &[String]| {
        for (i, cell) in r.iter().enumerate().take(ncol) {
            widths[i] = widths[i].max(cell.chars().count());
        }
    };
    let header_owned: Vec<String> = headers.iter().map(|s| s.to_string()).collect();
    consider(&header_owned);
    for r in rows {
        consider(r);
    }
    if let Some(t) = total {
        consider(t);
    }

    let gutter = "  ";
    let fmt_row = |r: &[String]| -> String {
        let cells: Vec<String> = (0..ncol)
            .map(|i| {
                let cell = r.get(i).map(String::as_str).unwrap_or("");
                let pad = widths[i].saturating_sub(cell.chars().count());
                if aligns.get(i).copied().unwrap_or('l') == 'r' {
                    format!("{}{}", " ".repeat(pad), cell)
                } else {
                    format!("{}{}", cell, " ".repeat(pad))
                }
            })
            .collect();
        cells.join(gutter).trim_end().to_string()
    };
    let rule = paint.dim(
        &widths
            .iter()
            .map(|w| "─".repeat(*w))
            .collect::<Vec<_>>()
            .join(gutter),
    );

    let mut lines = vec![paint.bold(&fmt_row(&header_owned)), rule.clone()];
    for r in rows {
        lines.push(fmt_row(r));
    }
    if let Some(t) = total {
        lines.push(rule);
        // Repeat the header just above the total so column meanings are
        // visible where the terminal lands (bottom) without scrolling up.
        lines.push(paint.dim(&fmt_row(&header_owned)));
        lines.push(paint.bold(&fmt_row(t)));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_iterators_match_a_naive_split() {
        // Needles at line starts and ends, twice in one line, and on a last
        // line without a newline. A lost, cut or doubled line changes totals.
        let needle = b"\"input_tokens\"";
        let mut seed = 7u64;
        let mut rand = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) % n
        };
        let mut data = Vec::new();
        for _ in 0..3_000 {
            let len = rand(300) as usize;
            let mut line: Vec<u8> = (0..len).map(|_| b'a' + rand(26) as u8).collect();
            for _ in 0..rand(3) {
                let at = [0, len, rand(len as u64 + 1) as usize][rand(3) as usize];
                line.splice(at..at, needle.iter().copied());
            }
            data.extend_from_slice(&line);
            data.push(b'\n');
        }
        data.extend_from_slice(b"tail ");
        data.extend_from_slice(needle);
        let finder = memchr::memmem::Finder::new(needle);
        let got: Vec<&[u8]> = lines_containing(&data, &finder).collect();
        let want: Vec<&[u8]> = data
            .split_inclusive(|&b| b == b'\n')
            .filter(|l| memchr::memmem::find(l, needle).is_some())
            .collect();
        assert!(want.len() > 1_000);
        assert!(got == want, "{} lines, want {}", got.len(), want.len());
        let all: Vec<&[u8]> = data.split_inclusive(|&b| b == b'\n').collect();
        assert!(lines(&data).eq(all), "lines");
        assert_eq!(lines(b"").count(), 0);
    }

    #[test]
    fn walk_order_matches_the_serial_stack_walk() {
        // Dedup credits a message re-logged in two files to the one walked
        // first, so reordering the walk moves usage between sessions.
        fn stack_walk(root: &Path, ext: &str) -> Vec<PathBuf> {
            let mut out = Vec::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for entry in fs::read_dir(&dir).unwrap().flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else if path.extension().is_some_and(|e| e == ext) {
                        out.push(path);
                    }
                }
            }
            out
        }
        let root = std::env::temp_dir().join("aiburn-test-walk-order");
        let _ = fs::remove_dir_all(&root);
        for dir in ["a/x/y", "a/z", "b", "c/w", "d"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in [
            "1.jsonl",
            "2.jsonl",
            "a/3.jsonl",
            "a/x/4.jsonl",
            "a/x/y/5.jsonl",
        ]
        .into_iter()
        .chain([
            "a/z/6.jsonl",
            "b/7.jsonl",
            "c/8.jsonl",
            "c/w/9.jsonl",
            "d/10.jsonl",
        ])
        .chain(["skip.txt", "a/skip.json"])
        {
            fs::write(root.join(file), "").unwrap();
        }
        let want = stack_walk(&root, "jsonl");
        assert_eq!(want.len(), 10);
        assert_eq!(find_files(&root, "jsonl"), want);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn numbers_stay_about_four_characters() {
        assert_eq!(human(56), "56");
        assert_eq!(human(944_000), "944K");
        assert_eq!(human(50_400_000), "50.4M");
        assert_eq!(human(3_360_000_000), "3.36B");
        assert_eq!(cost(1234.555), "$1,234.56");
        assert_eq!(commas(1_000_000), "1,000,000");
    }
}
