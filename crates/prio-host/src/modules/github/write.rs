//! The write side of GitHub. Every write is an external effect, and all five
//! go the same way:
//!
//! 1. The arguments and the capability are checked. Nothing has happened yet.
//! 2. The ledger is asked about the key. A confirmed write with the same
//!    content is answered from the ledger; a key that stands for another
//!    write is refused; a key whose outcome is not known is refused until the
//!    program has settled it. None of these sends anything.
//! 3. The run's budget for the repository is checked.
//! 4. What must hold before the write is read from GitHub: that the name
//!    still means the repository, that the number names an Issue of it where
//!    an Issue is meant, and that the object has not changed since
//!    `expect_updated_at`.
//! 5. The intention is recorded. If that fails, nothing is sent.
//! 6. The request is sent, once.
//! 7. What became of it is recorded: confirmed with its result, failed, or
//!    unknown. If *that* fails, the record is still the intention, which
//!    reads as unknown later, unless the ledger wrote the outcome and failed
//!    only in making it last. The request is not sent again.
//!
//! The keys are the program's own: the ledger keeps them under the program's
//! namespace and subagent ([`scope`]). `effects.get` shows a record only to a
//! run that holds a capability for the record's repository, and
//! `effects.settle` needs the capability that sends the write.

use prio_lang::doc::is_name;
use prio_rt::api::{self, Effect};
use serde_json::{Map, Value as Json, json};

use super::read::{
    belongs, is_of, is_pull_request, not_an_issue, status_error, unexpected, unreachable,
};
use super::transport::{Request, Response, TransportError};
use super::{GitHub, Options, Repo, number_arg, repo_arg};
use crate::effects::{EffectRecord, EffectState};
use crate::error::{HostError, arg_str};
use crate::modules::Context;
use crate::modules::core::sha256_hex;
use crate::policy::Authority;

/// Longest idempotency key, in characters.
const MAX_KEY: usize = 200;

/// The statuses by which GitHub says that it did not carry a request out.
/// Any other status that is not a success leaves the outcome open.
const REJECTED: [u16; 8] = [400, 401, 403, 404, 409, 410, 422, 429];

/// A write that has been checked and not yet sent.
struct Write<'a> {
    /// The function, which is also the kind of effect.
    kind: &'static str,
    repo: Repo<'a>,
    /// The Issue or pull request the write applies to, unless it creates one.
    number: Option<i64>,
    key: &'a str,
    method: &'static str,
    path: String,
    /// The body that is sent, and with the kind and the target what the key
    /// stands for.
    content: Map<String, Json>,
    expect_updated_at: Option<&'a str>,
    /// What the write is, for messages.
    doing: String,
}

impl Write<'_> {
    fn target(&self) -> String {
        match self.number {
            Some(number) => format!("{}#{number}", self.repo.full),
            None => self.repo.full.to_string(),
        }
    }

    /// Whether the write goes through the Issues API, which serves pull
    /// requests too.
    fn on_an_issue(&self) -> bool {
        matches!(self.kind, "github.issue_update" | "github.issue_comment")
    }
}

/// JSON in one fixed form: the fields of every record in the order of their
/// names, nothing between the tokens.
fn canonical(value: &Json, out: &mut String) {
    match value {
        Json::Object(fields) => {
            let mut names: Vec<&String> = fields.keys().collect();
            names.sort_unstable();
            out.push('{');
            for (index, name) in names.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Json::String(name.clone()).to_string());
                out.push(':');
                canonical(&fields[name], out);
            }
            out.push('}');
        }
        Json::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// What a key stands for, as text: the kind of write, what it applies to and
/// the content that is sent.
fn canonical_request(kind: &str, target: &str, content: &Map<String, Json>) -> String {
    let mut out = String::new();
    canonical(
        &json!({ "kind": kind, "target": target, "content": content }),
        &mut out,
    );
    out
}

pub(super) fn request_hash(kind: &str, target: &str, content: &Map<String, Json>) -> String {
    sha256_hex(canonical_request(kind, target, content).as_bytes())
}

/// The `key` of a write's options.
fn key_of<'a>(options: &Options<'a>) -> Result<&'a str, HostError> {
    let key = options.required("key")?;
    if key.chars().count() > MAX_KEY {
        return Err(options.wrong("key", &format!("at most {MAX_KEY} characters long")));
    }
    Ok(key)
}

