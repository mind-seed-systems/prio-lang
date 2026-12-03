//! Source files and positions.

/// A range of bytes in a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct Span {
    pub source: u32,
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Span {
        Span {
            source: 0,
            start: start as u32,
            end: end as u32,
        }
    }

    pub fn in_source(mut self, source: u32) -> Self {
        self.source = source;
        self
    }

    pub fn to(self, other: Span) -> Span {
        debug_assert_eq!(self.source, other.source);
        Span {
            source: self.source,
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

/// Why a file cannot be read as Prio source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    NotUtf8,
    ByteOrderMark,
    /// A carriage return that is not part of a CRLF line ending, at a line.
    LoneCarriageReturn(u32),
    /// The file's name holds a control character.
    UnusableName,
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::NotUtf8 => write!(f, "the file is not valid UTF-8"),
            LoadError::ByteOrderMark => {
                write!(f, "the file starts with a byte order mark; remove it")
            }
            LoadError::UnusableName => {
                write!(f, "the file's name contains a control character")
            }
            LoadError::LoneCarriageReturn(line) => {
                write!(
                    f,
                    "line {line} contains a carriage return that is not part of a CRLF line ending"
                )
            }
        }
    }
}

/// A Prio source file. Its text uses LF line endings: CRLF is converted when
/// the file is loaded.
#[derive(Debug, Clone)]
pub struct SourceFile {
    pub name: String,
    pub text: String,
    line_starts: Vec<u32>,
}

impl SourceFile {
    /// Reads source bytes. The name is what diagnostics show.
    pub fn load(name: &str, bytes: &[u8]) -> Result<SourceFile, LoadError> {
        // The name appears in diagnostics and in generated files.
        if name.chars().any(char::is_control) {
            return Err(LoadError::UnusableName);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| LoadError::NotUtf8)?;
        if text.starts_with('\u{feff}') {
            return Err(LoadError::ByteOrderMark);
        }
        let mut normalized = String::with_capacity(text.len());
        let mut line = 1u32;
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        continue;
                    }
                    return Err(LoadError::LoneCarriageReturn(line));
                }
                '\n' => {
                    line += 1;
                    normalized.push('\n');
                }
                c => normalized.push(c),
            }
        }
        Ok(SourceFile::new(name, normalized))
    }

    /// Wraps text that already uses LF line endings.
    pub fn new(name: &str, text: String) -> SourceFile {
        let mut line_starts = vec![0u32];
        for (offset, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(offset as u32 + 1);
            }
        }
        SourceFile {
            name: name.to_string(),
            text,
            line_starts,
        }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// One-based line and column of a byte offset. The column counts
    /// characters, not bytes.
    pub fn line_col(&self, offset: u32) -> (u32, u32) {
        let offset = offset.min(self.text.len() as u32);
        let line = match self.line_starts.binary_search(&offset) {
            Ok(index) => index,
            Err(index) => index - 1,
        };
        let start = self.line_starts[line] as usize;
        let column = self.text[start..offset as usize].chars().count() as u32 + 1;
        (line as u32 + 1, column)
    }

    /// The text of a one-based line, without its line ending.
    pub fn line_text(&self, line: u32) -> &str {
        let index = (line as usize).saturating_sub(1);
        let Some(&start) = self.line_starts.get(index) else {
            return "";
        };
        let end = self
            .line_starts
            .get(index + 1)
            .map(|next| *next as usize - 1)
            .unwrap_or(self.text.len());
        &self.text[start as usize..end]
    }

    pub fn slice(&self, span: Span) -> &str {
        &self.text[span.start as usize..span.end as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crlf_becomes_lf_and_positions_count_characters() {
        let file = SourceFile::load("t.prio", "# t\r\nkéy: v\r\n".as_bytes()).unwrap();
        assert_eq!(file.text, "# t\nkéy: v\n");
        assert_eq!(file.line_col(0), (1, 1));
        let offset = file.text.find(':').unwrap() as u32;
        assert_eq!(file.line_col(offset), (2, 4));
        assert_eq!(file.line_text(2), "kéy: v");
    }

    #[test]
    fn unusable_encodings_are_rejected() {
        assert_eq!(
            SourceFile::load("t", &[0xff, 0xfe]).unwrap_err(),
            LoadError::NotUtf8
        );
        assert_eq!(
            SourceFile::load("t", "\u{feff}# t".as_bytes()).unwrap_err(),
            LoadError::ByteOrderMark
        );
        assert_eq!(
            SourceFile::load("t", b"# t\na\rb").unwrap_err(),
            LoadError::LoneCarriageReturn(2)
        );
        assert_eq!(
            SourceFile::load("a\nb.prio", b"# t\n").unwrap_err(),
            LoadError::UnusableName
        );
    }
}
