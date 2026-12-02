//! `cargo xtask agent`: the local half of the repository's integration policy.
//!
//! The policy is `docs/development.md#integration`. One task is one branch
//! `task/<name>` in one worktree. `start` makes both from a freshly fetched
//! `origin/main`; `submit` pushes the branch and opens its pull request;
//! `finish` cleans up after the merge; `sync` brings checkouts up to date;
//! `status` reports.
//!
//! Nothing here forces, resets or cleans. Every deletion has its own
//! precondition, checked against what Git and the forge say at that moment,
//! and a precondition that does not hold stops the command with the reason.
//! The exit status is 0 when the command did what it was asked, 1 when it
//! stopped, and 2 when the command line cannot be understood.

mod forge;
mod git;
mod record;
#[cfg(test)]
mod tests;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use forge::{Forge, GhForge, PullRequest, State};
use git::{Change, Git, Worktree, short, shown, shown_path};
use record::{CREATED_BY, TaskName, TaskRecord};

/// The remote that tasks are fetched from and pushed to.
pub const REMOTE: &str = "origin";

/// The branch that tasks start from and are merged into.
pub const MAIN: &str = "main";

/// The label that marks a pull request for integration.
const LABEL: &str = "integrate";

/// How often, and how long apart, `submit` asks the forge whether it shows
/// the head that was pushed: half a minute in all.
const HEAD_WAIT_ATTEMPTS: u32 = 15;
const HEAD_WAIT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Cargo's output directory: the one ignored entry a disposable worktree may
/// hold, because it can be built again.
const BUILD_OUTPUT: &str = "target";

/// The variable that names the caller when `--owner` does not.
const OWNER_VARIABLE: &str = "PRIO_AGENT_OWNER";

/// The owner of a task nobody put a name to.
const NO_OWNER: &str = "unspecified";

/// How the command is used, set in like the other commands of `cargo xtask`
/// that it is printed after. The text begins on the line of its quote: a
/// line continuation there would take the first line's indentation away.
pub const USAGE: &str = "  agent <command>
        The local half of the integration policy (docs/development.md).

        start <name> [--owner <label>]
              Fetch, then create the branch task/<name> from origin/main in
              a new worktree beside the main checkout. Prints its path.
        submit [--title <text>] [--body-file <path>] [--draft]
              In a task worktree: push the branch, open its pull request and
              mark it for integration. With --draft: a draft, not marked.
        finish [--task <name>] [--keep-worktree]
              After the merge: confirm it, then delete the remote branch,
              the worktree and the local branch, each on its own condition.
        sync [--update] [--owner <label>]
              Fetch, fast-forward a clean main checkout, and report how far
              each task is behind. With --update: merge origin/main into the
              caller's clean task worktrees, except where the pull request
              is merged or marked for integration.
        status
              Tasks, their pull requests and what can be done next.

        The owner of a task is --owner, or $PRIO_AGENT_OWNER, or
        \"unspecified\". Exit status: 0 done, 1 stopped, 2 usage.
";

/// The body of a pull request that was given none.
const BODY: &str = "\
## Work object

<!-- What this changes, and the Issue or task it belongs to. -->

## Authority basis

<!-- Whose task this is, and what permitted the work. -->

## Executor

<!-- Who did the work: a person, or an agent session and the person who started it. -->

## Outcome

<!-- What is true now that was not before. -->

## Verification

<!-- What was run and what it showed. What was not verified. -->

## Deployment effect

<!-- What changes for anything that runs, or that nothing does. -->

## Explicit non-actions

<!-- What was deliberately left alone. -->
";

/// The steps of `finish`, in the order they are taken.
const STEPS: [&str; 4] = [
    "confirm the merge",
    "delete the remote branch",
    "remove the worktree",
    "delete the local branch",
];

fn branch_ref(branch: &str) -> String {
    format!("refs/heads/{branch}")
}

fn remote_main() -> String {
    format!("refs/remotes/{REMOTE}/{MAIN}")
}

/// A branch reference without its prefix, for a person.
fn branch_name(reference: &str) -> &str {
    reference.strip_prefix("refs/heads/").unwrap_or(reference)
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(path).map_err(|e| format!("cannot resolve {}: {e}", shown_path(path)))
}

fn text_of(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("the path {} is not UTF-8", shown_path(path)))
}

fn plural(count: u64, one: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {one}s")
    }
}

/// Up to `limit` entries, one to a line, and how many more there are.
fn listing(changes: &[Change], limit: usize) -> String {
    let mut lines: Vec<String> = changes
        .iter()
        .take(limit)
        .map(|change| format!("    {}", change.describe()))
        .collect();
    if changes.len() > limit {
        lines.push(format!("    … and {} more", changes.len() - limit));
    }
    lines.join("\n")
}

/// What a command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Start {
        name: TaskName,
        owner: String,
    },
    Submit {
        title: Option<String>,
        body_file: Option<PathBuf>,
        draft: bool,
    },
    Finish {
        task: Option<TaskName>,
        keep_worktree: bool,
    },
    Sync {
        update: bool,
        owner: String,
    },
    Status,
    Help,
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Self::Start { .. } => "start",
            Self::Submit { .. } => "submit",
            Self::Finish { .. } => "finish",
            Self::Sync { .. } => "sync",
            Self::Status => "status",
            Self::Help => "help",
        }
    }
}

/// Who the caller is: what `--owner` says, else what the environment says,
/// else nobody in particular.
fn owner(option: Option<String>, environment: Option<&str>) -> String {
    option
        .or_else(|| {
            environment
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| NO_OWNER.to_string())
}

/// The arguments of one command, read from left to right.
struct Arguments<'a> {
    command: &'a str,
    rest: std::slice::Iter<'a, String>,
}

impl<'a> Arguments<'a> {
    fn next(&mut self) -> Option<&'a str> {
        self.rest.next().map(String::as_str)
    }

    /// The value of an option: the next argument, which has to say something
    /// and cannot itself be an option.
    fn value(&mut self, option: &str, what: &str) -> Result<&'a str, String> {
        match self.next().map(str::trim) {
            Some(value) if !value.is_empty() && !value.starts_with("--") => Ok(value),
            _ => Err(format!("agent {}: {option} needs {what}", self.command)),
        }
    }

    fn task(&self, text: &str) -> Result<TaskName, String> {
        TaskName::parse(text).map_err(|e| format!("agent {}: {e}", self.command))
    }

    fn unknown(&self, argument: &str) -> String {
        let kind = if argument.starts_with('-') {
            "unknown option"
        } else {
            "unexpected argument"
        };
        format!("agent {}: {kind} '{}'", self.command, shown(argument))
    }
}

