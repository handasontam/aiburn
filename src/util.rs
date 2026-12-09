use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use crate::model::Agent;

/// Files under `root`, recursively, whose extension is one of `exts`.
pub fn find_files(root: &Path, exts: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(ft) if ft.is_dir() => stack.push(path),
                Ok(ft)
                    if ft.is_file()
                        && path
                            .extension()
                            .is_some_and(|e| exts.iter().any(|x| e == *x)) =>
                {
                    out.push(path);
                }
                _ => {}
            }
        }
    }
    out
}

/// Memory stays bounded to one line; files reach ~150 MB. Err means some or
/// all lines were never delivered.
pub fn for_each_line<F: FnMut(&[u8])>(path: &Path, mut f: F) -> std::io::Result<()> {
    let mut reader = BufReader::with_capacity(1 << 16, File::open(path)?);
    let mut buf = Vec::with_capacity(8192);
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            return Ok(());
        }
        f(&buf);
    }
}

/// Bytes per read in `for_each_line_containing`; the first read is twice this.
const READ_CHUNK: usize = 1 << 20;

/// `for_each_line`, but only for lines containing `needle`. A SIMD search runs
/// over raw chunks, so the bytes of other lines are never split or copied.
/// Memory stays bounded to one chunk plus the longest line.
pub fn for_each_line_containing<F: FnMut(&[u8])>(
    path: &Path,
    needle: &[u8],
    mut f: F,
) -> std::io::Result<()> {
    let finder = memchr::memmem::Finder::new(needle);
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 2 * READ_CHUNK];
    let mut filled = 0;
    // `start` is where the unconsumed line begins and `scan` where searching
    // resumes. `in_line`: buf[start..] is a line holding the needle whose end
    // has not been read yet.
    let (mut start, mut scan, mut in_line) = (0, 0, false);
    loop {
        buf.copy_within(start..filled, 0);
        (filled, scan, start) = (filled - start, scan - start, 0);
        if buf.len() - filled < READ_CHUNK {
            buf.resize(buf.len() * 2, 0);
        }
        let n = match file.read(&mut buf[filled..]) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            r => r?,
        };
        filled += n;
        let eof = n == 0;
        let data = &buf[..filled];
        loop {
            if !in_line {
                let Some(off) = finder.find(&data[scan..]) else {
                    // Keep only the unfinished last line, and re-search just
                    // enough of it to catch a needle split across chunks.
                    start = memchr::memrchr(b'\n', &data[start..]).map_or(start, |i| start + i + 1);
                    scan = filled.saturating_sub(needle.len() - 1).max(start);
                    break;
                };
                let hit = scan + off;
                start = memchr::memrchr(b'\n', &data[start..hit]).map_or(start, |i| start + i + 1);
                (scan, in_line) = (hit, true);
            }
            match memchr::memchr(b'\n', &data[scan..]) {
                Some(i) => {
                    let end = scan + i + 1;
                    f(&data[start..end]);
                    (start, scan, in_line) = (end, end, false);
                }
                None => {
                    if eof {
                        f(&data[start..]);
                    }
                    scan = filled;
                    break;
                }
            }
        }
        if eof {
            return Ok(());
        }
    }
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub fn basename(p: &str) -> String {
    p.rsplit(['/', '\\']).next().unwrap_or(p).to_string()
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
        let code = match agent {
            Agent::Claude => "36",
            Agent::Codex => "32",
            Agent::Gemini => "34",
            Agent::Antigravity => "35",
        };
        self.wrap(code, s)
    }
    pub fn yellow(&self, s: &str) -> String {
        self.wrap("33", s)
    }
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
    fn line_scan_matches_naive_split_across_chunk_boundaries() {
        // Several MB of random lines, one needle split by the first read's
        // end, a line longer than the buffer so it must grow, and a last line
        // without a newline. A lost, cut or doubled line changes totals.
        let needle = b"\"input_tokens\"";
        let mut seed = 7u64;
        let mut rand = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) % n
        };
        let mut content = Vec::new();
        let split_at = 2 * READ_CHUNK - 5;
        for i in 0..6_000 {
            if content.len() + 1_600 > split_at && content.len() < split_at {
                content.resize(split_at, b'a');
                content.extend_from_slice(needle);
                content.push(b'\n');
            }
            let len = if i == 3_000 {
                2_500_000
            } else {
                rand(1_500) as usize
            };
            let mut line: Vec<u8> = (0..len).map(|_| b'a' + rand(26) as u8).collect();
            if i == 3_000 || rand(3) == 0 {
                let at = if i == 3_000 {
                    len - 10
                } else {
                    rand(len as u64 + 1) as usize
                };
                line.splice(at..at, needle.iter().copied());
            }
            content.extend_from_slice(&line);
            content.push(b'\n');
        }
        content.extend_from_slice(b"tail ");
        content.extend_from_slice(needle);

        let path = std::env::temp_dir().join("aiburn-test-line-scan.jsonl");
        std::fs::write(&path, &content).unwrap();
        let mut got: Vec<Vec<u8>> = Vec::new();
        for_each_line_containing(&path, needle, |l| got.push(l.to_vec())).unwrap();
        let _ = std::fs::remove_file(&path);
        let want: Vec<&[u8]> = content
            .split_inclusive(|&b| b == b'\n')
            .filter(|l| memchr::memmem::find(l, needle).is_some())
            .collect();
        assert!(want.len() > 1_000);
        assert!(got == want, "{} lines, want {}", got.len(), want.len());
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
