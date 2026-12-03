//! Canonical formatting of documents.
//!
//! The formatter writes a parsed document back out in one fixed style. It
//! changes spacing and quoting; it keeps the order of everything, comments,
//! the layout the author chose for each value (inline, fenced block, bullet
//! list) and the code of scripts, byte for byte.
//!
//! Two properties hold for every document that parses, and are tested on
//! every document in the repository: formatting is idempotent, and the
//! formatted text reads back to the same content.

use crate::doc::{Document, Field, Layout, Section, ValueKind, render_inline};
use crate::source::SourceFile;

fn comments(out: &mut String, lines: &[String]) {
    for line in lines {
        if line.is_empty() {
            out.push_str(">\n");
        } else {
            out.push_str("> ");
            out.push_str(line);
            out.push('\n');
        }
    }
}

/// The number of backticks a fence needs so that no line of the content can
/// close it.
fn fence_for(content: &str, at_least: usize) -> usize {
    let longest = content
        .lines()
        .map(|line| line.trim_end())
        .filter(|line| !line.is_empty() && line.bytes().all(|b| b == b'`'))
        .map(str::len)
        .max()
        .unwrap_or(0);
    at_least
        .max(3)
        .max(if longest >= 3 { longest + 1 } else { 0 })
}

fn fenced(out: &mut String, lang: &str, content: &str, at_least: usize) {
    let ticks = "`".repeat(fence_for(content, at_least));
    out.push_str(&ticks);
    out.push_str(lang);
    out.push('\n');
    if !content.is_empty() {
        out.push_str(content);
        out.push('\n');
    }
    out.push_str(&ticks);
    out.push('\n');
}

fn field(out: &mut String, field: &Field) {
    comments(out, &field.comments);
    out.push_str(&field.key.text);
    out.push(':');
    match (&field.value.layout, &field.value.kind) {
        (Layout::Block { lang, fence }, ValueKind::Str(text)) => {
            out.push('\n');
            fenced(out, lang, text, *fence);
        }
        (Layout::Bullets, ValueKind::List(items)) if !items.is_empty() => {
            out.push('\n');
            for item in items {
                out.push_str("- ");
                out.push_str(&render_inline(item, true));
                out.push('\n');
            }
        }
        _ => {
            out.push(' ');
            out.push_str(&render_inline(&field.value, true));
            out.push('\n');
        }
    }
}

fn section(out: &mut String, file: &SourceFile, section: &Section) {
    out.push('\n');
    comments(out, &section.comments);
    out.push_str("## ");
    out.push_str(section.kind.as_str());
    out.push(' ');
    out.push_str(&section.name.text);
    if let Some(schema) = &section.schema {
        out.push_str(" : ");
        out.push_str(&schema.text);
    }
    out.push('\n');
    for item in &section.fields {
        field(out, item);
    }
    if let Some(code) = &section.code {
        comments(out, &code.comments);
        fenced(out, &code.lang, file.slice(code.span), code.fence);
    }
}

