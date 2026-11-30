//! Git, driven as a child process.
//!
//! Every Git command of `cargo xtask agent` goes through [`Git`]: it runs in
//! a directory the caller names, with an environment that cannot point it at
//! another repository, and with its output captured. A command that fails is
//! an error carrying Git's own words; nothing is concluded from a failure.
//!
//! Lists are read in their NUL-terminated forms (`-z`), which need Git 2.36
//! or newer, so that a path is never mistaken for a separator.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Variables that would make Git act on something other than the repository
/// of the directory it runs in.
const REDIRECTIONS: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_COMMON_DIR",
];

/// How Git is run. Clones share the settings.
#[derive(Debug, Clone, Default)]
pub struct Git {
    /// Variables added to Git's environment. Empty outside the tests, which
    /// pin an identity and switch the machine's configuration off.
    environment: Vec<(String, String)>,
}

/// A Git command that ran to its end.
#[derive(Debug)]
pub struct Finished {
    /// The exit status; `None` when a signal ended the process.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Finished {
    /// What the command said, for a person: its errors, or failing that its
    /// output.
    pub fn said(&self) -> String {
        if self.stderr.is_empty() {
            shown_lines(String::from_utf8_lossy(&self.stdout).trim())
        } else {
            shown_lines(&self.stderr)
        }
    }
}

/// One entry of `git worktree list`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    /// The commit `HEAD` names. A bare repository has none.
    pub head: Option<String>,
    /// The branch `HEAD` is on, as a full reference name. A detached `HEAD`
    /// is on none.
    pub branch: Option<String>,
    pub bare: bool,
    /// Why the worktree is locked, when it is.
    pub locked: Option<String>,
    /// Why Git would prune the worktree, when it would.
    pub prunable: Option<String>,
}

/// One entry of `git status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The two status letters: `??` for an untracked path, `!!` for an
    /// ignored one, otherwise the state of the index and of the work tree.
    pub code: String,
    pub path: String,
}

impl Change {
    pub fn is_ignored(&self) -> bool {
        self.code == "!!"
    }

    /// The entry in words, for a list of what a work tree holds.
    pub fn describe(&self) -> String {
        let kind = match self.code.as_str() {
            "??" => "untracked",
            "!!" => "ignored",
            _ => "changed",
        };
        format!("{kind:<10} {}", shown(&self.path))
    }
}

/// Text that comes from outside this program, as it can be printed on one
/// line: a path, a branch name, a label, what a commit or a remote says.
///
/// It is printed as it is when every character in it is shown as itself.
/// Otherwise it is printed in quotes with each character that is not —
/// controls, line breaks, characters that reorder or hide text — written as
/// an escape, so that such text can neither drive a terminal nor pass for a
/// line of this program's own. Which characters those are is the standard
/// library's knowledge of Unicode, not a list kept here.
pub fn shown(text: &str) -> String {
    let quoted = format!("{text:?}");
    // Nothing was escaped when only the two quotes were added.
    if quoted.len() == text.len() + 2 {
        text.to_string()
    } else {
        quoted
    }
}

/// [`shown`] for text of several lines, which stay lines.
pub fn shown_lines(text: &str) -> String {
    text.lines().map(shown).collect::<Vec<String>>().join("\n")
}

/// [`shown`] for a path.
pub fn shown_path(path: &Path) -> String {
    shown(&path.display().to_string())
}

/// Whether text is a full object name as Git and the forge print one.
pub fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The start of an object name, enough to recognise it.
pub fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn failure(args: &[&str], finished: &Finished) -> String {
    let status = match finished.code {
        Some(code) => format!("exit status {code}"),
        None => "ended by a signal".to_string(),
    };
    let command = shown(&args.join(" "));
    let said = finished.said();
    if said.is_empty() {
        format!("git {command} failed ({status})")
    } else {
        format!("git {command} failed ({status}): {said}")
    }
}