/// Reads a command line. An error is a usage error.
fn parse(args: &[String], environment_owner: Option<&str>) -> Result<Command, String> {
    let Some((command, rest)) = args.split_first() else {
        return Err("agent needs a command: start, submit, finish, sync or status".to_string());
    };
    let mut arguments = Arguments {
        command,
        rest: rest.iter(),
    };
    match command.as_str() {
        "start" => {
            let (mut name, mut label) = (None, None);
            while let Some(argument) = arguments.next() {
                match argument {
                    "--owner" => label = Some(arguments.value("--owner", "a label")?.to_string()),
                    word if name.is_none() && !word.starts_with('-') => {
                        name = Some(arguments.task(word)?);
                    }
                    other => return Err(arguments.unknown(other)),
                }
            }
            let name = name.ok_or("agent start: needs the name of the task")?;
            Ok(Command::Start {
                name,
                owner: owner(label, environment_owner),
            })
        }
        "submit" => {
            let (mut title, mut body_file, mut draft) = (None, None, false);
            while let Some(argument) = arguments.next() {
                match argument {
                    "--title" => title = Some(arguments.value("--title", "the title")?.to_string()),
                    "--body-file" => {
                        body_file = Some(PathBuf::from(arguments.value("--body-file", "a path")?));
                    }
                    "--draft" => draft = true,
                    other => return Err(arguments.unknown(other)),
                }
            }
            Ok(Command::Submit {
                title,
                body_file,
                draft,
            })
        }
        "finish" => {
            let (mut task, mut keep_worktree) = (None, false);
            while let Some(argument) = arguments.next() {
                match argument {
                    "--task" => {
                        let name = arguments.value("--task", "the name of the task")?;
                        task = Some(arguments.task(name)?);
                    }
                    "--keep-worktree" => keep_worktree = true,
                    other => return Err(arguments.unknown(other)),
                }
            }
            Ok(Command::Finish {
                task,
                keep_worktree,
            })
        }
        "sync" => {
            let (mut update, mut label) = (false, None);
            while let Some(argument) = arguments.next() {
                match argument {
                    "--update" => update = true,
                    "--owner" => label = Some(arguments.value("--owner", "a label")?.to_string()),
                    other => return Err(arguments.unknown(other)),
                }
            }
            Ok(Command::Sync {
                update,
                owner: owner(label, environment_owner),
            })
        }
        "status" => match arguments.next() {
            None => Ok(Command::Status),
            Some(other) => Err(arguments.unknown(other)),
        },
        "help" | "--help" | "-h" => Ok(Command::Help),
        other => Err(format!(
            "agent: unknown command '{other}': use start, submit, finish, sync or status"
        )),
    }
}

/// What is known about the task record of a linked worktree.
#[derive(Debug)]
enum Record {
    /// Written by `start`.
    Present(TaskRecord),
    /// There is none: this tooling did not create the worktree.
    Absent,
    /// The worktree or its record cannot be read; why.
    Unreadable(String),
}

/// A worktree other than the main checkout.
#[derive(Debug)]
struct Linked {
    worktree: Worktree,
    record: Record,
}

/// The repository's checkouts.
#[derive(Debug)]
struct Layout {
    main: Worktree,
    linked: Vec<Linked>,
}

/// Which checkout a command runs in.
enum Here<'l> {
    Main,
    Linked(&'l Linked),
}

/// The merge of a task's pull request, once it is established.
struct Merged {
    number: u64,
    /// The head that was merged, which is also the local branch's tip.
    head: String,
}

/// One run of a command: where it runs, how it reaches Git and the forge, and
/// what it has said.
pub struct Session<'a> {
    git: Git,
    forge: &'a mut dyn Forge,
    /// The directory the command runs in.
    cwd: PathBuf,
    /// Whether this is the process's own run: what is said is then printed,
    /// and the directory of the process follows `cwd`. The tests are not,
    /// and read `said`.
    live: bool,
    /// Everything said so far, in order.
    said: Vec<String>,
}

impl<'a> Session<'a> {
    fn new(git: Git, forge: &'a mut dyn Forge, cwd: &Path, live: bool) -> Result<Self, String> {
        Ok(Self {
            git,
            forge,
            cwd: canonical(cwd)?,
            live,
            said: Vec::new(),
        })
    }

    fn say(&mut self, text: impl Into<String>) {
        let text = text.into();
        if self.live {
            // A reader that has gone away is no reason to stop between two
            // steps, so a failure to print is not one either.
            let _ = writeln!(std::io::stdout(), "{text}");
        }
        self.said.push(text);
    }

    /// Runs a command and turns how it ended into an exit status.
    fn conclude(&mut self, command: Command) -> u8 {
        let name = command.name();
        match self.execute(command) {
            Ok(()) => 0,
            Err(reason) => {
                let text = format!("agent {name}: stopped: {reason}");
                if self.live {
                    let _ = writeln!(std::io::stderr(), "{text}");
                }
                self.said.push(text);
                1
            }
        }
    }

