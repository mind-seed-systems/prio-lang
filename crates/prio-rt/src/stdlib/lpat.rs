//! Lua patterns.
//!
//! The matcher follows the algorithm of the reference implementation
//! (`lstrlib.c`, Lua 5.4), so that Prio patterns mean exactly what Lua
//! patterns mean: single-character classes, sets, the `* + - ?` repetitions,
//! anchors, captures and position captures, back-references, `%b` and `%f`.
//! Subject and pattern are byte strings and classes are the ASCII ones.

const MAX_CAPTURES: usize = 32;
const MAX_DEPTH: u32 = 200;
const ESC: u8 = b'%';

const CAP_UNFINISHED: isize = -1;
const CAP_POSITION: isize = -2;

/// One capture of a successful match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    /// A substring of the subject, as a byte range.
    Text(usize, usize),
    /// A position capture `()`: a one-based index into the subject.
    Position(usize),
}

/// Matches one pattern against one subject.
pub struct Matcher<'a> {
    src: &'a [u8],
    pat: &'a [u8],
    depth: u32,
    level: usize,
    capture: [(usize, isize); MAX_CAPTURES],
}

type Matched = Result<Option<usize>, String>;

impl<'a> Matcher<'a> {
    pub fn new(src: &'a [u8], pat: &'a [u8]) -> Matcher<'a> {
        Matcher {
            src,
            pat,
            depth: MAX_DEPTH,
            level: 0,
            capture: [(0, 0); MAX_CAPTURES],
        }
    }

    /// Tries to match the pattern from position `p` at subject position `s`.
    /// Returns the end of the match.
    pub fn match_at(&mut self, s: usize, p: usize) -> Matched {
        self.level = 0;
        self.depth = MAX_DEPTH;
        self.do_match(s, p)
    }

    fn pat_at(&self, p: usize) -> u8 {
        self.pat.get(p).copied().unwrap_or(0)
    }

    fn src_at(&self, s: usize) -> u8 {
        self.src.get(s).copied().unwrap_or(0)
    }

    fn class_end(&self, mut p: usize) -> Result<usize, String> {
        if p >= self.pat.len() {
            return Err("malformed pattern (ends with '%')".to_string());
        }
        let c = self.pat[p];
        p += 1;
        if c == ESC {
            if p >= self.pat.len() {
                return Err("malformed pattern (ends with '%')".to_string());
            }
            return Ok(p + 1);
        }
        if c == b'[' {
            if self.pat_at(p) == b'^' {
                p += 1;
            }
            loop {
                if p >= self.pat.len() {
                    return Err("malformed pattern (missing ']')".to_string());
                }
                let c = self.pat[p];
                p += 1;
                if c == ESC && p < self.pat.len() {
                    p += 1;
                }
                if self.pat_at(p) == b']' {
                    break;
                }
            }
            return Ok(p + 1);
        }
        Ok(p)
    }

    fn single_match(&self, s: usize, p: usize, ep: usize) -> bool {
        if s >= self.src.len() {
            return false;
        }
        let c = self.src[s];
        match self.pat[p] {
            b'.' => true,
            ESC => match_class(c, self.pat_at(p + 1)),
            b'[' => self.match_bracket_class(c, p, ep - 1),
            other => other == c,
        }
    }

    /// `p` is at the `[` and `ec` at the closing `]`.
    fn match_bracket_class(&self, c: u8, mut p: usize, ec: usize) -> bool {
        let mut positive = true;
        if self.pat_at(p + 1) == b'^' {
            positive = false;
            p += 1;
        }
        loop {
            p += 1;
            if p >= ec {
                break;
            }
            if self.pat[p] == ESC {
                p += 1;
                if match_class(c, self.pat_at(p)) {
                    return positive;
                }
            } else if self.pat_at(p + 1) == b'-' && p + 2 < ec {
                p += 2;
                if self.pat[p - 2] <= c && c <= self.pat[p] {
                    return positive;
                }
            } else if self.pat[p] == c {
                return positive;
            }
        }
        !positive
    }

    fn match_balance(&self, s: usize, p: usize) -> Matched {
        if p + 1 >= self.pat.len() {
            return Err("malformed pattern (missing arguments to '%b')".to_string());
        }
        if s >= self.src.len() || self.src[s] != self.pat[p] {
            return Ok(None);
        }
        let open = self.pat[p];
        let close = self.pat[p + 1];
        let mut depth = 1;
        let mut s = s + 1;
        while s < self.src.len() {
            let c = self.src[s];
            if c == close {
                depth -= 1;
                if depth == 0 {
                    return Ok(Some(s + 1));
                }
            } else if c == open {
                depth += 1;
            }
            s += 1;
        }
        Ok(None)
    }

    fn max_expand(&mut self, s: usize, p: usize, ep: usize) -> Matched {
        let mut count = 0usize;
        while self.single_match(s + count, p, ep) {
            count += 1;
        }
        loop {
            if let Some(end) = self.do_match(s + count, ep + 1)? {
                return Ok(Some(end));
            }
            if count == 0 {
                return Ok(None);
            }
            count -= 1;
        }
    }

    fn min_expand(&mut self, mut s: usize, p: usize, ep: usize) -> Matched {
        loop {
            if let Some(end) = self.do_match(s, ep + 1)? {
                return Ok(Some(end));
            }
            if self.single_match(s, p, ep) {
                s += 1;
            } else {
                return Ok(None);
            }
        }
    }

    fn start_capture(&mut self, s: usize, p: usize, what: isize) -> Matched {
        if self.level >= MAX_CAPTURES {
            return Err("too many captures".to_string());
        }
        self.capture[self.level] = (s, what);
        self.level += 1;
        let result = self.do_match(s, p)?;
        if result.is_none() {
            self.level -= 1;
        }
        Ok(result)
    }

    fn end_capture(&mut self, s: usize, p: usize) -> Matched {
        let mut open = None;
        for level in (0..self.level).rev() {
            if self.capture[level].1 == CAP_UNFINISHED {
                open = Some(level);
                break;
            }
        }
        let Some(level) = open else {
            return Err("invalid pattern capture".to_string());
        };
        self.capture[level].1 = (s - self.capture[level].0) as isize;
        let result = self.do_match(s, p)?;
        if result.is_none() {
            self.capture[level].1 = CAP_UNFINISHED;
        }
        Ok(result)
    }

    fn match_capture(&self, s: usize, digit: u8) -> Matched {
        let index = digit as isize - b'1' as isize;
        if index < 0
            || index as usize >= self.level
            || self.capture[index as usize].1 == CAP_UNFINISHED
        {
            return Err(format!("invalid capture index %{}", index + 1));
        }
        let (start, length) = self.capture[index as usize];
        if length < 0 {
            // A position capture has no text to refer back to.
            return Ok(None);
        }
        let length = length as usize;
        if self.src.len() - s >= length
            && self.src[start..start + length] == self.src[s..s + length]
        {
            Ok(Some(s + length))
        } else {
            Ok(None)
        }
    }

    fn do_match(&mut self, s: usize, p: usize) -> Matched {
        if self.depth == 0 {
            return Err("pattern too complex".to_string());
        }
        self.depth -= 1;
        let result = self.match_loop(s, p);
        self.depth += 1;
        result
    }

    fn match_loop(&mut self, mut s: usize, mut p: usize) -> Matched {
        loop {
            if p >= self.pat.len() {
                return Ok(Some(s));
            }
            match self.pat[p] {
                b'(' => {
                    return if self.pat_at(p + 1) == b')' {
                        self.start_capture(s, p + 2, CAP_POSITION)
                    } else {
                        self.start_capture(s, p + 1, CAP_UNFINISHED)
                    };
                }
                b')' => return self.end_capture(s, p + 1),
                b'$' if p + 1 == self.pat.len() => {
                    return Ok(if s == self.src.len() { Some(s) } else { None });
                }
                ESC => match self.pat_at(p + 1) {
                    b'b' => match self.match_balance(s, p + 2)? {
                        Some(end) => {
                            s = end;
                            p += 4;
                            continue;
                        }
                        None => return Ok(None),
                    },
                    b'f' => {
                        p += 2;
                        if self.pat_at(p) != b'[' {
                            return Err("missing '[' after '%f' in pattern".to_string());
                        }
                        let ep = self.class_end(p)?;
                        let previous = if s == 0 { 0 } else { self.src[s - 1] };
                        if !self.match_bracket_class(previous, p, ep - 1)
                            && self.match_bracket_class(self.src_at(s), p, ep - 1)
                        {
                            p = ep;
                            continue;
                        }
                        return Ok(None);
                    }
                    digit @ b'0'..=b'9' => match self.match_capture(s, digit)? {
                        Some(end) => {
                            s = end;
                            p += 2;
                            continue;
                        }
                        None => return Ok(None),
                    },
                    _ => {}
                },
                _ => {}
            }
            // A single-character class with an optional repetition suffix.
            let ep = self.class_end(p)?;
            let suffix = self.pat_at(ep);
            if !self.single_match(s, p, ep) {
                if matches!(suffix, b'*' | b'?' | b'-') {
                    p = ep + 1;
                    continue;
                }
                return Ok(None);
            }
            match suffix {
                b'?' => {
                    if let Some(end) = self.do_match(s + 1, ep + 1)? {
                        return Ok(Some(end));
                    }
                    p = ep + 1;
                }
                b'+' => return self.max_expand(s + 1, p, ep),
                b'*' => return self.max_expand(s, p, ep),
                b'-' => return self.min_expand(s, p, ep),
                _ => {
                    s += 1;
                    p = ep;
                }
            }
        }
    }

    /// One capture of the last successful match. Capture 0 of a pattern
    /// without captures is the whole match `s..e`.
    pub fn get_capture(&self, index: usize, s: usize, e: usize) -> Result<Capture, String> {
        if index >= self.level {
            if index != 0 {
                return Err(format!("invalid capture index %{}", index + 1));
            }
            return Ok(Capture::Text(s, e));
        }
        let (start, length) = self.capture[index];
        match length {
            CAP_UNFINISHED => Err("unfinished capture".to_string()),
            CAP_POSITION => Ok(Capture::Position(start + 1)),
            length => Ok(Capture::Text(start, start + length as usize)),
        }
    }

    /// The captures of the last successful match. With `whole` set, a pattern
    /// without captures yields the whole match.
    pub fn captures(&self, s: usize, e: usize, whole: bool) -> Result<Vec<Capture>, String> {
        let count = if self.level == 0 && whole {
            1
        } else {
            self.level
        };
        (0..count)
            .map(|index| self.get_capture(index, s, e))
            .collect()
    }
}