/// Reads `git worktree list --porcelain -z`: attributes end with NUL, and an
/// empty one ends an entry.
pub fn parse_worktrees(text: &str) -> Result<Vec<Worktree>, String> {
    let mut entries = Vec::new();
    let mut current: Option<Worktree> = None;
    for field in text.split('\0') {
        if field.is_empty() {
            entries.extend(current.take());
            continue;
        }
        let (key, value) = field.split_once(' ').unwrap_or((field, ""));
        match (key, current.as_mut()) {
            ("worktree", None) => {
                current = Some(Worktree {
                    path: PathBuf::from(value),
                    ..Worktree::default()
                });
            }
            ("worktree", Some(_)) => {
                return Err("unreadable worktree list: an entry does not end".to_string());
            }
            (_, None) => {
                return Err(format!(
                    "unreadable worktree list: '{key}' outside an entry"
                ));
            }
            ("HEAD", Some(entry)) => entry.head = Some(value.to_string()),
            ("branch", Some(entry)) => entry.branch = Some(value.to_string()),
            ("bare", Some(entry)) => entry.bare = true,
            ("locked", Some(entry)) => entry.locked = Some(value.to_string()),
            ("prunable", Some(entry)) => entry.prunable = Some(value.to_string()),
            // `detached`, and whatever a newer Git adds: nothing here depends
            // on it.
            (_, Some(_)) => {}
        }
    }
    entries.extend(current);
    Ok(entries)
}

/// Reads `git status --porcelain=v1 -z`: two letters, a space and a path,
/// ended by NUL. A rename or a copy is followed by the path it came from.
pub fn parse_status(text: &str) -> Result<Vec<Change>, String> {
    let mut changes = Vec::new();
    let mut fields = text.split('\0');
    while let Some(field) = fields.next() {
        if field.is_empty() {
            continue;
        }
        let (Some(code), Some(" "), Some(path)) = (field.get(..2), field.get(2..3), field.get(3..))
        else {
            return Err(format!("unreadable status entry: {field:?}"));
        };
        if path.is_empty() {
            return Err(format!("unreadable status entry: {field:?}"));
        }
        if code.contains(['R', 'C']) && fields.next().is_none_or(str::is_empty) {
            return Err(format!(
                "unreadable status entry: {field:?} does not say where it came from"
            ));
        }
        changes.push(Change {
            code: code.to_string(),
            path: path.to_string(),
        });
    }
    Ok(changes)
}

impl Git {
    #[cfg(test)]
    pub fn with_environment(environment: Vec<(String, String)>) -> Self {
        Self { environment }
    }

    /// Runs Git in `dir` and waits for it. Only a command that could not run
    /// at all is an error here; how it ended is for the caller to judge.
    pub fn finish(&self, dir: &Path, args: &[&str]) -> Result<Finished, String> {
        let mut command = Command::new("git");
        command
            .current_dir(dir)
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for variable in REDIRECTIONS {
            command.env_remove(variable);
        }
        for (name, value) in &self.environment {
            command.env(name, value);
        }
        let output = command
            .output()
            .map_err(|e| format!("cannot run git in {}: {e}", shown_path(dir)))?;
        Ok(Finished {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }

    /// Runs a Git command that has to succeed; what it printed.
    pub fn run(&self, dir: &Path, args: &[&str]) -> Result<String, String> {
        let finished = self.finish(dir, args)?;
        if finished.code != Some(0) {
            return Err(failure(args, &finished));
        }
        // A path that is not UTF-8 would not survive being handed back to
        // Git or to the file system as text, so it is refused, not mangled.
        String::from_utf8(finished.stdout)
            .map_err(|_| format!("git {} printed text that is not UTF-8", args.join(" ")))
    }

    /// Runs a Git command that prints one line; the line.
    pub fn line(&self, dir: &Path, args: &[&str]) -> Result<String, String> {
        let text = self.run(dir, args)?;
        Ok(text.strip_suffix('\n').unwrap_or(&text).to_string())
    }

    /// Runs a Git command that answers with its exit status: 0 is yes, 1 is
    /// no, anything else is an error.
    pub fn test(&self, dir: &Path, args: &[&str]) -> Result<bool, String> {
        let finished = self.finish(dir, args)?;
        match finished.code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(failure(args, &finished)),
        }
    }

    /// The commit a revision names, when it names one in this repository.
    pub fn commit(&self, dir: &Path, revision: &str) -> Result<Option<String>, String> {
        let name = format!("{revision}^{{commit}}");
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &name,
        ];
        let finished = self.finish(dir, &args)?;
        match finished.code {
            Some(0) => {
                let id = String::from_utf8_lossy(&finished.stdout).trim().to_string();
                if is_object_id(&id) {
                    Ok(Some(id))
                } else {
                    Err(format!("git rev-parse answered '{id}' for {revision}"))
                }
            }
            Some(1) => Ok(None),
            _ => Err(failure(&args, &finished)),
        }
    }