fn nothing_to_change(function: &str, index: usize, fields: &str) -> HostError {
    HostError::new(
        "host.bad_argument",
        format!(
            "argument {} of '{}' names nothing to change; give {}",
            index + 1,
            function,
            fields
        ),
    )
}

fn issue_create<'a>(args: &'a [Json], context: &Context<'_>) -> Result<Write<'a>, HostError> {
    const FUNCTION: &str = "github.issue_create";
    let repo = repo_arg(args, 0, FUNCTION)?;
    context
        .authority
        .require("github.issues", Some(repo.full))?;
    let options = Options::new(args, 1, FUNCTION, &["key", "title", "body", "labels"])?;
    let key = key_of(&options)?;
    let mut content = Map::new();
    content.insert("title".to_string(), json!(options.required("title")?));
    if let Some(body) = options.text("body")? {
        content.insert("body".to_string(), json!(body));
    }
    if let Some(mut labels) = options.names("labels")? {
        // Labels are a set: their order and repetitions say nothing.
        labels.sort_unstable();
        labels.dedup();
        if !labels.is_empty() {
            content.insert("labels".to_string(), json!(labels));
        }
    }
    Ok(Write {
        kind: FUNCTION,
        repo,
        number: None,
        key,
        method: "POST",
        path: format!("{}/issues", repo.api()),
        content,
        expect_updated_at: None,
        doing: format!("creating an Issue in {}", repo.full),
    })
}

fn issue_update<'a>(args: &'a [Json], context: &Context<'_>) -> Result<Write<'a>, HostError> {
    const FUNCTION: &str = "github.issue_update";
    let repo = repo_arg(args, 0, FUNCTION)?;
    context
        .authority
        .require("github.issues", Some(repo.full))?;
    let number = number_arg(args, 1, FUNCTION)?;
    let options = Options::new(
        args,
        2,
        FUNCTION,
        &["key", "title", "body", "state", "expect_updated_at"],
    )?;
    let key = key_of(&options)?;
    let mut content = Map::new();
    if let Some(title) = options.name("title")? {
        content.insert("title".to_string(), json!(title));
    }
    if let Some(body) = options.text("body")? {
        content.insert("body".to_string(), json!(body));
    }
    if let Some(state) = options.choice("state", &["open", "closed"])? {
        content.insert("state".to_string(), json!(state));
    }
    if content.is_empty() {
        return Err(nothing_to_change(FUNCTION, 2, "title, body or state"));
    }
    Ok(Write {
        kind: FUNCTION,
        repo,
        number: Some(number),
        key,
        method: "PATCH",
        path: format!("{}/issues/{number}", repo.api()),
        content,
        expect_updated_at: options.name("expect_updated_at")?,
        doing: format!("changing Issue #{number} of {}", repo.full),
    })
}

fn issue_comment<'a>(args: &'a [Json], context: &Context<'_>) -> Result<Write<'a>, HostError> {
    const FUNCTION: &str = "github.issue_comment";
    let repo = repo_arg(args, 0, FUNCTION)?;
    context
        .authority
        .require("github.issues", Some(repo.full))?;
    let number = number_arg(args, 1, FUNCTION)?;
    let options = Options::new(args, 2, FUNCTION, &["key", "body"])?;
    let key = key_of(&options)?;
    let mut content = Map::new();
    content.insert("body".to_string(), json!(options.required("body")?));
    Ok(Write {
        kind: FUNCTION,
        repo,
        number: Some(number),
        key,
        method: "POST",
        path: format!("{}/issues/{number}/comments", repo.api()),
        content,
        expect_updated_at: None,
        doing: format!("commenting on Issue #{number} of {}", repo.full),
    })
}

