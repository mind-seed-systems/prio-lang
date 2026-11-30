//! The task record: what `cargo xtask agent start` writes down about a task.
//!
//! The record is the file `prio-task.json` in the worktree's private Git
//! directory, so it is never part of the tree, is never committed, and goes
//! away with the worktree. It is what tells this tooling that a worktree is
//! its own to remove: a worktree without one was made by someone else.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value as Json};

use super::git::shown_path;

/// The record's file name inside the worktree's private Git directory.
pub const FILE: &str = "prio-task.json";

/// What `created_by` says in a record this tooling wrote.
pub const CREATED_BY: &str = "cargo xtask agent";

/// The prefix of every task branch.
const BRANCH_PREFIX: &str = "task/";

/// The name of a task: lower-case letters, digits and hyphens, and no hyphen
/// first. The branch `task/<name>` and the worktree's directory are named
/// after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskName(String);

impl TaskName {
    pub fn parse(text: &str) -> Result<Self, String> {
        let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let valid = match text.as_bytes() {
            [first, rest @ ..] => allowed(*first) && rest.iter().all(|b| allowed(*b) || *b == b'-'),
            [] => false,
        };
        if valid {
            Ok(Self(text.to_string()))
        } else {
            Err(format!(
                "'{}' is not a task name: use lower-case letters, digits and hyphens, and do not start with a hyphen",
                text.escape_debug()
            ))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The task's branch.
    pub fn branch(&self) -> String {
        format!("{BRANCH_PREFIX}{}", self.0)
    }

    /// The task a branch belongs to, when it is a task branch.
    pub fn of_branch(branch: &str) -> Option<Self> {
        Self::parse(branch.strip_prefix(BRANCH_PREFIX)?).ok()
    }
}

impl std::fmt::Display for TaskName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What is recorded about a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
    pub name: TaskName,
    /// Always `task/<name>`.
    pub branch: String,
    /// The commit of `origin/main` the branch was created from.
    pub base_sha: String,
    /// Who wrote the record; [`CREATED_BY`] for this tooling.
    pub created_by: String,
    /// Whoever started the task, in their own words.
    pub owner: String,
    /// Whether the worktree may be removed once its work is merged.
    pub disposable: bool,
    /// When the task was started, as an RFC 3339 time in UTC.
    pub created_at: String,
}

impl TaskRecord {
    /// A record for a task this tooling starts now.
    pub fn new(name: &TaskName, base_sha: &str, owner: &str, now: SystemTime) -> Self {
        Self {
            name: name.clone(),
            branch: name.branch(),
            base_sha: base_sha.to_string(),
            created_by: CREATED_BY.to_string(),
            owner: owner.to_string(),
            disposable: true,
            created_at: timestamp(now),
        }
    }

    pub fn to_json(&self) -> String {
        // `serde_json` keeps the order of insertion here (`preserve_order`).
        let mut object = Map::new();
        object.insert("name".to_string(), Json::from(self.name.as_str()));
        object.insert("branch".to_string(), Json::from(self.branch.as_str()));
        object.insert("base_sha".to_string(), Json::from(self.base_sha.as_str()));
        object.insert(
            "created_by".to_string(),
            Json::from(self.created_by.as_str()),
        );
        object.insert("owner".to_string(), Json::from(self.owner.as_str()));
        object.insert("disposable".to_string(), Json::from(self.disposable));
        object.insert(
            "created_at".to_string(),
            Json::from(self.created_at.as_str()),
        );
        let mut text = serde_json::to_string_pretty(&Json::Object(object))
            .expect("a map of strings and a boolean is JSON");
        text.push('\n');
        text
    }

    /// Reads a record. Every field has to be there with its type: a record
    /// that cannot be read in full proves nothing about the worktree.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let value: Json = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let field = |key: &str| -> Result<String, String> {
            value
                .get(key)
                .and_then(Json::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("it has no text field '{key}'"))
        };
        let name = TaskName::parse(&field("name")?)?;
        let branch = field("branch")?;
        if branch != name.branch() {
            return Err(format!(
                "it names the branch '{}' for the task '{name}'",
                branch.escape_debug()
            ));
        }
        Ok(Self {
            name,
            branch,
            base_sha: field("base_sha")?,
            created_by: field("created_by")?,
            owner: field("owner")?,
            disposable: value
                .get("disposable")
                .and_then(Json::as_bool)
                .ok_or("it has no true-or-false field 'disposable'")?,
            created_at: field("created_at")?,
        })
    }

    /// Writes the record into a worktree's private Git directory.
    pub fn write(&self, git_dir: &Path) -> Result<(), String> {
        let path = git_dir.join(FILE);
        // Written beside its place and moved into it, so that a record is
        // either whole or absent.
        let unfinished = git_dir.join(format!("{FILE}.new"));
        std::fs::write(&unfinished, self.to_json())
            .and_then(|()| std::fs::rename(&unfinished, &path))
            .map_err(|e| format!("cannot write the task record {}: {e}", shown_path(&path)))
    }

    /// Reads the record in a worktree's private Git directory; `None` when
    /// there is none.
    pub fn read(git_dir: &Path) -> Result<Option<Self>, String> {
        let path = git_dir.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(format!(
                    "cannot read the task record {}: {e}",
                    shown_path(&path)
                ));
            }
        };
        Self::from_json(&text)
            .map(Some)
            .map_err(|e| format!("the task record {} is not usable: {e}", shown_path(&path)))
    }
}

