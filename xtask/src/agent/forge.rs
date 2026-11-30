//! The forge: where the remote repository and its pull requests live.
//!
//! The commands reach it through [`Forge`] only, so that the tests can put a
//! stand-in there. [`GhForge`] is the real one: pull requests through the
//! GitHub command line `gh`, the remote's branches through Git itself.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::Value as Json;

use super::git::{Git, shown_lines};
use super::{MAIN, REMOTE};

/// Where a pull request stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    // In the order in which one of several pull requests of a branch speaks
    // for it: see `select`.
    Closed,
    Merged,
    Open,
}

impl State {
    fn parse(text: &str) -> Result<Self, String> {
        match text {
            "OPEN" => Ok(Self::Open),
            "CLOSED" => Ok(Self::Closed),
            "MERGED" => Ok(Self::Merged),
            other => Err(format!("unknown pull request state '{other}'")),
        }
    }
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Open => "OPEN",
            Self::Closed => "CLOSED",
            Self::Merged => "MERGED",
        })
    }
}

/// A pull request, as far as this tooling reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub url: String,
    pub state: State,
    pub draft: bool,
    /// The branch it comes from.
    pub head_ref: String,
    /// The commit at the tip of that branch, as the pull request has it. For
    /// a merged pull request this is the head that was merged.
    pub head_sha: String,
    /// The branch it goes into.
    pub base_ref: String,
    /// The commit that put it on the base branch, once merged. After a squash
    /// or a rebase this commit does not descend from `head_sha`.
    pub merge_commit_sha: Option<String>,
    pub labels: Vec<String>,
}

impl PullRequest {
    /// Whether it carries a label. Label names do not differ by case alone.
    pub fn has_label(&self, label: &str) -> bool {
        self.labels
            .iter()
            .any(|name| name.eq_ignore_ascii_case(label))
    }
}

/// What the commands need from the remote repository.
pub trait Forge {
    /// The pull request from a branch of this repository into the main
    /// branch. A branch can have had several: the open one stands for it, or
    /// else a merged one, or else a closed one; the newest of a kind.
    fn pull_request_for_branch(&mut self, branch: &str) -> Result<Option<PullRequest>, String>;

    /// Opens a pull request from a branch, which is already on the remote,
    /// into the main branch.
    fn create_pull_request(
        &mut self,
        branch: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<PullRequest, String>;

    fn add_label(&mut self, number: u64, label: &str) -> Result<(), String>;

    /// Takes a pull request out of the draft state.
    fn mark_ready(&mut self, number: u64) -> Result<(), String>;

    /// Asks the forge to merge a pull request once its required checks have
    /// passed, provided its head is still `head`; with a merge queue on the
    /// main branch, that is when it enters the queue. The request is made
    /// with the caller's own credentials: integrating is the author's
    /// decision, and the repository's workflows can only take it back.
    fn enable_auto_merge(&mut self, number: u64, head: &str) -> Result<(), String>;

    /// The commit a branch of the remote is at now; `None` when the remote
    /// has no such branch.
    fn remote_branch_tip(&mut self, branch: &str) -> Result<Option<String>, String>;

    /// Deletes a branch of the remote, provided it is still at
    /// `expected_tip`. A branch that has moved is an error and stays.
    fn delete_remote_branch(&mut self, branch: &str, expected_tip: &str) -> Result<(), String>;
}

/// The one of a branch's pull requests that stands for it.
pub fn select(pulls: Vec<PullRequest>) -> Option<PullRequest> {
    pulls
        .into_iter()
        .max_by_key(|pull| (pull.state, pull.number))
}

/// The fields asked of `gh` for a pull request.
const FIELDS: &str = "number,url,state,isDraft,headRefName,headRefOid,baseRefName,mergeCommit,labels,isCrossRepository";

/// Reads one pull request from what `gh --json` prints. A field that is
/// missing is an error: nothing is decided on half a record.
fn pull_request(value: &Json) -> Result<PullRequest, String> {
    let text = |key: &str| -> Result<String, String> {
        value[key]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("the pull request record has no '{key}'"))
    };
    let labels = value["labels"]
        .as_array()
        .ok_or("the pull request record has no 'labels'")?
        .iter()
        .map(|label| {
            label["name"]
                .as_str()
                .map(str::to_string)
                .ok_or("the pull request record has a label without a name")
        })
        .collect::<Result<Vec<String>, _>>()?;
    Ok(PullRequest {
        number: value["number"]
            .as_u64()
            .ok_or("the pull request record has no 'number'")?,
        url: text("url")?,
        state: State::parse(&text("state")?)?,
        draft: value["isDraft"]
            .as_bool()
            .ok_or("the pull request record has no 'isDraft'")?,
        head_ref: text("headRefName")?,
        head_sha: text("headRefOid")?,
        base_ref: text("baseRefName")?,
        // Absent until merged.
        merge_commit_sha: value["mergeCommit"]["oid"].as_str().map(str::to_string),
        labels,
    })
}

