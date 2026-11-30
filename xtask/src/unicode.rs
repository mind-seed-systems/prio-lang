//! `cargo xtask unicode`: the table of characters that are not shown as
//! themselves, derived from the Unicode Character Database.
//!
//! Text that comes from a document, a file name or a program is shown to
//! people with every character that could mislead written as an escape. Which
//! characters those are is not a list anyone picked: it follows from two
//! properties the Unicode standard defines, and this command computes it.
//!
//! A character is **shown as itself** when both hold:
//!
//! - its General_Category is a letter, a mark, a number, punctuation, a
//!   symbol or a space separator, and
//! - it is not a Default_Ignorable_Code_Point.
//!
//! Everything else is in the table: controls, format characters, surrogates,
//! private-use and unassigned code points, the line and paragraph separators,
//! and every character that is invisible by default. The rule is an
//! allow-list, so a code point the database does not describe is in the table
//! as well.

use std::path::{Path, PathBuf};

/// General categories whose characters draw something, or are a space.
const SHOWN: &[&str] = &[
    "Lu", "Ll", "Lt", "Lm", "Lo", "Mn", "Mc", "Me", "Nd", "Nl", "No", "Pc", "Pd", "Ps", "Pe", "Pi",
    "Pf", "Po", "Sm", "Sc", "Sk", "So", "Zs",
];

/// The other general categories. A value outside both lists is an error: a
/// category this tool does not know is a decision, not a default.
const NOT_SHOWN: &[&str] = &["Cc", "Cf", "Cs", "Co", "Cn", "Zl", "Zp"];

const IGNORABLE: &str = "Default_Ignorable_Code_Point";
const LAST: u32 = 0x10_FFFF;

/// Where the generated table lives, relative to the workspace root.
const TABLE: &str = "crates/prio-lang/src/unicode_tables.rs";

type Range = (u32, u32);

/// One data line: a code point or a range, and the fields after it.
fn parse_line(line: &str) -> Result<Option<(Range, Vec<&str>)>, String> {
    let data = line.split('#').next().unwrap_or("").trim();
    if data.is_empty() {
        return Ok(None);
    }
    let mut fields = data.split(';').map(str::trim);
    let points = fields.next().unwrap_or("");
    let hex = |text: &str| {
        u32::from_str_radix(text, 16)
            .ok()
            .filter(|value| *value <= LAST)
            .ok_or_else(|| format!("not a code point: '{text}' in '{line}'"))
    };
    let range = match points.split_once("..") {
        Some((first, last)) => (hex(first)?, hex(last)?),
        None => {
            let point = hex(points)?;
            (point, point)
        }
    };
    if range.0 > range.1 {
        return Err(format!("a range that runs backwards in '{line}'"));
    }
    let rest: Vec<&str> = fields.collect();
    if rest.is_empty() {
        return Err(format!("no property in '{line}'"));
    }
    Ok(Some((range, rest)))
}

