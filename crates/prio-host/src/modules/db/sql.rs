//! What the host needs to know about SQL before sending it.
//!
//! The host does not parse SQL. It answers two questions. Does a statement
//! open or end a transaction block? That is decided by the first words of the
//! statement, and PostgreSQL's grammar leaves no other way to write it. And
//! where do the statements of a text of several begin and end? That needs
//! PostgreSQL's rules for quotes and comments only.

/// The length of a block comment after its `/*`, up to and with the `*/`
/// that closes it: block comments nest. `None` when it never ends.
fn block_comment(tail: &[u8]) -> Option<usize> {
    let mut depth = 1;
    let mut at = 0;
    while depth > 0 {
        match tail.get(at..at + 2) {
            Some(b"/*") => {
                depth += 1;
                at += 2;
            }
            Some(b"*/") => {
                depth -= 1;
                at += 2;
            }
            Some(_) => at += 1,
            None => return None,
        }
    }
    Some(at)
}

/// Skips what PostgreSQL skips between the words of a statement: white
/// space and comments, and before a statement also the empty statements a
/// semicolon ends. A comment that never ends swallows the rest.
fn skip_blank(mut rest: &[u8], semicolons: bool) -> &[u8] {
    loop {
        match rest {
            [b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c, tail @ ..] => rest = tail,
            [b';', tail @ ..] if semicolons => rest = tail,
            [b'-', b'-', tail @ ..] => {
                let end = tail
                    .iter()
                    .position(|byte| matches!(byte, b'\n' | b'\r'))
                    .unwrap_or(tail.len());
                rest = &tail[end..];
            }
            [b'/', b'*', tail @ ..] => match block_comment(tail) {
                Some(length) => rest = &tail[length..],
                None => return &[],
            },
            _ => return rest,
        }
    }
}

fn starts_word(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

/// A name or key word goes on with letters, digits and `$`.
fn continues_word(byte: u8) -> bool {
    starts_word(byte) || byte.is_ascii_digit() || byte == b'$'
}

/// A key word or identifier at the start of the text, and what follows it.
fn word(rest: &[u8]) -> (Option<&[u8]>, &[u8]) {
    match rest.first() {
        Some(first) if starts_word(*first) => {
            let length = rest
                .iter()
                .take_while(|byte| continues_word(**byte))
                .count();
            (Some(&rest[..length]), &rest[length..])
        }
        _ => (None, rest),
    }
}

/// The end of a string or quoted name whose opening `quote` is at `at`. A
/// doubled quote stands for itself; with `backslashes`, as in `E'…'`, a
/// backslash takes the character after it as it is. The end of the text
/// when the string never ends.
fn quoted_end(bytes: &[u8], at: usize, quote: u8, backslashes: bool) -> usize {
    let mut at = at + 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if backslashes => at += 2,
            byte if byte == quote => {
                if bytes.get(at + 1) == Some(&quote) {
                    at += 2;
                } else {
                    return at + 1;
                }
            }
            _ => at += 1,
        }
    }
    bytes.len()
}

/// The end of a dollar-quoted string whose `$tag$` begins at `at`, or `None`
/// when no such quote begins there: `$1` is a parameter.
fn dollar_quoted_end(bytes: &[u8], at: usize) -> Option<usize> {
    let rest = &bytes[at + 1..];
    let tag = match rest.first() {
        Some(first) if starts_word(*first) => rest
            .iter()
            .take_while(|byte| starts_word(**byte) || byte.is_ascii_digit())
            .count(),
        _ => 0,
    };
    if rest.get(tag) != Some(&b'$') {
        return None;
    }
    let delimiter = &bytes[at..at + tag + 2];
    let body = at + delimiter.len();
    let end = bytes[body..]
        .windows(delimiter.len())
        .position(|window| window == delimiter)
        .map_or(bytes.len(), |offset| body + offset + delimiter.len());
    Some(end)
}

/// Whether the first words of a statement create a function or a
/// procedure, whose body in standard SQL is `BEGIN ATOMIC … END`.
fn defines_routine(words: &[Vec<u8>]) -> bool {
    let routine = |word: Option<&Vec<u8>>| {
        word.is_some_and(|word| word.as_slice() == b"function" || word.as_slice() == b"procedure")
    };
    match words {
        [create, rest @ ..] if create.as_slice() == b"create" => {
            routine(rest.first())
                || (rest.first().is_some_and(|word| word.as_slice() == b"or")
                    && rest
                        .get(1)
                        .is_some_and(|word| word.as_slice() == b"replace")
                    && routine(rest.get(2)))
        }
        _ => false,
    }
}

