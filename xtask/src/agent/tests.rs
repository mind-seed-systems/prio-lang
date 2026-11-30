//! The commands, run against a remote and a checkout made for the test.
//!
//! Every test builds its own world under the system's temporary directory: a
//! bare repository that stands for the remote, a clone of it that is the main
//! checkout, and a second clone through which someone else changes the
//! remote. Nothing reaches the network, Git reads no configuration of the
//! machine, and commits carry an identity made up here.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::forge::{Forge, PullRequest, State, select};
use super::git::Git;
use super::record::{self, TaskName, TaskRecord};
use super::{Command, MAIN, REMOTE, Session, USAGE, parse};

static WORLDS: AtomicU32 = AtomicU32::new(0);

/// A stand-in for the forge. Its pull requests are a list the test reads and
/// changes. The remote's branches are not faked: they are asked of, and
/// deleted in, the test's bare repository with the Git commands the real
/// forge uses.
struct FakeForge {
    git: Git,
    /// A checkout whose `origin` is the test's remote.
    checkout: PathBuf,
    pulls: Vec<PullRequest>,
    /// The title and body of every pull request opened, in order.
    opened: Vec<(String, String)>,
    /// What was asked of the forge, in order.
    calls: Vec<String>,
    /// When set, pull requests cannot be read.
    unreachable: bool,
    /// When set, the forge refuses to enable auto-merge.
    refuse_auto_merge: bool,
    /// When set, someone else (as the cleanup workflow does) deletes the
    /// branch on the remote just before this forge is asked to.
    delete_concurrently: bool,
    /// When set, deleting a remote branch fails and leaves it there.
    refuse_delete: bool,
}

impl FakeForge {
    fn count(&self, call: &str) -> usize {
        self.calls
            .iter()
            .filter(|made| made.split(' ').next() == Some(call))
            .count()
    }

    fn pull(&mut self, number: u64) -> Result<&mut PullRequest, String> {
        self.pulls
            .iter_mut()
            .find(|pull| pull.number == number)
            .ok_or_else(|| format!("there is no pull request #{number}"))
    }
}

impl Forge for FakeForge {
    fn pull_request_for_branch(&mut self, branch: &str) -> Result<Option<PullRequest>, String> {
        self.calls.push(format!("pull_request_for_branch {branch}"));
        if self.unreachable {
            return Err("the forge cannot be reached".to_string());
        }
        // An open pull request follows its branch, as it does on a forge. A
        // merged one keeps the head that was merged.
        let tip = self.git.remote_branch_tip(&self.checkout, REMOTE, branch)?;
        for pull in &mut self.pulls {
            if pull.head_ref == branch
                && pull.state == State::Open
                && let Some(tip) = &tip
            {
                pull.head_sha = tip.clone();
            }
        }
        Ok(select(
            self.pulls
                .iter()
                .filter(|pull| pull.head_ref == branch)
                .cloned()
                .collect(),
        ))
    }

    fn create_pull_request(
        &mut self,
        branch: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<PullRequest, String> {
        self.calls.push(format!("create_pull_request {branch}"));
        let Some(head) = self.git.remote_branch_tip(&self.checkout, REMOTE, branch)? else {
            return Err(format!("the remote has no branch {branch}"));
        };
        if self
            .pulls
            .iter()
            .any(|pull| pull.head_ref == branch && pull.state == State::Open)
        {
            return Err(format!("a pull request for {branch} is open already"));
        }
        let number = self.pulls.len() as u64 + 1;
        let pull = PullRequest {
            number,
            url: format!("https://example.com/pulls/{number}"),
            state: State::Open,
            draft,
            head_ref: branch.to_string(),
            head_sha: head,
            base_ref: MAIN.to_string(),
            merge_commit_sha: None,
            labels: Vec::new(),
        };
        self.pulls.push(pull.clone());
        self.opened.push((title.to_string(), body.to_string()));
        Ok(pull)
    }

    fn add_label(&mut self, number: u64, label: &str) -> Result<(), String> {
        self.calls.push(format!("add_label {number} {label}"));
        let pull = self.pull(number)?;
        if !pull.has_label(label) {
            pull.labels.push(label.to_string());
        }
        Ok(())
    }

    fn mark_ready(&mut self, number: u64) -> Result<(), String> {
        self.calls.push(format!("mark_ready {number}"));
        self.pull(number)?.draft = false;
        Ok(())
    }

    fn enable_auto_merge(&mut self, number: u64, head: &str) -> Result<(), String> {
        self.calls
            .push(format!("enable_auto_merge {number} {head}"));
        if self.refuse_auto_merge {
            return Err("Head branch was modified".to_string());
        }
        let pull = self.pull(number)?;
        // As on the forge: the request names the head it is for.
        if pull.head_sha != head {
            return Err(format!(
                "the head of #{number} is {}, not {head}",
                pull.head_sha
            ));
        }
        if pull.draft || pull.state != State::Open {
            return Err(format!("#{number} cannot be merged"));
        }
        Ok(())
    }

    fn remote_branch_tip(&mut self, branch: &str) -> Result<Option<String>, String> {
        self.git.remote_branch_tip(&self.checkout, REMOTE, branch)
    }

    fn delete_remote_branch(&mut self, branch: &str, expected_tip: &str) -> Result<(), String> {
        self.calls.push(format!("delete_remote_branch {branch}"));
        if self.refuse_delete {
            return Err("the remote refused the deletion".to_string());
        }
        if self.delete_concurrently {
            self.git
                .delete_remote_branch(&self.checkout, REMOTE, branch, expected_tip)?;
        }
        self.git
            .delete_remote_branch(&self.checkout, REMOTE, branch, expected_tip)
    }
}

/// How a command ended, what it said, and where it was when it ended.
struct Outcome {
    code: u8,
    said: Vec<String>,
    cwd: PathBuf,
}

impl Outcome {
    fn text(&self) -> String {
        self.said.join("\n")
    }

    fn says(&self, words: &str) -> bool {
        self.text().contains(words)
    }

    /// Checks the exit status, showing what was said when it is another.
    fn ended(self, code: u8) -> Self {
        assert_eq!(self.code, code, "the command said:\n{}", self.text());
        self
    }

    /// Checks that something was said.
    fn saying(self, words: &str) -> Self {
        assert!(self.says(words), "nothing said '{words}':\n{}", self.text());
        self
    }
}

/// A task that was started, given a commit, submitted and merged by squash.
struct MergedTask {
    /// Its worktree.
    path: PathBuf,
    /// The tip of its branch: the head that was merged.
    head: String,
    /// The commit on the remote's main that the merge made.
    merge: String,
}

/// The world of one test.
struct Fixture {
    root: PathBuf,
    /// The bare repository that is `origin`.
    remote: PathBuf,
    /// The main checkout, in a directory named `checkout`.
    main: PathBuf,
    /// Another clone: where someone else works.
    other: PathBuf,
    runner: Git,
    forge: FakeForge,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, text).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Every file under a directory with its content, apart from a Git
/// directory: enough to tell whether anything in a checkout changed.
fn snapshot(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let kind = std::fs::symlink_metadata(&path).unwrap();
            if kind.is_dir() {
                if path.file_name().is_some_and(|name| name != ".git") {
                    pending.push(path);
                }
            } else {
                let name = path.strip_prefix(directory).unwrap().to_path_buf();
                files.insert(name, std::fs::read(&path).unwrap_or_default());
            }
        }
    }
    files
}