    /// The branch `HEAD` is on in the work tree at `dir`, as a full reference
    /// name; `None` when `HEAD` is detached.
    pub fn head_branch(&self, dir: &Path) -> Result<Option<String>, String> {
        let args = ["symbolic-ref", "--quiet", "HEAD"];
        let finished = self.finish(dir, &args)?;
        match finished.code {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&finished.stdout).trim().to_string(),
            )),
            Some(1) => Ok(None),
            _ => Err(failure(&args, &finished)),
        }
    }

    /// The top directory of the work tree `dir` is in.
    pub fn toplevel(&self, dir: &Path) -> Result<PathBuf, String> {
        self.line(dir, &["rev-parse", "--show-toplevel"])
            .map(PathBuf::from)
    }

    /// The Git directory of the work tree `dir` is in. For a linked worktree
    /// that is its private directory, not the one the repository shares.
    pub fn git_dir(&self, dir: &Path) -> Result<PathBuf, String> {
        self.line(dir, &["rev-parse", "--absolute-git-dir"])
            .map(PathBuf::from)
    }

    /// The repository's worktrees; the main one comes first.
    pub fn worktrees(&self, dir: &Path) -> Result<Vec<Worktree>, String> {
        parse_worktrees(&self.run(dir, &["worktree", "list", "--porcelain", "-z"])?)
    }

    /// What `git status` reports for the work tree at `dir`: changes to
    /// tracked files and untracked paths and, when asked, ignored paths. The
    /// options are spelled out so that no configuration can hide an entry.
    pub fn changes(&self, dir: &Path, ignored: bool) -> Result<Vec<Change>, String> {
        let mut args = vec![
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ];
        if ignored {
            args.push("--ignored=traditional");
        }
        parse_status(&self.run(dir, &args)?)
    }

    /// Tracked paths that `git status` is told not to look at: index entries
    /// marked assume-unchanged or skip-worktree. Such a file can differ from
    /// what is committed without any status entry saying so.
    pub fn unwatched(&self, dir: &Path) -> Result<Vec<String>, String> {
        let text = self.run(dir, &["ls-files", "-v", "-z"])?;
        let mut paths = Vec::new();
        for field in text.split('\0').filter(|field| !field.is_empty()) {
            let Some((tag, path)) = field.split_once(' ') else {
                return Err(format!("unreadable index entry: {field:?}"));
            };
            // `S` is skip-worktree; a lower-case tag is assume-unchanged.
            if tag == "S" || tag.chars().any(|c| c.is_ascii_lowercase()) {
                paths.push(path.to_string());
            }
        }
        Ok(paths)
    }

    /// How many commits `revision` has that `base` lacks, and how many it
    /// lacks that `base` has: ahead and behind.
    pub fn distance(&self, dir: &Path, base: &str, revision: &str) -> Result<(u64, u64), String> {
        let range = format!("{base}...{revision}");
        let line = self.line(dir, &["rev-list", "--left-right", "--count", &range])?;
        let mut counts = line.split_whitespace().map(str::parse::<u64>);
        match (counts.next(), counts.next(), counts.next()) {
            (Some(Ok(behind)), Some(Ok(ahead)), None) => Ok((ahead, behind)),
            _ => Err(format!("git rev-list --count answered '{line}'")),
        }
    }

    /// The commit a branch of the remote is at, asked of the remote itself
    /// and not of what was last fetched.
    pub fn remote_branch_tip(
        &self,
        dir: &Path,
        remote: &str,
        branch: &str,
    ) -> Result<Option<String>, String> {
        let name = format!("refs/heads/{branch}");
        let text = self.run(dir, &["ls-remote", remote, &name])?;
        for line in text.lines() {
            if let Some((id, reference)) = line.split_once('\t')
                && reference == name
            {
                if !is_object_id(id) {
                    return Err(format!("git ls-remote answered '{line}'"));
                }
                return Ok(Some(id.to_string()));
            }
        }
        Ok(None)
    }

    /// Deletes a branch of the remote if, and only if, it is still at
    /// `expected`.
    ///
    /// Deleting a reference needs no force. The lease is there for its
    /// condition alone: the remote compares the branch with `expected` and
    /// deletes it in one step, so a commit pushed after the caller looked is
    /// never deleted with it.
    pub fn delete_remote_branch(
        &self,
        dir: &Path,
        remote: &str,
        branch: &str,
        expected: &str,
    ) -> Result<(), String> {
        if !is_object_id(expected) {
            return Err(format!("'{expected}' is not a commit name"));
        }
        let lease = format!("--force-with-lease=refs/heads/{branch}:{expected}");
        let deletion = format!(":refs/heads/{branch}");
        self.run(dir, &["push", &lease, remote, &deletion])
            .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worktree_list_is_read_entry_by_entry() {
        let id = "a".repeat(40);
        let text = format!(
            "worktree /w/main\0HEAD {id}\0branch refs/heads/main\0\0\
             worktree /w/main task\0HEAD {id}\0detached\0locked being used\0\0\
             worktree /w/gone\0HEAD {id}\0branch refs/heads/task/x\0prunable gitdir file points to non-existent location\0\0"
        );
        let entries = parse_worktrees(&text).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path, PathBuf::from("/w/main"));
        assert_eq!(entries[0].branch.as_deref(), Some("refs/heads/main"));
        assert_eq!(entries[0].head.as_deref(), Some(id.as_str()));
        // A path with a space, a detached HEAD and a lock with a reason.
        assert_eq!(entries[1].path, PathBuf::from("/w/main task"));
        assert_eq!(entries[1].branch, None);
        assert_eq!(entries[1].locked.as_deref(), Some("being used"));
        assert!(entries[2].prunable.is_some());
        assert!(entries.iter().all(|entry| !entry.bare));

        let bare = parse_worktrees("worktree /w/bare.git\0bare\0\0").unwrap();
        assert!(bare[0].bare && bare[0].head.is_none());

        assert!(parse_worktrees("HEAD abc\0\0").is_err());
        assert!(parse_worktrees("worktree /a\0worktree /b\0\0").is_err());
        assert_eq!(parse_worktrees("").unwrap(), Vec::new());
    }

    #[test]
    fn status_entries_are_read_with_their_letters() {
        let changes = parse_status(
            " M file.txt\0A  sub/new.txt\0?? notes with space.txt\0!! target/\0!! notes.secret\0",
        )
        .unwrap();
        let read: Vec<(&str, &str)> = changes
            .iter()
            .map(|change| (change.code.as_str(), change.path.as_str()))
            .collect();
        assert_eq!(
            read,
            [
                (" M", "file.txt"),
                ("A ", "sub/new.txt"),
                ("??", "notes with space.txt"),
                ("!!", "target/"),
                ("!!", "notes.secret"),
            ]
        );
        assert!(changes[3].is_ignored() && !changes[2].is_ignored());
        assert_eq!(changes[2].describe(), "untracked  notes with space.txt");
        assert_eq!(changes[4].describe(), "ignored    notes.secret");
        assert_eq!(changes[0].describe(), "changed    file.txt");

        // A rename names where it came from in a field of its own, which is
        // not an entry.
        let renamed = parse_status("RM new.txt\0old.txt\0?? other\0").unwrap();
        assert_eq!(renamed.len(), 2);
        assert_eq!(renamed[0].path, "new.txt");
        assert_eq!(renamed[1].path, "other");

        assert_eq!(parse_status("").unwrap(), Vec::new());
        assert!(parse_status("M\0").is_err());
        assert!(parse_status("MM-file\0").is_err());
        assert!(parse_status("R  new.txt\0").is_err());
    }

    #[test]
    fn text_from_outside_is_shown_with_nothing_hidden() {
        // What is shown as itself stays as it is.
        for plain in [
            "",
            "plain name.txt",
            "task/fix-parser",
            "súbor s diakritikou.md",
            "файл.txt",
            "it's 100% (fine) [really] {so} <ok> & more; $HOME ~ * ? ! #",
        ] {
            assert_eq!(shown(plain), plain);
        }
        // A line break, a terminal escape, text that reorders what follows,
        // text that takes no room: each is written out.
        assert_eq!(shown("two\nlines"), "\"two\\nlines\"");
        assert_eq!(shown("\u{1b}[2Jgone"), "\"\\u{1b}[2Jgone\"");
        assert_eq!(shown("a\u{202e}txt.exe"), "\"a\\u{202e}txt.exe\"");
        assert_eq!(shown("in\u{200b}visible"), "\"in\\u{200b}visible\"");
        assert_eq!(shown("tab\there"), "\"tab\\there\"");
        // And so is what would end the quotes.
        assert_eq!(shown("a \"quoted\" name"), "\"a \\\"quoted\\\" name\"");
        assert_eq!(shown("back\\slash"), "\"back\\\\slash\"");

        // Several lines stay several lines, each shown by the same rule.
        assert_eq!(
            shown_lines("fatal: no\nremote: \u{1b}[31mred\r\nlast"),
            "fatal: no\n\"remote: \\u{1b}[31mred\"\nlast"
        );
        assert_eq!(shown_lines(""), "");
        assert_eq!(shown_path(Path::new("/w/a\u{7}b")), "\"/w/a\\u{7}b\"");
    }

    #[test]
    fn what_git_said_is_shown_the_same_way() {
        let finished = Finished {
            code: Some(128),
            stdout: b"on standard output\n".to_vec(),
            stderr: "fatal: bad \u{1b}[0m thing".to_string(),
        };
        assert_eq!(finished.said(), "\"fatal: bad \\u{1b}[0m thing\"");
        assert_eq!(
            failure(&["checkout", "a\nb"], &finished),
            "git \"checkout a\\nb\" failed (exit status 128): \"fatal: bad \\u{1b}[0m thing\""
        );
        let quiet = Finished {
            code: None,
            stdout: b" only output \n".to_vec(),
            stderr: String::new(),
        };
        assert_eq!(quiet.said(), "only output");
        assert_eq!(
            failure(&["status"], &quiet),
            "git status failed (ended by a signal): only output"
        );
    }

    #[test]
    fn object_names_are_recognised() {
        assert!(is_object_id(&"0123456789abcdef".repeat(4)[..40]));
        assert!(is_object_id(&"a".repeat(64)));
        assert!(!is_object_id(&"A".repeat(40)));
        assert!(!is_object_id(&"a".repeat(39)));
        assert!(!is_object_id("--upload-pack=x"));
        assert!(!is_object_id(""));
        assert_eq!(short(&"abcdef0123456789".repeat(3)), "abcdef012345");
        assert_eq!(short("abc"), "abc");
    }
}
