//! Minimal, zero-allocation selective JSON byte scanner.
//!
//! Used by `simc_json` and `items` to skip large unused JSON subtrees (such as SimC
//! `sim.targets`, `collected_data` timelines, `buffs`, and Raidbots item `stats`) at raw byte
//! speed while handing only the tiny needed sub-slices to `serde_json` or typed parsers.
use std::borrow::Cow;

const MAX_NESTING_DEPTH: usize = 128;

const SPECIAL: [bool; 256] = {
    let mut tbl = [false; 256];
    tbl[b'"' as usize] = true;
    tbl[b'{' as usize] = true;
    tbl[b'}' as usize] = true;
    tbl[b'[' as usize] = true;
    tbl[b']' as usize] = true;
    tbl
};

const STRING_STOP: [bool; 256] = {
    let mut tbl = [false; 256];
    let mut i = 0;
    while i < 0x20 {
        tbl[i] = true;
        i += 1;
    }
    tbl[b'"' as usize] = true;
    tbl[b'\\' as usize] = true;
    tbl
};

const NUM_CONT: [bool; 256] = {
    let mut tbl = [false; 256];
    let mut i = b'0' as usize;
    while i <= b'9' as usize {
        tbl[i] = true;
        i += 1;
    }
    tbl[b'.' as usize] = true;
    tbl[b'e' as usize] = true;
    tbl[b'E' as usize] = true;
    tbl[b'+' as usize] = true;
    tbl[b'-' as usize] = true;
    tbl
};