impl Fixture {
    fn new() -> Self {
        let moment = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.subsec_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "prio-xtask-agent-{}-{}-{moment}",
            std::process::id(),
            WORLDS.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(root.parent().unwrap()).unwrap();
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let environment = [
            ("GIT_AUTHOR_NAME", "Test Author"),
            ("GIT_AUTHOR_EMAIL", "test@example.com"),
            ("GIT_COMMITTER_NAME", "Test Committer"),
            ("GIT_COMMITTER_EMAIL", "test@example.com"),
            // No configuration of the machine or of its user.
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            // Never look for a repository above the world.
            ("GIT_CEILING_DIRECTORIES", root.to_str().unwrap()),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_CONFIG_COUNT", "4"),
            // No housekeeping in the background while a test runs.
            ("GIT_CONFIG_KEY_0", "gc.auto"),
            ("GIT_CONFIG_VALUE_0", "0"),
            ("GIT_CONFIG_KEY_1", "maintenance.auto"),
            ("GIT_CONFIG_VALUE_1", "false"),
            // And none of the user's own ignore rules or attributes, which
            // Git reads from a default place even without a configuration.
            ("GIT_CONFIG_KEY_2", "core.excludesFile"),
            ("GIT_CONFIG_VALUE_2", "/dev/null"),
            ("GIT_CONFIG_KEY_3", "core.attributesFile"),
            ("GIT_CONFIG_VALUE_3", "/dev/null"),
        ];
        let runner = Git::with_environment(
            environment
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
        );
        let fixture = Self {
            remote: root.join("origin.git"),
            main: root.join("checkout"),
            other: root.join("other"),
            forge: FakeForge {
                git: runner.clone(),
                checkout: root.join("checkout"),
                pulls: Vec::new(),
                opened: Vec::new(),
                calls: Vec::new(),
                unreachable: false,
                refuse_auto_merge: false,
                delete_concurrently: false,
                refuse_delete: false,
            },
            runner,
            root,
        };
        let root = fixture.root.as_path();
        fixture.git(
            root,
            &[
                "init",
                "--quiet",
                "--bare",
                "--initial-branch=main",
                "origin.git",
            ],
        );
        fixture.git(root, &["init", "--quiet", "--initial-branch=main", "other"]);
        let other = fixture.other.as_path();
        fixture.git(
            other,
            &["remote", "add", "origin", fixture.remote.to_str().unwrap()],
        );
        write(&other.join(".gitignore"), "/target/\n*.secret\n");
        write(&other.join("README.md"), "A repository made for a test.\n");
        fixture.git(other, &["add", "."]);
        fixture.git(other, &["commit", "--quiet", "-m", "Begin"]);
        fixture.git(other, &["push", "--quiet", "-u", "origin", "main"]);
        fixture.git(root, &["clone", "--quiet", "origin.git", "checkout"]);
        fixture
    }

    /// Runs a Git command that has to work.
    fn git(&self, directory: &Path, args: &[&str]) -> String {
        self.runner
            .run(directory, args)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    fn tip(&self, directory: &Path, revision: &str) -> Option<String> {
        self.runner.commit(directory, revision).unwrap()
    }

    /// The commit a branch of the remote is at, read in the remote itself.
    fn remote_tip(&self, branch: &str) -> Option<String> {
        self.tip(&self.remote, &format!("refs/heads/{branch}"))
    }

    fn head_of(&self, directory: &Path) -> String {
        self.git(directory, &["symbolic-ref", "HEAD"])
            .trim()
            .to_string()
    }

    /// Commits one file and returns the commit.
    fn commit(&self, directory: &Path, file: &str, text: &str, message: &str) -> String {
        write(&directory.join(file), text);
        self.git(directory, &["add", "--", file]);
        self.git(directory, &["commit", "--quiet", "-m", message]);
        self.tip(directory, "HEAD").unwrap()
    }

    fn other_on_main(&self) {
        self.git(&self.other, &["fetch", "--quiet", "--prune", "origin"]);
        self.git(&self.other, &["checkout", "--quiet", "main"]);
        self.git(
            &self.other,
            &["merge", "--quiet", "--ff-only", "origin/main"],
        );
    }

    /// Someone else pushes a commit to the remote's main.
    fn advance_remote(&self, file: &str, text: &str) -> String {
        self.other_on_main();
        let commit = self.commit(&self.other, file, text, "Advance main");
        self.git(&self.other, &["push", "--quiet", "origin", "main"]);
        commit
    }

    /// Someone else pushes a commit to a branch the remote already has.
    fn push_to_remote_branch(&self, branch: &str, file: &str, text: &str) -> String {
        self.git(&self.other, &["fetch", "--quiet", "--prune", "origin"]);
        let start = format!("origin/{branch}");
        self.git(&self.other, &["checkout", "--quiet", "-B", branch, &start]);
        let commit = self.commit(&self.other, file, text, "Push after the merge");
        self.git(&self.other, &["push", "--quiet", "origin", branch]);
        self.git(&self.other, &["checkout", "--quiet", "main"]);
        commit
    }

    /// What the cleanup workflow does once a pull request is merged.
    fn delete_remote_branch(&self, branch: &str) {
        self.git(
            &self.other,
            &["push", "--quiet", "origin", "--delete", branch],
        );
    }

    /// Puts an open pull request for a branch of the remote on the forge.
    fn open_pull_request(&mut self, branch: &str) {
        self.forge
            .create_pull_request(branch, "A pull request", "", false)
            .unwrap();
    }

    /// Merges a branch of the remote into its main the way the merge queue
    /// does: as one new commit, which does not descend from the branch. The
    /// branch's open pull request becomes a merged one.
    fn squash_merge(&mut self, branch: &str) -> String {
        self.other_on_main();
        let source = format!("origin/{branch}");
        self.git(&self.other, &["merge", "--squash", "--quiet", &source]);
        let message = format!("Squash {branch}");
        self.git(&self.other, &["commit", "--quiet", "-m", &message]);
        self.git(&self.other, &["push", "--quiet", "origin", "main"]);
        let merge = self.tip(&self.other, "HEAD").unwrap();
        let head = self.remote_tip(branch).unwrap();
        let pull = self
            .forge
            .pulls
            .iter_mut()
            .find(|pull| pull.head_ref == branch && pull.state == State::Open)
            .expect("an open pull request to merge");
        pull.state = State::Merged;
        pull.head_sha = head;
        pull.merge_commit_sha = Some(merge.clone());
        merge
    }

    /// Runs `cargo xtask agent` with these arguments in a directory.
    fn agent(&mut self, directory: &Path, args: &[&str]) -> Outcome {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let command = match parse(&args, None) {
            Ok(command) => command,
            Err(usage) => {
                return Outcome {
                    code: 2,
                    said: vec![usage],
                    cwd: directory.to_path_buf(),
                };
            }
        };
        let mut session =
            Session::new(self.runner.clone(), &mut self.forge, directory, false).unwrap();
        let code = session.conclude(command);
        Outcome {
            code,
            said: session.said,
            cwd: session.cwd,
        }
    }

    fn worktree(&self, name: &str) -> PathBuf {
        self.root.join(format!("checkout-{name}"))
    }

    /// Where the task record of a task's worktree is.
    fn record_file(&self, name: &str) -> PathBuf {
        self.main
            .join(".git/worktrees")
            .join(format!("checkout-{name}"))
            .join(record::FILE)
    }

    /// Starts a task for the owner `tester` and returns its worktree.
    fn start(&mut self, name: &str) -> PathBuf {
        let main = self.main.clone();
        self.agent(&main, &["start", name, "--owner", "tester"])
            .ended(0);
        let path = self.worktree(name);
        assert!(path.is_dir());
        path
    }

    fn merged_task(&mut self, name: &str) -> MergedTask {
        let path = self.start(name);
        let file = format!("{name}.txt");
        let head = self.commit(&path, &file, "the work\n", "Do the work");
        self.agent(&path, &["submit"]).ended(0);
        let merge = self.squash_merge(&format!("task/{name}"));
        MergedTask { path, head, merge }
    }

    /// What a refusal has to leave: the worktree, on its branch, and the
    /// local branch where it was.
    fn assert_kept(&self, name: &str, tip: &str) {
        let path = self.worktree(name);
        let branch = format!("refs/heads/task/{name}");
        assert!(path.is_dir(), "the worktree of {name} is gone");
        assert_eq!(
            self.tip(&self.main, &branch).as_deref(),
            Some(tip),
            "the local branch of {name}"
        );
        assert_eq!(self.tip(&path, "HEAD").as_deref(), Some(tip));
    }

    /// The state of a checkout: where it is and everything in it.
    fn state(&self, directory: &Path) -> (String, String, String, BTreeMap<PathBuf, Vec<u8>>) {
        (
            self.tip(directory, "HEAD").unwrap(),
            self.head_of(directory),
            self.git(directory, &["status", "--porcelain", "--ignored"]),
            snapshot(directory),
        )
    }

    fn worktree_count(&self) -> usize {
        self.runner.worktrees(&self.main).unwrap().len()
    }
}

// ---- the command line ---------------------------------------------------

#[test]
fn command_lines_are_read() {
    let read = |args: &[&str], environment: Option<&str>| {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        parse(&args, environment)
    };
    let name = |text: &str| TaskName::parse(text).unwrap();
    let start = |owner: &str| {
        Ok(Command::Start {
            name: name("alpha"),
            owner: owner.to_string(),
        })
    };
    // The owner: the option, else the environment, else nobody in particular.
    assert_eq!(read(&["start", "alpha"], None), start("unspecified"));
    assert_eq!(read(&["start", "alpha"], Some("  ")), start("unspecified"));
    assert_eq!(
        read(&["start", "alpha"], Some("a session")),
        start("a session")
    );
    assert_eq!(
        read(
            &["start", "--owner", "the option", "alpha"],
            Some("a session")
        ),
        start("the option")
    );
    assert_eq!(
        read(&["submit"], None),
        Ok(Command::Submit {
            title: None,
            body_file: None,
            draft: false
        })
    );
    assert_eq!(
        read(
            &[
                "submit",
                "--draft",
                "--title",
                "A title",
                "--body-file",
                "b.md"
            ],
            None
        ),
        Ok(Command::Submit {
            title: Some("A title".to_string()),
            body_file: Some(PathBuf::from("b.md")),
            draft: true
        })
    );
    assert_eq!(
        read(&["finish"], None),
        Ok(Command::Finish {
            task: None,
            keep_worktree: false
        })
    );
    assert_eq!(
        read(&["finish", "--keep-worktree", "--task", "alpha"], None),
        Ok(Command::Finish {
            task: Some(name("alpha")),
            keep_worktree: true
        })
    );
    assert_eq!(
        read(&["sync"], Some("a session")),
        Ok(Command::Sync {
            update: false,
            owner: "a session".to_string()
        })
    );
    assert_eq!(
        read(&["sync", "--update", "--owner", "me"], None),
        Ok(Command::Sync {
            update: true,
            owner: "me".to_string()
        })
    );
    assert_eq!(read(&["status"], None), Ok(Command::Status));
    assert_eq!(read(&["help"], None), Ok(Command::Help));

    let wrong: &[&[&str]] = &[
        &[],
        &["start"],
        &["start", "alpha", "beta"],
        &["start", "alpha", "--owner"],
        &["start", "alpha", "--owner", " "],
        &["start", "alpha", "--owner", "--force"],
        &["start", "Alpha"],
        &["start", "-alpha"],
        &["start", "alpha", "--force"],
        &["submit", "--title"],
        &["submit", "extra"],
        &["submit", "--force"],
        &["finish", "--task"],
        &["finish", "--task", "Not_A_Name"],
        &["finish", "alpha"],
        &["finish", "--force"],
        &["sync", "--rebase"],
        &["status", "alpha"],
        &["clean"],
    ];
    for line in wrong {
        assert!(read(line, None).is_err(), "{line:?} was accepted");
    }
}

#[test]
fn a_command_line_that_cannot_be_read_ends_with_status_two() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    fx.agent(&main, &["finish", "--force"]).ended(2);
    fx.agent(&main, &["sync", "--rebase"]).ended(2);
    fx.agent(&main, &["status"]).ended(0);
    fx.agent(&main, &["help"])
        .ended(0)
        .saying("finish [--task <name>]");
    // The usage text is printed after that of the other commands, and is
    // set in as theirs is, from its first line on.
    assert!(USAGE.starts_with("  agent <command>\n"));
    assert!(
        USAGE
            .lines()
            .all(|line| line.is_empty() || line.starts_with("  "))
    );
    assert!(USAGE.ends_with('\n'));
}