/// The statements of a text that may hold several, split where PostgreSQL
/// splits them: at every semicolon that is not in a string, a quoted name,
/// a dollar-quoted string, a comment, parentheses, or the `BEGIN ATOMIC … END`
/// body of a function (recognised as `psql` recognises it). Strings are read
/// as with `standard_conforming_strings` on: a backslash escapes only in an
/// `E'…'` string. A string or comment that never ends runs to the end.
pub fn statements(sql: &str) -> Vec<&str> {
    let bytes = sql.as_bytes();
    let mut statements = Vec::new();
    let (mut start, mut at) = (0, 0);
    let mut parentheses = 0usize;
    // The first words of the statement, and how deep the text is in the body
    // of a routine (CASE … END nests in it).
    let mut first_words: Vec<Vec<u8>> = Vec::new();
    let mut body = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b'-' if bytes.get(at + 1) == Some(&b'-') => {
                at = bytes[at..]
                    .iter()
                    .position(|byte| matches!(byte, b'\n' | b'\r'))
                    .map_or(bytes.len(), |end| at + end);
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                at = block_comment(&bytes[at + 2..]).map_or(bytes.len(), |length| at + 2 + length);
            }
            b'\'' => at = quoted_end(bytes, at, b'\'', false),
            b'"' => at = quoted_end(bytes, at, b'"', false),
            b'$' => at = dollar_quoted_end(bytes, at).unwrap_or(at + 1),
            b'(' => {
                parentheses += 1;
                at += 1;
            }
            b')' => {
                parentheses = parentheses.saturating_sub(1);
                at += 1;
            }
            b';' if parentheses == 0 && body == 0 => {
                statements.push(&sql[start..at]);
                at += 1;
                start = at;
                first_words.clear();
            }
            byte if starts_word(byte) => {
                let length = bytes[at..]
                    .iter()
                    .take_while(|byte| continues_word(**byte))
                    .count();
                let word = &bytes[at..at + length];
                let after = at + length;
                // Strings with a prefix: `E'…'` takes backslash escapes,
                // `U&'…'` and `U&"…"` do not.
                if word.eq_ignore_ascii_case(b"e") && bytes.get(after) == Some(&b'\'') {
                    at = quoted_end(bytes, after, b'\'', true);
                    continue;
                }
                if word.eq_ignore_ascii_case(b"u")
                    && bytes.get(after) == Some(&b'&')
                    && let Some(&quote @ (b'\'' | b'"')) = bytes.get(after + 1)
                {
                    at = quoted_end(bytes, after + 1, quote, false);
                    continue;
                }
                if first_words.len() < 4 {
                    first_words.push(word.to_ascii_lowercase());
                }
                if parentheses == 0 && defines_routine(&first_words) {
                    // CASE … END counts only inside the body.
                    let opens = word.eq_ignore_ascii_case(b"begin")
                        || (word.eq_ignore_ascii_case(b"case") && body > 0);
                    if opens {
                        body += 1;
                    } else if word.eq_ignore_ascii_case(b"end") && body > 0 {
                        body -= 1;
                    }
                }
                at = after;
            }
            _ => at += 1,
        }
    }
    if start < bytes.len() {
        statements.push(&sql[start..]);
    }
    statements
}

/// The first statement of a text of several that opens or ends a
/// transaction block, as [`transaction_control`] names it.
pub fn transaction_control_in(sql: &str) -> Option<&'static str> {
    statements(sql).into_iter().find_map(transaction_control)
}