    fn execute(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Start { name, owner } => self.start(&name, &owner),
            Command::Submit {
                title,
                body_file,
                draft,
            } => self.submit(title.as_deref(), body_file.as_deref(), draft),
            Command::Finish {
                task,
                keep_worktree,
            } => self.finish(task.as_ref(), keep_worktree),
            Command::Sync { update, owner } => self.sync(update, &owner),
            Command::Status => self.status(),
            Command::Help => {
                self.say(USAGE.trim_end());
                Ok(())
            }
        }
    }

    /// Reads the repository's checkouts and the task records of the linked
    /// ones. The main checkout is the first worktree Git lists.
    fn layout(&self) -> Result<Layout, String> {
        let mut worktrees = self.git.worktrees(&self.cwd)?.into_iter();
        let Some(mut main) = worktrees.next() else {
            return Err("Git lists no worktree here".to_string());
        };
        if main.bare {
            return Err("this repository is bare: it has no main checkout".to_string());
        }
        main.path = canonical(&main.path)?;
        // The Git directory of the main checkout is the one all worktrees
        // share; each linked worktree has a private one inside it.
        let common = canonical(&self.git.git_dir(&main.path)?)?;
        let linked = worktrees
            .map(|mut worktree| {
                let record = match self.record_of(&mut worktree, &common) {
                    Ok(Some(record)) => Record::Present(record),
                    Ok(None) => Record::Absent,
                    Err(why) => Record::Unreadable(why),
                };
                Linked { worktree, record }
            })
            .collect();
        Ok(Layout { main, linked })
    }

    fn record_of(
        &self,
        worktree: &mut Worktree,
        common: &Path,
    ) -> Result<Option<TaskRecord>, String> {
        if !worktree.path.is_dir() {
            return Err(match &worktree.prunable {
                Some(reason) => format!("its directory is missing ({})", shown(reason)),
                None => "its directory is missing".to_string(),
            });
        }
        worktree.path = canonical(&worktree.path)?;
        TaskRecord::read(&self.private_dir(&worktree.path, common)?)
    }

    /// The private Git directory of the linked worktree at `path`, after
    /// making sure that what is at `path` is that worktree, and not another
    /// repository that has taken its place.
    fn private_dir(&self, path: &Path, common: &Path) -> Result<PathBuf, String> {
        let top = canonical(&self.git.toplevel(path)?)?;
        let private = canonical(&self.git.git_dir(path)?)?;
        if top != path || !private.starts_with(common.join("worktrees")) {
            return Err(format!(
                "what is at {} is not the worktree Git lists there",
                shown_path(path)
            ));
        }
        Ok(private)
    }

    fn here<'l>(&self, layout: &'l Layout) -> Result<Here<'l>, String> {
        let top = canonical(&self.git.toplevel(&self.cwd)?)?;
        if top == layout.main.path {
            return Ok(Here::Main);
        }
        layout
            .linked
            .iter()
            .find(|linked| linked.worktree.path == top)
            .map(Here::Linked)
            .ok_or_else(|| {
                format!(
                    "Git does not list {} as a worktree of this repository",
                    shown_path(&top)
                )
            })
    }

    /// Fetches, and returns the commit `origin/main` is at afterwards.
    fn fetch(&mut self, main: &Path) -> Result<String, String> {
        self.git.run(main, &["fetch", "--prune", REMOTE])?;
        self.git
            .commit(main, &remote_main())?
            .ok_or_else(|| format!("{REMOTE} has no branch {MAIN} after a fetch"))
    }

    // ---- start ----------------------------------------------------------

    fn start(&mut self, name: &TaskName, owner: &str) -> Result<(), String> {
        let layout = self.layout()?;
        let main = layout.main.path;
        let branch = name.branch();
        let (Some(parent), Some(directory)) =
            (main.parent(), main.file_name().and_then(|n| n.to_str()))
        else {
            return Err(format!(
                "the main checkout {} has no parent directory to put a worktree in",
                shown_path(&main)
            ));
        };
        let path = parent.join(format!("{directory}-{name}"));

        let base = self.fetch(&main)?;
        self.say(format!(
            "fetched {REMOTE}: {REMOTE}/{MAIN} is at {}",
            short(&base)
        ));
        if self.git.commit(&main, &branch_ref(&branch))?.is_some() {
            return Err(format!(
                "the branch {branch} already exists in this repository"
            ));
        }
        if let Some(tip) = self.forge.remote_branch_tip(&branch)? {
            return Err(format!(
                "the branch {branch} already exists on {REMOTE}, at {}",
                short(&tip)
            ));
        }
        // Anything at the path counts, a dangling link included.
        if path.symlink_metadata().is_ok() {
            return Err(format!("{} already exists", shown_path(&path)));
        }

        // `--no-track`: the task branch is not a local name for main, and
        // gets its own upstream when it is submitted.
        self.git.run(
            &main,
            &[
                "worktree",
                "add",
                "--no-track",
                "-b",
                &branch,
                text_of(&path)?,
                &base,
            ],
        )?;
        let record = TaskRecord::new(name, &base, owner, SystemTime::now());
        let path = self.record_task(&main, &path, &record).map_err(|e| {
            format!(
                "{e}\nthe worktree {} was made but has no task record, so this tooling will not remove it",
                shown_path(&path)
            )
        })?;
        self.say(format!(
            "created the branch {branch} at {} and its worktree, owned by {}:",
            short(&base),
            shown(owner)
        ));
        self.say(shown_path(&path));
        Ok(())
    }

    /// Writes the record of a task into the private Git directory of the
    /// worktree just made for it; the worktree's resolved path.
    fn record_task(
        &self,
        main: &Path,
        path: &Path,
        record: &TaskRecord,
    ) -> Result<PathBuf, String> {
        let path = canonical(path)?;
        let common = canonical(&self.git.git_dir(main)?)?;
        record.write(&self.private_dir(&path, &common)?)?;
        Ok(path)
    }

    // ---- submit ---------------------------------------------------------

    fn submit(
        &mut self,
        title: Option<&str>,
        body_file: Option<&Path>,
        draft: bool,
    ) -> Result<(), String> {
        let layout = self.layout()?;
        let Here::Linked(linked) = self.here(&layout)? else {
            return Err(
                "this is the main checkout, which has no task record: a task is submitted from the worktree `cargo xtask agent start` made for it"
                    .to_string(),
            );
        };
        let record = match &linked.record {
            Record::Present(record) => record,
            Record::Absent => {
                return Err(
                    "this worktree has no task record: `cargo xtask agent start` did not create it, and this tooling submits only what it started"
                        .to_string(),
                );
            }
            Record::Unreadable(why) => return Err(why.clone()),
        };
        let path = &linked.worktree.path;
        let branch = record.branch.as_str();
        let reference = branch_ref(branch);

        match self.git.head_branch(path)? {
            Some(head) if head == reference => {}
            Some(head) => {
                return Err(format!(
                    "HEAD is on {}, not on the task's branch {branch}",
                    shown(branch_name(&head))
                ));
            }
            None => {
                return Err(format!(
                    "HEAD is detached, not on the task's branch {branch}"
                ));
            }
        }
        let changes = self.git.changes(path, false)?;
        if !changes.is_empty() {
            return Err(format!(
                "the worktree is not clean; commit or remove:\n{}",
                listing(&changes, 10)
            ));
        }
        let tip = self
            .git
            .commit(path, &reference)?
            .ok_or_else(|| format!("the branch {branch} has no commit"))?;
        // What origin/main was at the last fetch is enough to tell a branch
        // that has nothing on it.
        if self.git.commit(path, &remote_main())?.is_some()
            && self.git.distance(path, &remote_main(), &reference)?.0 == 0
        {
            return Err(format!(
                "{branch} has no commit that {REMOTE}/{MAIN} lacks: there is nothing to submit"
            ));
        }
        let body = match body_file {
            Some(file) => {
                let file = self.cwd.join(file);
                std::fs::read_to_string(&file)
                    .map_err(|e| format!("cannot read the body file {}: {e}", shown_path(&file)))?
            }
            None => BODY.to_string(),
        };
        let title = match title {
            Some(title) => title.to_string(),
            None => self
                .git
                .line(path, &["log", "-1", "--format=%s", &reference])?,
        };
        if title.trim().is_empty() {
            return Err(
                "the pull request needs a title: the last commit has no subject".to_string(),
            );
        }

        let existing = self.forge.pull_request_for_branch(branch)?;
        if let Some(pull) = &existing
            && pull.state == State::Merged
            && pull.head_sha == tip
        {
            return Err(format!(
                "pull request #{} has already merged this branch at {}: `cargo xtask agent finish` cleans up",
                pull.number,
                short(&tip)
            ));
        }

        // Named in full on both sides, so that no push configuration can
        // send the branch anywhere else. Never forced: a remote branch that
        // has commits this one lacks makes the push fail.
        self.git.run(
            path,
            &[
                "push",
                "--set-upstream",
                REMOTE,
                &format!("{reference}:{reference}"),
            ],
        )?;
        self.say(format!("pushed {branch} at {} to {REMOTE}", short(&tip)));

        let pull = match existing {
            Some(pull) if pull.state == State::Open => {
                self.say(format!(
                    "pull request #{} is open for this branch; its title and body stay as they are",
                    pull.number
                ));
                pull
            }
            _ => {
                let pull = self
                    .forge
                    .create_pull_request(branch, &title, &body, draft)?;
                self.say(format!(
                    "opened {}pull request #{} into {MAIN}: {}",
                    if draft { "draft " } else { "" },
                    pull.number,
                    shown(&title)
                ));
                if body_file.is_none() {
                    self.say(
                        "its body is the skeleton of headings: fill it in on the pull request",
                    );
                }
                pull
            }
        };
        if draft {
            self.say(if pull.draft {
                format!(
                    "pull request #{} is a draft and is not marked for integration",
                    pull.number
                )
            } else {
                format!(
                    "pull request #{} is not a draft; --draft changes nothing about it and adds no label",
                    pull.number
                )
            });
        } else {
            if pull.draft {
                self.forge.mark_ready(pull.number)?;
                self.say(format!(
                    "pull request #{} is no longer a draft",
                    pull.number
                ));
            }
            if pull.has_label(LABEL) {
                self.say(format!(
                    "pull request #{} carries the label {LABEL} already",
                    pull.number
                ));
            } else {
                self.forge.add_label(pull.number, LABEL)?;
                self.say(format!(
                    "pull request #{} now carries the label {LABEL}: the task is stated complete",
                    pull.number
                ));
            }
            // The author's decision, made with the author's own credentials
            // and only for the head that was just pushed. The repository's
            // workflow can take a pull request out, never put one in.
            self.await_head(branch, &tip, &pull)?;
            self.forge
                .enable_auto_merge(pull.number, &tip)
                .map_err(|e| {
                    format!(
                        "{e}\nauto-merge was not enabled; once the forge shows {} as the head, `cargo xtask agent submit` again enables it",
                        short(&tip)
                    )
                })?;
            self.say(format!(
                "auto-merge is enabled for pull request #{} at {}: it enters the merge queue when verify has passed on that head",
                pull.number,
                short(&tip)
            ));
        }
        self.say(shown(&pull.url));
        Ok(())
    }

    /// Waits until the forge shows `tip` as the head of the pull request.
    /// A forge learns of a push a moment after it lands; auto-merge asked
    /// for before then would be refused, or would be for the head before.
    fn await_head(&mut self, branch: &str, tip: &str, pull: &PullRequest) -> Result<(), String> {
        if pull.head_sha == tip {
            return Ok(());
        }
        for attempt in 0..HEAD_WAIT_ATTEMPTS {
            if attempt > 0 && self.live {
                std::thread::sleep(HEAD_WAIT_INTERVAL);
            }
            if let Some(found) = self.forge.pull_request_for_branch(branch)?
                && found.number == pull.number
                && found.head_sha == tip
            {
                return Ok(());
            }
        }
        Err(format!(
            "the forge does not show {} as the head of pull request #{} yet; auto-merge was not enabled, and `cargo xtask agent submit` again enables it",
            short(tip),
            pull.number
        ))
    }

    // ---- finish ---------------------------------------------------------

    fn finish(&mut self, task: Option<&TaskName>, keep_worktree: bool) -> Result<(), String> {
        let layout = self.layout()?;
        let main = layout.main.path.clone();
        let name = self.task_name(&layout, task)?;
        let branch = name.branch();
        // With --keep-worktree only the first two steps are taken.
        let steps = if keep_worktree { 2 } else { STEPS.len() };
        let stopped = |step: usize, reason: String| -> String {
            let mut text = format!("{}: {reason}", STEPS[step]);
            if step + 1 < steps {
                text.push_str(&format!(
                    "\nnot attempted: {}",
                    STEPS[step + 1..steps].join("; ")
                ));
            }
            text
        };
        self.say(format!("task {name}, branch {branch}"));

        let merged = self
            .confirm_merge(&main, &branch)
            .map_err(|reason| stopped(0, reason))?;
        self.delete_remote_branch(&branch, &merged)
            .map_err(|reason| stopped(1, reason))?;
        if keep_worktree {
            // The branch cannot be deleted while a worktree has it checked
            // out, and detaching that worktree's HEAD to free it would leave
            // it on no branch at all.
            self.say(format!(
                "kept, as asked: the worktree, and with it the local branch {branch}, which is checked out there"
            ));
            return Ok(());
        }
        // The worktree goes before the branch: Git does not delete a branch
        // that is checked out.
        self.remove_worktree(&main, &name)
            .map_err(|reason| stopped(2, reason))?;
        self.delete_local_branch(&main, &branch, &merged)
            .map_err(|reason| stopped(3, reason))?;
        self.say(format!("task {name} is finished"));
        Ok(())
    }

    /// The task a command is about: the one named, or the one whose worktree
    /// the command runs in.
    fn task_name(&self, layout: &Layout, task: Option<&TaskName>) -> Result<TaskName, String> {
        if let Some(name) = task {
            return Ok(name.clone());
        }
        match self.here(layout)? {
            Here::Main => Err(
                "this is the main checkout: name the task with --task <name>, or run this in the task's worktree"
                    .to_string(),
            ),
            Here::Linked(linked) => match &linked.record {
                Record::Present(record) => Ok(record.name.clone()),
                _ => linked
                    .worktree
                    .branch
                    .as_deref()
                    .and_then(|reference| TaskName::of_branch(branch_name(reference)))
                    .ok_or_else(|| {
                        "this worktree has no task record and is not on a task/<name> branch: name the task with --task <name>"
                            .to_string()
                    }),
            },
        }
    }

    /// The worktree of a task, when it has one: the one whose record names
    /// the task, or the one that has its branch checked out.
    fn worktree_of<'l>(layout: &'l Layout, name: &TaskName) -> Result<Option<&'l Linked>, String> {
        let reference = branch_ref(&name.branch());
        let found: Vec<&Linked> = layout
            .linked
            .iter()
            .filter(|linked| {
                matches!(&linked.record, Record::Present(record) if record.name == *name)
                    || linked.worktree.branch.as_deref() == Some(reference.as_str())
            })
            .collect();
        match found.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one)),
            several => Err(format!(
                "more than one worktree belongs to the task {name}: {}",
                several
                    .iter()
                    .map(|linked| shown_path(&linked.worktree.path))
                    .collect::<Vec<String>>()
                    .join(", ")
            )),
        }
    }

    /// Step one. The evidence is the pull request's own record: after a
    /// squash or a rebase the branch is no ancestor of main, and an ancestor
    /// of main need not have been merged by this pull request.
    fn confirm_merge(&mut self, main: &Path, branch: &str) -> Result<Merged, String> {
        let Some(tip) = self.git.commit(main, &branch_ref(branch))? else {
            return Err(format!("there is no local branch {branch}"));
        };
        let Some(pull) = self.forge.pull_request_for_branch(branch)? else {
            return Err(format!("there is no pull request for {branch}"));
        };
        if pull.head_ref != branch {
            return Err(format!(
                "the forge answered with pull request #{}, which is for {}",
                pull.number,
                shown(&pull.head_ref)
            ));
        }
        if pull.state != State::Merged {
            return Err(format!(
                "pull request #{} is {}, not merged",
                pull.number, pull.state
            ));
        }
        if pull.base_ref != MAIN {
            return Err(format!(
                "pull request #{} was merged into {}, not into {MAIN}",
                pull.number,
                shown(&pull.base_ref)
            ));
        }
        let Some(merge_commit) = pull.merge_commit_sha.as_deref() else {
            return Err(format!(
                "the record of pull request #{} names no merge commit",
                pull.number
            ));
        };
        for id in [merge_commit, pull.head_sha.as_str()] {
            if !git::is_object_id(id) {
                return Err(format!(
                    "the record of pull request #{} names '{}', which is not a commit name",
                    pull.number,
                    id.escape_debug()
                ));
            }
        }
        let remote_tip = self.fetch(main)?;
        if self.git.commit(main, merge_commit)?.is_none()
            || !self.git.test(
                main,
                &["merge-base", "--is-ancestor", merge_commit, &remote_main()],
            )?
        {
            return Err(format!(
                "the merge commit {} of pull request #{} is not on {REMOTE}/{MAIN}, which is at {} after a fetch",
                short(merge_commit),
                pull.number,
                short(&remote_tip)
            ));
        }
        if pull.head_sha != tip {
            return Err(format!(
                "pull request #{} merged {}, but the local branch {branch} is at {}: it may hold commits that were not merged",
                pull.number,
                short(&pull.head_sha),
                short(&tip)
            ));
        }
        self.say(format!(
            "confirmed: pull request #{} is merged as {}, which is on {REMOTE}/{MAIN}, and the head it merged, {}, is the tip of {branch}",
            pull.number,
            short(merge_commit),
            short(&tip)
        ));
        Ok(Merged {
            number: pull.number,
            head: tip,
        })
    }

    /// Step two.
    fn delete_remote_branch(&mut self, branch: &str, merged: &Merged) -> Result<(), String> {
        match self.forge.remote_branch_tip(branch)? {
            None => self.say(format!("remote branch: {REMOTE} has no {branch} any more")),
            Some(tip) if tip == merged.head => match self.forge.delete_remote_branch(branch, &tip) {
                Ok(()) => self.say(format!(
                    "remote branch: deleted {branch} on {REMOTE}; it was at the merged head {}",
                    short(&tip)
                )),
                // The cleanup workflow deletes the same branch when the pull
                // request closes, which is when this runs too. A deletion that
                // lost that race finds the branch gone, which is what it was
                // for; one that failed for any other reason stops here.
                Err(problem) => match self.forge.remote_branch_tip(branch)? {
                    None => self.say(format!(
                        "remote branch: {branch} was deleted on {REMOTE} meanwhile, by someone else"
                    )),
                    Some(_) => return Err(problem),
                },
            },
            Some(tip) => {
                return Err(format!(
                    "{branch} on {REMOTE} is at {}, not at the head {} that pull request #{} merged: commits arrived after the merge, so it is left alone",
                    short(&tip),
                    short(&merged.head),
                    merged.number
                ));
            }
        }
        Ok(())
    }

    /// Step three. A worktree is removed only when this tooling can account
    /// for everything in it.
    fn remove_worktree(&mut self, main: &Path, name: &TaskName) -> Result<(), String> {
        let branch = name.branch();
        let reference = branch_ref(&branch);
        // Read again: the steps before this one took their time.
        let layout = self.layout()?;
        if layout.main.branch.as_deref() == Some(reference.as_str()) {
            return Err(format!(
                "{branch} is checked out in the main checkout, which this tooling never removes"
            ));
        }
        let Some(linked) = Self::worktree_of(&layout, name)? else {
            self.say(format!(
                "worktree: no worktree belongs to {branch}; there is none to remove"
            ));
            return Ok(());
        };
        let path = linked.worktree.path.as_path();
        let stays = |why: String| format!("{} stays: {why}", shown_path(path));
        let record = match &linked.record {
            Record::Present(record) => record,
            Record::Absent => {
                return Err(stays(
                    "it has no task record, so it was not created by this tooling".to_string(),
                ));
            }
            Record::Unreadable(why) => return Err(stays(why.clone())),
        };
        if record.created_by != CREATED_BY {
            return Err(stays(format!(
                "its task record says it was created by '{}', not by this tooling",
                record.created_by.escape_debug()
            )));
        }
        if !record.disposable {
            return Err(stays(
                "its task record does not mark it disposable".to_string(),
            ));
        }
        match linked.worktree.branch.as_deref() {
            Some(head) if head == reference => {}
            Some(head) => {
                return Err(stays(format!(
                    "it is on {}, not on {branch}",
                    shown(branch_name(head))
                )));
            }
            None => {
                return Err(stays(format!(
                    "its HEAD is detached, not on {branch}: it may hold commits no branch has"
                )));
            }
        }
        if let Some(reason) = &linked.worktree.locked {
            return Err(stays(if reason.is_empty() {
                "it is locked".to_string()
            } else {
                format!("it is locked ({})", shown(reason))
            }));
        }

        let (unaccounted, build_output) = self.holdings(path)?;
        if !unaccounted.is_empty() {
            return Err(stays(format!(
                "it holds what this tooling cannot account for:\n{}",
                unaccounted.join("\n")
            )));
        }
        if build_output {
            let directory = path.join(BUILD_OUTPUT);
            // Status says a directory; a link by that name is not followed.
            let is_directory = std::fs::symlink_metadata(&directory)
                .map(|found| found.is_dir())
                .unwrap_or(false);
            if !is_directory {
                return Err(stays(format!("{BUILD_OUTPUT}/ is not a directory")));
            }
            std::fs::remove_dir_all(&directory)
                .map_err(|e| stays(format!("cannot remove {BUILD_OUTPUT}/: {e}")))?;
            self.say(format!(
                "worktree: removed the build output {BUILD_OUTPUT}/"
            ));
            let (unaccounted, build_output) = self.holdings(path)?;
            if build_output || !unaccounted.is_empty() {
                return Err(stays(format!(
                    "it changed while it was being checked:\n{}",
                    unaccounted.join("\n")
                )));
            }
        }

        if self.cwd.starts_with(path) {
            self.leave_for(main)?;
        }
        // Without --force: Git checks once more, and refuses a worktree with
        // changes or untracked files. Ignored files it would delete without
        // a word, which is why they were looked for above.
        self.git
            .run(main, &["worktree", "remove", text_of(path)?])
            .map_err(|e| stays(format!("Git does not remove it, and it is not forced: {e}")))?;
        if path.symlink_metadata().is_ok() {
            return Err(format!(
                "git worktree remove left {} behind",
                shown_path(path)
            ));
        }
        self.say(format!("worktree: removed {}", shown_path(path)));
        Ok(())
    }

    /// What a worktree holds beyond what is committed: the entries this
    /// tooling cannot account for, and whether there is build output.
    fn holdings(&self, path: &Path) -> Result<(Vec<String>, bool), String> {
        let build_output_entry = format!("{BUILD_OUTPUT}/");
        let mut unaccounted = Vec::new();
        let mut build_output = false;
        for change in self.git.changes(path, true)? {
            if change.is_ignored() && change.path == build_output_entry {
                build_output = true;
            } else {
                unaccounted.push(format!("    {}", change.describe()));
            }
        }
        for hidden in self.git.unwatched(path)? {
            unaccounted.push(format!("    unwatched  {}", shown(&hidden)));
        }
        Ok((unaccounted, build_output))
    }

    /// Moves the command, and the process when the command is the process,
    /// out of a directory that is about to go.
    fn leave_for(&mut self, directory: &Path) -> Result<(), String> {
        if self.live {
            std::env::set_current_dir(directory)
                .map_err(|e| format!("cannot change to {}: {e}", shown_path(directory)))?;
        }
        self.cwd = directory.to_path_buf();
        Ok(())
    }

    /// Step four. `git branch -D` is right here and nowhere else: step one
    /// established that everything on the branch is merged, and the branch
    /// is looked at once more to see that it has not moved since.
    fn delete_local_branch(
        &mut self,
        main: &Path,
        branch: &str,
        merged: &Merged,
    ) -> Result<(), String> {
        match self.git.commit(main, &branch_ref(branch))? {
            Some(tip) if tip == merged.head => {}
            Some(tip) => {
                return Err(format!(
                    "{branch} moved to {} while this ran; it was confirmed merged at {}",
                    short(&tip),
                    short(&merged.head)
                ));
            }
            None => return Err(format!("{branch} is gone already")),
        }
        self.git.run(main, &["branch", "-D", branch])?;
        self.say(format!(
            "local branch: deleted {branch}; it was at {}",
            short(&merged.head)
        ));
        Ok(())
    }

    // ---- sync -----------------------------------------------------------

    fn sync(&mut self, update: bool, owner: &str) -> Result<(), String> {
        let layout = self.layout()?;
        let remote_tip = self.fetch(&layout.main.path)?;
        self.say(format!(
            "fetched {REMOTE}: {REMOTE}/{MAIN} is at {}",
            short(&remote_tip)
        ));
        // What goes wrong with one checkout is said and counted, and does
        // not keep the others from being looked at.
        let mut left_behind = 0_u64;
        let forwarded = self.forward_main(&layout.main).unwrap_or_else(|why| {
            self.say(format!("main checkout: not fast-forwarded: {why}"));
            false
        });
        if !forwarded {
            left_behind += 1;
        }
        for linked in &layout.linked {
            let path = shown_path(&linked.worktree.path);
            match &linked.record {
                Record::Present(record) => {
                    let done = self
                        .sync_task(linked, record, update, owner)
                        .unwrap_or_else(|why| {
                            self.say(format!("task {}: {why}", record.name));
                            false
                        });
                    if !done {
                        left_behind += 1;
                    }
                }
                Record::Absent => {
                    self.say(format!("{path}: not created by this tooling; left alone"))
                }
                Record::Unreadable(why) => self.say(format!("{path}: {why}; left alone")),
            }
        }
        if left_behind > 0 {
            return Err(format!(
                "{} could not be brought up to date; the reasons are above",
                plural(left_behind, "checkout")
            ));
        }
        Ok(())
    }

    /// Fast-forwards the main checkout. Returns whether it is now at
    /// `origin/main`, or ahead of it with nothing to fetch.
    fn forward_main(&mut self, main: &Worktree) -> Result<bool, String> {
        let path = main.path.as_path();
        let on = match self.git.head_branch(path)? {
            Some(head) if head == branch_ref(MAIN) => None,
            Some(head) => Some(format!("it is on {}", shown(branch_name(&head)))),
            None => Some("its HEAD is detached".to_string()),
        };
        if let Some(elsewhere) = on {
            self.say(format!(
                "main checkout: not fast-forwarded: {elsewhere}, not on {MAIN}"
            ));
            return Ok(false);
        }
        let (ahead, behind) = self.git.distance(path, &remote_main(), "HEAD")?;
        if behind == 0 {
            self.say(if ahead == 0 {
                format!("main checkout: {MAIN} is at {REMOTE}/{MAIN} already")
            } else {
                format!(
                    "main checkout: {MAIN} has all of {REMOTE}/{MAIN}, and {} of its own",
                    plural(ahead, "commit")
                )
            });
            return Ok(true);
        }
        let changes = self.git.changes(path, false)?;
        if !changes.is_empty() {
            self.say(format!(
                "main checkout: not fast-forwarded, though {} behind {REMOTE}/{MAIN}: it has uncommitted changes or untracked files:\n{}",
                plural(behind, "commit"),
                listing(&changes, 5)
            ));
            return Ok(false);
        }
        if ahead > 0 {
            self.say(format!(
                "main checkout: not fast-forwarded: {MAIN} has {} that {REMOTE}/{MAIN} lacks and is {} behind it, which no fast-forward can join",
                plural(ahead, "commit"),
                plural(behind, "commit")
            ));
            return Ok(false);
        }
        if let Err(why) = self.git.run(path, &["merge", "--ff-only", &remote_main()]) {
            self.say(format!("main checkout: not fast-forwarded: {why}"));
            return Ok(false);
        }
        self.say(format!(
            "main checkout: fast-forwarded {MAIN} by {} to {REMOTE}/{MAIN}",
            plural(behind, "commit")
        ));
        Ok(true)
    }

    /// Reports one task and, when asked and allowed, merges `origin/main`
    /// into it. Returns false when it was to be updated and was not.
    fn sync_task(
        &mut self,
        linked: &Linked,
        record: &TaskRecord,
        update: bool,
        owner: &str,
    ) -> Result<bool, String> {
        let path = linked.worktree.path.as_path();
        let branch = record.branch.as_str();
        let reference = branch_ref(branch);
        let Some(tip) = self.git.commit(path, &reference)? else {
            self.say(format!("task {}: its branch {branch} is gone", record.name));
            return Ok(!update);
        };
        let (ahead, behind) = self.git.distance(path, &remote_main(), &reference)?;
        let report = format!(
            "task {} ({branch}): {} ahead of {REMOTE}/{MAIN}, {} behind",
            record.name,
            plural(ahead, "commit"),
            plural(behind, "commit")
        );
        if !update || behind == 0 {
            self.say(report);
            return Ok(true);
        }
        if record.owner != owner {
            self.say(format!(
                "{report}; not updated: it is owned by {}, not by {}",
                shown(&record.owner),
                shown(owner)
            ));
            return Ok(true);
        }
        // A branch whose work is merged, or is stated complete, is not edited
        // any more. A merge commit on top of it would make its tip something
        // other than the head its pull request has, and `finish` would then
        // rightly refuse it.
        match self.forge.pull_request_for_branch(branch) {
            Ok(Some(pull)) if pull.state == State::Merged && pull.head_sha == tip => {
                self.say(format!(
                    "{report}; not updated: pull request #{} has merged this branch; `cargo xtask agent finish --task {}` cleans up",
                    pull.number, record.name
                ));
                return Ok(true);
            }
            Ok(Some(pull)) if pull.state == State::Open && !pull.draft && pull.has_label(LABEL) => {
                self.say(format!(
                    "{report}; not updated: pull request #{} is marked for integration, which states that the branch is no longer edited",
                    pull.number
                ));
                return Ok(true);
            }
            Ok(_) => {}
            Err(why) => {
                self.say(format!(
                    "{report}; not updated: whether its pull request is merged or marked could not be read: {why}"
                ));
                return Ok(false);
            }
        }
        match self.git.head_branch(path)? {
            Some(head) if head == reference => {}
            _ => {
                self.say(format!(
                    "{report}; not updated: its worktree is not on {branch}"
                ));
                return Ok(false);
            }
        }
        let changes = self.git.changes(path, false)?;
        if !changes.is_empty() {
            self.say(format!(
                "{report}; not updated: its worktree has uncommitted changes or untracked files:\n{}",
                listing(&changes, 5)
            ));
            return Ok(false);
        }

        // A merge, never a rebase: a submitted branch is shared with its
        // pull request.
        let merge = self
            .git
            .finish(path, &["merge", "--no-edit", &remote_main()])?;
        if merge.code == Some(0) {
            let now = self.git.commit(path, &reference)?.unwrap_or_default();
            self.say(format!(
                "{report}; merged {REMOTE}/{MAIN} into it: now at {}",
                short(&now)
            ));
            return Ok(true);
        }
        // The merge did not go through. Whatever it began is taken back, so
        // that the worktree is as it was; and that it is, is looked at, not
        // assumed.
        let conflicts: Vec<String> = self
            .git
            .run(path, &["diff", "--name-only", "--diff-filter=U", "-z"])
            .map(|text| {
                text.split('\0')
                    .filter(|name| !name.is_empty())
                    .map(shown)
                    .collect()
            })
            .unwrap_or_default();
        let taken_back = match self.git.commit(path, "MERGE_HEAD") {
            // Nothing was begun.
            Ok(None) => Ok(()),
            _ => self.git.run(path, &["merge", "--abort"]).map(drop),
        };
        let restored = taken_back.is_ok()
            && self.git.commit(path, &reference)?.as_deref() == Some(tip.as_str())
            && self.git.changes(path, false)?.is_empty();
        if !restored {
            return Err(format!(
                "merging {REMOTE}/{MAIN} into {branch} failed and {} is not as it was: look at it before anything else{}",
                shown_path(path),
                taken_back
                    .err()
                    .map(|e| format!("\n{e}"))
                    .unwrap_or_default()
            ));
        }
        self.say(if conflicts.is_empty() {
            format!(
                "{report}; not updated: the merge failed and was taken back: {}",
                merge.said()
            )
        } else {
            format!(
                "{report}; not updated: merging {REMOTE}/{MAIN} conflicts in {}; the merge was aborted and the worktree is as it was",
                conflicts.join(", ")
            )
        });
        Ok(false)
    }

    // ---- status ---------------------------------------------------------

    fn status(&mut self) -> Result<(), String> {
        let layout = self.layout()?;
        let known = self
            .git
            .commit(&layout.main.path, &remote_main())?
            .is_some();
        if !known {
            self.say(format!(
                "{REMOTE}/{MAIN} is not known here; `cargo xtask agent sync` fetches it"
            ));
        }
        let main = &layout.main;
        // What cannot be read is said in its place and counted; the rest is
        // reported all the same.
        let mut unread = 0_u64;
        let at = self.place(main, known).unwrap_or_else(|why| {
            unread += 1;
            format!("cannot be read: {why}")
        });
        self.say(format!("main checkout  {}", shown_path(&main.path)));
        self.say(format!("    {at}"));

        for linked in &layout.linked {
            let path = shown_path(&linked.worktree.path);
            let record = match &linked.record {
                Record::Present(record) => record,
                Record::Absent => {
                    self.say(format!("worktree  {path}"));
                    self.say("    not created by this tooling");
                    continue;
                }
                Record::Unreadable(why) => {
                    self.say(format!("worktree  {path}"));
                    self.say(format!("    {why}"));
                    continue;
                }
            };
            self.say(format!("task {}  {path}", record.name));
            self.say(format!(
                "    branch {}, owner {}, started {}",
                record.branch,
                shown(&record.owner),
                shown(&record.created_at)
            ));
            let at = self.place(&linked.worktree, known).unwrap_or_else(|why| {
                unread += 1;
                format!("cannot be read: {why}")
            });
            self.say(format!("    {at}"));
            let on_branch =
                linked.worktree.branch.as_deref() == Some(branch_ref(&record.branch).as_str());
            let tip = if on_branch {
                linked.worktree.head.clone()
            } else {
                self.say(format!(
                    "    the worktree is not on {}: submit and finish will refuse",
                    record.branch
                ));
                self.git
                    .commit(&linked.worktree.path, &branch_ref(&record.branch))
                    .unwrap_or(None)
            };
            match self.forge.pull_request_for_branch(&record.branch) {
                Ok(pull) => {
                    for line in advice(record, tip.as_deref(), pull.as_ref()) {
                        self.say(format!("    {line}"));
                    }
                }
                Err(why) => {
                    unread += 1;
                    self.say(format!("    pull request: could not be read: {why}"));
                }
            }
        }
        if unread > 0 {
            return Err(format!(
                "{} of this report could not be read, as said above",
                plural(unread, "part")
            ));
        }
        Ok(())
    }

    /// Where a checkout is: its branch and tip, how far that is from
    /// `origin/main`, and whether anything in it is uncommitted.
    fn place(&self, worktree: &Worktree, remote_known: bool) -> Result<String, String> {
        let path = worktree.path.as_path();
        let head = match (&worktree.branch, &worktree.head) {
            (Some(reference), Some(id)) => {
                format!("on {} at {}", branch_name(reference), short(id))
            }
            (None, Some(id)) => format!("detached at {}", short(id)),
            (_, None) => "without a commit".to_string(),
        };
        let distance = if remote_known && worktree.head.is_some() {
            let (ahead, behind) = self.git.distance(path, &remote_main(), "HEAD")?;
            format!(", {ahead} ahead of {REMOTE}/{MAIN} and {behind} behind")
        } else {
            String::new()
        };
        let changes = self.git.changes(path, false)?;
        let clean = if changes.is_empty() {
            "clean".to_string()
        } else {
            format!("not clean ({} changed or untracked)", changes.len())
        };
        Ok(format!("{head}{distance}, {clean}"))
    }
}

