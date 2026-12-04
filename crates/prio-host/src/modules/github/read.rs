//! The read side of GitHub: single objects, listings and files.
//!
//! Three rules hold for everything here:
//!
//! * the capability is checked before anything is sent;
//! * a listing is read to its last page, and a listing that cannot be
//!   completed fails as a whole: what did arrive is never returned as if it
//!   were everything;
//! * a result is a compact record with fixed fields, not the object GitHub
//!   sent.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use prio_lang::diag::printable;
use serde_json::{Value as Json, json};

use super::transport::{Request, Response, TransportError, is_request_path};
use super::{GitHub, Options, Repo, base64, number_arg, owner_arg, repo_arg};
use crate::error::{HostError, arg_str, bad_argument};
use crate::modules::Context;

/// Items asked for per page: the most GitHub gives.
pub(super) const PER_PAGE: usize = 100;

/// Pages after which a listing is taken to be broken rather than long.
const MAX_PAGES: usize = 1_000;

/// Longest text of GitHub's own that is put into an error message.
const MAX_SAID: usize = 300;

/// Longest list of GitHub's validation errors that is passed on, as JSON.
const MAX_ERRORS: usize = 8 << 10;

/// The statuses with which what GitHub says is about the request. With any
/// other status it can be about who asks: the account, its address, what its
/// token may do. That is not for a program to know, and what a program knows
/// it may write somewhere public.
const QUOTED: [u16; 5] = [400, 404, 409, 410, 422];

// ----- errors -------------------------------------------------------------

/// Says something to whoever runs the host, on the host's standard error.
fn tell_the_operator(doing: &str, what: &str) {
    eprintln!("{}", operator_line(doing, what));
}

/// The line [`tell_the_operator`] writes. What GitHub said, and a path a
/// program named, are data on a terminal too: every character that is not
/// shown as itself is written as a visible escape.
fn operator_line(doing: &str, what: &str) -> String {
    format!("prio: github: {}", printable(&format!("{doing}: {what}")))
}

/// GitHub could not be asked, or did not answer a request that only reads.
pub(super) fn unreachable(doing: &str, error: &TransportError) -> HostError {
    HostError::new("github.unavailable", format!("{doing}: {error}")).retryable()
}

/// GitHub answered something this host cannot work with.
pub(super) fn unexpected(doing: &str, problem: &str) -> HostError {
    HostError::new(
        "github.error",
        format!("{doing}: GitHub's answer was not understood: {problem}"),
    )
}

pub(super) fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), HostError> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
        return Err(HostError::new("cancelled", "the GitHub scan was cancelled"));
    }
    Ok(())
}

/// GitHub answered with something of another repository. It does that for a
/// repository that was renamed or moved, and for an Issue that was moved to
/// another repository; the program that runs the requests follows it there.
/// A capability is for a name, and what answers elsewhere is not covered.
pub(super) fn moved(doing: &str) -> HostError {
    HostError::new(
        "github.moved",
        format!(
            "{doing}: GitHub answers with something of another repository; what was asked for was renamed or moved, and the host does not follow it there"
        ),
    )
}

/// The repository an object GitHub sent says it is of: the owner and the name
/// in the address the object gives for itself.
fn repository_of(raw: &Json) -> Option<(&str, &str)> {
    let (_, rest) = raw.get("url")?.as_str()?.split_once("/repos/")?;
    let mut parts = rest.split(['/', '?', '#']);
    match (parts.next(), parts.next()) {
        (Some(owner), Some(name)) if !owner.is_empty() && !name.is_empty() => Some((owner, name)),
        _ => None,
    }
}

/// Whether an object GitHub sent is of a repository.
pub(super) fn is_of(repo: &Repo<'_>, raw: &Json) -> bool {
    repository_of(raw).is_some_and(|(owner, name)| {
        owner.eq_ignore_ascii_case(repo.owner) && name.eq_ignore_ascii_case(repo.name)
    })
}

/// Makes sure that an object GitHub sent in answer to a request about a
/// repository is of that repository.
pub(super) fn belongs(repo: &Repo<'_>, raw: &Json, doing: &str) -> Result<(), HostError> {
    match repository_of(raw) {
        Some(_) if is_of(repo, raw) => Ok(()),
        Some(_) => Err(moved(doing)),
        None => Err(unexpected(
            doing,
            "it does not say which repository it is of",
        )),
    }
}

fn shorten(text: &str) -> String {
    let mut shown: String = text.chars().take(MAX_SAID).collect();
    if text.chars().count() > MAX_SAID {
        shown.push('…');
    }
    shown
}

/// What GitHub said about a refusal, when the answer says anything: its
/// message, and its list of what is wrong with the request.
fn said(response: &Response) -> (Option<String>, Option<Json>) {
    match serde_json::from_slice::<Json>(&response.body) {
        Ok(Json::Object(mut body)) => (
            body.get("message").and_then(Json::as_str).map(shorten),
            body.remove("errors")
                .filter(|errors| errors.is_array() && errors.to_string().len() <= MAX_ERRORS),
        ),
        _ => (None, None),
    }
}

fn header_number(response: &Response, name: &str) -> Option<u64> {
    response.header(name)?.trim().parse().ok()
}

/// The error for an answer whose status says the request was not carried
/// out.
pub(super) fn status_error(response: &Response, doing: &str) -> HostError {
    let status = response.status;
    let (message, errors) = said(response);
    let quoted = QUOTED.contains(&status);
    let text = match &message {
        Some(message) if quoted => format!("{doing}: GitHub answered {status} ({message})"),
        Some(message) => {
            tell_the_operator(doing, &format!("GitHub answered {status} ({message})"));
            format!("{doing}: GitHub answered {status}")
        }
        None => format!("{doing}: GitHub answered {status}"),
    };
    // A limit shows in the headers; a secondary limit sometimes only in the
    // message.
    let limited = status == 429
        || (status == 403
            && (response.header("retry-after").is_some()
                || header_number(response, "x-ratelimit-remaining") == Some(0)
                || message
                    .as_deref()
                    .is_some_and(|message| message.to_ascii_lowercase().contains("rate limit"))));
    let mut error = match status {
        404 => HostError::new("github.not_found", text),
        403 | 429 if limited => {
            let mut error = HostError::new("github.rate_limited", text).retryable();
            if let Some(seconds) = header_number(response, "retry-after") {
                error = error.with("retry_after_seconds", seconds);
            }
            if let Some(reset) = header_number(response, "x-ratelimit-reset") {
                error = error.with("rate_limit_reset", reset);
            }
            error
        }
        401 | 403 => HostError::new("github.forbidden", text),
        500..=599 => HostError::new("github.unavailable", text).retryable(),
        _ => HostError::new("github.error", text),
    };
    if quoted
        && error.kind == "github.error"
        && let Some(errors) = errors
    {
        error = error.with("errors", errors);
    }
    error.with("status", status)
}