/// The canonical text of a document. `document` must be the result of
/// parsing `file` without errors.
pub fn format_document(file: &SourceFile, document: &Document) -> String {
    let mut out = String::with_capacity(file.text.len() + 64);
    comments(&mut out, &document.comments);
    out.push_str("# ");
    out.push_str(&document.title);
    out.push('\n');
    if !document.fields.is_empty() {
        out.push('\n');
        for item in &document.fields {
            field(&mut out, item);
        }
    }
    for item in &document.sections {
        section(&mut out, file, item);
    }
    if !document.trailing.is_empty() {
        out.push('\n');
        comments(&mut out, &document.trailing);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{Value, parse_document};

    fn format(text: &str) -> String {
        let file = SourceFile::new("t.prio", text.to_string());
        let (document, diagnostics) = parse_document(&file);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        format_document(&file, &document)
    }

    /// The content of a value, without positions or spellings.
    fn content(value: &Value) -> String {
        match &value.kind {
            ValueKind::List(items) => format!(
                "[{}]",
                items.iter().map(content).collect::<Vec<_>>().join(",")
            ),
            ValueKind::Record(fields) => format!(
                "{{{}}}",
                fields
                    .iter()
                    .map(|(key, item)| format!("{}={}", key.text, content(item)))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            ValueKind::Float(f) => format!("float:{f:?}"),
            other => format!("{other:?}"),
        }
    }

    /// Everything a document says, as text.
    pub(crate) fn meaning(text: &str) -> String {
        let file = SourceFile::new("t.prio", text.to_string());
        let (document, diagnostics) = parse_document(&file);
        assert!(diagnostics.is_empty(), "{diagnostics:?}\n{text}");
        let mut out = format!(
            "title={} comments={:?}\n",
            document.title, document.comments
        );
        let fields = |fields: &[Field], out: &mut String| {
            for field in fields {
                out.push_str(&format!(
                    "  {}={} comments={:?}\n",
                    field.key.text,
                    content(&field.value),
                    field.comments
                ));
            }
        };
        fields(&document.fields, &mut out);
        for section in &document.sections {
            out.push_str(&format!(
                "{} {} schema={:?} comments={:?}\n",
                section.kind.as_str(),
                section.name.text,
                section.schema.as_ref().map(|s| &s.text),
                section.comments
            ));
            fields(&section.fields, &mut out);
            if let Some(code) = &section.code {
                out.push_str(&format!(
                    "  code[{}] comments={:?}: {:?}\n",
                    code.lang,
                    code.comments,
                    file.slice(code.span)
                ));
            }
        }
        out.push_str(&format!("trailing={:?}\n", document.trailing));
        out
    }

    const MESSY: &str = "> Leading note.\n#   A title  \nprio:   0.0.1\nnamespace: \"example.messy\"\n\n\n\n>  About the record.\n>\n## record  r.one :Thing\nplain:    some text   \nquoted: \"needs, no quotes\"\nreally-quoted: \"true\"\nnumber: 1.50\nlist: [a,\"b\",  3 ,[x,  y], {k:1,\"odd key\":@other.ns/id}]\nref: @r.two\nempty: \"\"\nspaced: \"  padded  \"\nblock:\n````text\nline one\n```\nstill inside\n````\nbullets:\n-   db:main\n- \"with, comma\"\n- [1,2]\n## schema Thing\nname:   string\ntags: [ string ]?\n*:   any\n## script main\n> About the code.\n```lua\nlocal x   =   1   -- spacing in code is the author's\n```\n> A closing remark.\n";

    #[test]
    fn the_canonical_form() {
        assert_eq!(
            format(MESSY),
            "> Leading note.\n# A title\n\nprio: 0.0.1\nnamespace: example.messy\n\n>  About the record.\n>\n## record r.one : Thing\nplain: some text\nquoted: needs, no quotes\nreally-quoted: \"true\"\nnumber: 1.50\nlist: [a, b, 3, [x, y], {k: 1, \"odd key\": @other.ns/id}]\nref: @r.two\nempty: \"\"\nspaced: \"  padded  \"\nblock:\n````text\nline one\n```\nstill inside\n````\nbullets:\n- db:main\n- with, comma\n- [1, 2]\n\n## schema Thing\nname: string\ntags: [string]?\n*: any\n\n## script main\n> About the code.\n```lua\nlocal x   =   1   -- spacing in code is the author's\n```\n\n> A closing remark.\n"
        );
    }

    #[test]
    fn formatting_is_idempotent_and_keeps_the_meaning() {
        let once = format(MESSY);
        assert_eq!(format(&once), once);
        assert_eq!(meaning(&once), meaning(MESSY));
    }

    #[test]
    fn a_fence_grows_when_the_content_needs_it() {
        // A block whose text contains a line of three backticks was written
        // with four; one whose text contains four needs five.
        let text = "# T\n## record r\nbody:\n`````\n````\n`````\n";
        let formatted = format(text);
        assert_eq!(formatted, "# T\n\n## record r\nbody:\n`````\n````\n`````\n");
        assert_eq!(meaning(&formatted), meaning(text));
        assert_eq!(fence_for("a\n```\nb", 3), 4);
        assert_eq!(fence_for("a\n``` \nb", 3), 4);
        assert_eq!(fence_for("a ``` b", 3), 3);
        assert_eq!(fence_for("", 6), 6);
    }

    #[test]
    fn strings_are_quoted_exactly_when_they_must_be() {
        let formatted = format(
            "# T\n## record r\na: \"plain\"\nb: \"12\"\nc: \"null\"\nd: \"[x\"\ne: \"@x\"\nf: \"line\\nbreak\"\ng: \"- item\"\nh: \"> quote\"\ni: \"x: y\"\nj: [\"a,b\", \"c]\", \"k: v\", \"fine\"]\n",
        );
        assert_eq!(
            formatted,
            "# T\n\n## record r\na: plain\nb: \"12\"\nc: \"null\"\nd: \"[x\"\ne: \"@x\"\nf: \"line\\nbreak\"\ng: \"- item\"\nh: \"> quote\"\ni: x: y\nj: [\"a,b\", \"c]\", \"k: v\", fine]\n"
        );
        assert_eq!(format(&formatted), formatted);
    }

    #[test]
    fn an_empty_bullet_list_cannot_be_written_as_bullets() {
        // There is no way to write zero bullets, so an empty list is inline.
        let formatted = format("# T\n## record r\nitems: []\n");
        assert_eq!(formatted, "# T\n\n## record r\nitems: []\n");
    }
}