/// What `status` says about a task's pull request, and what can be done
/// next.
fn advice(record: &TaskRecord, tip: Option<&str>, pull: Option<&PullRequest>) -> Vec<String> {
    let Some(pull) = pull else {
        return vec![
            "pull request: none; `cargo xtask agent submit` in the worktree opens one".to_string(),
        ];
    };
    let mut lines = vec![format!(
        "pull request #{}: {}{}  {}",
        pull.number,
        pull.state,
        if pull.draft { ", a draft" } else { "" },
        shown(&pull.url)
    )];
    lines.push(match pull.state {
        State::Open if pull.draft => {
            "a draft is not integrated; `cargo xtask agent submit` makes it ready and marks it"
                .to_string()
        }
        State::Open if pull.has_label(LABEL) => {
            format!("marked for integration with the label {LABEL}")
        }
        State::Open => format!(
            "not marked for integration; `cargo xtask agent submit` adds the label {LABEL}"
        ),
        State::Merged if tip == Some(pull.head_sha.as_str()) => format!(
            "merged at this tip; `cargo xtask agent finish --task {}` cleans up",
            record.name
        ),
        State::Merged => format!(
            "merged at {}, but the branch is at {}: finish will refuse, because the branch may hold commits that were not merged",
            shown(short(&pull.head_sha)),
            tip.map_or("no commit", short)
        ),
        State::Closed => "closed without a merge".to_string(),
    });
    lines
}

/// Runs `cargo xtask agent` with the process's arguments, directory and
/// environment.
pub fn run(args: &[String]) -> Result<u8, String> {
    let environment_owner = std::env::var(OWNER_VARIABLE).ok();
    let command = parse(args, environment_owner.as_deref())
        .map_err(|message| format!("{message}\n\n{USAGE}"))?;
    if command == Command::Help {
        print!("{USAGE}");
        return Ok(0);
    }
    let name = command.name();
    let stopped = |reason: String| -> Result<u8, String> {
        eprintln!("agent {name}: stopped: {reason}");
        Ok(1)
    };
    let git = Git::default();
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(e) => return stopped(format!("cannot tell the current directory: {e}")),
    };
    // The forge works from the main checkout, which no command removes.
    let main = match git.worktrees(&cwd) {
        Ok(worktrees) => match worktrees.into_iter().next() {
            Some(main) if !main.bare => main.path,
            _ => return stopped("this repository has no main checkout".to_string()),
        },
        Err(e) => return stopped(e),
    };
    let mut forge = GhForge::new(git.clone(), main);
    let mut session = match Session::new(git, &mut forge, &cwd, true) {
        Ok(session) => session,
        Err(e) => return stopped(e),
    };
    Ok(session.conclude(command))
}