// ---- start --------------------------------------------------------------

#[test]
fn start_branches_from_the_fetched_remote_main() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let stale = fx.tip(&main, "refs/remotes/origin/main").unwrap();
    let fresh = fx.advance_remote("later.txt", "pushed after the clone\n");
    assert_ne!(stale, fresh);

    let outcome = fx
        .agent(&main, &["start", "alpha", "--owner", "a tester"])
        .ended(0);
    let path = fx.worktree("alpha");
    // The path is the last thing said, on a line of its own.
    assert_eq!(outcome.said.last().map(String::as_str), path.to_str());
    assert_eq!(fx.tip(&path, "HEAD"), Some(fresh.clone()));
    assert_eq!(fx.head_of(&path), "refs/heads/task/alpha");
    assert!(path.join("later.txt").is_file());
    // The task branch is not a local name for main: it tracks nothing yet.
    let upstream = [
        "for-each-ref",
        "--format=%(upstream)",
        "refs/heads/task/alpha",
    ];
    assert_eq!(fx.git(&main, &upstream).trim(), "");

    // The record is in the worktree's private Git directory, not its tree.
    let record_file = fx.record_file("alpha");
    assert!(record_file.is_file());
    let record = TaskRecord::read(record_file.parent().unwrap())
        .unwrap()
        .expect("a task record");
    assert_eq!(record.name.as_str(), "alpha");
    assert_eq!(record.branch, "task/alpha");
    assert_eq!(record.base_sha, fresh);
    assert_eq!(record.created_by, "cargo xtask agent");
    assert_eq!(record.owner, "a tester");
    assert!(record.disposable);
    let time = record.created_at.as_bytes();
    assert!(time.len() == 20 && time[10] == b'T' && time[19] == b'Z');
    assert!(!path.join(record::FILE).exists());
    assert_eq!(fx.git(&path, &["status", "--porcelain", "--ignored"]), "");

    // The main checkout was fetched into, and not moved.
    assert_eq!(fx.tip(&main, "HEAD"), Some(stale));
    assert_eq!(fx.tip(&main, "refs/remotes/origin/main"), Some(fresh));
    assert_eq!(fx.head_of(&main), "refs/heads/main");
}

#[test]
fn start_can_be_run_from_another_task_worktree() {
    let mut fx = Fixture::new();
    let alpha = fx.start("alpha");
    fx.agent(&alpha, &["start", "beta"]).ended(0);
    // Beside the main checkout, not beside the worktree it was run in.
    assert!(fx.worktree("beta").is_dir());
    assert!(!fx.root.join("checkout-alpha-beta").exists());
    assert_eq!(fx.worktree_count(), 3);
}

#[test]
fn start_refuses_a_branch_that_exists_a_path_that_is_taken_and_a_bad_name() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let branches = |fx: &Fixture| {
        fx.git(
            &fx.main,
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        )
    };

    // A local branch of that name.
    fx.git(&main, &["branch", "task/local", "main"]);
    fx.agent(&main, &["start", "local"])
        .ended(1)
        .saying("task/local already exists in this repository");
    assert!(!fx.worktree("local").exists());

    // A branch of that name on the remote only.
    fx.git(
        &fx.other,
        &["push", "--quiet", "origin", "main:refs/heads/task/remote"],
    );
    fx.agent(&main, &["start", "remote"])
        .ended(1)
        .saying("task/remote already exists on origin");
    assert!(!fx.worktree("remote").exists());

    // Something at the path.
    std::fs::create_dir(fx.worktree("taken")).unwrap();
    fx.agent(&main, &["start", "taken"])
        .ended(1)
        .saying("already exists");
    assert!(snapshot(&fx.worktree("taken")).is_empty());

    // A name that is not a task name is a usage error.
    for bad in ["Alpha", "has_underscore", "a/b", "..", "a b", "", "-x"] {
        fx.agent(&main, &["start", bad]).ended(2);
    }

    // None of it made a branch or a worktree.
    assert_eq!(branches(&fx), "refs/heads/main\nrefs/heads/task/local\n");
    assert_eq!(fx.worktree_count(), 1);
}

// ---- submit -------------------------------------------------------------

#[test]
fn submit_refuses_what_it_did_not_start_and_what_is_not_clean() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();

    // The main checkout has no record.
    fx.agent(&main, &["submit"])
        .ended(1)
        .saying("no task record");

    // Neither has a worktree made by hand.
    fx.git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task/manual",
            "../checkout-manual",
            "origin/main",
        ],
    );
    let manual = fx.worktree("manual");
    fx.commit(&manual, "manual.txt", "by hand\n", "Work by hand");
    fx.agent(&manual, &["submit"])
        .ended(1)
        .saying("no task record");
    assert_eq!(fx.remote_tip("task/manual"), None);

    let alpha = fx.start("alpha");
    fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");

    // An untracked file.
    write(&alpha.join("notes.txt"), "not committed\n");
    fx.agent(&alpha, &["submit"])
        .ended(1)
        .saying("the worktree is not clean")
        .saying("untracked  notes.txt");
    std::fs::remove_file(alpha.join("notes.txt")).unwrap();

    // A change to a tracked file.
    write(&alpha.join("alpha.txt"), "changed and not committed\n");
    fx.agent(&alpha, &["submit"])
        .ended(1)
        .saying("changed    alpha.txt");
    fx.git(&alpha, &["checkout", "--quiet", "--", "alpha.txt"]);

    // HEAD somewhere other than the task's branch.
    fx.git(&alpha, &["checkout", "--quiet", "--detach"]);
    fx.agent(&alpha, &["submit"])
        .ended(1)
        .saying("HEAD is detached");
    fx.git(&alpha, &["checkout", "--quiet", "-b", "side"]);
    fx.agent(&alpha, &["submit"])
        .ended(1)
        .saying("HEAD is on side, not on the task's branch task/alpha");
    fx.git(&alpha, &["checkout", "--quiet", "task/alpha"]);

    // A record that cannot be read in full.
    let record_file = fx.record_file("alpha");
    let record = read(&record_file);
    write(&record_file, "{ \"name\": \"alpha\" }\n");
    fx.agent(&alpha, &["submit"])
        .ended(1)
        .saying("is not usable");
    write(&record_file, &record);

    // None of this pushed anything or opened a pull request.
    assert_eq!(fx.remote_tip("task/alpha"), None);
    assert_eq!(fx.remote_tip("side"), None);
    assert!(fx.forge.pulls.is_empty());
    assert_eq!(fx.forge.count("create_pull_request"), 0);

    // And clean, on its branch, with its record, it goes through.
    fx.agent(&alpha, &["submit"]).ended(0);
}