/// The version a data file says it is, from its first line:
/// `# DerivedGeneralCategory-17.0.0.txt`.
fn version_of(text: &str, name: &str) -> Result<String, String> {
    let first = text.lines().next().unwrap_or("");
    first
        .strip_prefix("# ")
        .and_then(|rest| rest.strip_prefix(name))
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_suffix(".txt"))
        .filter(|version| {
            !version.is_empty() && version.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
        .map(str::to_string)
        .ok_or_else(|| format!("{name}.txt does not start with its name and version: '{first}'"))
}

/// Sorts ranges and joins those that overlap or touch.
fn merge(mut ranges: Vec<Range>) -> Vec<Range> {
    ranges.sort_unstable();
    let mut out: Vec<Range> = Vec::with_capacity(ranges.len());
    for (first, last) in ranges {
        match out.last_mut() {
            Some(previous) if first <= previous.1.saturating_add(1) => {
                previous.1 = previous.1.max(last);
            }
            _ => out.push((first, last)),
        }
    }
    out
}

/// Every code point that is in none of the given (merged) ranges.
fn complement(ranges: &[Range]) -> Vec<Range> {
    let mut out = Vec::new();
    let mut next = 0u32;
    for &(first, last) in ranges {
        if first > next {
            out.push((next, first - 1));
        }
        next = last + 1;
    }
    if next <= LAST {
        out.push((next, LAST));
    }
    out
}

/// The table, from the text of the two data files.
fn derive(categories: &str, properties: &str) -> Result<(String, Vec<Range>), String> {
    let version = version_of(categories, "DerivedGeneralCategory")?;
    let other = version_of(properties, "DerivedCoreProperties")?;
    if version != other {
        return Err(format!(
            "the data files are of different versions: {version} and {other}"
        ));
    }

    let mut shown = Vec::new();
    let mut described: u64 = 0;
    let mut all = Vec::new();
    for line in categories.lines() {
        let Some((range, fields)) = parse_line(line)? else {
            continue;
        };
        let category = fields[0];
        if SHOWN.contains(&category) {
            shown.push(range);
        } else if !NOT_SHOWN.contains(&category) {
            return Err(format!("unknown general category '{category}' in '{line}'"));
        }
        described += u64::from(range.1 - range.0) + 1;
        all.push(range);
    }
    // The file gives every code point exactly one category. Anything else
    // means it is damaged or cut short, and a table made from it would be
    // wrong without looking wrong.
    if described != u64::from(LAST) + 1 || merge(all) != [(0, LAST)] {
        return Err(format!(
            "DerivedGeneralCategory.txt describes {described} code points, not each of {} once",
            u64::from(LAST) + 1
        ));
    }

    let mut ignorable = Vec::new();
    for line in properties.lines() {
        let Some((range, fields)) = parse_line(line)? else {
            continue;
        };
        if fields[0] == IGNORABLE {
            ignorable.push(range);
        }
    }
    if ignorable.is_empty() {
        return Err(format!("DerivedCoreProperties.txt lists no {IGNORABLE}"));
    }

    let mut table = complement(&merge(shown));
    table.extend(ignorable);
    Ok((version, merge(table)))
}

fn render(version: &str, table: &[Range]) -> String {
    let mut text = format!(
        "\
//! Generated by `cargo xtask unicode` from the Unicode Character Database,
//! version {version}. Do not edit by hand.
//!
//! Derived from `extracted/DerivedGeneralCategory.txt` and
//! `DerivedCoreProperties.txt`, © Unicode, Inc., used under the Unicode
//! License V3 (see `NOTICE.md`).

/// The version of the Unicode Character Database the table was made from.
pub const UNICODE_VERSION: &str = \"{version}\";

/// Code points that are not shown as themselves, as inclusive ranges in
/// ascending order: every code point whose General_Category is not a letter,
/// a mark, a number, punctuation, a symbol or a space separator, and every
/// Default_Ignorable_Code_Point.
pub const NOT_SHOWN: &[(u32, u32)] = &[
"
    );
    for (first, last) in table {
        text.push_str(&format!("    (0x{first:04x}, 0x{last:04x}),\n"));
    }
    text.push_str("];\n");
    text
}

fn read(directory: &Path, name: &str) -> Result<String, String> {
    let path = directory.join(name);
    std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

pub fn run(args: &[String]) -> Result<u8, String> {
    let mut check = false;
    let mut directory: Option<PathBuf> = std::env::var_os("PRIO_UCD_DIR").map(PathBuf::from);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--ucd" => {
                directory = Some(PathBuf::from(args.next().ok_or("--ucd needs a directory")?));
            }
            _ => return Err("usage: cargo xtask unicode [--check] [--ucd <directory>]".to_string()),
        }
    }
    let directory = directory.ok_or(
        "no Unicode Character Database: pass --ucd <directory> or set PRIO_UCD_DIR \
         (the development shell sets it)",
    )?;
    let (version, table) = derive(
        &read(&directory, "extracted/DerivedGeneralCategory.txt")?,
        &read(&directory, "DerivedCoreProperties.txt")?,
    )?;
    let text = render(&version, &table);
    let path = crate::workspace_root().join(TABLE);
    if check {
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if current != text {
            eprintln!("{TABLE} is not what Unicode {version} gives; run `cargo xtask unicode`");
            return Ok(1);
        }
        println!(
            "{TABLE} is current (Unicode {version}, {} ranges)",
            table.len()
        );
        return Ok(0);
    }
    std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    println!(
        "wrote {} (Unicode {version}, {} ranges)",
        path.display(),
        table.len()
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_lines_are_read_and_comments_are_not() {
        assert_eq!(parse_line("# a comment"), Ok(None));
        assert_eq!(parse_line("   "), Ok(None));
        assert_eq!(
            parse_line("0378..0379    ; Cn #   [2] <reserved-0378>..<reserved-0379>"),
            Ok(Some(((0x378, 0x379), vec!["Cn"])))
        );
        assert_eq!(
            parse_line("00AD          ; Default_Ignorable_Code_Point # Cf       SOFT HYPHEN"),
            Ok(Some(((0xAD, 0xAD), vec!["Default_Ignorable_Code_Point"])))
        );
        assert_eq!(
            parse_line("094D          ; InCB; Linker # Mn       DEVANAGARI SIGN VIRAMA"),
            Ok(Some(((0x94D, 0x94D), vec!["InCB", "Linker"])))
        );
        assert!(parse_line("zz ; Cn").is_err());
        assert!(parse_line("110000 ; Cn").is_err());
        assert!(parse_line("0041").is_err());
        assert!(parse_line("0042..0041 ; Lu").is_err());
    }

    #[test]
    fn ranges_merge_and_complement() {
        assert_eq!(
            merge(vec![(10, 12), (0, 3), (4, 5), (11, 20), (30, 30)]),
            [(0, 5), (10, 20), (30, 30)]
        );
        assert_eq!(complement(&[]), [(0, LAST)]);
        assert_eq!(complement(&[(0, LAST)]), []);
        assert_eq!(complement(&[(5, 9), (20, LAST)]), [(0, 4), (10, 19)]);
        assert_eq!(complement(&[(0, 4)]), [(5, LAST)]);
    }

    /// A database in miniature: one letter range, a control range, a format
    /// character, one mark that is invisible by default, and the rest
    /// unassigned.
    fn categories() -> String {
        "# DerivedGeneralCategory-99.0.0.txt\n\
         0000..001F ; Cc # controls\n\
         0020       ; Zs # SPACE\n\
         0021..00AC ; Lo\n\
         00AD       ; Cf # SOFT HYPHEN\n\
         00AE..02FF ; Lo\n\
         0300..036F ; Mn\n\
         0370..10FFFF ; Cn\n"
            .to_string()
    }

    const PROPERTIES: &str = "# DerivedCoreProperties-99.0.0.txt\n\
         0041..005A ; Alphabetic\n\
         00AD       ; Default_Ignorable_Code_Point # Cf\n\
         034F       ; Default_Ignorable_Code_Point # Mn\n";

    #[test]
    fn the_table_is_what_the_two_properties_give() {
        let (version, table) = derive(&categories(), PROPERTIES).unwrap();
        assert_eq!(version, "99.0.0");
        // Controls; the format character; the invisible mark, although marks
        // are otherwise shown; everything unassigned.
        assert_eq!(
            table,
            [(0x0, 0x1F), (0xAD, 0xAD), (0x34F, 0x34F), (0x370, LAST)]
        );
        let text = render(&version, &table);
        assert!(text.contains("pub const UNICODE_VERSION: &str = \"99.0.0\";"));
        assert!(text.contains("    (0x0000, 0x001f),\n    (0x00ad, 0x00ad),\n"));
        assert!(text.ends_with("    (0x0370, 0x10ffff),\n];\n"));
    }

    #[test]
    fn damaged_data_is_refused() {
        // A category nobody decided about.
        let unknown = categories().replace("; Cf", "; Xx");
        assert!(
            derive(&unknown, PROPERTIES)
                .unwrap_err()
                .contains("unknown general category")
        );
        // A file cut short: code points without a category.
        let short = categories().replace("0370..10FFFF ; Cn\n", "");
        assert!(
            derive(&short, PROPERTIES)
                .unwrap_err()
                .contains("describes")
        );
        // A code point with two categories.
        let twice = format!("{}0041 ; Lu\n", categories());
        assert!(
            derive(&twice, PROPERTIES)
                .unwrap_err()
                .contains("describes")
        );
        // Files of two versions.
        let other = PROPERTIES.replace("99.0.0", "98.0.0");
        assert!(
            derive(&categories(), &other)
                .unwrap_err()
                .contains("different versions")
        );
        // A properties file without the property.
        let none = "# DerivedCoreProperties-99.0.0.txt\n0041 ; Alphabetic\n";
        assert!(
            derive(&categories(), none)
                .unwrap_err()
                .contains("lists no")
        );
        // A file that does not say what it is.
        assert!(derive("0000..10FFFF ; Cn\n", PROPERTIES).is_err());
    }
}