fn match_class(c: u8, class: u8) -> bool {
    let result = match class.to_ascii_lowercase() {
        b'a' => c.is_ascii_alphabetic(),
        b'c' => c.is_ascii_control(),
        b'd' => c.is_ascii_digit(),
        b'g' => c.is_ascii_graphic(),
        b'l' => c.is_ascii_lowercase(),
        b'p' => c.is_ascii_punctuation(),
        b's' => matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c),
        b'u' => c.is_ascii_uppercase(),
        b'w' => c.is_ascii_alphanumeric(),
        b'x' => c.is_ascii_hexdigit(),
        _ => return class == c,
    };
    if class.is_ascii_lowercase() {
        result
    } else {
        !result
    }
}

/// Whether a pattern has no special characters, so that searching for it is
/// a plain substring search.
pub fn no_specials(pattern: &[u8]) -> bool {
    !pattern.iter().any(|b| b"^$*+?.([%-".contains(b))
}

/// Position of the first occurrence of `needle` in `haystack`.
pub fn find_plain(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(subject: &str, pattern: &str) -> Option<(usize, usize, Vec<String>)> {
        let (src, pat) = (subject.as_bytes(), pattern.as_bytes());
        let (anchor, start) = if pat.first() == Some(&b'^') {
            (true, 1)
        } else {
            (false, 0)
        };
        let mut matcher = Matcher::new(src, pat);
        let mut s = 0;
        loop {
            if let Some(e) = matcher.match_at(s, start).unwrap() {
                let captures = matcher
                    .captures(s, e, false)
                    .unwrap()
                    .into_iter()
                    .map(|c| match c {
                        Capture::Text(a, b) => subject[a..b].to_string(),
                        Capture::Position(p) => format!("@{p}"),
                    })
                    .collect();
                return Some((s + 1, e, captures));
            }
            s += 1;
            if anchor || s > src.len() {
                return None;
            }
        }
    }

    #[test]
    fn classes_sets_and_repetitions() {
        assert_eq!(find("hello world", "o w"), Some((5, 7, vec![])));
        assert_eq!(find("abc123", "%d+"), Some((4, 6, vec![])));
        assert_eq!(find("abc123", "%a-%d"), Some((1, 4, vec![])));
        assert_eq!(
            find("key = value", "(%w+)%s*=%s*(%w+)"),
            Some((1, 11, vec!["key".into(), "value".into()]))
        );
        assert_eq!(find("x[1]", "%[(%d)%]"), Some((2, 4, vec!["1".into()])));
        assert_eq!(find("aXb", "[^%l]"), Some((2, 2, vec![])));
        assert_eq!(find("a-z", "[a%-z]+"), Some((1, 3, vec![])));
        assert_eq!(find("f(a(b)c)d", "%b()"), Some((2, 8, vec![])));
        assert_eq!(find("THE (quick) fox", "%f[%a]%a+"), Some((1, 3, vec![])));
        assert_eq!(find("abab", "(ab)%1"), Some((1, 4, vec!["ab".into()])));
        assert_eq!(
            find("hello", "()ll()"),
            Some((3, 4, vec!["@3".into(), "@5".into()]))
        );
        assert_eq!(find("hello", "^he"), Some((1, 2, vec![])));
        assert_eq!(find("hello", "^el"), None);
        assert_eq!(find("hello", "lo$"), Some((4, 5, vec![])));
        assert_eq!(find("a$b", "a$b"), Some((1, 3, vec![])));
        assert_eq!(find("", ".-"), Some((1, 0, vec![])));
        assert_eq!(find("aaa", "a-b"), None);
        assert_eq!(
            find("[link](target.md)", "%[([^%]]*)%]%(([^%)]*)%)"),
            Some((1, 17, vec!["link".into(), "target.md".into()]))
        );
    }

    #[test]
    fn malformed_patterns_are_errors() {
        for pattern in ["%", "[a", "(a", "a)", "%1", "%b", "%f", "[%"] {
            let mut matcher = Matcher::new(b"aaa", pattern.as_bytes());
            let mut failed = false;
            for s in 0..=3 {
                match matcher.match_at(s, 0) {
                    Err(_) => {
                        failed = true;
                        break;
                    }
                    Ok(Some(e)) => {
                        if matcher.captures(s, e, true).is_err() {
                            failed = true;
                        }
                        break;
                    }
                    Ok(None) => {}
                }
            }
            assert!(failed, "{pattern}");
        }
    }

    #[test]
    fn pathological_patterns_stop() {
        let subject = "a".repeat(400);
        let pattern = "(a*)*b";
        let mut matcher = Matcher::new(subject.as_bytes(), pattern.as_bytes());
        // Deep recursion ends with an error instead of exhausting the stack.
        let _ = matcher.match_at(0, 0);
    }
}