#[test]
fn submit_pushes_and_opens_the_pull_request_once() {
    let mut fx = Fixture::new();
    let alpha = fx.start("alpha");
    let first = fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");

    let outcome = fx.agent(&alpha, &["submit"]).ended(0);
    assert_eq!(fx.remote_tip("task/alpha"), Some(first.clone()));
    let upstream = [
        "for-each-ref",
        "--format=%(upstream)",
        "refs/heads/task/alpha",
    ];
    assert_eq!(
        fx.git(&alpha, &upstream).trim(),
        "refs/remotes/origin/task/alpha"
    );
    assert_eq!(fx.forge.pulls.len(), 1);
    let pull = fx.forge.pulls[0].clone();
    assert_eq!((pull.state, pull.draft), (State::Open, false));
    assert_eq!(pull.head_ref, "task/alpha");
    assert_eq!(pull.base_ref, "main");
    assert_eq!(pull.head_sha, first);
    assert_eq!(pull.labels, ["integrate"]);
    // Auto-merge is asked for by the author, for the head that was pushed.
    assert_eq!(
        fx.forge.calls.last(),
        Some(&format!("enable_auto_merge {} {first}", pull.number))
    );
    // The title is the subject of the last commit, the body the skeleton.
    let (title, body) = fx.forge.opened[0].clone();
    assert_eq!(title, "Do the work");
    for heading in [
        "Work object",
        "Authority basis",
        "Executor",
        "Outcome",
        "Verification",
        "Deployment effect",
        "Explicit non-actions",
    ] {
        assert!(body.contains(&format!("## {heading}\n")), "no {heading}");
    }
    // The address is the last thing said, on a line of its own.
    assert_eq!(outcome.said.last(), Some(&pull.url));

    // Again, after more work: the same pull request, at the new tip.
    let second = fx.commit(&alpha, "more.txt", "more work\n", "Do more");
    let outcome = fx.agent(&alpha, &["submit"]).ended(0);
    assert_eq!(fx.remote_tip("task/alpha"), Some(second.clone()));
    assert_eq!(
        fx.forge.calls.last(),
        Some(&format!("enable_auto_merge {} {second}", pull.number))
    );
    assert_eq!(fx.forge.pulls.len(), 1);
    assert_eq!(fx.forge.count("create_pull_request"), 1);
    assert_eq!(fx.forge.count("add_label"), 1);
    assert_eq!(fx.forge.pulls[0].labels, ["integrate"]);
    assert_eq!(outcome.said.last(), Some(&pull.url));

    // And with nothing new at all: asking again is harmless.
    fx.agent(&alpha, &["submit"]).ended(0);
    assert_eq!(fx.forge.count("create_pull_request"), 1);
    assert_eq!(fx.forge.count("add_label"), 1);
    assert_eq!(fx.forge.count("enable_auto_merge"), 3);

    // When the forge refuses, the command says so and what to do; what was
    // done before stays done.
    fx.forge.refuse_auto_merge = true;
    let third = fx.commit(&alpha, "last.txt", "last work\n", "Do the last");
    fx.agent(&alpha, &["submit"])
        .ended(1)
        .saying("auto-merge was not enabled");
    assert_eq!(fx.remote_tip("task/alpha"), Some(third));
    assert_eq!(fx.forge.pulls[0].labels, ["integrate"]);
}

#[test]
fn submit_does_not_push_over_what_the_remote_has() {
    let mut fx = Fixture::new();
    let alpha = fx.start("alpha");
    fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    fx.agent(&alpha, &["submit"]).ended(0);
    // Someone else pushes to the task's branch, and the worktree goes on
    // without having that commit.
    let theirs = fx.push_to_remote_branch("task/alpha", "theirs.txt", "from someone else\n");
    let mine = fx.commit(&alpha, "mine.txt", "more work\n", "Do more");

    fx.agent(&alpha, &["submit"]).ended(1).saying("git push");
    assert_eq!(fx.remote_tip("task/alpha"), Some(theirs));
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(mine));
    assert_eq!(fx.forge.count("create_pull_request"), 1);
}

#[test]
fn submit_draft_opens_a_draft_and_does_not_mark_it() {
    let mut fx = Fixture::new();
    let alpha = fx.start("alpha");
    fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    // The body file is named from where the command runs.
    write(&fx.root.join("body.md"), "## Work object\n\nThe thing.\n");

    fx.agent(
        &alpha,
        &[
            "submit",
            "--draft",
            "--title",
            "A chosen title",
            "--body-file",
            "../body.md",
        ],
    )
    .ended(0);
    assert!(fx.forge.pulls[0].draft);
    assert!(fx.forge.pulls[0].labels.is_empty());
    assert_eq!(
        fx.forge.opened,
        [(
            "A chosen title".to_string(),
            "## Work object\n\nThe thing.\n".to_string()
        )]
    );

    // As a draft again: still a draft, still not marked.
    fx.agent(&alpha, &["submit", "--draft"]).ended(0);
    assert!(fx.forge.pulls[0].draft && fx.forge.pulls[0].labels.is_empty());
    assert_eq!(
        fx.forge.count("mark_ready")
            + fx.forge.count("add_label")
            + fx.forge.count("enable_auto_merge"),
        0
    );

    // Without --draft the same pull request is made ready and marked.
    fx.agent(&alpha, &["submit"]).ended(0);
    assert_eq!(fx.forge.pulls.len(), 1);
    assert!(!fx.forge.pulls[0].draft);
    assert_eq!(fx.forge.pulls[0].labels, ["integrate"]);
    assert_eq!(fx.forge.count("mark_ready"), 1);
    assert_eq!(fx.forge.count("enable_auto_merge"), 1);

    // --draft does not take back what was stated.
    fx.agent(&alpha, &["submit", "--draft"])
        .ended(0)
        .saying("is not a draft; --draft changes nothing");
    assert!(!fx.forge.pulls[0].draft);
    assert_eq!(fx.forge.pulls[0].labels, ["integrate"]);
    assert_eq!(fx.forge.count("create_pull_request"), 1);

    // A body file that is not there stops the command before the push.
    let beta = fx.start("beta");
    fx.commit(&beta, "beta.txt", "the work\n", "Do the work");
    fx.agent(&beta, &["submit", "--body-file", "../missing.md"])
        .ended(1)
        .saying("cannot read the body file");
    assert_eq!(fx.remote_tip("task/beta"), None);
}

#[test]
fn submit_refuses_a_branch_with_nothing_on_it_and_one_that_is_merged() {
    let mut fx = Fixture::new();
    let alpha = fx.start("alpha");
    fx.agent(&alpha, &["submit"])
        .ended(1)
        .saying("there is nothing to submit");
    assert_eq!(fx.remote_tip("task/alpha"), None);

    fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    fx.agent(&alpha, &["submit"]).ended(0);
    fx.squash_merge("task/alpha");
    fx.delete_remote_branch("task/alpha");

    // Submitting the merged tip again would put the branch back on the
    // remote and open a second pull request for work that is on main.
    fx.agent(&alpha, &["submit"])
        .ended(1)
        .saying("has already merged this branch");
    assert_eq!(fx.remote_tip("task/alpha"), None);
    assert_eq!(fx.forge.pulls.len(), 1);

    // More work on the branch is another pull request.
    let next = fx.commit(&alpha, "next.txt", "more\n", "Continue");
    fx.agent(&alpha, &["submit"]).ended(0);
    assert_eq!(fx.remote_tip("task/alpha"), Some(next));
    assert_eq!(fx.forge.pulls.len(), 2);
    assert_eq!(fx.forge.pulls[1].state, State::Open);
}

