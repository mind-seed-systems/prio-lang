//! `cargo xtask leak-check`: looks for private material in what Git stores.
//!
//! The check reads Git objects, not the working tree: the commits that are
//! about to be pushed (their messages and headers), every tree path and blob
//! reachable from them, and the blobs staged in the index. What is on disk
//! but not staged cannot be pushed and is not its concern; what is in history
//! is, even if a later commit removed it.
//!
//! It fails closed: a Git command that fails, or output it cannot read, is an
//! error, never "nothing found".

use std::collections::BTreeSet;
use std::io::Write;
use std::process::{Command, Stdio};

/// One thing that should not be there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Which rule matched.
    pub rule: &'static str,
    /// Where: a path, or a commit.
    pub place: String,
    pub line: usize,
    /// The matched text, shortened so that the report does not repeat a secret.
    pub excerpt: String,
}

/// Domains whose addresses are not anyone's: documentation examples and
/// GitHub's no-reply addresses.
const SAFE_DOMAINS: [&str; 5] = [
    "example.com",
    "example.org",
    "example.net",
    "users.noreply.github.com",
    "noreply.github.com",
];

/// Reserved top-level names. An address is safe only when exactly one label
/// stands before the reserved name.
const RESERVED_TLDS: [&str; 3] = ["test", "invalid", "example"];

/// Account names that stand for "some user" in examples.
const PLACEHOLDER_USERS: [&str; 5] = ["user", "you", "example", "alice", "bob"];

fn shorten(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    let shown: String = text.chars().take(12).collect();
    if text.chars().count() > 12 {
        format!("{shown}…")
    } else {
        shown
    }
}

fn is_local_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_domain_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

fn safe_address(local: &str, domain: &str) -> bool {
    let domain = domain.to_ascii_lowercase();
    if SAFE_DOMAINS.contains(&domain.as_str()) {
        return true;
    }
    if local == "git" && (domain == "github.com" || domain == "gitlab.com") {
        return true;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    labels.len() == 2 && RESERVED_TLDS.contains(&labels[1])
}

/// E-mail addresses in a line.
fn addresses(line: &[u8], out: &mut Vec<(usize, usize)>) {
    for (at, &b) in line.iter().enumerate() {
        if b != b'@' {
            continue;
        }
        let mut start = at;
        while start > 0 && is_local_char(line[start - 1]) {
            start -= 1;
        }
        let mut end = at + 1;
        while end < line.len() && is_domain_char(line[end]) {
            end += 1;
        }
        while end > at + 1 && matches!(line[end - 1], b'.' | b'-') {
            end -= 1;
        }
        if start == at || end == at + 1 {
            continue;
        }
        let local = String::from_utf8_lossy(&line[start..at]).into_owned();
        let domain = String::from_utf8_lossy(&line[at + 1..end]).into_owned();
        let Some((_, tld)) = domain.rsplit_once('.') else {
            continue;
        };
        if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
            continue;
        }
        if !safe_address(&local, &domain) {
            out.push((start, end));
        }
    }
}

