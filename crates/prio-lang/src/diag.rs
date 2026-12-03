//! Diagnostics, and the one way text from outside reaches a person.

use std::cmp::Ordering;

use crate::source::{SourceFile, Span};
use crate::unicode_tables::NOT_SHOWN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// A message about a place in a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    /// A stable identifier such as `P2001`. See `docs/diagnostics.md`.
    pub code: &'static str,
    pub message: String,
    pub span: Span,
    pub notes: Vec<String>,
    pub related: Vec<(Span, String)>,
}

impl Diagnostic {
    pub fn error(code: &'static str, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            severity: Severity::Error,
            code,
            message: message.into(),
            span,
            notes: Vec::new(),
            related: Vec::new(),
        }
    }

    pub fn warning(code: &'static str, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            severity: Severity::Warning,
            code,
            message: message.into(),
            span,
            notes: Vec::new(),
            related: Vec::new(),
        }
    }

    pub fn note(mut self, note: impl Into<String>) -> Diagnostic {
        self.notes.push(note.into());
        self
    }

    pub fn related(mut self, span: Span, message: impl Into<String>) -> Self {
        self.related.push((span, message.into()));
        self
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }

    /// Render a diagnostic from a linked program's source table.
    pub fn render_in(&self, entry: &SourceFile, libraries: &[SourceFile]) -> String {
        let file = |span: Span| {
            if span.source == 0 {
                entry
            } else {
                &libraries[span.source as usize - 1]
            }
        };
        let mut rendered = self.render(file(self.span));
        for (span, message) in &self.related {
            let source = file(*span);
            let (line, column) = source.line_col(span.start);
            rendered.push_str(&format!(
                "  = note: {} at {}:{line}:{column}\n",
                printable(message),
                printable(&source.name)
            ));
        }
        rendered
    }

    /// The diagnostic as text, with the source line it refers to.
    pub fn render(&self, file: &SourceFile) -> String {
        let (line, column) = file.line_col(self.span.start);
        let label = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let source = file.line_text(line);
        let gutter = line.to_string().len();
        let width = {
            let end = self.span.end.max(self.span.start + 1);
            let (end_line, end_column) = file.line_col(end);
            if end_line == line {
                (end_column - column).max(1) as usize
            } else {
                1
            }
        };
        // Everything shown here may come from the document: the message can
        // quote it, and the source line is it. None of it reaches the terminal
        // with a control character in it.
        let mut out = format!("{}[{}]: {}\n", label, self.code, printable(&self.message));
        out.push_str(&format!(
            "{:gutter$}--> {}:{}:{}\n",
            "",
            printable(&file.name),
            line,
            column
        ));
        out.push_str(&format!("{:gutter$} |\n", ""));
        out.push_str(&format!("{line} | {}\n", printable(source)));
        // The marker goes under the text as it is shown, so an escaped
        // character before it widens the padding by as much as it grew.
        let before: String = source.chars().take(column as usize - 1).collect();
        let pad: String = printable(&before)
            .chars()
            .map(|c| if c == '\t' { '\t' } else { ' ' })
            .collect();
        out.push_str(&format!("{:gutter$} | {}{}\n", "", pad, "^".repeat(width)));
        for note in &self.notes {
            out.push_str(&format!("{:gutter$} = note: {}\n", "", printable(note)));
        }
        out
    }
}

/// Whether a character is shown as itself: it draws something, or it is a
/// space.
///
/// The answer comes from the Unicode Character Database, not from a list
/// kept here: a character is shown as itself when its General_Category is a
/// letter, a mark, a number, punctuation, a symbol or a space separator, and
/// it is not a Default_Ignorable_Code_Point. Controls, format characters
/// (among them everything that reorders text), private-use and unassigned
/// code points, line and paragraph separators and every character that is
/// invisible by default are not. `cargo xtask unicode` derives the table.
pub fn shown_as_itself(c: char) -> bool {
    let point = c as u32;
    NOT_SHOWN
        .binary_search_by(|&(first, last)| {
            if last < point {
                Ordering::Less
            } else if first > point {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
        .is_err()
}

/// Text made safe to show to a person. Text that comes from a document, a
/// file name or a running program is data: on a terminal, a control sequence
/// in it could move the cursor, recolour or overwrite what was printed; a
/// bidirectional override could make it read as something else; an invisible
/// character could carry text a program or a model reads and a person does
/// not see. Every character that is not [shown as itself](shown_as_itself)
/// is written as a visible `\u{..}` escape. A tab is kept.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\t' || shown_as_itself(c) {
            out.push(c);
        } else {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        }
    }
    out
}