/// The JSON document of an answer.
pub(super) fn document(response: &Response, doing: &str) -> Result<Json, HostError> {
    serde_json::from_slice(&response.body)
        .map_err(|_| unexpected(doing, "it is not JSON").with("status", response.status))
}

// ----- paths --------------------------------------------------------------

/// Text as one component of a path or a query: every byte that does not
/// stand for itself everywhere in a URL is escaped.
pub(super) fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The reverse of [`encode_component`], for text GitHub escaped.
fn decode_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let digits = bytes.get(at + 1..at + 3)?;
            if !digits.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            out.push(u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A query from names and values. The names are the host's own.
pub(super) fn query(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={}", encode_component(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The segments of a file path inside a repository, escaped. A path that is
/// empty, absolute, or has a segment that is empty or means a directory is
/// not a file path.
fn file_segments(path: &str) -> Option<Vec<String>> {
    if path.is_empty() || path.len() > 4096 {
        return None;
    }
    path.split('/')
        .map(|segment| match segment {
            "" | "." | ".." => None,
            segment => Some(encode_component(segment)),
        })
        .collect()
}

// ----- pagination ---------------------------------------------------------

/// The links of a `Link` header: each target with its relation.
fn links(value: &str) -> Result<Vec<(&str, &str)>, String> {
    let malformed = || "the Link header is malformed".to_string();
    let mut out = Vec::new();
    let mut rest = value.trim();
    while !rest.is_empty() {
        let (target, mut after) = rest
            .strip_prefix('<')
            .and_then(|inside| inside.split_once('>'))
            .ok_or_else(malformed)?;
        let mut relation = "";
        loop {
            after = after.trim_start();
            if let Some(next) = after.strip_prefix(',') {
                after = next;
                break;
            }
            if after.is_empty() {
                break;
            }
            let parameter = after.strip_prefix(';').ok_or_else(malformed)?.trim_start();
            let name_end = parameter.find(['=', ';', ',']).unwrap_or(parameter.len());
            let name = parameter[..name_end].trim();
            let mut value = "";
            after = &parameter[name_end..];
            if let Some(given) = after.strip_prefix('=') {
                let given = given.trim_start();
                if let Some(quoted) = given.strip_prefix('"') {
                    let (inside, tail) = quoted.split_once('"').ok_or_else(malformed)?;
                    value = inside;
                    after = tail;
                } else {
                    let end = given.find([';', ',']).unwrap_or(given.len());
                    value = given[..end].trim();
                    after = &given[end..];
                }
            }
            if name.eq_ignore_ascii_case("rel") {
                relation = value;
            }
        }
        out.push((target, relation));
        rest = after.trim_start();
    }
    Ok(out)
}

/// The query of the next page, if the answer names one.
///
/// Only the query of GitHub's link is taken. The path of the next request
/// stays the one this host built from the arguments it checked, so that the
/// capability decided for the first page covers every page.
fn next_query(response: &Response) -> Result<Option<String>, String> {
    for (name, value) in &response.headers {
        if !name.eq_ignore_ascii_case("link") {
            continue;
        }
        for (target, relation) in links(value)? {
            if relation
                .split_ascii_whitespace()
                .any(|relation| relation.eq_ignore_ascii_case("next"))
            {
                return match target.split_once('?') {
                    Some((_, query)) if !query.is_empty() => Ok(Some(query.to_string())),
                    _ => Err("the link to the next page has no query".to_string()),
                };
            }
        }
    }
    Ok(None)
}

/// Records of a listing, each kept once. The pages of a listing overlap when
/// something is added to it while it is being read.
#[derive(Default)]
struct Distinct {
    seen: HashSet<String>,
    records: Vec<Json>,
}

impl Distinct {
    fn add(&mut self, identity: String, record: Json) {
        if self.seen.insert(identity) {
            self.records.push(record);
        }
    }
}

/// What one item of a listing becomes: nothing, or its identity and record.
type Shaped = Result<Option<(String, Json)>, HostError>;

/// Keeps a record, known by one of its fields. Without that field two
/// records could not be told apart, so a record that lacks it is refused
/// rather than merged with the others.
fn keep(identity: &str, record: Json) -> Shaped {
    match record.get(identity).filter(|value| !value.is_null()) {
        Some(value) => Ok(Some((value.to_string(), record))),
        None => Err(HostError::new(
            "github.error",
            format!("an item of a listing has no '{identity}' to know it by"),
        )),
    }
}

impl GitHub {
    /// Sends a request that changes nothing.
    pub(super) fn ask(
        &mut self,
        method: &str,
        path: &str,
        body: Option<Json>,
        doing: &str,
    ) -> Result<Response, HostError> {
        if !is_request_path(path) {
            return Err(HostError::new(
                "github.error",
                format!("{doing}: the request would not be one the host sends"),
            ));
        }
        self.transport
            .send(&Request {
                method: method.to_string(),
                path: path.to_string(),
                body,
            })
            .map_err(|error| unreachable(doing, &error))
    }

    /// Reads one JSON document. Any status but 200 is an error.
    pub(super) fn get(&mut self, path: &str, doing: &str) -> Result<Json, HostError> {
        let response = self.ask("GET", path, None, doing)?;
        if response.status != 200 {
            return Err(status_error(&response, doing));
        }
        document(&response, doing)
    }

    /// Reads a repository and makes sure that the answer is about it.
    pub(super) fn read_repository(
        &mut self,
        repo: &Repo<'_>,
        doing: &str,
    ) -> Result<Json, HostError> {
        let raw = self.get(&repo.api(), doing)?;
        match raw.get("full_name").and_then(Json::as_str) {
            Some(named) if named.eq_ignore_ascii_case(repo.full) => {
                self.known.insert(repo.full.to_ascii_lowercase());
                Ok(raw)
            }
            Some(_) => Err(moved(doing)),
            None => Err(unexpected(doing, "it does not say which repository it is")),
        }
    }

    /// Makes sure that a name still means the repository it is taken to mean.
    ///
    /// GitHub answers a request for a repository that was renamed or moved
    /// with the repository at its new place, and the program that runs the
    /// requests follows it there without saying so. A capability is for a
    /// name. So before the first request of a run that concerns a repository,
    /// the host asks for the repository itself and compares the name in the
    /// answer; only then does it read or write under that name.
    pub(super) fn know(&mut self, repo: &Repo<'_>, doing: &str) -> Result<(), HostError> {
        if self.known.contains(&repo.full.to_ascii_lowercase()) {
            return Ok(());
        }
        self.read_repository(repo, doing).map(|_| ())
    }

    /// Reads a listing page by page. `visit` receives each page's document
    /// and says whether to go on.
    pub(super) fn walk_cancellable(
        &mut self,
        path: &str,
        first_query: &str,
        doing: &str,
        cancel: Option<&AtomicBool>,
        visit: &mut dyn FnMut(Json) -> Result<bool, HostError>,
    ) -> Result<(), HostError> {
        let mut query = first_query.to_string();
        let mut requested: HashSet<String> = HashSet::new();
        for _ in 0..MAX_PAGES {
            check_cancelled(cancel)?;
            if !requested.insert(query.clone()) {
                return Err(unexpected(
                    doing,
                    "the listing leads back to a page that was already read",
                ));
            }
            let page = format!("{path}?{query}");
            // The query of every page but the first is GitHub's own text.
            if !is_request_path(&page) {
                return Err(unexpected(
                    doing,
                    "the link to the next page is not one the host follows",
                ));
            }
            let response = self.ask("GET", &page, None, doing)?;
            check_cancelled(cancel)?;
            if response.status != 200 {
                return Err(status_error(&response, doing));
            }
            let next = next_query(&response).map_err(|problem| unexpected(doing, &problem))?;
            if !visit(document(&response, doing)?)? {
                return Ok(());
            }
            match next {
                Some(next) => query = next,
                None => return Ok(()),
            }
        }
        Err(unexpected(
            doing,
            &format!("the listing did not end after {MAX_PAGES} pages"),
        ))
    }

    /// Reads every page of a listing whose pages are lists, and shapes each
    /// item.
    fn listing(
        &mut self,
        path: &str,
        pairs: &[(&str, &str)],
        doing: &str,
        shape: &mut dyn FnMut(&Json) -> Shaped,
    ) -> Result<Vec<Json>, HostError> {
        let mut distinct = Distinct::default();
        self.list_pages(path, pairs, doing, None, &mut |item| {
            if let Some((identity, record)) = shape(item)? {
                distinct.add(identity, record);
            }
            Ok(())
        })?;
        Ok(distinct.records)
    }

    /// Visits the items of each page, retaining successful visits even when
    /// the provider cannot finish the listing.
    pub(super) fn list_pages(
        &mut self,
        path: &str,
        pairs: &[(&str, &str)],
        doing: &str,
        cancel: Option<&AtomicBool>,
        visit: &mut dyn FnMut(&Json) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let per_page = PER_PAGE.to_string();
        let mut pairs: Vec<(&str, &str)> = pairs.to_vec();
        pairs.push(("per_page", &per_page));
        self.walk_cancellable(path, &query(&pairs), doing, cancel, &mut |page| {
            let Json::Array(items) = page else {
                return Err(unexpected(doing, "a page of the listing is not a list"));
            };
            for item in &items {
                visit(item)?;
            }
            Ok(true)
        })
    }

    /// Asks the GraphQL API. Returns the `data` of the answer; an answer
    /// that carries errors is an error, whatever data came with it.
    fn graphql(&mut self, query: &str, variables: Json, doing: &str) -> Result<Json, HostError> {
        let body = json!({ "query": query, "variables": variables });
        let response = self.ask("POST", "/graphql", Some(body), doing)?;
        if response.status != 200 {
            return Err(status_error(&response, doing));
        }
        let mut answer = document(&response, doing)?;
        if let Some(first) = answer
            .get("errors")
            .and_then(Json::as_array)
            .and_then(|errors| errors.first())
        {
            // What GitHub says here can name what the host's token may and may
            // not do. The program is told what kind of failure it is.
            if let Some(message) = first.get("message").and_then(Json::as_str) {
                tell_the_operator(
                    doing,
                    &format!("GitHub answered with an error ({})", shorten(message)),
                );
            }
            let text = format!("{doing}: GitHub answered with an error");
            return Err(match first.get("type").and_then(Json::as_str) {
                Some("NOT_FOUND") => HostError::new("github.not_found", text),
                Some("FORBIDDEN" | "INSUFFICIENT_SCOPES") => {
                    HostError::new("github.forbidden", text)
                }
                Some("RATE_LIMITED") => HostError::new("github.rate_limited", text).retryable(),
                _ => HostError::new("github.error", text),
            });
        }
        match answer.get_mut("data").map(Json::take) {
            Some(data) if data.is_object() => Ok(data),
            _ => Err(unexpected(doing, "it carries no data")),
        }
    }

    // ----- repositories ---------------------------------------------------

    pub(super) fn repos(
        &mut self,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        let function = "github.repos";
        let owner = owner_arg(args, 0, function)?;
        context
            .authority
            .require("github.read", Some(&format!("{owner}/*")))?;
        let (records, outcome) = self.owner_repositories(owner, None);
        outcome.map(|()| Json::Array(records))
    }

    /// Returns the repositories actually seen and whether discovery ended.
    /// The public reader returns records only when discovery succeeds.
    pub(super) fn owner_repositories(
        &mut self,
        owner: &str,
        cancel: Option<&AtomicBool>,
    ) -> (Vec<Json>, Result<(), HostError>) {
        self.owner_repositories_checked(owner, cancel, &mut |_| Ok(()))
    }

    pub(super) fn owner_repositories_checked(
        &mut self,
        owner: &str,
        cancel: Option<&AtomicBool>,
        check: &mut dyn FnMut(&Json) -> Result<(), HostError>,
    ) -> (Vec<Json>, Result<(), HostError>) {
        let mut distinct = Distinct::default();
        let outcome = self.discover_repositories(owner, cancel, &mut distinct, check);
        (distinct.records, outcome)
    }

    fn discover_repositories(
        &mut self,
        owner: &str,
        cancel: Option<&AtomicBool>,
        distinct: &mut Distinct,
        check: &mut dyn FnMut(&Json) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let doing = format!("listing the repositories of {owner}");
        // An organisation and a user account are listed in different ways,
        // so the account says first what it is, and that it is the one asked
        // for.
        check_cancelled(cancel)?;
        let account = self.get(&format!("/users/{owner}"), &doing)?;
        match account.get("login").and_then(Json::as_str) {
            Some(login) if login.eq_ignore_ascii_case(owner) => {}
            Some(_) => return Err(moved(&doing)),
            None => return Err(unexpected(&doing, "it does not say which account it is")),
        }
        let organisation = match account.get("type").and_then(Json::as_str) {
            Some("Organization") => true,
            Some("User") => false,
            _ => {
                return Err(unexpected(
                    &doing,
                    "it does not say whether the account is an organisation or a user",
                ));
            }
        };
        // Whether a repository is the owner's, going by its name.
        let owned = |full_name: &str| {
            full_name
                .split_once('/')
                .is_some_and(|(account, _)| account.eq_ignore_ascii_case(owner))
        };
        let ordered = [("sort", "full_name"), ("direction", "asc")];
        // A repository of another owner in a listing of this owner's means
        // that GitHub answered for another account.
        let mut listed = |item: &Json| {
            check(item)?;
            let record = repository(item, &doing)?;
            let name = need_text(&record, "full_name", &doing)?;
            if owned(name) {
                distinct.add(name.to_ascii_lowercase(), record);
                Ok(())
            } else {
                Err(moved(&doing))
            }
        };
        if organisation {
            let pairs = [[("type", "all")].as_slice(), &ordered].concat();
            return self.list_pages(
                &format!("/orgs/{owner}/repos"),
                &pairs,
                &doing,
                cancel,
                &mut listed,
            );
        }
        // What GitHub lists for a user account is its public repositories.
        // The private ones the host may see are among those the host's own
        // account has access to; both listings together are everything.
        let pairs = [[("type", "owner")].as_slice(), &ordered].concat();
        self.list_pages(
            &format!("/users/{owner}/repos"),
            &pairs,
            &doing,
            cancel,
            &mut listed,
        )?;
        let pairs = [
            [
                ("affiliation", "owner,collaborator"),
                ("visibility", "private"),
            ]
            .as_slice(),
            &ordered,
        ]
        .concat();
        // From everything the host's account has access to, the owner's.
        let mut picked = |item: &Json| {
            check(item)?;
            let record = repository(item, &doing)?;
            let name = need_text(&record, "full_name", &doing)?;
            if owned(name) {
                distinct.add(name.to_ascii_lowercase(), record);
            }
            Ok(())
        };
        self.list_pages("/user/repos", &pairs, &doing, cancel, &mut picked)?;
        distinct.records.sort_by_cached_key(|record| {
            record["full_name"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
        });
        Ok(())
    }

    pub(super) fn repo(&mut self, args: &[Json], context: &Context<'_>) -> Result<Json, HostError> {
        let repo = repo_arg(args, 0, "github.repo")?;
        context.authority.require("github.read", Some(repo.full))?;
        let doing = format!("reading the repository {}", repo.full);
        let raw = self.read_repository(&repo, &doing)?;
        repository(&raw, &doing)
    }

    // ----- Issues and pull requests ---------------------------------------

    pub(super) fn issues(
        &mut self,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        let function = "github.issues";
        let repo = repo_arg(args, 0, function)?;
        context.authority.require("github.read", Some(repo.full))?;
        let options = Options::new(args, 1, function, &["state"])?;
        let state = options
            .choice("state", &["open", "closed", "all"])?
            .unwrap_or("open");
        let doing = format!("listing the Issues of {}", repo.full);
        self.know(&repo, &doing)?;
        // In order of creation: what is added while the listing is read
        // arrives at its end and moves nothing that was already read.
        let records = self.listing(
            &format!("{}/issues", repo.api()),
            &[("state", state), ("sort", "created"), ("direction", "asc")],
            &doing,
            // The Issues of the REST API include the pull requests.
            &mut |item| {
                if is_pull_request(item) {
                    Ok(None)
                } else {
                    keep("number", issue(item, &doing)?)
                }
            },
        )?;
        Ok(Json::Array(records))
    }

    pub(super) fn issue(
        &mut self,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        let function = "github.issue";
        let repo = repo_arg(args, 0, function)?;
        context.authority.require("github.read", Some(repo.full))?;
        let number = number_arg(args, 1, function)?;
        let doing = format!("reading Issue #{number} of {}", repo.full);
        self.know(&repo, &doing)?;
        let path = format!("{}/issues/{number}", repo.api());
        let raw = self.get(&path, &doing)?;
        // An Issue that was moved to another repository is answered from
        // there.
        belongs(&repo, &raw, &doing)?;
        if is_pull_request(&raw) {
            return Err(not_an_issue(&doing, number));
        }
        let mut record = issue(&raw, &doing)?;
        let comments = self.listing(&format!("{path}/comments"), &[], &doing, &mut |item| {
            keep("id", comment(item, &doing)?)
        })?;
        record["comment_list"] = Json::Array(comments);
        Ok(record)
    }

    pub(super) fn pulls(
        &mut self,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        let function = "github.pulls";
        let repo = repo_arg(args, 0, function)?;
        context.authority.require("github.read", Some(repo.full))?;
        let options = Options::new(args, 1, function, &["state"])?;
        let state = options
            .choice("state", &["open", "closed", "all"])?
            .unwrap_or("open");
        let doing = format!("listing the pull requests of {}", repo.full);
        self.know(&repo, &doing)?;
        let records = self.listing(
            &format!("{}/pulls", repo.api()),
            &[("state", state), ("sort", "created"), ("direction", "asc")],
            &doing,
            &mut |item| keep("number", pull(item, &doing)?),
        )?;
        Ok(Json::Array(records))
    }

    pub(super) fn pull(&mut self, args: &[Json], context: &Context<'_>) -> Result<Json, HostError> {
        let function = "github.pull";
        let repo = repo_arg(args, 0, function)?;
        context.authority.require("github.read", Some(repo.full))?;
        let number = number_arg(args, 1, function)?;
        let doing = format!("reading pull request #{number} of {}", repo.full);
        self.know(&repo, &doing)?;
        let raw = self.get(&format!("{}/pulls/{number}", repo.api()), &doing)?;
        belongs(&repo, &raw, &doing)?;
        pull(&raw, &doing)
    }

    // ----- other listings -------------------------------------------------

    pub(super) fn branches(
        &mut self,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        let repo = repo_arg(args, 0, "github.branches")?;
        context.authority.require("github.read", Some(repo.full))?;
        let doing = format!("listing the branches of {}", repo.full);
        self.know(&repo, &doing)?;
        let records = self.listing(
            &format!("{}/branches", repo.api()),
            &[],
            &doing,
            &mut |item| keep("name", branch(item, &doing)?),
        )?;
        Ok(Json::Array(records))
    }

    pub(super) fn runs(&mut self, args: &[Json], context: &Context<'_>) -> Result<Json, HostError> {
        let function = "github.runs";
        let repo = repo_arg(args, 0, function)?;
        context.authority.require("github.read", Some(repo.full))?;
        let options = Options::new(args, 1, function, &["branch", "limit"])?;
        let branch = options.name("branch")?;
        let limit = options.positive("limit")?;
        let doing = format!("listing the workflow runs of {}", repo.full);
        self.know(&repo, &doing)?;
        let per_page = limit
            .map_or(PER_PAGE, |limit| limit.min(PER_PAGE))
            .to_string();
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        if let Some(branch) = branch {
            pairs.push(("branch", branch));
        }
        pairs.push(("per_page", &per_page));
        let mut distinct = Distinct::default();
        let mut total: Option<u64> = None;
        self.walk_cancellable(
            &format!("{}/actions/runs", repo.api()),
            &query(&pairs),
            &doing,
            None,
            &mut |page| {
                let Some(items) = page.get("workflow_runs").and_then(Json::as_array) else {
                    return Err(unexpected(&doing, "a page of the listing holds no runs"));
                };
                if total.is_none() {
                    total = page.get("total_count").and_then(Json::as_u64);
                }
                for item in items {
                    let record = run(item, &doing)?;
                    distinct.add(record["id"].to_string(), record);
                }
                Ok(limit.is_none_or(|limit| distinct.records.len() < limit))
            },
        )?;
        let mut records = distinct.records;
        let wanted = limit.unwrap_or(usize::MAX);
        // GitHub says how many runs there are, and stops handing them out
        // after a number of its own. A listing that ended with fewer runs than
        // were asked for, and fewer than GitHub counts, is not what was asked
        // for.
        if records.len() < wanted
            && let Some(total) = total
            && (records.len() as u64) < total
        {
            return Err(HostError::new(
                "github.incomplete",
                format!(
                    "{doing}: GitHub counts {total} runs and listed {}; it hands out only the newest part of a long listing, so ask for no more than that with 'limit'",
                    records.len()
                ),
            )
            .with("total", total)
            .with("listed", records.len()));
        }
        // The newest runs come first: a limit keeps the newest.
        records.truncate(wanted);
        Ok(Json::Array(records))
    }

    pub(super) fn releases(
        &mut self,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        let repo = repo_arg(args, 0, "github.releases")?;
        context.authority.require("github.read", Some(repo.full))?;
        let doing = format!("listing the releases of {}", repo.full);
        self.know(&repo, &doing)?;
        let records = self.listing(
            &format!("{}/releases", repo.api()),
            &[],
            &doing,
            // Two drafts may carry the same tag; the identity is GitHub's own.
            &mut |item| {
                Ok(Some((
                    need_integer(item, "id", &doing)?.to_string(),
                    release(item, &doing)?,
                )))
            },
        )?;
        Ok(Json::Array(records))
    }

    pub(super) fn milestones(
        &mut self,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        let repo = repo_arg(args, 0, "github.milestones")?;
        context.authority.require("github.read", Some(repo.full))?;
        let doing = format!("listing the milestones of {}", repo.full);
        self.know(&repo, &doing)?;
        let records = self.listing(
            &format!("{}/milestones", repo.api()),
            &[("state", "all")],
            &doing,
            &mut |item| keep("number", milestone(item, &doing)?),
        )?;
        Ok(Json::Array(records))
    }

    pub(super) fn projects(
        &mut self,
        args: &[Json],
        context: &Context<'_>,
    ) -> Result<Json, HostError> {
        let owner = owner_arg(args, 0, "github.projects")?;
        context
            .authority
            .require("github.read", Some(&format!("{owner}/*")))?;
        let doing = format!("listing the projects of {owner}");
        let mut cursor: Option<String> = None;
        let mut cursors: HashSet<String> = HashSet::new();
        let mut distinct = Distinct::default();
        for _ in 0..MAX_PAGES {
            let data = self.graphql(
                PROJECTS,
                json!({ "owner": owner, "cursor": cursor }),
                &doing,
            )?;
            let Some(account) = data
                .get("repositoryOwner")
                .filter(|account| account.is_object())
            else {
                return Err(HostError::new(
                    "github.not_found",
                    format!("{doing}: GitHub knows no such account, or the host may not see it"),
                ));
            };
            let connection = account.get("projectsV2");
            let (Some(nodes), Some(info)) = (
                connection
                    .and_then(|connection| connection.get("nodes"))
                    .and_then(Json::as_array),
                connection.and_then(|connection| connection.get("pageInfo")),
            ) else {
                return Err(unexpected(&doing, "it holds no list of projects"));
            };
            // A project the host may not see is listed as nothing.
            for node in nodes.iter().filter(|node| !node.is_null()) {
                let record = json!({
                    "number": need_integer(node, "number", &doing)?,
                    "title": text(node, "title"),
                    "closed": flag(node, "closed"),
                    "public": flag(node, "public"),
                    "items": node.get("items").map(|items| integer(items, "totalCount")),
                });
                distinct.add(record["number"].to_string(), record);
            }
            match info.get("hasNextPage").and_then(Json::as_bool) {
                Some(false) => return Ok(Json::Array(distinct.records)),
                Some(true) => {}
                None => {
                    return Err(unexpected(&doing, "it does not say whether more follows"));
                }
            }
            let Some(next) = info.get("endCursor").and_then(Json::as_str) else {
                return Err(unexpected(&doing, "more follows, but not from where"));
            };
            if !cursors.insert(next.to_string()) {
                return Err(unexpected(
                    &doing,
                    "the listing leads back to a page that was already read",
                ));
            }
            cursor = Some(next.to_string());
        }
        Err(unexpected(
            &doing,
            &format!("the listing did not end after {MAX_PAGES} pages"),
        ))
    }

    // ----- files ----------------------------------------------------------

    /// `github.tree(repo [, ref])`: every entry of the repository's tree at a
    /// reference, its default branch when none is named. A tree GitHub lists
    /// only in part is an error, never taken for the whole.
    pub(super) fn tree(&mut self, args: &[Json], context: &Context<'_>) -> Result<Json, HostError> {
        let function = "github.tree";
        let repo = repo_arg(args, 0, function)?;
        context.authority.require("github.read", Some(repo.full))?;
        let reference = match args.get(1) {
            None | Some(Json::Null) => None,
            Some(Json::String(reference))
                if !reference.is_empty()
                    && reference.len() <= 255
                    && !reference.chars().any(char::is_control) =>
            {
                Some(reference.clone())
            }
            Some(_) => return Err(bad_argument(function, 1, "a branch, a tag or a commit")),
        };
        let doing = format!("reading the file tree of {}", repo.full);
        let reference = match reference {
            Some(reference) => {
                self.know(&repo, &doing)?;
                reference
            }
            // The repository is read anyway before anything about it; its
            // record names the default branch.
            None => {
                let raw = self.read_repository(&repo, &doing)?;
                match raw.get("default_branch").and_then(Json::as_str) {
                    Some(branch) if !branch.is_empty() => branch.to_string(),
                    _ => return Err(unexpected(&doing, "it names no default branch")),
                }
            }
        };
        let request = format!(
            "{}/git/trees/{}?recursive=1",
            repo.api(),
            encode_component(&reference)
        );
        if !is_request_path(&request) {
            return Err(bad_argument(
                function,
                1,
                "a reference short enough to ask for",
            ));
        }
        let response = self.ask("GET", &request, None, &doing)?;
        match response.status {
            200 => {}
            // GitHub's answer for a repository that has no commit yet.
            409 => return Ok(json!({ "sha": null, "ref": reference, "entries": [] })),
            404 => {
                return Err(HostError::new(
                    "github.not_found",
                    format!("{doing}: it has no {reference}"),
                ));
            }
            _ => return Err(status_error(&response, &doing)),
        }
        let content = document(&response, &doing)?;
        match content.get("truncated").and_then(Json::as_bool) {
            Some(false) => {}
            Some(true) => {
                return Err(HostError::new(
                    "github.too_large",
                    format!("{doing}: GitHub lists only part of a tree this large"),
                ));
            }
            None => return Err(unexpected(&doing, "it does not say whether it is complete")),
        }
        let sha = need_text(&content, "sha", &doing)?.to_string();
        let Some(items) = content.get("tree").and_then(Json::as_array) else {
            return Err(unexpected(&doing, "it lists no entries"));
        };
        let mut entries = Vec::with_capacity(items.len());
        for item in items {
            let kind = match item.get("type").and_then(Json::as_str) {
                Some(kind @ ("blob" | "tree" | "commit")) => kind,
                _ => return Err(unexpected(&doing, "an entry does not say what it is")),
            };
            entries.push(json!({
                "path": need_text(item, "path", &doing)?,
                "type": kind,
                "sha": item.get("sha").and_then(Json::as_str),
                "size": item.get("size").and_then(Json::as_u64),
            }));
        }
        Ok(json!({ "sha": sha, "ref": reference, "entries": entries }))
    }

    pub(super) fn file(&mut self, args: &[Json], context: &Context<'_>) -> Result<Json, HostError> {
        let function = "github.file";
        let repo = repo_arg(args, 0, function)?;
        context.authority.require("github.read", Some(repo.full))?;
        let path = arg_str(args, 1, function)?;
        let Some(segments) = file_segments(path) else {
            return Err(bad_argument(
                function,
                1,
                "the path of a file inside the repository, such as docs/guide.md",
            ));
        };
        let reference = match args.get(2) {
            None | Some(Json::Null) => None,
            Some(Json::String(reference))
                if !reference.is_empty()
                    && reference.len() <= 255
                    && !reference.chars().any(char::is_control) =>
            {
                Some(reference.as_str())
            }
            Some(_) => return Err(bad_argument(function, 2, "a branch, a tag or a commit")),
        };
        let mut request = format!("{}/contents/{}", repo.api(), segments.join("/"));
        if let Some(reference) = reference {
            request.push_str(&format!("?{}", query(&[("ref", reference)])));
        }
        // Escaped, a long path with many characters to escape can be longer
        // than anything the host asks for.
        if !is_request_path(&request) {
            return Err(bad_argument(
                function,
                1,
                "a path, with its reference, short enough to ask for",
            ));
        }
        let doing = format!("reading {path} of {}", repo.full);
        self.know(&repo, &doing)?;
        let response = self.ask("GET", &request, None, &doing)?;
        match response.status {
            200 => {}
            // The repository is there, so this is about the file: it is not
            // there. GitHub answers the same for a reference it does not
            // know.
            404 => return Ok(Json::Null),
            _ => return Err(status_error(&response, &doing)),
        }
        let content = document(&response, &doing)?;
        let not_a_file = |kind: &str| {
            HostError::new(
                "github.not_a_file",
                format!("{doing}: it is a {kind}, not a file"),
            )
            .with("type", kind)
        };
        if content.is_array() {
            return Err(not_a_file("directory"));
        }
        match content.get("type").and_then(Json::as_str) {
            Some("file") => {}
            Some("dir") => return Err(not_a_file("directory")),
            Some(kind @ ("symlink" | "submodule")) => return Err(not_a_file(kind)),
            _ => return Err(unexpected(&doing, "it does not say what it is")),
        }
        let size = content.get("size").and_then(Json::as_u64);
        let encoded = match content.get("encoding").and_then(Json::as_str) {
            Some("base64") => content.get("content").and_then(Json::as_str),
            // How GitHub answers for a file too large to be sent this way.
            Some("none") => {
                let mut error = HostError::new(
                    "github.too_large",
                    format!("{doing}: the file is larger than GitHub sends as content"),
                );
                if let Some(size) = size {
                    error = error.with("size", size);
                }
                return Err(error);
            }
            _ => None,
        };
        let Some(encoded) = encoded else {
            return Err(unexpected(&doing, "it holds no content in base64"));
        };
        let bytes = base64::decode(encoded).map_err(|problem| {
            unexpected(&doing, &format!("its content is not base64: {problem}"))
        })?;
        // A content shorter than the file is not the file.
        if size.is_some_and(|size| size != bytes.len() as u64) {
            return Err(unexpected(
                &doing,
                "its content does not have the size of the file",
            ));
        }
        let Ok(decoded) = String::from_utf8(bytes) else {
            return Err(HostError::new(
                "github.not_text",
                format!("{doing}: the file is not UTF-8 text"),
            ));
        };
        // Without a reference GitHub reads the default branch, and names it
        // in the address it gives for the content.
        let read_from = match reference {
            Some(reference) => Some(reference.to_string()),
            None => content
                .get("url")
                .and_then(Json::as_str)
                .and_then(|url| url.split_once('?'))
                .and_then(|(_, parameters)| {
                    parameters
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("ref="))
                })
                .and_then(decode_component),
        };
        Ok(json!({
            "path": content.get("path").and_then(Json::as_str).unwrap_or(path),
            "text": decoded,
            "sha": text(&content, "sha"),
            "ref": read_from,
        }))
    }
}

/// Projects of an account, a hundred at a time. An organisation and a user
/// both have projects, and nothing else does that is a repository owner.
const PROJECTS: &str = "\
query($owner: String!, $cursor: String) {
  repositoryOwner(login: $owner) {
    ... on Organization { projectsV2(first: 100, after: $cursor) { ...page } }
    ... on User { projectsV2(first: 100, after: $cursor) { ...page } }
  }
}
fragment page on ProjectV2Connection {
  nodes { number title closed public items { totalCount } }
  pageInfo { hasNextPage endCursor }
}";

// ----- records ------------------------------------------------------------

pub(super) fn text(raw: &Json, key: &str) -> Json {
    raw.get(key)
        .filter(|value| value.is_string())
        .cloned()
        .unwrap_or(Json::Null)
}

fn flag(raw: &Json, key: &str) -> Json {
    raw.get(key)
        .filter(|value| value.is_boolean())
        .cloned()
        .unwrap_or(Json::Null)
}

fn integer(raw: &Json, key: &str) -> Json {
    raw.get(key)
        .filter(|value| value.is_i64() || value.is_u64())
        .cloned()
        .unwrap_or(Json::Null)
}

pub(super) fn need_text<'a>(raw: &'a Json, key: &str, doing: &str) -> Result<&'a str, HostError> {
    raw.get(key)
        .and_then(Json::as_str)
        .ok_or_else(|| unexpected(doing, &format!("an item has no '{key}'")))
}