/// Reads the list `gh pr list --json` prints, leaving out pull requests that
/// come from another repository: a fork can name its branch anything.
fn own_pull_requests(text: &str) -> Result<Vec<PullRequest>, String> {
    let value: Json =
        serde_json::from_str(text).map_err(|e| format!("gh printed no JSON list: {e}"))?;
    let entries = value.as_array().ok_or("gh printed no JSON list")?;
    let mut pulls = Vec::new();
    for entry in entries {
        let foreign = entry["isCrossRepository"]
            .as_bool()
            .ok_or("the pull request record has no 'isCrossRepository'")?;
        if !foreign {
            pulls.push(pull_request(entry)?);
        }
    }
    Ok(pulls)
}

/// GitHub, through `gh` and `git`.
pub struct GhForge {
    git: Git,
    /// A directory of the repository: where `git` and `gh` run.
    dir: PathBuf,
    /// The remote's URL, which tells `gh` which repository is meant. Without
    /// it `gh` chooses among the remotes by rules of its own.
    repository: Option<String>,
}

impl GhForge {
    pub fn new(git: Git, dir: PathBuf) -> Self {
        Self {
            git,
            dir,
            repository: None,
        }
    }

    fn repository(&mut self) -> Result<String, String> {
        if let Some(url) = &self.repository {
            return Ok(url.clone());
        }
        let url = self.git.line(&self.dir, &["remote", "get-url", REMOTE])?;
        if url.is_empty() || url.starts_with('-') {
            return Err(format!("the remote {REMOTE} has no usable URL"));
        }
        self.repository = Some(url.clone());
        Ok(url)
    }

    /// Runs `gh` and returns what it printed. `input` goes to its standard
    /// input.
    fn gh(&self, args: &[&str], input: Option<&str>) -> Result<String, String> {
        // The first two words name the command; the rest can be long.
        let name = args
            .iter()
            .take(2)
            .copied()
            .collect::<Vec<&str>>()
            .join(" ");
        let mut child = Command::new("gh")
            .current_dir(&self.dir)
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1")
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!("cannot run gh, the GitHub command line that pull requests need: {e}")
            })?;
        if let Some(text) = input {
            let mut stdin = child.stdin.take().ok_or("gh has no standard input")?;
            let text = text.to_string();
            std::thread::spawn(move || {
                let _ = stdin.write_all(text.as_bytes());
            });
        }
        let output = child
            .wait_with_output()
            .map_err(|e| format!("gh {name} did not finish: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "gh {name} failed: {}",
                shown_lines(String::from_utf8_lossy(&output.stderr).trim())
            ));
        }
        String::from_utf8(output.stdout).map_err(|_| format!("gh {name} printed no text"))
    }

    fn view(&mut self, pull: &str) -> Result<PullRequest, String> {
        let repository = self.repository()?;
        let text = self.gh(
            &["pr", "view", pull, "--repo", &repository, "--json", FIELDS],
            None,
        )?;
        let value: Json =
            serde_json::from_str(&text).map_err(|e| format!("gh printed no JSON: {e}"))?;
        pull_request(&value)
    }
}