/// [`printable`] for text of several lines: line breaks are kept.
pub fn printable_lines(text: &str) -> String {
    text.split('\n')
        .map(printable)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether any diagnostic is an error.
pub fn has_errors(diagnostics: &[Diagnostic]) -> bool {
    diagnostics.iter().any(Diagnostic::is_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_altering_characters_are_made_visible() {
        assert_eq!(
            printable("plain text\twith a tab"),
            "plain text\twith a tab"
        );
        assert_eq!(printable("a\u{1b}[2Jb"), "a\\u{1b}[2Jb");
        assert_eq!(printable("a\rb\nc\u{7}"), "a\\u{d}b\\u{a}c\\u{7}");
        assert_eq!(printable("csi\u{9b}31m"), "csi\\u{9b}31m");
        // Bidirectional overrides and invisible characters.
        assert_eq!(
            printable("a\u{202e}b\u{2066}c\u{200b}d"),
            "a\\u{202e}b\\u{2066}c\\u{200b}d"
        );
        assert_eq!(printable("é ✓ 日本"), "é ✓ 日本");
        assert_eq!(printable_lines("one\u{1b}\ntwo"), "one\\u{1b}\ntwo");
    }

    /// What the Unicode standard says about particular characters, stated
    /// here independently of the generated table.
    #[test]
    fn the_classification_follows_the_unicode_standard() {
        // Shown: letters of any script, numbers, punctuation, symbols, emoji,
        // a combining accent, and spaces, including the ones that are not
        // the plain space.
        for c in
            "aZ9_-.,;:!?\"'()[]{}<>/\\|@#$%^&*+=~` éßЖעبक日本한✓€→❤😀\u{301}\u{a0}\u{3000}".chars()
        {
            assert!(shown_as_itself(c), "U+{:04X} should be shown", c as u32);
        }
        let not_shown: &[(&str, &[u32])] = &[
            (
                "C0 and C1 controls",
                &[0x00, 0x07, 0x08, 0x0A, 0x0D, 0x1B, 0x7F, 0x85, 0x9B],
            ),
            ("line and paragraph separators", &[0x2028, 0x2029]),
            (
                "bidirectional controls",
                &[
                    0x061C, 0x200E, 0x200F, 0x202A, 0x202B, 0x202C, 0x202D, 0x202E, 0x2066, 0x2067,
                    0x2068, 0x2069,
                ],
            ),
            (
                "invisible format characters",
                &[
                    0x00AD, 0x180E, 0x200B, 0x200C, 0x200D, 0x2060, 0x2064, 0xFEFF, 0x1D173,
                    0x1BCA0,
                ],
            ),
            ("interlinear annotation", &[0xFFF9, 0xFFFA, 0xFFFB]),
            ("tag characters", &[0xE0001, 0xE0020, 0xE0041, 0xE007F]),
            (
                "variation selectors and other invisible marks",
                &[
                    0x034F, 0x17B4, 0x180B, 0x180F, 0xFE00, 0xFE0F, 0xE0100, 0xE01EF,
                ],
            ),
            ("invisible letters", &[0x115F, 0x1160, 0x3164, 0xFFA0]),
            ("private use", &[0xE000, 0xF8FF, 0xF0000, 0x10FFFD]),
            (
                "unassigned and reserved",
                &[0x0378, 0x2065, 0xFFF0, 0xE0000, 0xE0FFF],
            ),
            (
                "noncharacters",
                &[0xFDD0, 0xFFFE, 0xFFFF, 0x1FFFE, 0x10FFFF],
            ),
        ];
        for (what, points) in not_shown {
            for point in *points {
                let c = char::from_u32(*point).unwrap();
                assert!(
                    !shown_as_itself(c),
                    "U+{point:04X} ({what}) should not be shown"
                );
                assert_eq!(printable(&c.to_string()), format!("\\u{{{point:x}}}"));
            }
        }
        // A tab is a control, and the one character kept although it is not
        // shown as itself.
        assert!(!shown_as_itself('\t'));
        assert_eq!(printable("\t"), "\t");
    }

    #[test]
    fn the_table_is_well_formed_and_covers_what_rust_calls_control() {
        assert!(!crate::unicode_tables::UNICODE_VERSION.is_empty());
        let mut previous: Option<u32> = None;
        for &(first, last) in NOT_SHOWN {
            assert!(first <= last && last <= 0x10_FFFF, "{first:x}..{last:x}");
            // Ascending, and never touching: touching ranges are one range.
            if let Some(previous) = previous {
                assert!(first > previous + 1, "{first:x} follows {previous:x}");
            }
            previous = Some(last);
        }
        // Whatever the standard library calls a control or a line break is in
        // the table, for every character there is.
        for c in (0..=0x10_FFFF).filter_map(char::from_u32) {
            if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
                assert!(!shown_as_itself(c), "U+{:04X}", c as u32);
            }
            // And nothing an identifier or a number is made of is in it.
            if c.is_ascii_graphic() || c == ' ' {
                assert!(shown_as_itself(c), "U+{:04X}", c as u32);
            }
        }
    }

    #[test]
    fn a_diagnostic_never_prints_a_control_character() {
        let source = "# T\nkey: \u{1b}[31mred\u{1b}[0m \"unterminated\n";
        let file = SourceFile::new("evil\u{1b}[2J.prio", source.to_string());
        let column_of_quote = source
            .lines()
            .nth(1)
            .unwrap()
            .chars()
            .position(|c| c == '"')
            .unwrap();
        let start = source.find('"').unwrap();
        let diagnostic = Diagnostic::error(
            "P0103",
            crate::source::Span::new(start, start + 1),
            "unterminated string after \u{1b}[31m",
        )
        .note("see \u{7}");
        let rendered = diagnostic.render(&file);
        assert!(
            rendered.chars().all(|c| c == '\n' || !c.is_control()),
            "{rendered:?}"
        );
        assert!(rendered.contains("evil\\u{1b}[2J.prio:2:"), "{rendered}");
        assert!(
            rendered.contains("key: \\u{1b}[31mred\\u{1b}[0m \"unterminated"),
            "{rendered}"
        );
        // The marker sits under the quote in the line as it is shown: two
        // escapes before it each take six columns instead of one.
        let marker_line = rendered
            .lines()
            .find(|line| line.trim_end().ends_with('^'))
            .unwrap();
        let shown_line = rendered
            .lines()
            .find(|line| line.contains("key: "))
            .unwrap();
        assert_eq!(
            marker_line.find('^').unwrap(),
            shown_line.find('"').unwrap()
        );
        assert_eq!(
            column_of_quote + 2 * 5,
            shown_line.find('"').unwrap() - "2 | ".len()
        );
    }
}