pub(super) fn need_integer(raw: &Json, key: &str, doing: &str) -> Result<i64, HostError> {
    raw.get(key)
        .and_then(Json::as_i64)
        .ok_or_else(|| unexpected(doing, &format!("an item has no '{key}'")))
}

/// The login of the account in a field.
fn login(raw: &Json, key: &str) -> Json {
    raw.get(key)
        .map(|account| text(account, "login"))
        .unwrap_or(Json::Null)
}

/// The names of an item's labels.
fn label_names(raw: &Json) -> Json {
    let names = raw
        .get("labels")
        .and_then(Json::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| match label {
                    Json::String(_) => Some(label.clone()),
                    label => label.get("name").filter(|name| name.is_string()).cloned(),
                })
                .collect()
        })
        .unwrap_or_default();
    Json::Array(names)
}

/// Whether an item of the Issues API is a pull request.
pub(super) fn is_pull_request(raw: &Json) -> bool {
    raw.get("pull_request")
        .is_some_and(|marker| !marker.is_null())
}

/// The number names a pull request where an Issue was asked for. To the
/// Issue functions that is a number without an Issue.
pub(super) fn not_an_issue(doing: &str, number: i64) -> HostError {
    HostError::new(
        "github.not_found",
        format!("{doing}: #{number} is a pull request, not an Issue"),
    )
    .with("pull_request", true)
}