impl Forge for GhForge {
    fn pull_request_for_branch(&mut self, branch: &str) -> Result<Option<PullRequest>, String> {
        let repository = self.repository()?;
        let text = self.gh(
            &[
                "pr",
                "list",
                "--repo",
                &repository,
                "--head",
                branch,
                "--base",
                MAIN,
                "--state",
                "all",
                "--limit",
                "100",
                "--json",
                FIELDS,
            ],
            None,
        )?;
        let pulls = own_pull_requests(&text)?
            .into_iter()
            .filter(|pull| pull.head_ref == branch && pull.base_ref == MAIN)
            .collect();
        Ok(select(pulls))
    }

    fn create_pull_request(
        &mut self,
        branch: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<PullRequest, String> {
        let repository = self.repository()?;
        let mut args = vec![
            "pr",
            "create",
            "--repo",
            &repository,
            "--head",
            branch,
            "--base",
            MAIN,
            "--title",
            title,
            "--body-file",
            "-",
        ];
        if draft {
            args.push("--draft");
        }
        let printed = self.gh(&args, Some(body))?;
        // `gh` prints the address of the pull request it opened, last.
        let url = printed
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .ok_or("gh pr create printed no address")?
            .to_string();
        self.view(&url)
    }

    fn add_label(&mut self, number: u64, label: &str) -> Result<(), String> {
        let repository = self.repository()?;
        let number = number.to_string();
        self.gh(
            &[
                "pr",
                "edit",
                &number,
                "--repo",
                &repository,
                "--add-label",
                label,
            ],
            None,
        )
        .map(drop)
        .map_err(|e| {
            format!(
                "{e}\nshould the repository have no label '{label}' yet, `gh label create {label}` makes it"
            )
        })
    }

    fn mark_ready(&mut self, number: u64) -> Result<(), String> {
        let repository = self.repository()?;
        let number = number.to_string();
        self.gh(&["pr", "ready", &number, "--repo", &repository], None)
            .map(drop)
    }

    fn enable_auto_merge(&mut self, number: u64, head: &str) -> Result<(), String> {
        let repository = self.repository()?;
        let number = number.to_string();
        // With a merge queue the queue decides how to merge; the method is
        // required by the command and not used.
        self.gh(
            &[
                "pr",
                "merge",
                &number,
                "--repo",
                &repository,
                "--auto",
                "--squash",
                "--match-head-commit",
                head,
            ],
            None,
        )
        .map(drop)
    }

    fn remote_branch_tip(&mut self, branch: &str) -> Result<Option<String>, String> {
        self.git.remote_branch_tip(&self.dir, REMOTE, branch)
    }

    fn delete_remote_branch(&mut self, branch: &str, expected_tip: &str) -> Result<(), String> {
        self.git
            .delete_remote_branch(&self.dir, REMOTE, branch, expected_tip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `gh pr list --json` prints for one pull request.
    fn listed(number: u64, state: &str, extra: &str) -> String {
        format!(
            r#"{{"baseRefName":"main","headRefName":"task/alpha","headRefOid":"{head}",
                "isCrossRepository":false,"isDraft":false,
                "labels":[{{"id":"L_1","name":"integrate","description":"","color":"0e8a16"}}],
                "mergeCommit":null,"number":{number},"state":"{state}",
                "url":"https://example.com/owner/repo/pull/{number}"{extra}}}"#,
            head = "b".repeat(40),
        )
    }

    #[test]
    fn a_pull_request_is_read_from_what_gh_prints() {
        let text = format!("[{}]", listed(7, "OPEN", ""));
        let pulls = own_pull_requests(&text).unwrap();
        assert_eq!(
            pulls,
            [PullRequest {
                number: 7,
                url: "https://example.com/owner/repo/pull/7".to_string(),
                state: State::Open,
                draft: false,
                head_ref: "task/alpha".to_string(),
                head_sha: "b".repeat(40),
                base_ref: "main".to_string(),
                merge_commit_sha: None,
                labels: vec!["integrate".to_string()],
            }]
        );
        assert!(pulls[0].has_label("integrate") && pulls[0].has_label("Integrate"));
        assert!(!pulls[0].has_label("integrated"));

        let merged = listed(8, "MERGED", "").replace(
            "\"mergeCommit\":null",
            &format!("\"mergeCommit\":{{\"oid\":\"{}\"}}", "c".repeat(40)),
        );
        let pulls = own_pull_requests(&format!("[{merged}]")).unwrap();
        assert_eq!(pulls[0].state, State::Merged);
        assert_eq!(pulls[0].merge_commit_sha, Some("c".repeat(40)));
        assert_eq!(pulls[0].state.to_string(), "MERGED");

        assert_eq!(own_pull_requests("[]").unwrap(), Vec::new());
    }

    #[test]
    fn a_pull_request_from_a_fork_is_left_out() {
        let foreign = listed(9, "OPEN", "")
            .replace("\"isCrossRepository\":false", "\"isCrossRepository\":true");
        let text = format!("[{foreign},{}]", listed(4, "CLOSED", ""));
        let pulls = own_pull_requests(&text).unwrap();
        assert_eq!(pulls.len(), 1);
        assert_eq!(pulls[0].number, 4);
    }

    #[test]
    fn half_a_record_is_an_error() {
        let whole = listed(7, "OPEN", "");
        for (from, to) in [
            ("\"number\":7,", ""),
            ("\"state\":\"OPEN\",", ""),
            ("\"OPEN\"", "\"DRAFT\""),
            ("\"isDraft\":false,", ""),
            ("\"isCrossRepository\":false,", ""),
            ("\"headRefOid\"", "\"headOid\""),
            ("\"name\":\"integrate\",", ""),
            ("\"baseRefName\":\"main\",", ""),
        ] {
            assert!(whole.contains(from), "the sample has no {from}");
            let text = format!("[{}]", whole.replacen(from, to, 1));
            assert!(own_pull_requests(&text).is_err(), "accepted: {text}");
        }
        assert!(own_pull_requests("{}").is_err());
        assert!(own_pull_requests("not json").is_err());
    }

    #[test]
    fn the_open_pull_request_stands_for_its_branch() {
        let pull = |number: u64, state: State| PullRequest {
            number,
            url: String::new(),
            state,
            draft: false,
            head_ref: "task/alpha".to_string(),
            head_sha: "b".repeat(40),
            base_ref: "main".to_string(),
            merge_commit_sha: None,
            labels: Vec::new(),
        };
        let chosen = |pulls: Vec<PullRequest>| select(pulls).map(|pull| pull.number);
        assert_eq!(chosen(Vec::new()), None);
        // Open before anything else, however old.
        assert_eq!(
            chosen(vec![
                pull(9, State::Merged),
                pull(3, State::Open),
                pull(12, State::Closed)
            ]),
            Some(3)
        );
        // Merged before closed: a later pull request that was closed unmerged
        // does not hide the merge.
        assert_eq!(
            chosen(vec![pull(5, State::Merged), pull(9, State::Closed)]),
            Some(5)
        );
        // The newest of a kind.
        assert_eq!(
            chosen(vec![pull(5, State::Merged), pull(8, State::Merged)]),
            Some(8)
        );
        assert_eq!(
            chosen(vec![pull(2, State::Closed), pull(1, State::Closed)]),
            Some(2)
        );
    }
}