/// The key word a statement begins with, when the statement opens or ends a
/// transaction block: `BEGIN`, `START TRANSACTION`, `COMMIT`, `END`,
/// `ROLLBACK` and `ABORT`; and `PREPARE TRANSACTION`, which hands the
/// session's transaction over to two-phase commit and leaves the session
/// without one, as a rollback would.
///
/// `ROLLBACK TO SAVEPOINT` is not one of them: the transaction stays open.
/// Neither are `COMMIT PREPARED` and `ROLLBACK PREPARED`, which finish a
/// transaction prepared earlier and leave the session's own alone, nor
/// `SAVEPOINT` and `RELEASE`, nor `PREPARE name AS …`, which defines a
/// prepared statement.
pub fn transaction_control(sql: &str) -> Option<&'static str> {
    let is = |word: &[u8], keyword: &str| word.eq_ignore_ascii_case(keyword.as_bytes());
    let (first, rest) = word(skip_blank(sql.as_bytes(), true));
    let first = first?;
    if is(first, "PREPARE") {
        let (next, rest) = word(skip_blank(rest, false));
        if !next.is_some_and(|word| is(word, "TRANSACTION")) {
            return None;
        }
        // `PREPARE transaction AS …` and `PREPARE transaction (…) AS …` define
        // a prepared statement that happens to have that name.
        let after = skip_blank(rest, false);
        let defines_statement =
            word(after).0.is_some_and(|word| is(word, "AS")) || after.first() == Some(&b'(');
        return (!defines_statement).then_some("PREPARE TRANSACTION");
    }
    let keyword = ["BEGIN", "START", "COMMIT", "END", "ROLLBACK", "ABORT"]
        .into_iter()
        .find(|keyword| is(first, keyword))?;
    if matches!(keyword, "COMMIT" | "ROLLBACK") {
        let (mut next, rest) = word(skip_blank(rest, false));
        if next.is_some_and(|word| is(word, "WORK") || is(word, "TRANSACTION")) {
            next = word(skip_blank(rest, false)).0;
        }
        match next {
            Some(word) if is(word, "PREPARED") => return None,
            Some(word) if keyword == "ROLLBACK" && is(word, "TO") => return None,
            _ => {}
        }
    }
    Some(keyword)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_that_open_or_end_a_transaction_are_recognised() {
        for (sql, keyword) in [
            ("BEGIN", "BEGIN"),
            ("begin", "BEGIN"),
            ("  BeGiN ISOLATION LEVEL SERIALIZABLE", "BEGIN"),
            ("begin;", "BEGIN"),
            ("start transaction read only", "START"),
            ("commit", "COMMIT"),
            ("COMMIT WORK", "COMMIT"),
            ("commit transaction and chain", "COMMIT"),
            ("commit and no chain", "COMMIT"),
            ("end", "END"),
            ("END TRANSACTION", "END"),
            ("rollback", "ROLLBACK"),
            ("rollback work", "ROLLBACK"),
            ("ROLLBACK AND CHAIN", "ROLLBACK"),
            ("abort", "ABORT"),
            // What PostgreSQL skips in front of a statement does not hide it.
            ("\n\t begin", "BEGIN"),
            ("\x0b\x0cbegin", "BEGIN"),
            ("-- a comment\nbegin", "BEGIN"),
            ("-- a comment\rbegin", "BEGIN"),
            ("/* a comment */ begin", "BEGIN"),
            ("/* a /* nested */ comment */begin", "BEGIN"),
            ("/**/begin", "BEGIN"),
            ("/*/ */begin", "BEGIN"),
            ("; begin", "BEGIN"),
            (";;-- x\n;/* y */;commit", "COMMIT"),
            ("begin--x", "BEGIN"),
            ("begin/**/transaction", "BEGIN"),
            ("rollback/* to */", "ROLLBACK"),
            ("rollback -- to savepoint a", "ROLLBACK"),
            ("rollback;to", "ROLLBACK"),
            ("commit 'prepared'", "COMMIT"),
            // The session's transaction is handed over and gone.
            ("prepare transaction 'id'", "PREPARE TRANSACTION"),
            ("PREPARE TRANSACTION E'id'", "PREPARE TRANSACTION"),
            ("prepare /* x */ transaction $$id$$", "PREPARE TRANSACTION"),
            ("prepare\ntransaction", "PREPARE TRANSACTION"),
        ] {
            assert_eq!(transaction_control(sql), Some(keyword), "{sql:?}");
        }
    }

    #[test]
    fn other_statements_are_not() {
        for sql in [
            "",
            "   ",
            ";",
            "select 1",
            "select 'begin'",
            "insert into log (line) values ('commit')",
            "savepoint a",
            "release savepoint a",
            "rollback to savepoint a",
            "ROLLBACK TO a",
            "rollback work to a",
            "rollback transaction to savepoint a",
            "rollback /* back */ to a",
            "commit prepared 'id'",
            "ROLLBACK PREPARED 'id'",
            // Prepared statements, even one named `transaction`.
            "prepare next_item as select 1",
            "prepare transaction as select 1",
            "PREPARE transaction (integer) AS select $1",
            "prepare transactions as select 1",
            "set transaction isolation level serializable",
            "do $$ begin perform 1; end $$",
            "create function f() returns int begin atomic select 1; end",
            // A word that only starts like a key word is another word.
            "beginning",
            "begin_work()",
            "commits",
            "end$",
            "\"begin\"",
            "(begin)",
            // A comment that never ends leaves nothing to run.
            "/* begin",
            "/* /* */ begin",
            "-- begin",
            // The text of a later statement is the server's to refuse.
            "select 1; begin",
        ] {
            assert_eq!(transaction_control(sql), None, "{sql:?}");
        }
    }

    fn split(sql: &str) -> Vec<&str> {
        statements(sql)
            .into_iter()
            .map(str::trim)
            .filter(|statement| !statement.is_empty())
            .collect()
    }

    #[test]
    fn a_text_is_split_where_postgresql_splits_it() {
        assert_eq!(split("select 1; select 2"), ["select 1", "select 2"]);
        assert_eq!(split(";;select 1;;"), ["select 1"]);
        assert_eq!(split("select 1"), ["select 1"]);
        // Semicolons that end nothing: in strings, names, dollar quotes,
        // comments and parentheses.
        for (sql, first) in [
            ("select 'a;b'; select 2", "select 'a;b'"),
            ("select 'it''s;'; select 2", "select 'it''s;'"),
            (
                "select \"a;\"\"b\" from t; select 2",
                "select \"a;\"\"b\" from t",
            ),
            ("select $$a;b$$; select 2", "select $$a;b$$"),
            (
                "select $x$ $$; $y$ ; $x$; select 2",
                "select $x$ $$; $y$ ; $x$",
            ),
            ("select E'\\';'; select 2", "select E'\\';'"),
            ("select e'\\\\'; select 2", "select e'\\\\'"),
            ("select U&'a;\\0062'; select 2", "select U&'a;\\0062'"),
            (
                "select U&\"a;b\" from t; select 2",
                "select U&\"a;b\" from t",
            ),
            ("select 1 -- a; b\n; select 2", "select 1 -- a; b"),
            (
                "select /* a; /* b; */ c; */ 1; select 2",
                "select /* a; /* b; */ c; */ 1",
            ),
            (
                "create rule r as on insert to t do instead (insert into a values (1); insert into b values (2)); select 2",
                "create rule r as on insert to t do instead (insert into a values (1); insert into b values (2))",
            ),
        ] {
            assert_eq!(split(sql), [first, "select 2"], "{sql:?}");
        }
        // A backslash is a character like others in a standard string, `$1`
        // is a parameter and `$` may be part of a name: none of them quotes.
        assert_eq!(split("select '\\'; select 2"), ["select '\\'", "select 2"]);
        assert_eq!(split("select $1; select 2"), ["select $1", "select 2"]);
        assert_eq!(
            split("select a$b$c; select $d$"),
            ["select a$b$c", "select $d$"]
        );
        // The body of a function in standard SQL holds statements of its own.
        assert_eq!(
            split(
                "create function f() returns int language sql begin atomic select case when true then 1 end; select 2; end; select 3"
            ),
            [
                "create function f() returns int language sql begin atomic select case when true then 1 end; select 2; end",
                "select 3"
            ]
        );
        assert_eq!(
            split(
                "CREATE OR REPLACE PROCEDURE p() BEGIN ATOMIC insert into t values (1); END; commit"
            ),
            [
                "CREATE OR REPLACE PROCEDURE p() BEGIN ATOMIC insert into t values (1); END",
                "commit"
            ]
        );
        // Elsewhere BEGIN and END are words like others.
        assert_eq!(split("begin; select 1; end"), ["begin", "select 1", "end"]);
        assert_eq!(
            split("create table t (\"begin\" int); select 2"),
            ["create table t (\"begin\" int)", "select 2"]
        );
        // What never ends runs to the end.
        for sql in [
            "select 'a; b",
            "select $$a; b",
            "select /* a; b",
            "select \"a; b",
        ] {
            assert_eq!(split(sql), [sql], "{sql:?}");
        }
    }

    #[test]
    fn transaction_control_is_found_in_any_statement_of_a_text() {
        for (sql, keyword) in [
            ("commit", "COMMIT"),
            ("create table a (id int); commit", "COMMIT"),
            (
                "create table a (id int); commit; create table b (id int)",
                "COMMIT",
            ),
            ("select 1;\n-- a comment\ncommit;", "COMMIT"),
            ("select 1; /* a comment */ end", "END"),
            ("select 1; rollback and chain; select 2", "ROLLBACK"),
            ("select 1; commit and chain", "COMMIT"),
            ("select 'x'; prepare transaction 'p'", "PREPARE TRANSACTION"),
            ("select 1; begin isolation level serializable", "BEGIN"),
            ("select 1;start transaction", "START"),
            ("select $$;$$; abort", "ABORT"),
        ] {
            assert_eq!(transaction_control_in(sql), Some(keyword), "{sql:?}");
        }
        for sql in [
            "create table a (id int); insert into a values (1)",
            "insert into t values ('commit; rollback')",
            "create function f() returns int language plpgsql as $$ begin return 1; end $$",
            "create procedure p() language plpgsql as $body$ begin commit; end $body$",
            "create function g() returns int language sql begin atomic select 1; end",
            "select 1 as \"commit\"",
            "-- commit\nselect 1",
            "/* rollback; */ select 1",
            "savepoint a; rollback to savepoint a; release a",
            "select E'\\'; commit; '",
            "commit prepared 'p'",
        ] {
            assert_eq!(transaction_control_in(sql), None, "{sql:?}");
        }
    }
}
