//! Extracts a few scalars per line and skips the rest, including huge
//! `content` arrays, without building a value tree.

use std::borrow::Cow;

pub struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> P<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        P { b, i: 0 }
    }

    fn peek(&self) -> u8 {
        if self.i < self.b.len() {
            self.b[self.i]
        } else {
            0
        }
    }

    fn ws(&mut self) {
        while matches!(self.peek(), b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    /// If the next value is an object, consume `{` and return true; otherwise
    /// skip the value (e.g. `null`) and return false.
    pub fn enter_obj(&mut self) -> bool {
        self.ws();
        if self.peek() == b'{' {
            self.i += 1;
            true
        } else {
            self.skip();
            false
        }
    }

    /// Next `"key":` in the current object, positioned at its value. Returns
    /// None at the closing `}` (which it consumes).
    pub fn obj_next(&mut self) -> Option<&'a [u8]> {
        self.ws();
        match self.peek() {
            b',' => {
                self.i += 1;
                self.ws();
            }
            b'}' => {
                self.i += 1;
                return None;
            }
            _ => {}
        }
        self.ws();
        match self.peek() {
            b'}' => {
                self.i += 1;
                None
            }
            b'"' => {
                let k = self.raw_str();
                self.ws();
                if self.peek() == b':' {
                    self.i += 1;
                }
                k
            }
            _ => None,
        }
    }

    pub fn str_opt(&mut self) -> Option<String> {
        self.str_ref().map(Cow::into_owned)
    }

    /// The next value if it is a string, borrowed from the input unless it
    /// has escapes.
    pub fn str_ref(&mut self) -> Option<Cow<'a, str>> {
        self.ws();
        if self.peek() == b'"' {
            self.string()
        } else {
            self.skip();
            None
        }
    }

    pub fn u64(&mut self) -> Option<u64> {
        self.ws();
        let c = self.peek();
        if c == b'"' {
            return self.string().and_then(|s| s.parse::<u64>().ok());
        }
        if !(c == b'-' || c.is_ascii_digit()) {
            self.skip();
            return None;
        }
        let negative = c == b'-';
        if negative {
            self.i += 1;
        }
        let start = self.i;
        let mut n: Option<u64> = Some(0);
        while let Some(d) = self.peek().checked_sub(b'0').filter(|d| *d < 10) {
            n = n.and_then(|n| n.checked_mul(10)?.checked_add(d as u64));
            self.i += 1;
        }
        let digits = self.i > start;
        if self.peek() == b'.' {
            self.i += 1;
            while self.peek().is_ascii_digit() {
                self.i += 1;
            }
        }
        if matches!(self.peek(), b'e' | b'E') {
            self.i += 1;
            if matches!(self.peek(), b'+' | b'-') {
                self.i += 1;
            }
            while self.peek().is_ascii_digit() {
                self.i += 1;
            }
        }
        n.filter(|_| digits && !negative)
    }

    fn string(&mut self) -> Option<Cow<'a, str>> {
        let raw = self.raw_str()?;
        if memchr::memchr(b'\\', raw).is_none() {
            return std::str::from_utf8(raw).ok().map(Cow::Borrowed);
        }
        unescape(raw).map(Cow::Owned)
    }

    /// A string's bytes between its quotes, still escaped.
    fn raw_str(&mut self) -> Option<&'a [u8]> {
        if self.peek() != b'"' {
            return None;
        }
        let start = self.i + 1;
        self.skip_string_raw();
        let end = self
            .i
            .checked_sub(1)
            .filter(|&e| e >= start && self.b[e] == b'"')?;
        Some(&self.b[start..end])
    }

    fn skip_string_raw(&mut self) {
        if self.peek() != b'"' {
            return;
        }
        let b = self.b;
        let mut i = self.i + 1;
        // Most strings are keys and ids under 48 bytes: eight bytes at a time,
        // stopping at the first `"` or `\`.
        let short = self.i + 48;
        while let Some(word) = b.get(i..i + 8).filter(|_| i < short) {
            let w = u64::from_le_bytes(word.try_into().unwrap());
            let hits = zero_bytes(w ^ QUOTES) | zero_bytes(w ^ BACKSLASHES);
            if hits == 0 {
                i += 8;
                continue;
            }
            let at = i + (hits.trailing_zeros() / 8) as usize;
            if b[at] == b'"' {
                self.i = at + 1;
                return;
            }
            i = at + 2;
        }
        // Long strings are full of `\n` escapes, so jump between quotes; one
        // after an odd run of backslashes is escaped.
        while let Some(off) = memchr::memchr(b'"', &b[i.min(b.len())..]) {
            let quote = i + off;
            i = quote + 1;
            let run = b[..quote].iter().rev().take_while(|&&c| c == b'\\').count();
            if run % 2 == 0 {
                self.i = i;
                return;
            }
        }
        self.i = b.len();
    }

    pub fn skip(&mut self) {
        self.ws();
        match self.peek() {
            b'{' => {
                self.i += 1;
                self.ws();
                if self.peek() == b'}' {
                    self.i += 1;
                    return;
                }
                loop {
                    self.ws();
                    self.skip_string_raw();
                    self.ws();
                    if self.peek() == b':' {
                        self.i += 1;
                    }
                    self.skip();
                    self.ws();
                    match self.peek() {
                        b',' => self.i += 1,
                        _ => {
                            if self.peek() == b'}' {
                                self.i += 1;
                            }
                            return;
                        }
                    }
                }
            }
            b'[' => {
                self.i += 1;
                self.ws();
                if self.peek() == b']' {
                    self.i += 1;
                    return;
                }
                loop {
                    self.skip();
                    self.ws();
                    match self.peek() {
                        b',' => self.i += 1,
                        _ => {
                            if self.peek() == b']' {
                                self.i += 1;
                            }
                            return;
                        }
                    }
                }
            }
            b'"' => self.skip_string_raw(),
            _ => {
                while self.i < self.b.len()
                    && !matches!(
                        self.b[self.i],
                        b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'
                    )
                {
                    self.i += 1;
                }
            }
        }
    }
}