// ---- finish -------------------------------------------------------------

#[test]
fn finish_refuses_while_the_pull_request_is_not_merged() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let alpha = fx.start("alpha");
    let tip = fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");

    // No pull request at all.
    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(1)
        .saying("confirm the merge: there is no pull request for task/alpha");
    fx.assert_kept("alpha", &tip);

    // An open one.
    fx.agent(&alpha, &["submit"]).ended(0);
    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(1)
        .saying("confirm the merge: pull request #1 is OPEN, not merged")
        .saying(
            "not attempted: delete the remote branch; remove the worktree; delete the local branch",
        );
    fx.assert_kept("alpha", &tip);
    assert_eq!(fx.remote_tip("task/alpha"), Some(tip.clone()));

    // One that was closed without a merge, asked from inside the worktree.
    fx.forge.pulls[0].state = State::Closed;
    fx.agent(&alpha, &["finish"])
        .ended(1)
        .saying("pull request #1 is CLOSED, not merged");
    fx.assert_kept("alpha", &tip);
    assert_eq!(fx.remote_tip("task/alpha"), Some(tip));
    assert_eq!(fx.forge.count("delete_remote_branch"), 0);
}

#[test]
fn finish_does_not_take_ancestry_for_a_merge() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    // A branch with nothing on it is an ancestor of main, and so is one
    // that main was fast-forwarded to. Neither was merged by a pull request.
    let alpha = fx.start("alpha");
    let tip = fx.tip(&alpha, "HEAD").unwrap();
    assert!(
        fx.runner
            .test(
                &main,
                &[
                    "merge-base",
                    "--is-ancestor",
                    &tip,
                    "refs/remotes/origin/main"
                ]
            )
            .unwrap()
    );
    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(1)
        .saying("there is no pull request for task/alpha");
    fx.assert_kept("alpha", &tip);

    // The other way round: the forge says merged, and the commit it names
    // is not on the remote's main.
    let tip = fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    fx.agent(&alpha, &["submit"]).ended(0);
    fx.forge.pulls[0].state = State::Merged;
    for (merge_commit, reason) in [
        // A commit main does not have: the branch's own tip.
        (Some(tip.clone()), "is not on origin/main"),
        // A commit this repository has never seen.
        (
            Some("0123456789abcdef".repeat(3)[..40].to_string()),
            "is not on origin/main",
        ),
        (None, "names no merge commit"),
        (Some("--upload-pack=x".to_string()), "is not a commit name"),
    ] {
        fx.forge.pulls[0].merge_commit_sha = merge_commit;
        fx.agent(&main, &["finish", "--task", "alpha"])
            .ended(1)
            .saying(reason);
    }
    // Merged, but into another branch.
    let on_main = fx.tip(&main, "refs/remotes/origin/main");
    fx.forge.pulls[0].merge_commit_sha = on_main;
    fx.forge.pulls[0].base_ref = "release".to_string();
    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(1)
        .saying("was merged into release, not into main");

    fx.assert_kept("alpha", &tip);
    assert_eq!(fx.remote_tip("task/alpha"), Some(tip));
    assert_eq!(fx.forge.count("delete_remote_branch"), 0);
}

#[test]
fn finish_refuses_a_branch_that_gained_a_commit_after_the_merge() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let task = fx.merged_task("alpha");
    let later = fx.commit(
        &task.path,
        "later.txt",
        "after the merge\n",
        "Work after the merge",
    );

    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(1)
        .saying("confirm the merge: pull request #1 merged")
        .saying("it may hold commits that were not merged");
    fx.assert_kept("alpha", &later);
    assert!(task.path.join("later.txt").is_file());
    // The remote branch is at the merged head, and it stays too: nothing
    // after the step that failed is attempted.
    assert_eq!(fx.remote_tip("task/alpha"), Some(task.head));
    assert_eq!(fx.forge.count("delete_remote_branch"), 0);
}

#[test]
fn finish_keeps_a_remote_branch_that_moved_after_the_merge() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let task = fx.merged_task("alpha");
    let pushed = fx.push_to_remote_branch("task/alpha", "pushed.txt", "pushed after the merge\n");

    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(1)
        .saying("delete the remote branch: task/alpha on origin is at")
        .saying("commits arrived after the merge, so it is left alone")
        .saying("not attempted: remove the worktree; delete the local branch");
    assert_eq!(fx.remote_tip("task/alpha"), Some(pushed));
    fx.assert_kept("alpha", &task.head);
    assert_eq!(fx.forge.count("delete_remote_branch"), 0);
}

/// Runs `finish` on a merged task whose worktree `spoil` has put in a state
/// the tooling cannot account for, and checks that everything local stays:
/// the worktree with every file in it, its record and the local branch.
///
/// The steps are separate operations. Deleting the remote branch comes first
/// and has a condition of its own, which holds here, so that step is taken
/// whatever the worktree looks like. The check runs both ways: with the
/// remote branch already deleted, as the cleanup workflow leaves it, when
/// nothing at all is deleted; and with it still there.
fn finish_keeps_the_worktree(spoil: impl Fn(&Fixture, &MergedTask), reason: &str) {
    for remote_branch_remains in [false, true] {
        let mut fx = Fixture::new();
        let main = fx.main.clone();
        let task = fx.merged_task("alpha");
        if !remote_branch_remains {
            fx.delete_remote_branch("task/alpha");
        }
        // Build output is there as well, and is not removed either.
        write(&task.path.join("target/debug/build.log"), "built\n");
        spoil(&fx, &task);
        let record = read(&fx.record_file("alpha"));
        let before = snapshot(&task.path);
        let main_before = fx.state(&main);

        fx.agent(&main, &["finish", "--task", "alpha"])
            .ended(1)
            .saying("remove the worktree: ")
            .saying(reason)
            .saying("not attempted: delete the local branch");

        fx.assert_kept("alpha", &task.head);
        assert_eq!(snapshot(&task.path), before, "the worktree changed");
        assert_eq!(read(&fx.record_file("alpha")), record);
        assert_eq!(fx.state(&main), main_before, "the main checkout changed");
        assert_eq!(fx.remote_tip("task/alpha"), None);
        assert_eq!(
            fx.forge.count("delete_remote_branch"),
            usize::from(remote_branch_remains)
        );
        assert_eq!(fx.remote_tip("main"), Some(task.merge));
    }
}

#[test]
fn finish_keeps_a_worktree_with_an_untracked_file() {
    finish_keeps_the_worktree(
        |_, task| write(&task.path.join("notes.txt"), "not committed\n"),
        "untracked  notes.txt",
    );
}

#[test]
fn finish_keeps_a_worktree_with_an_ignored_file_that_is_not_build_output() {
    // Private data in a worktree looks like this: a file Git is told to
    // ignore, which `git worktree remove` would delete without a word.
    finish_keeps_the_worktree(
        |_, task| write(&task.path.join("notes.secret"), "private\n"),
        "ignored    notes.secret",
    );
    // Deeper down, and beside build output of another name.
    finish_keeps_the_worktree(
        |_, task| write(&task.path.join("sub/target/keys.secret"), "private\n"),
        "ignored    sub/",
    );
}

#[test]
fn finish_keeps_a_worktree_with_uncommitted_changes() {
    finish_keeps_the_worktree(
        |_, task| write(&task.path.join("alpha.txt"), "changed and not committed\n"),
        "changed    alpha.txt",
    );
    finish_keeps_the_worktree(
        |fx, task| {
            write(&task.path.join("staged.txt"), "staged and not committed\n");
            fx.git(&task.path, &["add", "staged.txt"]);
        },
        "changed    staged.txt",
    );
}

#[test]
fn finish_keeps_a_worktree_whose_changes_git_is_told_not_to_see() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        finish_keeps_the_worktree(
            |fx, task| {
                fx.git(&task.path, &["update-index", flag, "alpha.txt"]);
                write(
                    &task.path.join("alpha.txt"),
                    "changed where status does not look\n",
                );
                assert_eq!(fx.git(&task.path, &["status", "--porcelain"]), "");
            },
            "unwatched  alpha.txt",
        );
    }
}

