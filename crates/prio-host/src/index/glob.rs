//! Patterns on paths, for the `include` and `exclude` of an index declaration.
//!
//! A pattern is matched against a whole path relative to the root of what is
//! indexed, with `/` between its parts:
//!
//! | In a pattern | Matches |
//! | --- | --- |
//! | `*` | any run of characters within one part of the path |
//! | `?` | one character within one part |
//! | `[abc]`, `[a-z]`, `[!a-z]` | one character of, or not of, a set |
//! | `**` as a whole part | any number of parts, including none |
//! | anything else | itself |
//!
//! So `*.md` matches Markdown files at the root only, `**/*.md` matches them
//! everywhere, and `drafts/**` matches everything under `drafts`.

/// One part of a pattern, between slashes.
#[derive(Debug, Clone, PartialEq)]
enum Part {
    /// `**`: any number of path parts.
    Any,
    /// A sequence of pieces that together match one path part.
    Pieces(Vec<Piece>),
}

#[derive(Debug, Clone, PartialEq)]
enum Piece {
    Literal(char),
    /// `?`
    One,
    /// `*`
    Run,
    /// `[...]`: the ranges, and whether the set is negated.
    Set(Vec<(char, char)>, bool),
}

/// A compiled pattern.
#[derive(Debug, Clone, PartialEq)]
pub struct Glob {
    source: String,
    parts: Vec<Part>,
}

impl Glob {
    /// Compiles a pattern, or says what is wrong with it.
    pub fn new(pattern: &str) -> Result<Glob, String> {
        if pattern.is_empty() {
            return Err("an empty pattern matches nothing".to_string());
        }
        if pattern.starts_with('/') {
            return Err(format!(
                "'{pattern}': a pattern is relative to the root of what is indexed and does not start with '/'"
            ));
        }
        let mut parts = Vec::new();
        for text in pattern.split('/') {
            if text == "**" {
                // Two in a row say nothing more than one.
                if parts.last() != Some(&Part::Any) {
                    parts.push(Part::Any);
                }
                continue;
            }
            if text.is_empty() {
                return Err(format!("'{pattern}': an empty part between slashes"));
            }
            if text == "." || text == ".." {
                return Err(format!(
                    "'{pattern}': '.' and '..' are not parts of an indexed path"
                ));
            }
            if text.contains("**") {
                return Err(format!(
                    "'{pattern}': '**' stands for whole parts of a path; write it between slashes"
                ));
            }
            parts.push(Part::Pieces(pieces(text, pattern)?));
        }
        Ok(Glob {
            source: pattern.to_string(),
            parts,
        })
    }

    /// The pattern as it was written.
    pub fn as_str(&self) -> &str {
        &self.source
    }

    /// Whether the pattern matches a path given as `a/b/c`.
    pub fn matches(&self, path: &str) -> bool {
        let segments: Vec<&str> = path.split('/').collect();
        match_parts(&self.parts, &segments)
    }
}

fn pieces(text: &str, pattern: &str) -> Result<Vec<Piece>, String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' => {
                if out.last() != Some(&Piece::Run) {
                    out.push(Piece::Run);
                }
            }
            '?' => out.push(Piece::One),
            '[' => {
                let negated = matches!(chars.peek(), Some('!'));
                if negated {
                    chars.next();
                }
                let mut ranges = Vec::new();
                let mut closed = false;
                let mut first = true;
                while let Some(start) = chars.next() {
                    // A `]` right after the opening is a member of the set.
                    if start == ']' && !first {
                        closed = true;
                        break;
                    }
                    first = false;
                    let mut ahead = chars.clone();
                    let end = match (ahead.next(), ahead.next()) {
                        (Some('-'), Some(end)) if end != ']' => {
                            chars.next();
                            chars.next();
                            end
                        }
                        _ => start,
                    };
                    if end < start {
                        return Err(format!(
                            "'{pattern}': the range {start}-{end} runs backwards"
                        ));
                    }
                    ranges.push((start, end));
                }
                if !closed {
                    return Err(format!("'{pattern}': '[' without a closing ']'"));
                }
                out.push(Piece::Set(ranges, negated));
            }
            literal => out.push(Piece::Literal(literal)),
        }
    }
    Ok(out)
}