fn repository(raw: &Json, doing: &str) -> Result<Json, HostError> {
    Ok(json!({
        "name": need_text(raw, "name", doing)?,
        "full_name": need_text(raw, "full_name", doing)?,
        "visibility": text(raw, "visibility"),
        "archived": flag(raw, "archived"),
        "fork": flag(raw, "fork"),
        "default_branch": text(raw, "default_branch"),
        "description": text(raw, "description"),
        "pushed_at": text(raw, "pushed_at"),
        "updated_at": text(raw, "updated_at"),
        "open_issues_count": integer(raw, "open_issues_count"),
        "has_issues": flag(raw, "has_issues"),
        "license": raw.get("license").map(|license| text(license, "spdx_id")),
    }))
}

pub(super) fn issue(raw: &Json, doing: &str) -> Result<Json, HostError> {
    Ok(json!({
        "number": need_integer(raw, "number", doing)?,
        "title": text(raw, "title"),
        "state": text(raw, "state"),
        "state_reason": text(raw, "state_reason"),
        "labels": label_names(raw),
        "user": login(raw, "user"),
        "created_at": text(raw, "created_at"),
        "updated_at": text(raw, "updated_at"),
        "closed_at": text(raw, "closed_at"),
        "body": text(raw, "body"),
        "comments": integer(raw, "comments"),
        "url": text(raw, "html_url"),
    }))
}