#[test]
fn finish_keeps_a_worktree_that_is_not_marked_disposable() {
    let rewrite = |from: &'static str, to: &'static str| {
        move |fx: &Fixture, _: &MergedTask| {
            let file = fx.record_file("alpha");
            let text = read(&file);
            assert!(text.contains(from));
            write(&file, &text.replace(from, to));
        }
    };
    finish_keeps_the_worktree(
        rewrite("\"disposable\": true", "\"disposable\": false"),
        "its task record does not mark it disposable",
    );
    finish_keeps_the_worktree(
        rewrite("cargo xtask agent", "somebody else"),
        "its task record says it was created by 'somebody else', not by this tooling",
    );
    finish_keeps_the_worktree(rewrite("\"disposable\": true,", ""), "is not usable");
}

#[test]
fn finish_keeps_a_worktree_that_left_its_branch_or_is_locked() {
    finish_keeps_the_worktree(
        |fx, task| {
            fx.git(&task.path, &["checkout", "--quiet", "--detach"]);
        },
        "its HEAD is detached, not on task/alpha",
    );
    finish_keeps_the_worktree(
        |fx, task| {
            fx.git(&task.path, &["checkout", "--quiet", "-b", "side"]);
        },
        "it is on side, not on task/alpha",
    );
    finish_keeps_the_worktree(
        |fx, task| {
            fx.git(&task.path, &["worktree", "lock", "--reason", "in use", "."]);
        },
        "it is locked (in use)",
    );
}

#[test]
fn finish_keeps_a_worktree_it_did_not_create() {
    for inside in [false, true] {
        let mut fx = Fixture::new();
        let main = fx.main.clone();
        // Made by hand, with no task record.
        fx.git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "--no-track",
                "-b",
                "task/manual",
                "../checkout-manual",
                "origin/main",
            ],
        );
        let manual = fx.worktree("manual");
        let head = fx.commit(&manual, "manual.txt", "by hand\n", "Work by hand");
        fx.git(&manual, &["push", "--quiet", "origin", "task/manual"]);
        fx.open_pull_request("task/manual");
        fx.squash_merge("task/manual");
        let before = snapshot(&manual);

        let outcome = if inside {
            fx.agent(&manual, &["finish"])
        } else {
            fx.agent(&main, &["finish", "--task", "manual"])
        };
        outcome
            .ended(1)
            .saying("remove the worktree: ")
            .saying("it has no task record, so it was not created by this tooling")
            .saying("not attempted: delete the local branch");
        fx.assert_kept("manual", &head);
        assert_eq!(snapshot(&manual), before);
        // The merge was confirmed and the remote branch was at the merged
        // head, so that step, which comes first, was taken.
        assert_eq!(fx.remote_tip("task/manual"), None);
    }
}

#[test]
fn finish_does_not_choose_between_two_worktrees_of_a_task() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let task = fx.merged_task("alpha");
    // The task's worktree moves to another branch, and a second worktree,
    // made by hand, takes the task's branch.
    fx.git(&task.path, &["checkout", "--quiet", "-b", "side"]);
    fx.git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "../checkout-second",
            "task/alpha",
        ],
    );

    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(1)
        .saying("remove the worktree: more than one worktree belongs to the task alpha");
    assert!(task.path.is_dir() && fx.worktree("second").is_dir());
    assert_eq!(fx.tip(&main, "refs/heads/task/alpha"), Some(task.head));
}

#[test]
fn finish_never_removes_the_main_checkout() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    // The task's branch is checked out in the main checkout itself.
    fx.git(&main, &["checkout", "--quiet", "-b", "task/inplace"]);
    let head = fx.commit(
        &main,
        "inplace.txt",
        "the work\n",
        "Work in the main checkout",
    );
    fx.git(&main, &["push", "--quiet", "origin", "task/inplace"]);
    fx.open_pull_request("task/inplace");
    fx.squash_merge("task/inplace");
    fx.delete_remote_branch("task/inplace");
    let before = fx.state(&main);

    fx.agent(&main, &["finish", "--task", "inplace"])
        .ended(1)
        .saying("remove the worktree: task/inplace is checked out in the main checkout");
    assert_eq!(fx.state(&main), before);
    assert_eq!(fx.tip(&main, "refs/heads/task/inplace"), Some(head));

    // And without a task named, the main checkout is not a task.
    fx.agent(&main, &["finish"])
        .ended(1)
        .saying("name the task with --task <name>");
}

#[test]
fn finish_cleans_up_after_a_squash_merge() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let task = fx.merged_task("alpha");
    // Build output with something in it: the one thing a worktree may hold.
    write(&task.path.join("target/debug/build.log"), "built\n");
    write(
        &task.path.join("target/prio-test-cache/runtime.rlib"),
        "built\n",
    );

    // A squash: the remote's main has the merge commit and does not descend
    // from the branch.
    let on_main = |commit: &str| {
        fx.runner
            .test(
                &fx.remote,
                &["merge-base", "--is-ancestor", commit, "refs/heads/main"],
            )
            .unwrap()
    };
    assert!(on_main(&task.merge));
    assert!(!on_main(&task.head));
    let before = fx.state(&main);

    let outcome = fx.agent(&main, &["finish", "--task", "alpha"]).ended(0);

    assert_eq!(fx.remote_tip("task/alpha"), None, "the remote branch");
    assert!(!task.path.exists(), "the worktree");
    assert!(!fx.record_file("alpha").parent().unwrap().exists());
    assert_eq!(fx.worktree_count(), 1);
    assert_eq!(
        fx.tip(&main, "refs/heads/task/alpha"),
        None,
        "the local branch"
    );
    assert_eq!(fx.tip(&main, "refs/remotes/origin/task/alpha"), None);
    // The main checkout is where it was, with what it had.
    assert_eq!(fx.state(&main), before, "the main checkout");
    assert_eq!(fx.remote_tip("main"), Some(task.merge));
    // The steps, in the order they were taken.
    let said = outcome.text();
    let position = |words: &str| {
        said.find(words)
            .unwrap_or_else(|| panic!("nothing said '{words}':\n{said}"))
    };
    let steps = [
        position("confirmed: pull request #1 is merged as"),
        position("remote branch: deleted task/alpha on origin"),
        position("worktree: removed the build output target/"),
        position(&format!("worktree: removed {}", task.path.display())),
        position("local branch: deleted task/alpha"),
    ];
    assert!(steps.is_sorted(), "{said}");
    assert_eq!(fx.forge.count("delete_remote_branch"), 1);
}

#[test]
fn finish_notes_a_remote_branch_that_is_gone_already() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let task = fx.merged_task("alpha");
    fx.delete_remote_branch("task/alpha");

    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(0)
        .saying("remote branch: origin has no task/alpha any more");
    assert_eq!(fx.forge.count("delete_remote_branch"), 0);
    assert!(!task.path.exists());
    assert_eq!(fx.tip(&main, "refs/heads/task/alpha"), None);
}

#[test]
fn finish_run_inside_the_worktree_leaves_it_first() {
    let mut fx = Fixture::new();
    let task = fx.merged_task("alpha");
    // An empty directory is nothing Git knows about.
    let inside = task.path.join("deep/down");
    std::fs::create_dir_all(&inside).unwrap();

    let outcome = fx.agent(&inside, &["finish"]).ended(0);
    assert_eq!(outcome.cwd, fx.main);
    assert!(!task.path.exists());
    assert_eq!(fx.tip(&fx.main, "refs/heads/task/alpha"), None);
    assert_eq!(fx.remote_tip("task/alpha"), None);
}

#[test]
fn finish_keep_worktree_leaves_the_worktree_and_the_local_branch() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let task = fx.merged_task("alpha");
    write(&task.path.join("target/debug/build.log"), "built\n");
    let before = snapshot(&task.path);

    fx.agent(&main, &["finish", "--task", "alpha", "--keep-worktree"])
        .ended(0)
        .saying("kept, as asked: the worktree, and with it the local branch task/alpha");
    fx.assert_kept("alpha", &task.head);
    assert_eq!(snapshot(&task.path), before);
    // Its HEAD was not detached to free the branch.
    assert_eq!(fx.head_of(&task.path), "refs/heads/task/alpha");
    assert!(fx.record_file("alpha").is_file());
    // The steps before those two were taken.
    assert_eq!(fx.remote_tip("task/alpha"), None);

    // A failure names only the steps that were going to be taken.
    let beta = fx.start("beta");
    fx.commit(&beta, "beta.txt", "the work\n", "Do the work");
    fx.agent(&beta, &["submit"]).ended(0);
    let outcome = fx
        .agent(&main, &["finish", "--task", "beta", "--keep-worktree"])
        .ended(1)
        .saying("not attempted: delete the remote branch");
    assert!(!outcome.says("remove the worktree"));

    // Without the option, later, the rest is done.
    fx.agent(&main, &["finish", "--task", "alpha"]).ended(0);
    assert!(!task.path.exists());
    assert_eq!(fx.tip(&main, "refs/heads/task/alpha"), None);
}