/// A moment as an RFC 3339 time in UTC, to the second.
pub fn timestamp(moment: SystemTime) -> String {
    let seconds = moment
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default();
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // The civil date of a day count, in the proleptic Gregorian calendar.
    // Years are counted from 1 March, which puts the leap day last; an era
    // is the 400-year cycle of 146 097 days.
    let shifted = days + 719_468;
    let (era, day_of_era) = (shifted / 146_097, shifted % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(seconds: u64) -> String {
        timestamp(UNIX_EPOCH + Duration::from_secs(seconds))
    }

    #[test]
    fn task_names_are_lower_case_words() {
        for good in ["a", "7", "fix-parser", "a1-b2--c", "0-day"] {
            assert_eq!(TaskName::parse(good).unwrap().as_str(), good);
        }
        for bad in [
            "",
            "-a",
            "A",
            "fix_parser",
            "fix parser",
            "a/b",
            "a.b",
            "..",
            "é",
            "a\n",
            "--owner",
        ] {
            assert!(TaskName::parse(bad).is_err(), "{bad:?} was accepted");
        }
        let name = TaskName::parse("fix-parser").unwrap();
        assert_eq!(name.branch(), "task/fix-parser");
        assert_eq!(TaskName::of_branch("task/fix-parser"), Some(name));
        assert_eq!(TaskName::of_branch("main"), None);
        assert_eq!(TaskName::of_branch("task/"), None);
        assert_eq!(TaskName::of_branch("task/a/b"), None);
        assert_eq!(TaskName::of_branch("feature/task/a"), None);
    }

    #[test]
    fn a_record_survives_being_written_and_read() {
        let name = TaskName::parse("alpha").unwrap();
        let record = TaskRecord::new(
            &name,
            &"1".repeat(40),
            "a \"quoted\" owner",
            UNIX_EPOCH + Duration::from_secs(951_782_400),
        );
        assert_eq!(record.branch, "task/alpha");
        assert_eq!(record.created_by, CREATED_BY);
        assert!(record.disposable);
        assert_eq!(record.created_at, "2000-02-29T00:00:00Z");
        let text = record.to_json();
        assert_eq!(TaskRecord::from_json(&text).unwrap(), record);
        // The fields come in the order the record is documented in.
        let positions: Vec<usize> = [
            "\"name\"",
            "\"branch\"",
            "\"base_sha\"",
            "\"created_by\"",
            "\"owner\"",
            "\"disposable\"",
            "\"created_at\"",
        ]
        .iter()
        .map(|key| text.find(key).unwrap())
        .collect();
        assert!(positions.is_sorted());
        assert!(text.ends_with("}\n"));
    }

    #[test]
    fn a_record_that_is_not_whole_is_refused() {
        let good = TaskRecord::new(
            &TaskName::parse("alpha").unwrap(),
            &"1".repeat(40),
            "someone",
            UNIX_EPOCH,
        )
        .to_json();
        assert!(TaskRecord::from_json(&good).is_ok());
        for (from, to) in [
            ("\"disposable\": true", "\"disposable\": \"yes\""),
            ("\"disposable\": true,", ""),
            ("\"task/alpha\"", "\"task/beta\""),
            ("\"task/alpha\"", "\"main\""),
            ("\"alpha\"", "\"Not A Name\""),
            ("\"owner\": \"someone\",", ""),
            ("\"created_by\"", "\"made_by\""),
            ("{", "["),
        ] {
            assert!(good.contains(from), "the sample has no {from}");
            let bad = good.replacen(from, to, 1);
            assert!(TaskRecord::from_json(&bad).is_err(), "accepted: {bad}");
        }
        assert!(TaskRecord::from_json("").is_err());
        assert!(TaskRecord::from_json("null").is_err());
    }

    #[test]
    fn moments_are_written_as_utc_dates() {
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(59), "1970-01-01T00:00:59Z");
        assert_eq!(at(86_399), "1970-01-01T23:59:59Z");
        assert_eq!(at(86_400), "1970-01-02T00:00:00Z");
        // Around a leap day in a year divisible by 400, and in one by 4.
        assert_eq!(at(951_782_399), "2000-02-28T23:59:59Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(951_868_800), "2000-03-01T00:00:00Z");
        assert_eq!(at(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(at(1_709_251_200), "2024-03-01T00:00:00Z");
        // The end of a year, and a year that is not a leap year.
        assert_eq!(at(1_767_225_599), "2025-12-31T23:59:59Z");
        assert_eq!(at(1_767_225_600), "2026-01-01T00:00:00Z");
        assert_eq!(at(4_107_542_400), "2100-03-01T00:00:00Z");
    }
}
