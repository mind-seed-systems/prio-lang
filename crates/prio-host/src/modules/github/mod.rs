//! GitHub: reading repositories and their work-management state, and creating
//! and changing Issues and pull requests.
//!
//! Reads go through complete pagination and come back as compact records
//! (`read`). Writes are external effects: each is recorded in the ledger
//! under the program's idempotency key before it is sent, and afterwards with
//! what became of it (`write`). Everything reaches GitHub through a
//! [`Transport`], so the same code runs against the GitHub command-line
//! program and against scripted responses.
//!
//! This module also serves `effects.*`: those functions are views of the
//! ledger it writes.

mod base64;
mod index;
mod read;
#[cfg(test)]
mod tests;
pub mod transport;
mod write;

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value as Json};

use super::{Context, Module};
use crate::effects::Ledger;
use crate::error::{HostError, arg_record, arg_str, bad_argument};

pub(crate) use index::{IndexObservation, IndexRequest, IndexScan};
pub use transport::{Fixture, FixtureLog, GhCli, Request, Response, Transport, TransportError};

/// The `github` and `effects` namespaces of the host interface.
pub struct GitHub {
    transport: Box<dyn Transport>,
    ledger: Box<dyn Ledger>,
    max_writes_per_repository: u32,
    /// Writes sent in the current run, by repository.
    writes_sent: BTreeMap<String, u32>,
    /// The repositories whose names the current run has seen GitHub answer
    /// to. See `GitHub::know`.
    known: BTreeSet<String>,
}

impl GitHub {
    /// How many writes a run may send to one repository unless the host is
    /// set up otherwise.
    pub const DEFAULT_MAX_WRITES_PER_REPOSITORY: u32 = 5;

    pub fn new(transport: Box<dyn Transport>, ledger: Box<dyn Ledger>) -> GitHub {
        GitHub {
            transport,
            ledger,
            max_writes_per_repository: GitHub::DEFAULT_MAX_WRITES_PER_REPOSITORY,
            writes_sent: BTreeMap::new(),
            known: BTreeSet::new(),
        }
    }

    /// Sets how many writes a run may send to one repository.
    pub fn with_max_writes_per_repository(mut self, limit: u32) -> GitHub {
        self.max_writes_per_repository = limit;
        self
    }
}

impl Module for GitHub {
    fn namespaces(&self) -> &'static [&'static str] {
        &["github", "effects"]
    }

    fn call(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError> {
        let value = match function {
            "github.repos" => self.repos(args, context),
            "github.repo" => self.repo(args, context),
            "github.issues" => self.issues(args, context),
            "github.issue" => self.issue(args, context),
            "github.pulls" => self.pulls(args, context),
            "github.pull" => self.pull(args, context),
            "github.branches" => self.branches(args, context),
            "github.runs" => self.runs(args, context),
            "github.releases" => self.releases(args, context),
            "github.milestones" => self.milestones(args, context),
            "github.projects" => self.projects(args, context),
            "github.file" => self.file(args, context),
            "github.tree" => self.tree(args, context),
            "github.issue_create"
            | "github.issue_update"
            | "github.issue_comment"
            | "github.pull_create"
            | "github.pull_update" => self.write(function, args, context),
            "effects.get" => self.effect(args, context),
            "effects.settle" => self.settle(args, context),
            other => Err(HostError::new(
                "host.unavailable",
                format!("this host does not provide '{other}'"),
            )),
        }?;
        Ok(vec![value])
    }

    fn finish(&mut self) {
        // The budget is per run, and so is what a run has seen for itself.
        self.writes_sent.clear();
        self.known.clear();
    }
}

/// A repository argument, `owner/name`.
///
/// Both parts are limited to characters that stand for themselves in a URL
/// path, so a repository can be written into a request path as it is, and
/// nothing a program passes can change which path that is.
#[derive(Debug, Clone, Copy)]
struct Repo<'a> {
    owner: &'a str,
    name: &'a str,
    /// `owner/name`, as given.
    full: &'a str,
}

impl Repo<'_> {
    /// The repository's path in the API.
    fn api(&self) -> String {
        format!("/repos/{}/{}", self.owner, self.name)
    }
}

/// An account name: letters, digits, `-` and `_`.
fn is_owner(text: &str) -> bool {
    (1..=39).contains(&text.len())
        && !text.starts_with('-')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// A repository name: letters, digits, `-`, `_` and `.`. Not a name that means
/// a directory, and not one that ends in `.git`: no repository is named so,
/// and GitHub takes such a name for the repository without the ending, which
/// would give one repository two names.
fn is_repository_name(text: &str) -> bool {
    (1..=100).contains(&text.len())
        && text != "."
        && text != ".."
        && !text.to_ascii_lowercase().ends_with(".git")
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn owner_arg<'a>(args: &'a [Json], index: usize, function: &str) -> Result<&'a str, HostError> {
    let owner = arg_str(args, index, function)?;
    if is_owner(owner) {
        Ok(owner)
    } else {
        Err(bad_argument(
            function,
            index,
            "the name of an account or organisation",
        ))
    }
}