fn pull_create<'a>(args: &'a [Json], context: &Context<'_>) -> Result<Write<'a>, HostError> {
    const FUNCTION: &str = "github.pull_create";
    let repo = repo_arg(args, 0, FUNCTION)?;
    context.authority.require("github.pulls", Some(repo.full))?;
    let options = Options::new(
        args,
        1,
        FUNCTION,
        &["key", "head", "base", "title", "body", "draft"],
    )?;
    let key = key_of(&options)?;
    let mut content = Map::new();
    content.insert("title".to_string(), json!(options.required("title")?));
    content.insert("head".to_string(), json!(options.required("head")?));
    content.insert("base".to_string(), json!(options.required("base")?));
    if let Some(body) = options.text("body")? {
        content.insert("body".to_string(), json!(body));
    }
    // Always said, so that leaving it out and saying `false` are one write.
    content.insert(
        "draft".to_string(),
        json!(options.flag("draft")?.unwrap_or(false)),
    );
    Ok(Write {
        kind: FUNCTION,
        repo,
        number: None,
        key,
        method: "POST",
        path: format!("{}/pulls", repo.api()),
        content,
        expect_updated_at: None,
        doing: format!("opening a pull request in {}", repo.full),
    })
}

fn pull_update<'a>(args: &'a [Json], context: &Context<'_>) -> Result<Write<'a>, HostError> {
    const FUNCTION: &str = "github.pull_update";
    let repo = repo_arg(args, 0, FUNCTION)?;
    context.authority.require("github.pulls", Some(repo.full))?;
    let number = number_arg(args, 1, FUNCTION)?;
    let options = Options::new(
        args,
        2,
        FUNCTION,
        &["key", "title", "body", "expect_updated_at"],
    )?;
    let key = key_of(&options)?;
    let mut content = Map::new();
    if let Some(title) = options.name("title")? {
        content.insert("title".to_string(), json!(title));
    }
    if let Some(body) = options.text("body")? {
        content.insert("body".to_string(), json!(body));
    }
    if content.is_empty() {
        return Err(nothing_to_change(FUNCTION, 2, "title or body"));
    }
    Ok(Write {
        kind: FUNCTION,
        repo,
        number: Some(number),
        key,
        method: "PATCH",
        path: format!("{}/pulls/{number}", repo.api()),
        content,
        expect_updated_at: options.name("expect_updated_at")?,
        doing: format!("changing pull request #{number} of {}", repo.full),
    })
}

/// The answer to a program for a write whose result is known.
fn reply(result: &Json, replayed: bool) -> Json {
    json!({
        "key": result.get("key"),
        "number": result.get("number"),
        "url": result.get("url"),
        "updated_at": result.get("updated_at"),
        "replayed": replayed,
    })
}

/// The error for a key whose write may or may not have happened.
fn unknown_outcome(record: &EffectRecord) -> HostError {
    let why = match (&record.state, &record.detail) {
        (_, Some(detail)) => detail.clone(),
        (EffectState::Intended, None) => {
            "it was recorded as about to be sent, and what followed was never recorded".to_string()
        }
        (_, None) => "no answer settled it".to_string(),
    };
    HostError::new(
        "effect.unknown_outcome",
        format!(
            "it is not known whether '{}' on {} under the key '{}' happened: {}. Read what is there, then settle the key with effects.settle; until then the write is not sent again",
            record.kind, record.target, record.key, why
        ),
    )
    .with("key", record.key.as_str())
    .with("kind", record.kind.as_str())
    .with("target", record.target.as_str())
    .with("state", record.state.as_str())
}

/// What a 2xx answer says the write produced.
///
/// A status alone does not say that the write happened where it was meant
/// to: the program that runs the requests follows a redirect, and what it
/// then reports is the answer of the place it was sent on to, which for a
/// write can be a mere reading of something else. Only an answer that is
/// about the object in the repository the write was for confirms it.
fn result_of(write: &Write<'_>, response: &Response) -> Result<Json, String> {
    let answer: Json =
        serde_json::from_slice(&response.body).map_err(|_| "its answer is not JSON".to_string())?;
    if !answer.is_object() {
        return Err("its answer is not about one object".to_string());
    }
    if !is_of(&write.repo, &answer) {
        return Err("its answer is not about something in that repository".to_string());
    }
    let url = answer
        .get("html_url")
        .and_then(Json::as_str)
        .ok_or("its answer names no address")?;
    let answered = answer.get("number").and_then(Json::as_i64);
    let number = match write.number {
        // A comment is not numbered like an Issue; the Issue it is on is.
        Some(number) if write.kind == "github.issue_comment" => number,
        Some(number) if answered == Some(number) => number,
        Some(_) => return Err("its answer is about another number".to_string()),
        None => answered
            .filter(|number| *number > 0)
            .ok_or("its answer names no number")?,
    };
    Ok(json!({
        "key": write.key,
        "number": number,
        "url": url,
        "updated_at": answer.get("updated_at").and_then(Json::as_str),
    }))
}

