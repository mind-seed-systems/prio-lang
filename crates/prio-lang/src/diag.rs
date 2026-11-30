//! Diagnostics.

use crate::source::{SourceFile, Span};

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
}

impl Diagnostic {
    pub fn error(code: &'static str, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            severity: Severity::Error,
            code,
            message: message.into(),
            span,
            notes: Vec::new(),
        }
    }

    pub fn warning(code: &'static str, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            severity: Severity::Warning,
            code,
            message: message.into(),
            span,
            notes: Vec::new(),
        }
    }

    pub fn note(mut self, note: impl Into<String>) -> Diagnostic {
        self.notes.push(note.into());
        self
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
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

/// Whether a character changes what a terminal or an editor shows beyond
/// printing itself: control characters, and the Unicode characters that
/// reorder or hide the text around them.
fn alters_display(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
                | '\u{feff}'
        )
}

/// Text made safe to show to a person. Text that comes from a document, a
/// file name or a running program is data: on a terminal, a control sequence
/// in it could move the cursor, recolour or overwrite what was printed, and
/// a bidirectional override could make it read as something else. Every such
/// character is written as a visible `\u{..}` escape. A tab is kept.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c != '\t' && alters_display(c) {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else {
            out.push(c);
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