/// The text of a JSON string body that contains escapes.
fn unescape(b: &[u8]) -> Option<String> {
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        i += 1;
        if c != b'\\' {
            out.push(c);
            continue;
        }
        let e = *b.get(i)?;
        i += 1;
        match e {
            b'"' => out.push(b'"'),
            b'\\' => out.push(b'\\'),
            b'/' => out.push(b'/'),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0C),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'u' => {
                let hex = |at: usize| -> Option<u32> {
                    u32::from_str_radix(std::str::from_utf8(b.get(at..at + 4)?).ok()?, 16).ok()
                };
                let code = hex(i)?;
                i += 4;
                let cp = if (0xD800..=0xDBFF).contains(&code) && b.get(i..i + 2) == Some(b"\\u") {
                    let lo = hex(i + 2)?;
                    i += 6;
                    0x10000 + ((code - 0xD800) << 10) + lo.wrapping_sub(0xDC00)
                } else {
                    code
                };
                if let Some(ch) = char::from_u32(cp) {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
            }
            _ => return None,
        }
    }
    String::from_utf8(out).ok()
}

pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

const QUOTES: u64 = u64::from_ne_bytes([b'"'; 8]);
const BACKSLASHES: u64 = u64::from_ne_bytes([b'\\'; 8]);

/// The high bit of each zero byte of `v`, exactly (no false positives).
fn zero_bytes(v: u64) -> u64 {
    const LOW7: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    !(((v & LOW7) + LOW7) | v | LOW7)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_lands_at_the_end_of_nested_and_escaped_values() {
        // Both loaders rely on `skip` to step over `content` arrays; a scanner
        // that stops early inside one silently loses the fields after it.
        let line = br#"{"content":[{"text":"a \"}\" ] b","n":[1,[2,{}]]},null,"x\\"],"model":"m","usage":{"input_tokens":"123","output_tokens":4.0}}"#;
        let mut p = P::new(line);
        assert!(p.enter_obj());
        let mut model = None;
        let mut input = None;
        let mut output = None;
        while let Some(k) = p.obj_next() {
            match k {
                b"model" => model = p.str_opt(),
                b"usage" => {
                    assert!(p.enter_obj());
                    while let Some(kk) = p.obj_next() {
                        match kk {
                            b"input_tokens" => input = p.u64(),
                            b"output_tokens" => output = p.u64(),
                            _ => p.skip(),
                        }
                    }
                }
                _ => p.skip(),
            }
        }
        assert_eq!(model.as_deref(), Some("m"));
        // Quoted integers count; a float-shaped value keeps its integer part.
        assert_eq!((input, output), (Some(123), Some(4)));
    }

    #[test]
    fn strings_end_where_a_byte_by_byte_scan_ends() {
        // The word-at-a-time and quote-jumping paths switch at fixed lengths;
        // a slip at either seam ends a string early or late.
        let naive = |b: &[u8]| {
            let mut i = 1;
            while i < b.len() {
                match b[i] {
                    b'"' => return i + 1,
                    b'\\' => i += 2,
                    _ => i += 1,
                }
            }
            b.len()
        };
        let mut seed = 7u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            let mut b = vec![b'"'];
            for _ in 0..next() % 140 {
                b.extend_from_slice(match next() % 8 {
                    0 => b"\\\"",
                    1 => b"\\\\",
                    2 => b"\\n",
                    _ => b"x",
                });
            }
            // Bytes after the string, sometimes none, so it can run off the
            // end or close on the last byte.
            for _ in 0..next() % 12 {
                b.push(*b"\"\\x".get(next() as usize % 3).unwrap());
            }
            let mut p = P::new(&b);
            p.skip_string_raw();
            assert_eq!(p.i, naive(&b), "{}", String::from_utf8_lossy(&b));
        }
    }

    #[test]
    fn integers_parse_like_std() {
        for v in [
            "0",
            "7",
            "18446744073709551615",
            "18446744073709551616",
            "-3",
            "-",
            "12.9",
            "4e3",
        ] {
            assert_eq!(
                P::new(v.as_bytes()).u64(),
                v.split(['.', 'e']).next().unwrap().parse().ok(),
                "{v}"
            );
        }
    }
}