/// What became of a write that was handed to the transport.
enum Outcome {
    Confirmed(Json),
    /// GitHub said no, or nothing was sent.
    Failed(HostError, String),
    Unknown(String),
}

fn outcome_of(write: &Write<'_>, sent: Result<Response, TransportError>) -> Outcome {
    match sent {
        Ok(response) if (200..300).contains(&response.status) => {
            match result_of(write, &response) {
                Ok(result) => Outcome::Confirmed(result),
                // The write happened, but what it made cannot be told from
                // the answer; that is for a readback to establish.
                Err(problem) => Outcome::Unknown(format!(
                    "GitHub answered {}, but {problem}",
                    response.status
                )),
            }
        }
        Ok(response) if REJECTED.contains(&response.status) => {
            let error = status_error(&response, &write.doing);
            let detail = format!("GitHub answered {}", response.status);
            Outcome::Failed(error, detail)
        }
        Ok(response) => Outcome::Unknown(format!(
            "GitHub answered {}, which does not say whether the write happened",
            response.status
        )),
        Err(error @ TransportError::NoResponse(_)) => Outcome::Unknown(error.to_string()),
        Err(error @ TransportError::Unavailable(_)) => {
            let detail = format!("not sent: {error}");
            Outcome::Failed(unreachable(&write.doing, &error), detail)
        }
    }
}

/// The number at the end of a target such as `example-org/alpha#12`.
fn target_number(target: &str) -> Option<i64> {
    target.rsplit_once('#')?.1.parse().ok()
}

/// Where a run's effects are kept in the ledger: under its program, named by
/// the namespace and the subagent of the manifest the host verified before
/// the run began. A key is a program's own, so the records of one program
/// are never read, replayed or settled by another.
fn scope(context: &Context<'_>) -> Result<String, HostError> {
    let program = context.manifest.get("program");
    let namespace = program
        .and_then(|program| program.get("namespace"))
        .and_then(Json::as_str);
    let subagent = program
        .and_then(|program| program.get("subagent"))
        .and_then(|subagent| subagent.get("name"))
        .and_then(Json::as_str);
    match (namespace, subagent) {
        // A name holds no `/`, so the scope says which part is which.
        (Some(namespace), Some(subagent)) if is_name(namespace) && is_name(subagent) => {
            Ok(format!("{namespace}/{subagent}"))
        }
        _ => Err(HostError::new(
            "effect.ledger_unavailable",
            "the effect ledger cannot be used: the run's manifest does not name its program, and the ledger keeps a program's keys under that name",
        )),
    }
}

/// What sending a recorded write needs: the capability of the function that
/// made the record, which the interface's table names, and the repository
/// the write is for. Nothing, for a record of something else.
fn needs(record: &EffectRecord) -> Option<(&'static str, &str)> {
    let function = api::host_function(&record.kind).filter(|function| {
        function.name.starts_with("github.") && function.effect == Effect::External
    })?;
    let repository = record
        .target
        .split_once('#')
        .map_or(record.target.as_str(), |(repository, _)| repository);
    Some((function.capability, repository))
}

/// Whether a run may see a record: it holds a capability for the record's
/// repository, to read there or to write there as the record's write does.
fn visible(record: &EffectRecord, authority: &Authority) -> bool {
    needs(record).is_some_and(|(class, repository)| {
        authority.require("github.read", Some(repository)).is_ok()
            || authority.require(class, Some(repository)).is_ok()
    })
}

impl GitHub {
    pub(super) fn write(
        &mut self,
        function: &str,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        let write = match function {
            "github.issue_create" => issue_create(args, context)?,
            "github.issue_update" => issue_update(args, context)?,
            "github.issue_comment" => issue_comment(args, context)?,
            "github.pull_create" => pull_create(args, context)?,
            _ => pull_update(args, context)?,
        };
        let scope = scope(context)?;
        self.perform(&scope, write)
    }