fn comment(raw: &Json, doing: &str) -> Result<Json, HostError> {
    Ok(json!({
        "id": need_integer(raw, "id", doing)?,
        "user": login(raw, "user"),
        "created_at": text(raw, "created_at"),
        "updated_at": text(raw, "updated_at"),
        "body": text(raw, "body"),
    }))
}

pub(super) fn pull(raw: &Json, doing: &str) -> Result<Json, HostError> {
    let merged_at = text(raw, "merged_at");
    // A listing does not say `merged`; the time of the merge does.
    let merged = raw
        .get("merged")
        .and_then(Json::as_bool)
        .unwrap_or(!merged_at.is_null());
    let side = |key: &str| raw.get(key).cloned().unwrap_or(Json::Null);
    let (head, base) = (side("head"), side("base"));
    Ok(json!({
        "number": need_integer(raw, "number", doing)?,
        "title": text(raw, "title"),
        "state": text(raw, "state"),
        "draft": flag(raw, "draft"),
        "merged": merged,
        "merged_at": merged_at,
        "merge_commit_sha": text(raw, "merge_commit_sha"),
        "head": {
            "ref": text(&head, "ref"),
            "sha": text(&head, "sha"),
            "repo": head.get("repo").map(|repo| text(repo, "full_name")),
        },
        "base": {
            "ref": text(&base, "ref"),
            "sha": text(&base, "sha"),
        },
        "labels": label_names(raw),
        "user": login(raw, "user"),
        "created_at": text(raw, "created_at"),
        "updated_at": text(raw, "updated_at"),
        "closed_at": text(raw, "closed_at"),
        "body": text(raw, "body"),
        "url": text(raw, "html_url"),
    }))
}