#[test]
fn finish_deletes_the_branch_of_a_task_whose_worktree_is_gone() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let task = fx.merged_task("alpha");
    fx.git(&main, &["worktree", "remove", task.path.to_str().unwrap()]);

    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(0)
        .saying("worktree: no worktree belongs to task/alpha");
    assert_eq!(fx.tip(&main, "refs/heads/task/alpha"), None);

    // A task nobody has: there is nothing to confirm.
    fx.agent(&main, &["finish", "--task", "nobody"])
        .ended(1)
        .saying("confirm the merge: there is no local branch task/nobody");
}

#[test]
fn a_remote_branch_is_deleted_only_at_the_tip_that_was_seen() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let alpha = fx.start("alpha");
    let seen = fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    fx.git(&alpha, &["push", "--quiet", "origin", "task/alpha"]);
    assert_eq!(
        fx.runner.remote_branch_tip(&main, REMOTE, "task/alpha"),
        Ok(Some(seen.clone()))
    );
    // Someone pushes between the look and the deletion.
    let moved = fx.push_to_remote_branch("task/alpha", "pushed.txt", "pushed since\n");

    let delete = |expected: &str| {
        fx.runner
            .delete_remote_branch(&main, REMOTE, "task/alpha", expected)
    };
    assert!(delete(&seen).is_err());
    assert_eq!(fx.remote_tip("task/alpha"), Some(moved.clone()));
    assert!(delete("--force").is_err());
    assert!(delete("").is_err());
    assert_eq!(fx.remote_tip("task/alpha"), Some(moved.clone()));

    assert_eq!(delete(&moved), Ok(()));
    assert_eq!(fx.remote_tip("task/alpha"), None);
    assert_eq!(
        fx.runner.remote_branch_tip(&main, REMOTE, "task/alpha"),
        Ok(None)
    );
    // A branch that is gone is not at the tip that was seen either.
    assert!(delete(&moved).is_err());
}

// ---- sync ---------------------------------------------------------------

#[test]
fn sync_fast_forwards_a_clean_main() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    fx.advance_remote("first.txt", "one\n");
    let fresh = fx.advance_remote("second.txt", "two\n");

    fx.agent(&main, &["sync"])
        .ended(0)
        .saying("main checkout: fast-forwarded main by 2 commits to origin/main");
    assert_eq!(fx.tip(&main, "HEAD"), Some(fresh.clone()));
    assert_eq!(fx.head_of(&main), "refs/heads/main");
    assert!(main.join("first.txt").is_file() && main.join("second.txt").is_file());
    assert_eq!(fx.git(&main, &["status", "--porcelain"]), "");

    // Again: there is nothing to do, and that is not a failure.
    fx.agent(&main, &["sync"])
        .ended(0)
        .saying("main checkout: main is at origin/main already");
    assert_eq!(fx.tip(&main, "HEAD"), Some(fresh));
}

#[test]
fn sync_leaves_a_dirty_main_alone_and_says_why() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let old = fx.tip(&main, "HEAD").unwrap();
    let fresh = fx.advance_remote("later.txt", "pushed after the clone\n");

    // A change to a tracked file.
    write(&main.join("README.md"), "edited and not committed\n");
    fx.agent(&main, &["sync"])
        .ended(1)
        .saying("main checkout: not fast-forwarded, though 1 commit behind origin/main")
        .saying("it has uncommitted changes or untracked files")
        .saying("changed    README.md");
    assert_eq!(fx.tip(&main, "HEAD"), Some(old.clone()));
    assert_eq!(read(&main.join("README.md")), "edited and not committed\n");
    assert!(!main.join("later.txt").exists());
    // It was fetched all the same.
    assert_eq!(
        fx.tip(&main, "refs/remotes/origin/main"),
        Some(fresh.clone())
    );
    fx.git(&main, &["checkout", "--quiet", "--", "README.md"]);

    // An untracked file.
    write(&main.join("scratch.txt"), "not committed\n");
    fx.agent(&main, &["sync"])
        .ended(1)
        .saying("untracked  scratch.txt");
    assert_eq!(fx.tip(&main, "HEAD"), Some(old.clone()));
    assert_eq!(read(&main.join("scratch.txt")), "not committed\n");
    std::fs::remove_file(main.join("scratch.txt")).unwrap();

    // On another branch.
    fx.git(&main, &["checkout", "--quiet", "-b", "side"]);
    fx.agent(&main, &["sync"])
        .ended(1)
        .saying("main checkout: not fast-forwarded: it is on side, not on main");
    assert_eq!(fx.tip(&main, "refs/heads/main"), Some(old.clone()));
    fx.git(&main, &["checkout", "--quiet", "main"]);

    // With a commit of its own, which no fast-forward can join.
    let own = fx.commit(&main, "own.txt", "local\n", "A commit main does not have");
    fx.agent(&main, &["sync"])
        .ended(1)
        .saying("which no fast-forward can join");
    assert_eq!(fx.tip(&main, "HEAD"), Some(own));

    // Clean, on main and only behind, it moves.
    fx.git(&main, &["branch", "--quiet", "-f", "side", "HEAD"]);
    fx.git(&main, &["checkout", "--quiet", "-B", "main", &old]);
    fx.agent(&main, &["sync"]).ended(0);
    assert_eq!(fx.tip(&main, "HEAD"), Some(fresh));
}

#[test]
fn sync_reports_tasks_and_changes_nothing_unless_asked() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let alpha = fx.start("alpha");
    let tip = fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    fx.git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task/manual",
            "../checkout-manual",
            "origin/main",
        ],
    );
    fx.advance_remote("later.txt", "pushed since\n");

    // The caller owns the task and its worktree is clean: only the option is
    // missing.
    fx.agent(&main, &["sync", "--owner", "tester"])
        .ended(0)
        .saying("task alpha (task/alpha): 1 commit ahead of origin/main, 1 commit behind")
        .saying("checkout-manual: not created by this tooling; left alone");
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(tip.clone()));
    assert!(!alpha.join("later.txt").exists());
    // A worktree without a record is not updated when asked, either.
    let manual = fx.worktree("manual");
    let manual_tip = fx.tip(&manual, "HEAD");
    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(0)
        .saying("merged origin/main into it");
    assert_ne!(fx.tip(&alpha, "HEAD"), Some(tip));
    assert_eq!(fx.tip(&manual, "HEAD"), manual_tip);
    assert!(!manual.join("later.txt").exists());
}

#[test]
fn sync_update_merges_the_remote_main_into_a_clean_task_worktree() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let alpha = fx.start("alpha");
    let tip = fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    let fresh = fx.advance_remote("later.txt", "pushed since\n");

    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(0)
        .saying("merged origin/main into it");
    let now = fx.tip(&alpha, "HEAD").unwrap();
    // A merge with both histories as parents: nothing was rebased.
    let parents = fx.git(&alpha, &["rev-list", "--parents", "-1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().collect::<Vec<&str>>(),
        [now.as_str(), tip.as_str(), fresh.as_str()]
    );
    assert_eq!(fx.head_of(&alpha), "refs/heads/task/alpha");
    assert!(alpha.join("later.txt").is_file() && alpha.join("alpha.txt").is_file());
    assert_eq!(fx.git(&alpha, &["status", "--porcelain"]), "");

    // Up to date now: asked again, nothing happens.
    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(0);
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(now));
}

#[test]
fn sync_update_takes_back_a_merge_that_conflicts() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let alpha = fx.start("alpha");
    let tip = fx.commit(&alpha, "README.md", "from the task\n", "Change the readme");
    let fresh = fx.advance_remote("README.md", "from main\n");

    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(1)
        .saying("not updated: merging origin/main conflicts in README.md")
        .saying("the merge was aborted and the worktree is as it was");
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(tip));
    assert_eq!(fx.head_of(&alpha), "refs/heads/task/alpha");
    assert_eq!(fx.git(&alpha, &["status", "--porcelain"]), "");
    assert_eq!(fx.tip(&alpha, "MERGE_HEAD"), None);
    assert_eq!(read(&alpha.join("README.md")), "from the task\n");
    // The main checkout was brought up to date before that.
    assert_eq!(fx.tip(&main, "HEAD"), Some(fresh));
}