    fn perform(&mut self, scope: &str, write: Write<'_>) -> Result<Json, HostError> {
        let target = write.target();
        let request_hash = request_hash(write.kind, &target, &write.content);

        let mut attempts = 1;
        if let Some(record) = self.ledger.get(scope, write.key)? {
            if record.request_hash != request_hash {
                return Err(HostError::new(
                    "effect.key_reused",
                    format!(
                        "the key '{}' already stands for '{}' on {}, with other content; a key stands for one write",
                        record.key, record.kind, record.target
                    ),
                )
                .with("key", record.key.as_str())
                .with("kind", record.kind.as_str())
                .with("target", record.target.as_str())
                .with("state", record.state.as_str()));
            }
            match record.state {
                EffectState::Confirmed => {
                    return match &record.result {
                        Some(result)
                            if result.get("number").is_some_and(Json::is_i64)
                                && result.get("url").is_some_and(Json::is_string) =>
                        {
                            Ok(reply(result, true))
                        }
                        _ => Err(HostError::new(
                            "effect.ledger_corrupt",
                            format!(
                                "the ledger says the key '{}' is confirmed but holds no usable result for it",
                                record.key
                            ),
                        )),
                    };
                }
                EffectState::Intended | EffectState::Unknown => {
                    return Err(unknown_outcome(&record));
                }
                // GitHub said no, or nothing was sent: it may be tried again.
                EffectState::Failed => attempts = record.attempts.saturating_add(1),
            }
        }

        // Names of repositories do not differ by case; neither does a budget.
        let repository = write.repo.full.to_ascii_lowercase();
        let sent = self.writes_sent.get(&repository).copied().unwrap_or(0);
        if sent >= self.max_writes_per_repository {
            return Err(HostError::new(
                "effect.budget_exceeded",
                format!(
                    "this run has sent {} writes to {}, which is all it may send there",
                    sent, write.repo.full
                ),
            )
            .with("repository", write.repo.full)
            .with("limit", self.max_writes_per_repository));
        }

        self.precondition(&write)?;

        let mut record = EffectRecord {
            scope: scope.to_string(),
            key: write.key.to_string(),
            kind: write.kind.to_string(),
            target,
            request_hash,
            state: EffectState::Intended,
            result: None,
            attempts,
            detail: None,
        };
        // Durably, before anything leaves. If this fails, nothing is sent.
        self.ledger.put(&record)?;

        let sent = self.transport.send(&Request {
            method: write.method.to_string(),
            path: write.path.clone(),
            body: Some(Json::Object(write.content.clone())),
        });
        // A request the transport provably did not send is not a write sent.
        if !matches!(sent, Err(TransportError::Unavailable(_))) {
            *self.writes_sent.entry(repository).or_insert(0) += 1;
        }

        let answer = match outcome_of(&write, sent) {
            Outcome::Confirmed(result) => {
                record.state = EffectState::Confirmed;
                let answer = reply(&result, false);
                record.result = Some(result);
                Ok(answer)
            }
            Outcome::Failed(error, detail) => {
                record.state = EffectState::Failed;
                record.detail = Some(detail);
                Err(error)
            }
            Outcome::Unknown(why) => {
                record.state = EffectState::Unknown;
                record.detail = Some(why);
                Err(unknown_outcome(&record))
            }
        };
        if let Err(mut error) = self.ledger.put(&record) {
            // The record is still the intention, unless the ledger wrote the
            // outcome and failed only in making it last. An intention reads as
            // unknown from now on, which is the safe side. Either way the
            // request is not sent again here.
            error.message = format!(
                "{}: the outcome ('{}') could not be recorded for certain, so the key '{}' reads as unknown unless the record was written after all: {}",
                write.doing,
                record.state.as_str(),
                record.key,
                error.message
            );
            error = error
                .with("key", record.key.as_str())
                .with("kind", record.kind.as_str())
                .with("target", record.target.as_str())
                .with("outcome", record.state.as_str());
            if let Some(result) = record.result {
                error = error.with("result", result);
            }
            return Err(error);
        }
        answer
    }