pub(super) fn branch(raw: &Json, doing: &str) -> Result<Json, HostError> {
    Ok(json!({
        "name": need_text(raw, "name", doing)?,
        "sha": raw.get("commit").map(|commit| text(commit, "sha")),
        "protected": flag(raw, "protected"),
    }))
}

pub(super) fn release(raw: &Json, doing: &str) -> Result<Json, HostError> {
    Ok(json!({
        "tag": need_text(raw, "tag_name", doing)?,
        "name": text(raw, "name"),
        "draft": flag(raw, "draft"),
        "prerelease": flag(raw, "prerelease"),
        "published_at": text(raw, "published_at"),
    }))
}

pub(super) fn milestone(raw: &Json, doing: &str) -> Result<Json, HostError> {
    Ok(json!({
        "number": need_integer(raw, "number", doing)?,
        "title": text(raw, "title"),
        "state": text(raw, "state"),
        "open_issues": integer(raw, "open_issues"),
        "closed_issues": integer(raw, "closed_issues"),
        "due_on": text(raw, "due_on"),
    }))
}

pub(super) fn run(raw: &Json, doing: &str) -> Result<Json, HostError> {
    Ok(json!({
        "id": need_integer(raw, "id", doing)?,
        "name": text(raw, "name"),
        "event": text(raw, "event"),
        "status": text(raw, "status"),
        "conclusion": text(raw, "conclusion"),
        "head_branch": text(raw, "head_branch"),
        "head_sha": text(raw, "head_sha"),
        "created_at": text(raw, "created_at"),
        "updated_at": text(raw, "updated_at"),
        "url": text(raw, "html_url"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_are_escaped_and_read_back() {
        assert_eq!(encode_component("docs"), "docs");
        assert_eq!(encode_component("user guide.md"), "user%20guide.md");
        assert_eq!(
            encode_component("a/b?c#d%e&f=g+h"),
            "a%2Fb%3Fc%23d%25e%26f%3Dg%2Bh"
        );
        assert_eq!(encode_component("{owner}"), "%7Bowner%7D");
        assert_eq!(encode_component("d\u{e9}j\u{e0}"), "d%C3%A9j%C3%A0");
        assert_eq!(encode_component("A-Z_a.z~0"), "A-Z_a.z~0");
        for sample in [
            "",
            "main",
            "release/1.0",
            "d\u{e9}j\u{e0} vu",
            "100%",
            "a b+c",
        ] {
            assert_eq!(
                decode_component(&encode_component(sample)).as_deref(),
                Some(sample)
            );
        }
        assert_eq!(decode_component("%"), None);
        assert_eq!(decode_component("%4"), None);
        assert_eq!(decode_component("%zz"), None);
        assert_eq!(decode_component("%ff"), None);
        assert_eq!(decode_component("%+f"), None);
    }

    #[test]
    fn what_the_operator_is_told_is_shown_as_data() {
        let line = operator_line(
            "reading docs/\u{1b}[2J.md of example-org/alpha",
            "GitHub answered 403 (\u{1b}]0;a title\u{7}\r\nprio: forged\u{202e})",
        );
        assert_eq!(
            line,
            "prio: github: reading docs/\\u{1b}[2J.md of example-org/alpha: GitHub answered 403 (\\u{1b}]0;a title\\u{7}\\u{d}\\u{a}prio: forged\\u{202e})"
        );
        assert!(!line.chars().any(char::is_control), "{line}");
    }

    #[test]
    fn a_file_path_is_made_of_named_segments() {
        assert_eq!(
            file_segments("docs/user guide.md").unwrap(),
            ["docs", "user%20guide.md"]
        );
        assert_eq!(file_segments(".github/workflows/ci.yml").unwrap().len(), 3);
        assert_eq!(file_segments("a?b/c#d").unwrap(), ["a%3Fb", "c%23d"]);
        for bad in [
            "",
            "/",
            "/README.md",
            "docs/",
            "docs//guide.md",
            ".",
            "..",
            "../README.md",
            "docs/../../other",
            "docs/./guide.md",
        ] {
            assert_eq!(file_segments(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_link_header_is_read_for_the_next_page() {
        let response = |link: &str| Response {
            status: 200,
            headers: vec![("Link".to_string(), link.to_string())],
            body: Vec::new(),
        };
        // GitHub's form: the next page and the last one.
        assert_eq!(
            next_query(&response(
                "<https://api.github.com/repositories/1/issues?state=all&per_page=100&page=2>; rel=\"next\", <https://api.github.com/repositories/1/issues?state=all&per_page=100&page=9>; rel=\"last\""
            )),
            Ok(Some("state=all&per_page=100&page=2".to_string()))
        );
        // The last page names where it came from, not where to go.
        assert_eq!(
            next_query(&response(
                "<https://api.github.com/repositories/1/issues?page=1>; rel=\"prev\", <https://api.github.com/repositories/1/issues?page=1>; rel=\"first\""
            )),
            Ok(None)
        );
        // Order, other parameters, unquoted values, several relations and a
        // comma inside a target do not matter.
        assert_eq!(
            next_query(&response(
                "<https://api.github.com/x?page=1>; rel=first; title=\"a, b; c\" , <https://api.github.com/x?labels=a,b&page=3>; type=\"x\"; rel=\"last next\""
            )),
            Ok(Some("labels=a,b&page=3".to_string()))
        );
        assert_eq!(
            next_query(&response(
                "<https://api.github.com/x?after=abc%3D%3D>;rel=NEXT"
            )),
            Ok(Some("after=abc%3D%3D".to_string()))
        );
        assert_eq!(next_query(&response("")), Ok(None));
        assert_eq!(
            next_query(&Response {
                status: 200,
                headers: Vec::new(),
                body: Vec::new()
            }),
            Ok(None)
        );
        // What cannot be read is an error, not the end of the listing.
        for malformed in [
            "https://api.github.com/x?page=2; rel=\"next\"",
            "<https://api.github.com/x?page=2; rel=\"next\"",
            "<https://api.github.com/x?page=2> rel=\"next\"",
            "<https://api.github.com/x?page=2>; rel=\"next",
            "<https://api.github.com/x>; rel=\"next\"",
            "<https://api.github.com/x?>; rel=\"next\"",
        ] {
            assert!(next_query(&response(malformed)).is_err(), "{malformed}");
        }
    }
}