fn repo_arg<'a>(args: &'a [Json], index: usize, function: &str) -> Result<Repo<'a>, HostError> {
    let full = arg_str(args, index, function)?;
    match full.split_once('/') {
        Some((owner, name)) if is_owner(owner) && is_repository_name(name) => {
            Ok(Repo { owner, name, full })
        }
        _ => Err(bad_argument(
            function,
            index,
            "a repository written as owner/name",
        )),
    }
}

/// The number of an Issue or pull request.
fn number_arg(args: &[Json], index: usize, function: &str) -> Result<i64, HostError> {
    match args.get(index).and_then(Json::as_i64) {
        Some(number) if number > 0 => Ok(number),
        _ => Err(bad_argument(
            function,
            index,
            "the number of an Issue or pull request",
        )),
    }
}

/// A record argument whose fields are fixed. A field that is not among them
/// is an error: a misspelt option must not be ignored.
struct Options<'a> {
    function: &'a str,
    index: usize,
    fields: Option<&'a Map<String, Json>>,
}

impl<'a> Options<'a> {
    fn new(
        args: &'a [Json],
        index: usize,
        function: &'a str,
        allowed: &[&str],
    ) -> Result<Options<'a>, HostError> {
        let fields = arg_record(args, index, function)?;
        if let Some(fields) = fields
            && let Some(unknown) = fields.keys().find(|key| !allowed.contains(&key.as_str()))
        {
            return Err(HostError::new(
                "host.bad_argument",
                format!(
                    "argument {} of '{}' has no field '{}'; its fields are: {}",
                    index + 1,
                    function,
                    unknown,
                    allowed.join(", ")
                ),
            ));
        }
        Ok(Options {
            function,
            index,
            fields,
        })
    }

    /// A field's value. A field that holds nothing is absent.
    fn get(&self, name: &str) -> Option<&'a Json> {
        self.fields
            .and_then(|fields| fields.get(name))
            .filter(|value| !value.is_null())
    }

    fn wrong(&self, name: &str, expected: &str) -> HostError {
        HostError::new(
            "host.bad_argument",
            format!(
                "field '{}' of argument {} of '{}' must be {}",
                name,
                self.index + 1,
                self.function,
                expected
            ),
        )
    }

    fn text(&self, name: &str) -> Result<Option<&'a str>, HostError> {
        match self.get(name) {
            None => Ok(None),
            Some(Json::String(text)) => Ok(Some(text.as_str())),
            Some(_) => Err(self.wrong(name, "a string")),
        }
    }

    /// A string that says something.
    fn name(&self, name: &str) -> Result<Option<&'a str>, HostError> {
        match self.text(name)? {
            Some(text) if text.trim().is_empty() => {
                Err(self.wrong(name, "a string that is not empty"))
            }
            other => Ok(other),
        }
    }

    fn required(&self, name: &str) -> Result<&'a str, HostError> {
        self.name(name)?
            .ok_or_else(|| self.wrong(name, "given: a string that is not empty"))
    }

    fn choice(&self, name: &str, choices: &[&str]) -> Result<Option<&'a str>, HostError> {
        match self.text(name)? {
            Some(text) if !choices.contains(&text) => {
                Err(self.wrong(name, &format!("one of: {}", choices.join(", "))))
            }
            other => Ok(other),
        }
    }

    fn flag(&self, name: &str) -> Result<Option<bool>, HostError> {
        match self.get(name) {
            None => Ok(None),
            Some(Json::Bool(flag)) => Ok(Some(*flag)),
            Some(_) => Err(self.wrong(name, "true or false")),
        }
    }

    fn positive(&self, name: &str) -> Result<Option<usize>, HostError> {
        match self.get(name) {
            None => Ok(None),
            Some(value) => value
                .as_u64()
                .filter(|number| *number > 0)
                .and_then(|number| usize::try_from(number).ok())
                .map(Some)
                .ok_or_else(|| self.wrong(name, "an integer above zero")),
        }
    }

    /// A list of strings that say something. An empty record counts as an
    /// empty list, because an empty Prio table has no shape of its own.
    fn names(&self, name: &str) -> Result<Option<Vec<&'a str>>, HostError> {
        let items: &[Json] = match self.get(name) {
            None => return Ok(None),
            Some(Json::Array(items)) => items.as_slice(),
            Some(Json::Object(fields)) if fields.is_empty() => &[],
            Some(_) => return Err(self.wrong(name, "a list of strings")),
        };
        items
            .iter()
            .map(|item| match item.as_str() {
                Some(text) if !text.trim().is_empty() => Ok(text),
                _ => Err(self.wrong(name, "a list of strings that are not empty")),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    fn record(&self, name: &str) -> Result<Option<&'a Map<String, Json>>, HostError> {
        match self.get(name) {
            None => Ok(None),
            Some(Json::Object(fields)) => Ok(Some(fields)),
            Some(_) => Err(self.wrong(name, "a record")),
        }
    }
}