    /// Reads from GitHub what must hold before a write is sent. A failure
    /// here means nothing was recorded and nothing was written.
    fn precondition(&mut self, write: &Write<'_>) -> Result<(), HostError> {
        // The name must still mean the repository the capability is for.
        self.know(&write.repo, &write.doing)?;
        let Some(number) = write.number else {
            return Ok(());
        };
        // The Issues API changes pull requests as readily as Issues. The
        // capability for Issues does not cover pull requests, so a write
        // through that API first makes sure of what the number names.
        if !write.on_an_issue() && write.expect_updated_at.is_none() {
            return Ok(());
        }
        let path = if write.on_an_issue() {
            format!("{}/issues/{number}", write.repo.api())
        } else {
            format!("{}/pulls/{number}", write.repo.api())
        };
        let current = self.get(&path, &write.doing)?;
        // An Issue that was moved to another repository is answered from
        // there; writing to it would be writing there.
        belongs(&write.repo, &current, &write.doing)?;
        if write.on_an_issue() && is_pull_request(&current) {
            return Err(not_an_issue(&write.doing, number));
        }
        if let Some(expected) = write.expect_updated_at {
            let Some(actual) = current.get("updated_at").and_then(Json::as_str) else {
                return Err(unexpected(
                    &write.doing,
                    "it does not say when the object was last changed",
                ));
            };
            if actual != expected {
                return Err(HostError::new(
                    "github.conflict",
                    format!(
                        "{}: it was last changed at {actual}, not at the {expected} the write expects; nothing was written",
                        write.doing
                    ),
                )
                .with("expected", expected)
                .with("actual", actual));
            }
        }
        Ok(())
    }

    /// `effects.get(key)`: the program's record of a key.
    pub(super) fn effect(
        &mut self,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        let key = arg_str(args, 0, "effects.get")?;
        let scope = scope(context)?;
        Ok(match self.ledger.get(&scope, key)? {
            Some(record) if visible(&record, context.authority) => record.to_value(),
            // A record the run may not see is answered as a key the ledger
            // does not hold: not even that it exists is told.
            _ => Json::Null,
        })
    }