pub struct Scanner<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline(always)]
    pub fn skip_ws(&mut self) {
        let bytes = self.buf;
        let mut i = self.pos;
        if i < bytes.len() && bytes[i] > b' ' {
            return;
        }
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\n' | b'\r' | b'\t') {
            i += 1;
        }
        self.pos = i;
    }

    #[inline]
    pub fn peek(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    #[inline]
    pub fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
        self.skip_ws();
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            Some(b) => Err(format!(
                "expected '{}' at byte {}, found '{}'",
                expected as char, self.pos, b as char
            )),
            None => Err(format!(
                "expected '{}' at byte {}, found EOF",
                expected as char, self.pos
            )),
        }
    }

    #[inline]
    pub fn expect_eof(&mut self) -> Result<(), String> {
        self.skip_ws();
        if self.pos == self.buf.len() {
            Ok(())
        } else {
            Err(format!("trailing characters at byte {}", self.pos))
        }
    }

    /// Reads a JSON string starting at the current `"` and returns the raw slice between quotes
    /// plus the full quoted slice and whether any `\` escape appeared.
    #[inline]
    fn read_string_parts(&mut self) -> Result<(&'a [u8], &'a [u8], bool), String> {
        self.skip_ws();
        let bytes = self.buf;
        let start = self.pos;
        if bytes.get(start) != Some(&b'"') {
            return Err(format!("expected JSON string at byte {start}"));
        }
        let mut i = start + 1;
        let mut has_escape = false;
        loop {
            while i < bytes.len() && !STRING_STOP[bytes[i] as usize] {
                i += 1;
            }
            if i >= bytes.len() {
                return Err("unterminated JSON string".into());
            }
            let b = bytes[i];
            if b == b'"' {
                let inner = &bytes[start + 1..i];
                let quoted = &bytes[start..=i];
                self.pos = i + 1;
                return Ok((inner, quoted, has_escape));
            }
            if b == b'\\' {
                has_escape = true;
                i += 2;
                if i > bytes.len() {
                    return Err("unterminated escape in JSON string".into());
                }
            } else {
                return Err(format!(
                    "unescaped control character 0x{b:02x} in JSON string at byte {i}"
                ));
            }
        }
    }

    /// Reads a JSON object key as raw bytes when unescaped (avoiding per-key UTF-8 validation
    /// across millions of skipped keys), falling back to full JSON string decoding on escapes.
    #[inline]
    fn read_key_bytes(&mut self) -> Result<Cow<'a, [u8]>, String> {
        let (inner, quoted, has_escape) = self.read_string_parts()?;
        if !has_escape {
            Ok(Cow::Borrowed(inner))
        } else {
            let s: String = serde_json::from_slice(quoted).map_err(|e| e.to_string())?;
            Ok(Cow::Owned(s.into_bytes()))
        }
    }

    /// Reads a JSON string into an owned `String`.
    #[inline]
    pub fn read_string(&mut self) -> Result<String, String> {
        let (inner, quoted, has_escape) = self.read_string_parts()?;
        if !has_escape {
            let s = std::str::from_utf8(inner).map_err(|e| format!("invalid UTF-8: {e}"))?;
            Ok(s.to_owned())
        } else {
            serde_json::from_slice(quoted).map_err(|e| e.to_string())
        }
    }

    /// Reads a JSON boolean (`true` or `false`) without allocation.
    #[inline]
    pub fn read_bool(&mut self) -> Result<bool, String> {
        self.skip_ws();
        let rest = &self.buf[self.pos..];
        if rest.starts_with(b"true") {
            self.pos += 4;
            Ok(true)
        } else if rest.starts_with(b"false") {
            self.pos += 5;
            Ok(false)
        } else {
            Err(format!("expected boolean at byte {}", self.pos))
        }
    }

    /// Reads an unsigned `u32` JSON integer directly without serde overhead.
    #[inline]
    pub fn read_u32(&mut self) -> Result<u32, String> {
        self.skip_ws();
        let bytes = self.buf;
        let start = self.pos;
        let mut i = start;
        let mut val: u64 = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_digit() {
                val = val * 10 + u64::from(b - b'0');
                if val > u64::from(u32::MAX) {
                    return Err(format!("u32 overflow at byte {start}"));
                }
                i += 1;
            } else {
                break;
            }
        }
        if i == start {
            return Err(format!("expected unsigned integer at byte {start}"));
        }
        if matches!(bytes.get(i), Some(b'.' | b'e' | b'E')) {
            return Err(format!("expected integer, found float at byte {start}"));
        }
        self.pos = i;
        Ok(val as u32)
    }

    /// Reads a signed `i32` JSON integer directly without serde overhead.
    #[inline]
    pub fn read_i32(&mut self) -> Result<i32, String> {
        self.skip_ws();
        let bytes = self.buf;
        let start = self.pos;
        let mut i = start;
        let neg = if bytes.get(i) == Some(&b'-') {
            i += 1;
            true
        } else {
            false
        };
        let digits_start = i;
        let max_mag = if neg {
            (i32::MAX as u64) + 1
        } else {
            i32::MAX as u64
        };
        let mut val: u64 = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_digit() {
                val = val * 10 + u64::from(b - b'0');
                if val > max_mag {
                    return Err(format!("i32 overflow at byte {start}"));
                }
                i += 1;
            } else {
                break;
            }
        }
        if i == digits_start {
            return Err(format!("expected signed integer at byte {start}"));
        }
        if matches!(bytes.get(i), Some(b'.' | b'e' | b'E')) {
            return Err(format!("expected integer, found float at byte {start}"));
        }
        self.pos = i;
        if neg {
            if val == (i32::MAX as u64) + 1 {
                Ok(i32::MIN)
            } else {
                Ok(-(val as i32))
            }
        } else {
            Ok(val as i32)
        }
    }

    /// Skips any JSON value (object, array, string, number, bool, null) without heap allocation.
    #[inline]
    pub fn skip_value(&mut self) -> Result<(), String> {
        self.skip_ws();
        let bytes = self.buf;
        let Some(&b) = bytes.get(self.pos) else {
            return Err("unexpected EOF while expecting JSON value".into());
        };
        match b {
            b'"' => {
                let mut i = self.pos + 1;
                loop {
                    while i < bytes.len() && !STRING_STOP[bytes[i] as usize] {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        return Err("unterminated JSON string".into());
                    }
                    let sb = bytes[i];
                    if sb == b'"' {
                        self.pos = i + 1;
                        return Ok(());
                    }
                    if sb == b'\\' {
                        i += 2;
                        if i > bytes.len() {
                            return Err("unterminated escape in JSON string".into());
                        }
                    } else {
                        return Err("unescaped control character in JSON string".into());
                    }
                }
            }
            b'{' | b'[' => self.skip_compound(b),
            b't' => {
                if bytes[self.pos..].starts_with(b"true") {
                    self.pos += 4;
                    Ok(())
                } else {
                    Err(format!("invalid JSON literal at byte {}", self.pos))
                }
            }
            b'f' => {
                if bytes[self.pos..].starts_with(b"false") {
                    self.pos += 5;
                    Ok(())
                } else {
                    Err(format!("invalid JSON literal at byte {}", self.pos))
                }
            }
            b'n' => {
                if bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    Ok(())
                } else {
                    Err(format!("invalid JSON literal at byte {}", self.pos))
                }
            }
            b'-' | b'0'..=b'9' => {
                let mut i = self.pos;
                if bytes[i] == b'-' {
                    i += 1;
                    if !matches!(bytes.get(i), Some(b'0'..=b'9')) {
                        return Err(format!("invalid JSON number at byte {}", self.pos));
                    }
                }
                while i < bytes.len() && NUM_CONT[bytes[i] as usize] {
                    i += 1;
                }
                self.pos = i;
                Ok(())
            }
            _ => Err(format!("unexpected byte 0x{b:02x} at byte {}", self.pos)),
        }
    }

    fn skip_compound(&mut self, open: u8) -> Result<(), String> {
        let mut stack = [0u8; MAX_NESTING_DEPTH];
        stack[0] = if open == b'{' { b'}' } else { b']' };
        let mut depth: usize = 1;
        let bytes = self.buf;
        let mut i = self.pos + 1;
        while i < bytes.len() {
            let b = bytes[i];
            i += 1;
            if !SPECIAL[b as usize] {
                continue;
            }
            match b {
                b'"' => loop {
                    while i < bytes.len() && !STRING_STOP[bytes[i] as usize] {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        return Err("unterminated JSON string".into());
                    }
                    let sb = bytes[i];
                    if sb == b'"' {
                        i += 1;
                        break;
                    }
                    if sb == b'\\' {
                        i += 2;
                        if i > bytes.len() {
                            return Err("unterminated escape in JSON string".into());
                        }
                    } else {
                        return Err("unescaped control character in JSON string".into());
                    }
                },
                b'{' => {
                    if depth >= stack.len() {
                        return Err("JSON nesting depth exceeded".into());
                    }
                    stack[depth] = b'}';
                    depth += 1;
                }
                b'[' => {
                    if depth >= stack.len() {
                        return Err("JSON nesting depth exceeded".into());
                    }
                    stack[depth] = b']';
                    depth += 1;
                }
                b'}' | b']' => {
                    depth -= 1;
                    if stack[depth] != b {
                        return Err(format!("mismatched JSON delimiter at byte {}", i - 1));
                    }
                    if depth == 0 {
                        self.pos = i;
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        Err("unexpected EOF inside JSON object or array".into())
    }

    /// Captures the exact byte slice of the next JSON value without allocating.
    #[inline]
    pub fn capture_value(&mut self) -> Result<&'a [u8], String> {
        self.skip_ws();
        let start = self.pos;
        self.skip_value()?;
        Ok(&self.buf[start..self.pos])
    }

    /// Iterates key-value pairs of a JSON object `{ ... }`.
    /// `on_field` receives the key bytes and `self` positioned just after `:`, and must consume the value.
    pub fn read_object<F>(&mut self, mut on_field: F) -> Result<(), String>
    where
        F: FnMut(&[u8], &mut Self) -> Result<(), String>,
    {
        self.expect_byte(b'{')?;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            let key = self.read_key_bytes()?;
            self.expect_byte(b':')?;
            on_field(&key, self)?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                Some(b) => {
                    return Err(format!(
                        "expected ',' or '}}' at byte {}, found '{}'",
                        self.pos, b as char
                    ));
                }
                None => return Err("unexpected EOF inside JSON object".into()),
            }
        }
    }

    /// Iterates elements of a JSON array `[ ... ]`.
    /// `on_elem` receives `(index, self)` and must consume the element value.
    pub fn read_array<F>(&mut self, mut on_elem: F) -> Result<(), String>
    where
        F: FnMut(usize, &mut Self) -> Result<(), String>,
    {
        self.expect_byte(b'[')?;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        let mut idx = 0usize;
        loop {
            on_elem(idx, self)?;
            idx += 1;
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                Some(b) => {
                    return Err(format!(
                        "expected ',' or ']' at byte {}, found '{}'",
                        self.pos, b as char
                    ));
                }
                None => return Err("unexpected EOF inside JSON array".into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_escaped_strings_and_nested_skips() {
        let raw = br#"{ "skip": [1, {"a": "x\"y\\z}"}, [true, false, null, -3.14e+2]], "keep": "hello \"world\"" }"#;
        let mut sc = Scanner::new(raw);
        let mut kept = None;
        sc.read_object(|k, s| {
            if k == b"keep" {
                kept = Some(s.read_string()?);
            } else {
                s.skip_value()?;
            }
            Ok(())
        })
        .unwrap();
        sc.expect_eof().unwrap();
        assert_eq!(kept.as_deref(), Some("hello \"world\""));
    }

    #[test]
    fn rejects_mismatched_truncated_and_trailing_garbage() {
        let mut sc = Scanner::new(br#"{"a": [1, 2}"#);
        assert!(sc.read_object(|_, s| s.skip_value()).is_err());

        let mut sc2 = Scanner::new(br#"{"a": "unterminated"#);
        assert!(sc2.read_object(|_, s| s.skip_value()).is_err());

        let mut sc3 = Scanner::new(br#"{"a": 1} extra"#);
        sc3.read_object(|_, s| s.skip_value()).unwrap();
        assert!(sc3.expect_eof().is_err());
    }

    #[test]
    fn scans_escaped_keys_unicode_strings_arrays_bools_u32_and_capture() {
        let raw = br#"{
            "k\u0041\"\\": "caf\u00e9",
            "empty_obj": {},
            "empty_arr": [],
            "flags": [true, false],
            "nums": [0, 4294967295],
            "captured": {"nested": [1, -2.5e+1, null, "ok"]}
        }"#;
        let mut sc = Scanner::new(raw);
        let mut decoded_val = None;
        let mut flags = Vec::new();
        let mut nums = Vec::new();
        let mut captured = Vec::new();
        let mut empty_obj_hits = 0usize;
        let mut empty_arr_hits = 0usize;

        sc.read_object(|k, s| {
            match k {
                b"kA\"\\" => decoded_val = Some(s.read_string()?),
                b"empty_obj" => s.read_object(|_, _| {
                    empty_obj_hits += 1;
                    Ok(())
                })?,
                b"empty_arr" => s.read_array(|_, _| {
                    empty_arr_hits += 1;
                    Ok(())
                })?,
                b"flags" => s.read_array(|_, el| {
                    flags.push(el.read_bool()?);
                    Ok(())
                })?,
                b"nums" => s.read_array(|_, el| {
                    nums.push(el.read_u32()?);
                    Ok(())
                })?,
                b"captured" => captured = s.capture_value()?.to_vec(),
                _ => s.skip_value()?,
            }
            Ok(())
        })
        .unwrap();
        sc.expect_eof().unwrap();

        assert_eq!(decoded_val.as_deref(), Some("café"));
        assert_eq!(empty_obj_hits, 0);
        assert_eq!(empty_arr_hits, 0);
        assert_eq!(flags, vec![true, false]);
        assert_eq!(nums, vec![0, u32::MAX]);
        assert_eq!(captured, br#"{"nested": [1, -2.5e+1, null, "ok"]}"#);
    }

    #[test]
    fn enforces_max_nesting_depth_boundary() {
        let ok_raw = format!(
            "{}{}",
            "[".repeat(MAX_NESTING_DEPTH),
            "]".repeat(MAX_NESTING_DEPTH)
        );
        let mut sc_ok = Scanner::new(ok_raw.as_bytes());
        sc_ok.skip_value().unwrap();
        sc_ok.expect_eof().unwrap();

        let deep_arr = format!(
            "{}{}",
            "[".repeat(MAX_NESTING_DEPTH + 1),
            "]".repeat(MAX_NESTING_DEPTH + 1)
        );
        let mut sc_arr = Scanner::new(deep_arr.as_bytes());
        let err = sc_arr.skip_value().unwrap_err();
        assert!(
            err.contains("nesting depth exceeded"),
            "unexpected error: {err}"
        );

        let deep_obj = format!(
            "{}{}",
            "{\"a\":".repeat(MAX_NESTING_DEPTH + 1),
            "}".repeat(MAX_NESTING_DEPTH + 1)
        );
        let mut sc_obj = Scanner::new(deep_obj.as_bytes());
        let err = sc_obj.skip_value().unwrap_err();
        assert!(
            err.contains("nesting depth exceeded"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_malformed_primitives_escapes_control_chars_and_delimiters() {
        // Control characters and truncated escapes in strings (direct, skip_value, skip_compound).
        for bad in [
            &b"\"line1\nline2\""[..],
            &b"\"abc\\"[..],
            &b"{\"k\":\"bad\x01char\"}"[..],
            &b"[{\"k\":\"bad\\"[..],
            &b"tru"[..],
            &b"fals"[..],
            &b"nul"[..],
            &b"-"[..],
            &b"-a"[..],
            &b""[..],
            &b"   "[..],
            &b"@"[..],
            &b"{\"a\": 1]"[..],
            &b"[1, 2"[..],
            &b"{\"a\": [1}"[..],
        ] {
            let mut sc = Scanner::new(bad);
            assert!(
                sc.skip_value().is_err(),
                "expected skip_value error for {:?}",
                String::from_utf8_lossy(bad)
            );
        }

        // Invalid UTF-8 in unescaped string.
        let mut bad_utf8 = Scanner::new(&[b'"', 0xff, 0xfe, b'"']);
        assert!(bad_utf8.read_string().is_err());

        // read_bool errors.
        assert!(Scanner::new(b"null").read_bool().is_err());

        // read_u32 edge cases: overflow, float, exponent, negative, empty.
        for bad_num in [
            &b"4294967296"[..],
            &b"1.5"[..],
            &b"1e3"[..],
            &b"1E3"[..],
            &b"-5"[..],
            &b"abc"[..],
        ] {
            assert!(
                Scanner::new(bad_num).read_u32().is_err(),
                "expected read_u32 error for {:?}",
                String::from_utf8_lossy(bad_num)
            );
        }

        // read_i32 valid values: negative, zero, positive, and extremes.
        for (raw, expected) in [
            (&b"0"[..], 0),
            (&b"-0"[..], 0),
            (&b"-3"[..], -3),
            (&b"42"[..], 42),
            (&b"2147483647"[..], i32::MAX),
            (&b"-2147483648"[..], i32::MIN),
        ] {
            let mut sc = Scanner::new(raw);
            assert_eq!(sc.read_i32().unwrap(), expected);
            sc.expect_eof().unwrap();
        }

        // read_i32 edge cases: overflow, underflow, leading '+', bare '-', float, exponent, non-int.
        for bad_i32 in [
            &b"2147483648"[..],
            &b"-2147483649"[..],
            &b"+3"[..],
            &b"-"[..],
            &b"-a"[..],
            &b"1.5"[..],
            &b"-1.5"[..],
            &b"1e3"[..],
            &b"-1E3"[..],
            &b"abc"[..],
            &b""[..],
        ] {
            assert!(
                Scanner::new(bad_i32).read_i32().is_err(),
                "expected read_i32 error for {:?}",
                String::from_utf8_lossy(bad_i32)
            );
        }

        // Object & array structural errors (trailing commas, missing colon, EOF).
        for bad_obj in [
            &b"{\"a\": 1,}"[..],
            &b"{\"a\" 1}"[..],
            &b"{\"a\": 1"[..],
            &b"{\"a\": 1 \"b\": 2}"[..],
        ] {
            let mut sc = Scanner::new(bad_obj);
            assert!(
                sc.read_object(|_, s| s.skip_value()).is_err(),
                "expected read_object error for {:?}",
                String::from_utf8_lossy(bad_obj)
            );
        }

        for bad_arr in [&b"[1,]"[..], &b"[1 2]"[..], &b"[1"[..]] {
            let mut sc = Scanner::new(bad_arr);
            assert!(
                sc.read_array(|_, s| s.skip_value()).is_err(),
                "expected read_array error for {:?}",
                String::from_utf8_lossy(bad_arr)
            );
        }
    }
}