/// Matches a pattern of single-item matchers and stars against a sequence.
///
/// A star takes as little as it can, and only the latest star is ever given
/// more: that is enough to find a match if there is one, and it bounds the
/// work by the product of the two lengths. A matcher that tried every split
/// for every star would take time exponential in the number of stars, on
/// names that the indexed content chooses.
fn wildcard<P, T>(
    pattern: &[P],
    input: &[T],
    is_star: impl Fn(&P) -> bool,
    matches: impl Fn(&P, &T) -> bool,
) -> bool {
    let (mut p, mut i) = (0, 0);
    // Where the latest star is, and how much of the input it has taken.
    let mut star: Option<(usize, usize)> = None;
    while i < input.len() {
        if p < pattern.len() && is_star(&pattern[p]) {
            star = Some((p, i));
            p += 1;
        } else if p < pattern.len() && matches(&pattern[p], &input[i]) {
            p += 1;
            i += 1;
        } else if let Some((at, taken)) = star {
            star = Some((at, taken + 1));
            p = at + 1;
            i = taken + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(is_star)
}

fn match_parts(parts: &[Part], segments: &[&str]) -> bool {
    wildcard(
        parts,
        segments,
        |part| matches!(part, Part::Any),
        |part, segment| match part {
            Part::Any => true,
            Part::Pieces(pieces) => {
                let chars: Vec<char> = segment.chars().collect();
                match_pieces(pieces, &chars)
            }
        },
    )
}

fn match_pieces(pieces: &[Piece], chars: &[char]) -> bool {
    wildcard(
        pieces,
        chars,
        |piece| matches!(piece, Piece::Run),
        |piece, c| match piece {
            Piece::Literal(literal) => literal == c,
            Piece::One | Piece::Run => true,
            Piece::Set(ranges, negated) => {
                ranges.iter().any(|(start, end)| start <= c && c <= end) != *negated
            }
        },
    )
}

/// The `include` and `exclude` of a declaration, compiled.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Filter {
    include: Vec<Glob>,
    exclude: Vec<Glob>,
}

impl Filter {
    /// A filter from the patterns of a declaration. Without `include`,
    /// everything is included.
    pub fn new(include: &[String], exclude: &[String]) -> Result<Filter, String> {
        let compile = |patterns: &[String]| {
            patterns
                .iter()
                .map(|pattern| Glob::new(pattern))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Filter {
            include: compile(include)?,
            exclude: compile(exclude)?,
        })
    }

    /// Whether a path is to be indexed: included, and not excluded.
    pub fn selects(&self, path: &str) -> bool {
        (self.include.is_empty() || self.include.iter().any(|glob| glob.matches(path)))
            && !self.exclude.iter().any(|glob| glob.matches(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, path: &str) -> bool {
        Glob::new(pattern)
            .unwrap_or_else(|e| panic!("{e}"))
            .matches(path)
    }

    #[test]
    fn a_pattern_matches_the_whole_path() {
        assert!(matches("README.md", "README.md"));
        assert!(!matches("README.md", "docs/README.md"));
        assert!(!matches("README", "README.md"));
        assert!(matches("docs/spec/script.md", "docs/spec/script.md"));
    }

    #[test]
    fn a_star_stays_within_one_part() {
        assert!(matches("*.md", "README.md"));
        assert!(!matches("*.md", "docs/README.md"));
        assert!(matches("docs/*.md", "docs/README.md"));
        assert!(!matches("docs/*.md", "docs/spec/script.md"));
        assert!(matches("*", "anything"));
        assert!(!matches("*", "a/b"));
        assert!(matches("a*c", "abc"));
        assert!(matches("a*c", "ac"));
        assert!(matches("a*b*c", "a-b-b-c"));
        assert!(!matches("a*c", "ab"));
        assert!(matches("file?.txt", "file1.txt"));
        assert!(!matches("file?.txt", "file.txt"));
        assert!(!matches("a?b", "a/b"));
    }

    #[test]
    fn two_stars_stand_for_whole_parts() {
        assert!(matches("**/*.md", "README.md"));
        assert!(matches("**/*.md", "docs/README.md"));
        assert!(matches("**/*.md", "docs/spec/script.md"));
        assert!(!matches("**/*.md", "docs/spec/script.rs"));
        assert!(matches("drafts/**", "drafts/a"));
        assert!(matches("drafts/**", "drafts/a/b/c"));
        assert!(!matches("drafts/**", "other/a"));
        assert!(matches("a/**/z", "a/z"));
        assert!(matches("a/**/z", "a/b/c/z"));
        assert!(!matches("a/**/z", "a/b/c"));
        assert!(matches("**", "anything/at/all"));
        assert!(matches("**/target/**", "crates/x/target/debug/y"));
        assert!(matches("**/**/a", "a"));
    }

    #[test]
    fn sets_match_one_character() {
        assert!(matches("[abc].txt", "b.txt"));
        assert!(!matches("[abc].txt", "d.txt"));
        assert!(matches("[a-c]x", "bx"));
        assert!(matches("[!a-c]x", "dx"));
        assert!(!matches("[!a-c]x", "bx"));
        assert!(matches("[]]", "]"));
        assert!(matches("[a-]", "-"));
        assert!(matches("v[0-9].[0-9]", "v1.2"));
        assert!(!matches("[a-c]", "/"));
        // Characters beyond ASCII are characters.
        assert!(matches("caf?", "café"));
        assert!(matches("*é", "café"));
    }

    #[test]
    fn malformed_patterns_are_refused() {
        for (pattern, message) in [
            ("", "matches nothing"),
            ("/abs", "does not start with '/'"),
            ("a//b", "an empty part"),
            ("a/", "an empty part"),
            ("../x", "not parts of an indexed path"),
            ("a/./b", "not parts of an indexed path"),
            ("a**b", "between slashes"),
            ("[abc", "without a closing"),
            ("[z-a]", "runs backwards"),
        ] {
            let error = Glob::new(pattern).unwrap_err();
            assert!(error.contains(message), "{pattern:?}: {error}");
        }
    }

    #[test]
    fn a_filter_includes_and_then_excludes() {
        let filter = Filter::new(
            &["**/*.md".to_string(), "src/**".to_string()],
            &["drafts/**".to_string(), "**/*.tmp".to_string()],
        )
        .unwrap();
        assert!(filter.selects("README.md"));
        assert!(filter.selects("src/main.rs"));
        assert!(!filter.selects("Cargo.toml"));
        assert!(!filter.selects("drafts/idea.md"));
        assert!(!filter.selects("src/scratch.tmp"));
        // Without include, everything that is not excluded.
        let all = Filter::new(&[], &["**/*.tmp".to_string()]).unwrap();
        assert!(all.selects("anything/else"));
        assert!(!all.selects("a.tmp"));
        assert!(Filter::new(&["[".to_string()], &[]).is_err());
    }

    #[test]
    fn matching_takes_time_in_proportion_to_its_input() {
        // Many stars against long names that almost match: a matcher that
        // tried every split would not finish.
        let pattern = format!("{}b", "*a".repeat(30));
        let name = "a".repeat(5000);
        assert!(!matches(&pattern, &name));
        assert!(matches(&pattern, &format!("{name}b")));
        let deep = format!("{}z", "**/a/".repeat(30));
        let path = vec!["a"; 2000].join("/");
        assert!(!matches(&deep, &path));
        assert!(matches(&deep, &format!("{path}/z")));
    }

    #[test]
    fn the_latest_star_is_the_one_that_gives() {
        // Cases a greedy matcher without backtracking gets wrong.
        assert!(matches("*ab", "aab"));
        assert!(matches("*ab*ab", "abxabab"));
        assert!(matches("a*b*c", "abbbc"));
        assert!(!matches("a*b*c", "abbb"));
        assert!(matches("**/a/b", "a/a/b"));
        assert!(matches("**/a/**/b", "x/a/y/a/b"));
        assert!(!matches("**/a/**/b", "x/b/y/a"));
        assert!(matches("*?", "a"));
        assert!(!matches("*?", ""));
    }
}