    /// `effects.settle(key, {state, result})`: records what a readback
    /// established about a write whose outcome was not known.
    pub(super) fn settle(
        &mut self,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        const FUNCTION: &str = "effects.settle";
        let key = arg_str(args, 0, FUNCTION)?;
        let options = Options::new(args, 1, FUNCTION, &["state", "result"])?;
        let Some(state) = options.choice("state", &["confirmed", "failed"])? else {
            return Err(options.wrong("state", "given: confirmed or failed"));
        };
        let result = options.record("result")?;
        if state == "failed" && result.is_some() {
            return Err(options.wrong("result", "left out when the state is failed"));
        }
        let scope = scope(context)?;
        let Some(mut record) = self.ledger.get(&scope, key)? else {
            return Err(HostError::new(
                "effect.not_found",
                format!("the ledger holds nothing under the key '{key}'"),
            )
            .with("key", key));
        };
        // Settling decides whether the write may be sent again, or stands
        // for it as sent: it needs the capability that sends it.
        let Some((class, repository)) = needs(&record) else {
            return Err(HostError::new(
                "effect.ledger_corrupt",
                format!(
                    "the effect ledger holds under the key '{key}' a record of '{}', which is not a write this host makes",
                    record.kind
                ),
            ));
        };
        context.authority.require(class, Some(repository))?;
        if !record.state.is_unsettled() {
            return Err(HostError::new(
                "effect.not_unsettled",
                format!(
                    "the key '{}' is {}; only a write whose outcome is not known can be settled",
                    key,
                    record.state.as_str()
                ),
            )
            .with("key", key)
            .with("state", record.state.as_str()));
        }
        if state == "failed" {
            record.state = EffectState::Failed;
            record.result = None;
            record.detail = Some("settled as failed by the program".to_string());
        } else {
            let Some(result) = result else {
                return Err(options.wrong(
                    "result",
                    "given when the state is confirmed: a record with number and url",
                ));
            };
            // The result of a GitHub write, the only kind of effect this
            // ledger holds: what was made or changed, and where it is.
            let number = result
                .get("number")
                .and_then(Json::as_i64)
                .filter(|number| *number > 0);
            let url = result
                .get("url")
                .and_then(Json::as_str)
                .filter(|url| !url.trim().is_empty());
            let updated_at = match result.get("updated_at") {
                None | Some(Json::Null) => Ok(None),
                Some(Json::String(updated_at)) => Ok(Some(updated_at.as_str())),
                Some(_) => Err(options.wrong("result", "a record whose updated_at is a string")),
            }?;
            let (Some(number), Some(url)) = (number, url) else {
                return Err(options.wrong("result", "a record with number and url"));
            };
            // A write on a numbered object produced that object, not another.
            if target_number(&record.target).is_some_and(|expected| expected != number) {
                return Err(options.wrong(
                    "result",
                    &format!("about {}, which this key's write applies to", record.target),
                ));
            }
            record.state = EffectState::Confirmed;
            record.result = Some(json!({
                "key": record.key,
                "number": number,
                "url": url,
                "updated_at": updated_at,
            }));
            record.detail = Some("settled as confirmed by the program".to_string());
        }
        self.ledger.put(&record)?;
        Ok(record.to_value())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(value: Json) -> Map<String, Json> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn a_request_has_one_canonical_form() {
        let first = content(json!({"title": "t", "body": "b", "labels": ["x", "y"]}));
        assert_eq!(
            canonical_request("github.issue_create", "example-org/alpha", &first),
            r#"{"content":{"body":"b","labels":["x","y"],"title":"t"},"kind":"github.issue_create","target":"example-org/alpha"}"#
        );
        // The order in which fields were given says nothing.
        let second = content(json!({"labels": ["x", "y"], "body": "b", "title": "t"}));
        assert_eq!(
            request_hash("github.issue_create", "example-org/alpha", &first),
            request_hash("github.issue_create", "example-org/alpha", &second)
        );
        // Text is written as JSON writes it, so nothing in it can pass for
        // structure.
        let tricky = content(
            json!({"title": "a\",\"kind\":\"x", "n": 1, "f": 1.5, "t": true, "z": null, "deep": {"b": [1, {"d": 2, "c": 3}], "a": ""}}),
        );
        assert_eq!(
            canonical_request("k", "t", &tricky),
            r#"{"content":{"deep":{"a":"","b":[1,{"c":3,"d":2}]},"f":1.5,"n":1,"t":true,"title":"a\",\"kind\":\"x","z":null},"kind":"k","target":"t"}"#
        );
    }

    #[test]
    fn the_hash_tells_writes_apart() {
        let base = content(json!({"title": "t"}));
        let hash = request_hash("github.issue_create", "example-org/alpha", &base);
        assert_eq!(hash.len(), 64);
        assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(
            hash,
            sha256_hex(
                br#"{"content":{"title":"t"},"kind":"github.issue_create","target":"example-org/alpha"}"#
            )
        );
        for (kind, target, other) in [
            (
                "github.pull_create",
                "example-org/alpha",
                json!({"title": "t"}),
            ),
            (
                "github.issue_create",
                "example-org/beta",
                json!({"title": "t"}),
            ),
            (
                "github.issue_create",
                "example-org/alpha",
                json!({"title": "u"}),
            ),
            (
                "github.issue_create",
                "example-org/alpha",
                json!({"title": "t", "body": ""}),
            ),
        ] {
            assert_ne!(hash, request_hash(kind, target, &content(other)));
        }
    }

    #[test]
    fn a_target_ends_with_its_number() {
        assert_eq!(target_number("example-org/alpha#12"), Some(12));
        assert_eq!(target_number("example-org/alpha"), None);
        assert_eq!(target_number("example-org/alpha#"), None);
    }

    #[test]
    fn a_record_needs_the_capability_of_the_write_that_made_it() {
        let record = |kind: &str, target: &str| EffectRecord {
            scope: "test.github/writer".to_string(),
            key: "k".to_string(),
            kind: kind.to_string(),
            target: target.to_string(),
            request_hash: "ab".repeat(32),
            state: EffectState::Unknown,
            result: None,
            attempts: 1,
            detail: None,
        };
        for (kind, target, class) in [
            ("github.issue_create", "example-org/alpha", "github.issues"),
            (
                "github.issue_update",
                "example-org/alpha#4",
                "github.issues",
            ),
            (
                "github.issue_comment",
                "example-org/alpha#4",
                "github.issues",
            ),
            ("github.pull_create", "example-org/alpha", "github.pulls"),
            ("github.pull_update", "example-org/alpha#6", "github.pulls"),
        ] {
            assert_eq!(
                needs(&record(kind, target)),
                Some((class, "example-org/alpha")),
                "{kind}"
            );
        }
        // No write this host sends to GitHub: no capability stands for it.
        for kind in [
            "github.issue",
            "github.issues",
            "agent.invoke",
            "effects.settle",
            "db.exec",
            "",
        ] {
            assert_eq!(needs(&record(kind, "example-org/alpha")), None, "{kind}");
        }
    }
}