/// Paths into somebody's home directory.
fn home_paths(line: &[u8], out: &mut Vec<(usize, usize)>) {
    for root in [&b"/home/"[..], &b"/Users/"[..]] {
        let mut from = 0;
        while let Some(found) = find(&line[from..], root) {
            let start = from + found;
            let name_start = start + root.len();
            let mut end = name_start;
            while end < line.len()
                && (line[end].is_ascii_alphanumeric() || matches!(line[end], b'.' | b'_' | b'-'))
            {
                end += 1;
            }
            let name = String::from_utf8_lossy(&line[name_start..end]).to_ascii_lowercase();
            if end > name_start && !PLACEHOLDER_USERS.contains(&name.as_str()) {
                out.push((start, end));
            }
            from = name_start;
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Text that has the shape of a credential.
fn credentials(line: &[u8], out: &mut Vec<(usize, usize)>) {
    let token_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for (prefix, minimum) in [
        (&b"ghp_"[..], 36),
        (&b"gho_"[..], 36),
        (&b"ghu_"[..], 36),
        (&b"ghs_"[..], 36),
        (&b"ghr_"[..], 36),
        (&b"github_pat_"[..], 22),
        (&b"AKIA"[..], 16),
        (&b"xoxb-"[..], 10),
        (&b"xoxp-"[..], 10),
    ] {
        let mut from = 0;
        while let Some(found) = find(&line[from..], prefix) {
            let start = from + found;
            let mut end = start + prefix.len();
            while end < line.len() && (token_char(line[end]) || line[end] == b'-') {
                end += 1;
            }
            if end - start - prefix.len() >= minimum {
                out.push((start, end));
            }
            from = start + prefix.len();
        }
    }
    // A PEM private key header: BEGIN, capitals and spaces, PRIVATE KEY.
    if let Some(begin) = find(line, b"-----BEGIN ") {
        let rest = &line[begin + 11..];
        if let Some(end) = find(rest, b"PRIVATE KEY-----")
            && rest[..end]
                .iter()
                .all(|b| b.is_ascii_uppercase() || *b == b' ')
        {
            out.push((begin, begin + 11 + end + 16));
        }
    }
}

/// Scans one piece of content. `strict` is false for the identity lines of a
/// commit, which hold an address by design.
pub fn scan(
    content: &[u8],
    place: &str,
    deny: &[Vec<u8>],
    strict: bool,
    findings: &mut Vec<Finding>,
) {
    for (index, line) in content.split(|b| *b == b'\n').enumerate() {
        let mut add = |rule: &'static str, spans: Vec<(usize, usize)>| {
            for (start, end) in spans {
                findings.push(Finding {
                    rule,
                    place: place.to_string(),
                    line: index + 1,
                    excerpt: shorten(&line[start..end]),
                });
            }
        };
        if strict {
            let mut spans = Vec::new();
            addresses(line, &mut spans);
            add("e-mail address", spans);
            let mut spans = Vec::new();
            home_paths(line, &mut spans);
            add("home directory path", spans);
        }
        let mut spans = Vec::new();
        credentials(line, &mut spans);
        add("credential", spans);
        if !deny.is_empty() {
            let lowered = line.to_ascii_lowercase();
            let mut spans = Vec::new();
            for literal in deny {
                if let Some(at) = find(&lowered, literal) {
                    spans.push((at, at + literal.len()));
                }
            }
            add("deny-list entry", spans);
        }
    }
}

/// Runs Git with an environment that cannot redirect it to other objects.
fn git(args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut command = Command::new("git");
    command
        .current_dir(crate::workspace_root())
        .args(args)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(variable);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if let Some(bytes) = input {
        let mut stdin = child.stdin.take().ok_or("git has no standard input")?;
        let bytes = bytes.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("git did not finish: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

/// Reads the content of objects through one `git cat-file --batch`.
fn read_objects(ids: &[String]) -> Result<Vec<(String, Vec<u8>)>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let request: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let raw = git(&["cat-file", "--batch"], Some(request.as_bytes()))?;
    let mut out = Vec::with_capacity(ids.len());
    let mut at = 0;
    for id in ids {
        let header_end = raw[at..]
            .iter()
            .position(|b| *b == b'\n')
            .ok_or("truncated output from git cat-file")?;
        let header = String::from_utf8_lossy(&raw[at..at + header_end]).into_owned();
        let mut parts = header.split(' ');
        let (object, kind, size) = (parts.next(), parts.next(), parts.next());
        if object != Some(id.as_str()) || kind == Some("missing") {
            return Err(format!("git cannot read object {id}: {header}"));
        }
        let size: usize = size
            .and_then(|size| size.parse().ok())
            .ok_or_else(|| format!("unreadable object header: {header}"))?;
        let start = at + header_end + 1;
        let end = start + size;
        if end > raw.len() {
            return Err("truncated output from git cat-file".to_string());
        }
        out.push((id.clone(), raw[start..end].to_vec()));
        at = end + 1;
    }
    Ok(out)
}

fn lines(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Scans the commits of a revision range (or all history) and the index.
pub fn check(range: &[String], deny: &[Vec<u8>]) -> Result<(Vec<Finding>, usize), String> {
    let mut findings = Vec::new();
    let range_args: Vec<&str> = range.iter().map(String::as_str).collect();

    let mut rev_list = vec!["rev-list"];
    rev_list.extend(&range_args);
    let commits = lines(&git(&rev_list, None)?);
    for (id, content) in read_objects(&commits)? {
        // Identity lines hold an address by design; everything after the
        // first blank line is the message.
        let split = find(&content, b"\n\n").unwrap_or(content.len());
        let place = format!("commit {}", &id[..12.min(id.len())]);
        scan(&content[..split], &place, deny, false, &mut findings);
        scan(
            &content[split..],
            &format!("{place} (message)"),
            deny,
            true,
            &mut findings,
        );
    }

    let mut blobs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut named = vec!["rev-list", "--objects"];
    named.extend(&range_args);
    for line in lines(&git(&named, None)?) {
        if let Some((id, path)) = line.split_once(' ')
            && !path.is_empty()
        {
            scan(
                path.as_bytes(),
                &format!("path {path}"),
                deny,
                true,
                &mut findings,
            );
            blobs.insert((id.to_string(), path.to_string()));
        }
    }
    // The index: what the next commit would contain.
    let staged = git(&["ls-files", "--stage", "-z"], None)?;
    for entry in staged.split(|b| *b == 0).filter(|entry| !entry.is_empty()) {
        let entry = String::from_utf8_lossy(entry);
        let Some((meta, path)) = entry.split_once('\t') else {
            return Err(format!("unreadable index entry: {entry}"));
        };
        let id = meta.split(' ').nth(1).ok_or("unreadable index entry")?;
        scan(
            path.as_bytes(),
            &format!("path {path}"),
            deny,
            true,
            &mut findings,
        );
        blobs.insert((id.to_string(), path.to_string()));
    }

    // Trees are listed by `rev-list --objects` too; only blobs have content
    // worth reading as text, and reading a tree as one is harmless.
    let ids: Vec<String> = blobs
        .iter()
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let kinds_request: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let kinds = lines(&git(
        &["cat-file", "--batch-check"],
        Some(kinds_request.as_bytes()),
    )?);
    if kinds.len() != ids.len() {
        return Err(
            "git cat-file --batch-check answered for a different number of objects".to_string(),
        );
    }
    let blob_ids: Vec<String> = ids
        .iter()
        .zip(&kinds)
        .filter(|(_, kind)| kind.split(' ').nth(1) == Some("blob"))
        .map(|(id, _)| id.clone())
        .collect();
    let contents = read_objects(&blob_ids)?;
    let scanned = contents.len();
    for (id, content) in contents {
        for (_, path) in blobs.iter().filter(|(blob, _)| *blob == id) {
            scan(&content, path, deny, true, &mut findings);
        }
    }
    findings.sort_by(|a, b| (&a.place, a.line, a.rule).cmp(&(&b.place, b.line, b.rule)));
    findings.dedup();
    Ok((findings, scanned + commits.len()))
}

fn load_deny(path: &str) -> Result<Vec<Vec<u8>>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the deny-list {path}: {e}"))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.to_ascii_lowercase().into_bytes())
        .collect())
}

pub fn run(args: &[String]) -> Result<u8, String> {
    let mut range: Option<Vec<String>> = None;
    let mut deny = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--all" => range = Some(vec!["--all".to_string()]),
            "--range" => {
                let value = iter.next().ok_or("--range needs a revision range")?;
                range = Some(value.split_whitespace().map(str::to_string).collect());
            }
            "--deny-file" => {
                deny.extend(load_deny(iter.next().ok_or("--deny-file needs a path")?)?)
            }
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    if let Ok(path) = std::env::var("PRIO_LEAK_DENY")
        && !path.is_empty()
    {
        deny.extend(load_deny(&path)?);
    }
    let range = match range {
        Some(range) => range,
        None => {
            // What is on HEAD and not yet on the remote main branch; all of
            // HEAD's history when there is no remote yet.
            let has_remote =
                git(&["rev-parse", "--verify", "--quiet", "origin/main"], None).is_ok();
            let has_head = git(&["rev-parse", "--verify", "--quiet", "HEAD"], None).is_ok();
            match (has_head, has_remote) {
                (true, true) => vec!["origin/main..HEAD".to_string()],
                (true, false) => vec!["HEAD".to_string()],
                // Nothing committed yet: only the index is there to read.
                (false, _) => vec!["--all".to_string()],
            }
        }
    };
    let (findings, scanned) = check(&range, &deny)?;
    if findings.is_empty() {
        println!(
            "leak-check: {} objects read ({}), {} deny-list entries: nothing found",
            scanned,
            range.join(" "),
            deny.len()
        );
        return Ok(0);
    }
    for finding in &findings {
        eprintln!(
            "{}:{}: {}: {}",
            finding.place, finding.line, finding.rule, finding.excerpt
        );
    }
    eprintln!("leak-check: {} findings", findings.len());
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(text: &str, deny: &[&str], strict: bool) -> Vec<&'static str> {
        let deny: Vec<Vec<u8>> = deny
            .iter()
            .map(|d| d.to_ascii_lowercase().into_bytes())
            .collect();
        let mut findings = Vec::new();
        scan(text.as_bytes(), "test", &deny, strict, &mut findings);
        findings.into_iter().map(|f| f.rule).collect()
    }

    // Samples are assembled at run time, so that this file does not contain
    // what it looks for.
    fn home(name: &str) -> String {
        format!("/{}/{}/project", "home", name)
    }

    fn token(prefix: &str, length: usize) -> String {
        format!("{}_{}", prefix, "a1B2".repeat(length / 4 + 1))
    }

    #[test]
    fn addresses_outside_reserved_domains_are_found() {
        assert_eq!(
            rules(&format!("mail {}@{}", "someone", "gmail.com"), &[], true),
            ["e-mail address"]
        );
        assert_eq!(
            rules(
                "mail someone@example.com and x@users.noreply.github.com",
                &[],
                true
            ),
            Vec::<&str>::new()
        );
        assert_eq!(
            rules("git@github.com:owner/repo.git", &[], true),
            Vec::<&str>::new()
        );
        assert_eq!(
            rules("uses: actions/checkout@3d3c42e5aac5ba80", &[], true),
            Vec::<&str>::new()
        );
        assert_eq!(rules("serde@1.0.228", &[], true), Vec::<&str>::new());
        assert_eq!(rules("a@b.test", &[], true), Vec::<&str>::new());
        // A reserved name does not launder a real domain placed before it.
        assert_eq!(
            rules(&format!("real@{}.test", "domain.tld"), &[], true),
            ["e-mail address"]
        );
        assert_eq!(
            rules(&format!("real@{}.example.com", "evil"), &[], true),
            ["e-mail address"]
        );
        // Identity lines of a commit are not scanned for addresses.
        assert_eq!(
            rules(
                &format!("author A <{}@{}> 1 +0000", "a", "real.org"),
                &[],
                false
            ),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn home_paths_are_found() {
        assert_eq!(rules(&home("jane"), &[], true), ["home directory path"]);
        assert_eq!(
            rules(&format!("/{}/jane/x", "Users"), &[], true),
            ["home directory path"]
        );
        assert_eq!(rules(&home("user"), &[], true), Vec::<&str>::new());
        assert_eq!(
            rules(&format!("see /{}/ for homes", "home"), &[], true),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn credentials_are_found_everywhere() {
        assert_eq!(rules(&token("ghp", 36), &[], false), ["credential"]);
        assert_eq!(rules(&token("github_pat", 40), &[], true), ["credential"]);
        assert_eq!(
            rules(&format!("{}{}", "AKIA", "ABCDEFGHIJKLMNOP"), &[], true),
            ["credential"]
        );
        assert_eq!(
            rules(
                &format!("-----BEGIN {} KEY-----", "OPENSSH PRIVATE"),
                &[],
                true
            ),
            ["credential"]
        );
        // A prefix alone is not a token.
        assert_eq!(rules("the ghp_ prefix", &[], true), Vec::<&str>::new());
        assert_eq!(
            rules("-----BEGIN CERTIFICATE-----", &[], true),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn deny_list_entries_match_without_regard_to_case() {
        assert_eq!(
            rules("the Secret-Project repo", &["secret-project"], true),
            ["deny-list entry"]
        );
        assert_eq!(
            rules("secretProjectName", &["secretproject"], true),
            ["deny-list entry"]
        );
        assert_eq!(
            rules("nothing here", &["secret-project"], true),
            Vec::<&str>::new()
        );
        assert_eq!(
            rules("author secret-project <x>", &["secret-project"], false),
            ["deny-list entry"]
        );
    }

    #[test]
    fn findings_do_not_repeat_the_secret() {
        let mut findings = Vec::new();
        scan(token("ghp", 36).as_bytes(), "f", &[], true, &mut findings);
        assert!(findings[0].excerpt.chars().count() <= 13);
    }
}