#[test]
fn sync_update_does_not_touch_a_worktree_with_uncommitted_changes() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let alpha = fx.start("alpha");
    let tip = fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    fx.advance_remote("later.txt", "pushed since\n");

    write(&alpha.join("alpha.txt"), "half done\n");
    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(1)
        .saying("not updated: its worktree has uncommitted changes or untracked files")
        .saying("changed    alpha.txt");
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(tip.clone()));
    assert_eq!(read(&alpha.join("alpha.txt")), "half done\n");
    assert!(!alpha.join("later.txt").exists());
    fx.git(&alpha, &["checkout", "--quiet", "--", "alpha.txt"]);

    // An untracked file is enough.
    write(&alpha.join("notes.txt"), "not committed\n");
    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(1)
        .saying("untracked  notes.txt");
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(tip.clone()));
    std::fs::remove_file(alpha.join("notes.txt")).unwrap();

    // So is a worktree that is not on its branch: detached, or on another
    // branch, into which main would otherwise be merged.
    fx.git(&alpha, &["checkout", "--quiet", "--detach"]);
    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(1)
        .saying("not updated: its worktree is not on task/alpha");
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(tip.clone()));
    fx.git(&alpha, &["checkout", "--quiet", "-b", "side"]);
    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(1)
        .saying("not updated: its worktree is not on task/alpha");
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(tip.clone()));
    assert_eq!(fx.tip(&main, "refs/heads/side"), Some(tip.clone()));
    assert_eq!(fx.tip(&main, "refs/heads/task/alpha"), Some(tip));
    assert!(!alpha.join("later.txt").exists());
}

#[test]
fn sync_update_leaves_the_task_of_another_owner_alone() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let alpha = fx.start("alpha");
    let tip = fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    fx.advance_remote("later.txt", "pushed since\n");

    // Not the caller's, so not the caller's to change; and not a failure.
    fx.agent(&main, &["sync", "--update", "--owner", "someone else"])
        .ended(0)
        .saying("not updated: it is owned by tester, not by someone else");
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(tip.clone()));
    // A caller who does not say who they are owns only what nobody claimed.
    fx.agent(&main, &["sync", "--update"])
        .ended(0)
        .saying("it is owned by tester, not by unspecified");
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(tip));
    assert!(!alpha.join("later.txt").exists());
}

#[test]
fn sync_update_leaves_a_merged_task_for_finish() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let task = fx.merged_task("alpha");

    // After a squash the branch is ahead of main and behind it. Merging main
    // into it would put a commit on it that no pull request merged.
    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(0)
        .saying("task alpha (task/alpha): 1 commit ahead of origin/main, 1 commit behind")
        .saying("not updated: pull request #1 has merged this branch");
    fx.assert_kept("alpha", &task.head);

    // So finish finds the branch where the pull request left it.
    fx.agent(&main, &["finish", "--task", "alpha"]).ended(0);
    assert!(!task.path.exists());
    assert_eq!(fx.tip(&main, "refs/heads/task/alpha"), None);
}

#[test]
fn sync_update_leaves_a_task_that_is_marked_for_integration() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let alpha = fx.start("alpha");
    let tip = fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    fx.agent(&alpha, &["submit"]).ended(0);
    let beta = fx.start("beta");
    let draft_tip = fx.commit(&beta, "beta.txt", "the work\n", "Do the work");
    fx.agent(&beta, &["submit", "--draft"]).ended(0);
    fx.advance_remote("later.txt", "pushed since\n");

    // Marked: stated complete, and so no longer edited.
    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(0)
        .saying("not updated: pull request #1 is marked for integration");
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(tip.clone()));
    // A draft is still being worked on.
    assert_ne!(fx.tip(&beta, "HEAD"), Some(draft_tip));
    assert!(beta.join("later.txt").is_file());

    // When the forge cannot say which it is, nothing is updated, and that
    // is not a success.
    fx.forge.pulls[0].labels.clear();
    fx.forge.unreachable = true;
    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(1)
        .saying("whether its pull request is merged or marked could not be read");
    assert_eq!(fx.tip(&alpha, "HEAD"), Some(tip.clone()));

    // Open and not marked, it is updated.
    fx.forge.unreachable = false;
    fx.agent(&main, &["sync", "--update", "--owner", "tester"])
        .ended(0);
    assert_ne!(fx.tip(&alpha, "HEAD"), Some(tip));
    assert!(alpha.join("later.txt").is_file());
}

// ---- status -------------------------------------------------------------

#[test]
fn status_reports_tasks_and_the_worktrees_of_others() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let alpha = fx.start("alpha");
    fx.commit(&alpha, "alpha.txt", "the work\n", "Do the work");
    fx.start("beta");
    fx.git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task/manual",
            "../checkout-manual",
            "origin/main",
        ],
    );
    write(&alpha.join("notes.txt"), "not committed\n");
    let before = (fx.state(&main), fx.state(&alpha));

    let outcome = fx.agent(&main, &["status"]).ended(0);
    let said = outcome.text();
    for words in [
        "main checkout  ",
        "on main at ",
        ", 0 ahead of origin/main and 0 behind, clean",
        "task alpha  ",
        "branch task/alpha, owner tester, started ",
        "on task/alpha at ",
        ", 1 ahead of origin/main and 0 behind, not clean (1 changed or untracked)",
        "pull request: none; `cargo xtask agent submit` in the worktree opens one",
        "task beta  ",
        "checkout-manual",
        "not created by this tooling",
    ] {
        assert!(said.contains(words), "nothing said '{words}':\n{said}");
    }
    // Status reads; it changes nothing.
    assert_eq!((fx.state(&main), fx.state(&alpha)), before);

    std::fs::remove_file(alpha.join("notes.txt")).unwrap();
    fx.agent(&alpha, &["submit", "--draft"]).ended(0);
    fx.agent(&main, &["status"])
        .ended(0)
        .saying("pull request #1: OPEN, a draft  https://example.com/pulls/1")
        .saying("a draft is not integrated");
    fx.agent(&alpha, &["submit"]).ended(0);
    fx.agent(&main, &["status"])
        .ended(0)
        .saying("marked for integration with the label integrate");
    fx.squash_merge("task/alpha");
    fx.agent(&main, &["status"])
        .ended(0)
        .saying("pull request #1: MERGED")
        .saying("merged at this tip; `cargo xtask agent finish --task alpha` cleans up");
    fx.commit(
        &alpha,
        "later.txt",
        "after the merge\n",
        "Work after the merge",
    );
    fx.agent(&main, &["status"])
        .ended(0)
        .saying("finish will refuse");

    // A forge that cannot be reached is said, and is not a success; what is
    // known locally is reported all the same.
    fx.forge.unreachable = true;
    fx.agent(&main, &["status"])
        .ended(1)
        .saying("task alpha  ")
        .saying("pull request: could not be read: the forge cannot be reached")
        .saying("2 parts of this report could not be read");

    // So is a checkout that Git cannot read: the others are reported, and
    // the command does not end as if all were well.
    fx.forge.unreachable = false;
    let index = fx.record_file("beta").with_file_name("index");
    assert!(index.is_file());
    write(&index, "not an index\n");
    fx.agent(&main, &["status"])
        .ended(1)
        .saying("task alpha  ")
        .saying("task beta  ")
        .saying("cannot be read: git status")
        .saying("1 part of this report could not be read");
}

#[test]
fn finish_takes_a_remote_branch_deleted_meanwhile_as_deleted() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    fx.merged_task("alpha");
    // The cleanup workflow deletes the branch between the look and the
    // deletion: this deletion loses the race and finds what it was for.
    fx.forge.delete_concurrently = true;
    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(0)
        .saying("remote branch: task/alpha was deleted on origin meanwhile, by someone else")
        .saying("task alpha is finished");
    assert_eq!(fx.remote_tip("task/alpha"), None);
}

#[test]
fn finish_stops_when_a_remote_branch_it_cannot_delete_is_still_there() {
    let mut fx = Fixture::new();
    let main = fx.main.clone();
    let task = fx.merged_task("alpha");
    fx.forge.refuse_delete = true;
    fx.agent(&main, &["finish", "--task", "alpha"])
        .ended(1)
        .saying("the remote refused the deletion")
        .saying("not attempted: remove the worktree; delete the local branch");
    assert_eq!(fx.remote_tip("task/alpha"), Some(task.head.clone()));
    fx.assert_kept("alpha", &task.head);
}
