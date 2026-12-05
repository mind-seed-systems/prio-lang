//! How the host reaches GitHub.
//!
//! The module that implements `github.*` speaks to a [`Transport`]: it hands
//! over a method, a path and a body, and gets back a status, headers and a
//! body. Two transports exist:
//!
//! * [`GhCli`] runs the GitHub command-line program, which holds the
//!   credential. The host never reads or handles a token.
//! * [`Fixture`] answers from a script of prepared responses and remembers
//!   every request, so that a test can say exactly what was sent and what
//!   was not. It reaches nothing.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use prio_lang::diag::printable;
use serde_json::Value as Json;

/// One request to the GitHub API.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// `GET`, `POST` or `PATCH`.
    pub method: String,
    /// The path with its query, for example
    /// `/repos/example-org/alpha/issues?state=all&per_page=100`.
    pub path: String,
    pub body: Option<Json>,
}

/// What GitHub answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// An answer whose body is a JSON document.
    pub fn json(status: u16, body: &Json) -> Response {
        Response {
            status,
            headers: vec![(
                "content-type".to_string(),
                "application/json; charset=utf-8".to_string(),
            )],
            body: body.to_string().into_bytes(),
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Response {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// The first header of a name. Names compare without regard to case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Why a request has no response. The two cases differ in what they say
/// about a request that changes something.
#[derive(Debug, Clone, PartialEq)]
pub enum TransportError {
    /// Nothing usable came back. A request that writes may have been carried
    /// out: its outcome is unknown.
    NoResponse(String),
    /// Nothing was changed: the request was not sent, or it was one that
    /// only reads.
    Unavailable(String),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransportError::NoResponse(detail) => {
                write!(f, "no answer came back from GitHub ({detail})")
            }
            TransportError::Unavailable(detail) => {
                write!(f, "GitHub could not be asked ({detail})")
            }
        }
    }
}

/// A way to send requests to GitHub.
pub trait Transport {
    fn send(&mut self, request: &Request) -> Result<Response, TransportError>;
}

/// Longest path, with its query, that is sent.
const MAX_PATH: usize = 8 << 10;

/// Whether text is a request path the host sends: absolute, with an optional
/// query, made only of characters that stand for themselves in a URL, and
/// without segments that would lead somewhere else.
///
/// Braces and colons are not among those characters, which matters for
/// [`GhCli`]: the program it runs replaces `{owner}` and `:owner` in a path
/// with values of its own, and takes a path with `://` in it for a complete
/// address. Nothing the host builds needs either.
pub fn is_request_path(path: &str) -> bool {
    if !path.starts_with('/') || path.len() > MAX_PATH {
        return false;
    }
    let bytes = path.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' => {
                let escaped = |offset: usize| {
                    bytes
                        .get(at + offset)
                        .is_some_and(|byte| byte.is_ascii_hexdigit())
                };
                if !(escaped(1) && escaped(2)) {
                    return false;
                }
                at += 3;
            }
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'.'
            | b'_'
            | b'~'
            | b'!'
            | b'$'
            | b'&'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b','
            | b';'
            | b'='
            | b'/'
            | b'?' => at += 1,
            _ => return false,
        }
    }
    let route = path.split('?').next().unwrap_or(path);
    route[1..]
        .split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Whether a method only reads. A request with such a method that got no
/// answer changed nothing, whatever became of it.
fn only_reads(method: &str) -> bool {
    matches!(method, "GET" | "HEAD")
}

// ----- the GitHub command-line program ------------------------------------

/// Most of an answer the host reads, in bytes.
const MAX_ANSWER: u64 = 64 << 20;
/// Most of the program's diagnostics the host reads, in bytes.
const MAX_DIAGNOSTICS: u64 = 64 << 10;

/// Sends requests by running `gh api`.
///
/// `gh` holds the credential and decides which host it speaks to. This
/// process hands it a method, a path and a body, and reads the status line,
/// the headers and the body it prints; it never reads or handles a token.
///
/// No test in this repository runs `gh`. The arguments it is given and the
/// reading of what it prints follow what `gh api` is understood to do, and
/// are tested as functions of their inputs; against the real program they
/// are unverified.
///
/// What a failure means is decided conservatively:
///
/// * the program could not be started: nothing was sent (`Unavailable`);
/// * the program ran and printed an HTTP response: that is the answer, also
///   when the program reports failure, which it does for every status that
///   is not a success. The answer is that of the last request the program
///   made: it follows redirects and does not say so, which is why what
///   builds on this checks whose answer it got;
/// * the program ran and printed no usable response: for a request that
///   only reads, nothing was changed (`Unavailable`); for any other request
///   the outcome is unknown (`NoResponse`), because the request may have
///   been carried out before the answer was lost.
///
/// What `gh` writes to its standard error is shown to whoever runs the host,
/// on the host's own standard error. It is not put into the error a program
/// receives: it can name files and hosts of the machine the host runs on.
pub struct GhCli {
    program: PathBuf,
    timeout: Duration,
}

impl GhCli {
    /// How long one request may take before the program is stopped.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

    /// The `gh` on the search path, if there is one.
    pub fn discover() -> Option<GhCli> {
        crate::sandbox::find_program("gh").map(GhCli::with_program)
    }

    pub fn with_program(program: impl Into<PathBuf>) -> GhCli {
        GhCli {
            program: program.into(),
            timeout: GhCli::DEFAULT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> GhCli {
        self.timeout = timeout;
        self
    }

    /// The arguments `gh` is run with for a request. The body is not among
    /// them: it goes to the program's standard input.
    pub fn arguments(request: &Request) -> Result<Vec<String>, TransportError> {
        const METHODS: [&str; 6] = ["GET", "HEAD", "POST", "PATCH", "PUT", "DELETE"];
        let refuse = |why: &str| {
            Err(TransportError::Unavailable(format!(
                "the request was not sent: {why}"
            )))
        };
        if !METHODS.contains(&request.method.as_str()) {
            return refuse("its method is not one the host uses");
        }
        if !is_request_path(&request.path) {
            return refuse("its path is not one the host sends");
        }
        if only_reads(&request.method) && request.body.is_some() {
            return refuse("a request that reads carries no body");
        }
        let mut arguments: Vec<String> = [
            "api",
            "--include",
            "--method",
            request.method.as_str(),
            "--header",
            "Accept: application/vnd.github+json",
            "--header",
            "X-GitHub-Api-Version: 2022-11-28",
        ]
        .iter()
        .map(|argument| argument.to_string())
        .collect();
        if request.body.is_some() {
            // gh does not say what a body it is handed is; the host does.
            for argument in [
                "--header",
                "Content-Type: application/json; charset=utf-8",
                "--input",
                "-",
            ] {
                arguments.push(argument.to_string());
            }
        }
        // The GraphQL endpoint is named, not given as a path.
        arguments.push(if request.path == "/graphql" {
            "graphql".to_string()
        } else {
            request.path.clone()
        });
        Ok(arguments)
    }
}

impl Transport for GhCli {
    fn send(&mut self, request: &Request) -> Result<Response, TransportError> {
        let arguments = GhCli::arguments(request)?;
        let input = request
            .body
            .as_ref()
            .map(|body| body.to_string().into_bytes());
        let mut command = Command::new(&self.program);
        command
            .args(&arguments)
            // Plain output, no questions, nothing but the answer.
            .env("NO_COLOR", "1")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("GH_FORCE_TTY")
            .env_remove("GH_DEBUG")
            .env_remove("DEBUG");
        let (ended, diagnostics) = run_process(command, input, self.timeout);
        let answer = interpret(&request.method, ended);
        if answer.is_err() {
            show_diagnostics(&diagnostics);
        }
        answer
    }
}

/// Shows the first lines of what the program wrote to its standard error.
fn show_diagnostics(diagnostics: &[u8]) {
    for line in diagnostic_lines(diagnostics) {
        eprintln!("{line}");
    }
}

/// The lines [`show_diagnostics`] writes: the first five that say
/// something, each of at most 300 characters. What the program writes can
/// repeat what GitHub said, so it is data: every character that is not shown
/// as itself is written as a visible escape.
fn diagnostic_lines(diagnostics: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(diagnostics)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(5)
        .map(|line| {
            let shown: String = line.chars().take(300).collect();
            format!("prio: gh: {}", printable(&shown))
        })
        .collect()
}

/// How a child process ended.
#[derive(Debug, PartialEq)]
pub(crate) enum Ended {
    /// It could not be started: nothing ran.
    NotStarted(String),
    /// It ran to its end. `whole` is false when it printed more than the
    /// host reads.
    Exited {
        success: bool,
        stdout: Vec<u8>,
        whole: bool,
    },
    /// It did not finish in time and was stopped.
    TimedOut,
}

/// Reads a pipe to its end on a thread of its own, keeping at most `limit`
/// bytes. The second value says whether that was everything.
fn drain<R: Read + Send + 'static>(pipe: Option<R>, limit: u64) -> Receiver<(Vec<u8>, bool)> {
    let (sender, receiver) = channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut whole = true;
        if let Some(pipe) = pipe {
            let mut limited = pipe.take(limit);
            whole = limited.read_to_end(&mut kept).is_ok();
            // Read on, so that the process is not left blocked on a full
            // pipe; what is beyond the limit is dropped.
            let mut rest = limited.into_inner();
            if std::io::copy(&mut rest, &mut std::io::sink()).is_ok_and(|more| more > 0) {
                whole = false;
            }
        }
        let _ = sender.send((kept, whole));
    });
    receiver
}

/// Runs a command to its end, or stops it when it takes too long. Returns
/// how it ended and what it wrote to its standard error.
pub(crate) fn run_process(
    command: Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> (Ended, Vec<u8>) {
    run_process_capped(command, input, timeout, MAX_ANSWER)
}

/// Runs a command with an explicit bound on captured standard output.
pub(crate) fn run_process_capped(
    mut command: Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    output_limit: u64,
) -> (Ended, Vec<u8>) {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return (Ended::NotStarted(error.to_string()), Vec::new()),
    };
    if let (Some(mut pipe), Some(bytes)) = (child.stdin.take(), input) {
        // Written from a thread of its own: a process that prints before it
        // has read everything must not be able to block both sides.
        std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        });
    }
    let stdout = drain(child.stdout.take(), output_limit);
    let stderr = drain(child.stderr.take(), MAX_DIAGNOSTICS);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // The pipes close when the process is gone. Something it started may
    // hold them open; that is not waited for without end.
    let patience = Duration::from_secs(if status.is_some() { 10 } else { 1 });
    let diagnostics = stderr
        .recv_timeout(patience)
        .map(|(bytes, _)| bytes)
        .unwrap_or_default();
    let ended = match status {
        None => Ended::TimedOut,
        Some(status) => match stdout.recv_timeout(patience) {
            Ok((stdout, whole)) => Ended::Exited {
                success: status.success(),
                stdout,
                whole,
            },
            Err(_) => Ended::Exited {
                success: status.success(),
                stdout: Vec::new(),
                whole: false,
            },
        },
    };
    (ended, diagnostics)
}

fn split_line(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = bytes.iter().position(|byte| *byte == b'\n')?;
    let line = &bytes[..end];
    Some((line.strip_suffix(b"\r").unwrap_or(line), &bytes[end + 1..]))
}

/// Reads what `gh api --include` prints: a status line, the headers, an empty
/// line and the body. Anything that does not have this form is not a
/// response.
pub(crate) fn parse_response(output: &[u8]) -> Option<Response> {
    let (status_line, mut rest) = split_line(output)?;
    let mut words = std::str::from_utf8(status_line).ok()?.split(' ');
    if !words.next()?.starts_with("HTTP/") {
        return None;
    }
    let code = words.next()?;
    if code.len() != 3 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let status: u16 = code.parse().ok()?;
    if !(100..=599).contains(&status) {
        return None;
    }
    let mut headers = Vec::new();
    loop {
        // Output that ends inside the headers was cut short.
        let (line, after) = split_line(rest)?;
        rest = after;
        if line.is_empty() {
            break;
        }
        let (name, value) = std::str::from_utf8(line).ok()?.split_once(':')?;
        if name.is_empty() || name.contains(char::is_whitespace) {
            return None;
        }
        headers.push((name.to_string(), value.trim().to_string()));
    }
    Some(Response {
        status,
        headers,
        body: rest.to_vec(),
    })
}

/// Decides what the end of a `gh` process says about a request.
pub(crate) fn interpret(method: &str, ended: Ended) -> Result<Response, TransportError> {
    // Whatever went wrong once the program had started: a request that only
    // reads changed nothing, and one that writes may have been carried out.
    let lost = |detail: String| {
        if only_reads(method) {
            TransportError::Unavailable(detail)
        } else {
            TransportError::NoResponse(detail)
        }
    };
    match ended {
        Ended::NotStarted(why) => Err(TransportError::Unavailable(format!(
            "the GitHub command-line program (gh) could not be started: {why}"
        ))),
        Ended::TimedOut => Err(lost(
            "the GitHub command-line program did not finish in time and was stopped".to_string(),
        )),
        Ended::Exited { whole: false, .. } => Err(lost(
            "the GitHub command-line program printed more than the host reads, or its output could not be read".to_string(),
        )),
        Ended::Exited {
            success, stdout, ..
        } => match parse_response(&stdout) {
            None => Err(lost(format!(
                "the GitHub command-line program {} without printing an HTTP response",
                if success { "ended" } else { "failed" }
            ))),
            // The program reports failure for every status that is not a
            // success, and for a GraphQL answer that carries errors; those
            // answers are complete. When it fails with a success status, the
            // body may have been cut short, and only a complete JSON document
            // is taken as the answer.
            Some(response)
                if success
                    || response.status >= 300
                    || serde_json::from_slice::<Json>(&response.body).is_ok() =>
            {
                Ok(response)
            }
            Some(response) => Err(lost(format!(
                "the GitHub command-line program failed after status {} arrived, and what it printed of the answer is not whole",
                response.status
            ))),
        },
    }
}

// ----- scripted responses -------------------------------------------------

#[derive(Debug, Clone)]
enum Reply {
    Answer(Response),
    Failure(TransportError),
}

#[derive(Debug)]
struct Scripted {
    method: String,
    path: String,
    reply: Reply,
    used: bool,
}

#[derive(Debug, Default)]
struct Script {
    scripted: Vec<Scripted>,
    requests: Vec<Request>,
    unscripted: Vec<String>,
}

fn locked(script: &Mutex<Script>) -> MutexGuard<'_, Script> {
    script.lock().unwrap_or_else(PoisonError::into_inner)
}

fn line(method: &str, path: &str) -> String {
    format!("{method} {path}")
}

/// A transport that answers from a script and reaches nothing.
///
/// Each scripted answer serves one request with its method and path. Several
/// answers for the same method and path are given in the order they were
/// scripted, which is how a sequence of writes to one path is described. A
/// request nothing was scripted for fails as [`TransportError::Unavailable`]
/// and is remembered as unscripted.
///
/// Every request is recorded, answered or not. [`Fixture::log`] gives a
/// handle on that record which stays usable after the fixture has been handed
/// to the module under test.
#[derive(Debug, Default)]
pub struct Fixture {
    script: Arc<Mutex<Script>>,
}

/// What a [`Fixture`] received.
#[derive(Debug, Clone)]
pub struct FixtureLog {
    script: Arc<Mutex<Script>>,
}

impl Fixture {
    pub fn new() -> Fixture {
        Fixture::default()
    }

    fn script(self, method: &str, path: &str, reply: Reply) -> Fixture {
        locked(&self.script).scripted.push(Scripted {
            method: method.to_ascii_uppercase(),
            path: path.to_string(),
            reply,
            used: false,
        });
        self
    }

    /// Scripts the answer to one request.
    pub fn answer(self, method: &str, path: &str, response: Response) -> Fixture {
        self.script(method, path, Reply::Answer(response))
    }

    /// Scripts status 200 with a JSON document for one `GET`.
    pub fn get(self, path: &str, body: Json) -> Fixture {
        self.answer("GET", path, Response::json(200, &body))
    }

    /// Scripts a request that gets no response.
    pub fn fail(self, method: &str, path: &str, error: TransportError) -> Fixture {
        self.script(method, path, Reply::Failure(error))
    }

    /// A handle on what the fixture receives.
    pub fn log(&self) -> FixtureLog {
        FixtureLog {
            script: self.script.clone(),
        }
    }

    /// Reads a script from JSON: a list of entries
    /// `{method, path, status, headers, body}`.
    ///
    /// `headers` is a record of text values. `body` is a JSON document;
    /// `text` gives a body that is not JSON instead. An entry with `error`
    /// (`no_response` or `unavailable`, with an optional `message`) scripts a
    /// request that gets no response. `note` is for the reader and is
    /// ignored. Any other field is an error.
    pub fn from_json(text: &str) -> Result<Fixture, String> {
        const FIELDS: [&str; 9] = [
            "method", "path", "status", "headers", "body", "text", "error", "message", "note",
        ];
        let document: Json =
            serde_json::from_str(text).map_err(|error| format!("not valid JSON: {error}"))?;
        let entries = document
            .as_array()
            .ok_or("a fixture is a list of entries")?;
        let mut fixture = Fixture::new();
        for (index, entry) in entries.iter().enumerate() {
            let place = format!("entry {}", index + 1);
            let object = entry
                .as_object()
                .ok_or_else(|| format!("{place} is not a record"))?;
            if let Some(unknown) = object.keys().find(|key| !FIELDS.contains(&key.as_str())) {
                return Err(format!("{place} has the unknown field '{unknown}'"));
            }
            let field = |name: &str| match object.get(name) {
                None => Ok(None),
                Some(Json::String(value)) => Ok(Some(value.as_str())),
                Some(_) => Err(format!("'{name}' of {place} is not text")),
            };
            let method = field("method")?.ok_or_else(|| format!("{place} has no method"))?;
            let path = field("path")?
                .filter(|path| is_request_path(path))
                .ok_or_else(|| format!("{place} has no path the host would send"))?;
            let reply = match field("error")? {
                Some(error) => {
                    if ["status", "headers", "body", "text"]
                        .iter()
                        .any(|name| object.contains_key(*name))
                    {
                        return Err(format!("{place} has both an error and an answer"));
                    }
                    let message = field("message")?
                        .unwrap_or("scripted by the fixture")
                        .to_string();
                    Reply::Failure(match error {
                        "no_response" => TransportError::NoResponse(message),
                        "unavailable" => TransportError::Unavailable(message),
                        other => return Err(format!("{place} has the unknown error '{other}'")),
                    })
                }
                None => {
                    if object.contains_key("message") {
                        return Err(format!("{place} has a message but no error"));
                    }
                    let status = object
                        .get("status")
                        .and_then(Json::as_u64)
                        .and_then(|status| u16::try_from(status).ok())
                        .filter(|status| (100..=599).contains(status))
                        .ok_or_else(|| format!("{place} has no HTTP status"))?;
                    let mut response = match (object.get("body"), field("text")?) {
                        (Some(_), Some(_)) => {
                            return Err(format!("{place} has both a body and a text"));
                        }
                        (Some(body), None) => Response::json(status, body),
                        (None, text) => Response {
                            status,
                            headers: Vec::new(),
                            body: text.unwrap_or_default().as_bytes().to_vec(),
                        },
                    };
                    match object.get("headers") {
                        None => {}
                        Some(Json::Object(headers)) => {
                            for (name, value) in headers {
                                let value = value.as_str().ok_or_else(|| {
                                    format!("the header '{name}' of {place} is not text")
                                })?;
                                response = response.with_header(name, value);
                            }
                        }
                        Some(_) => return Err(format!("the headers of {place} are not a record")),
                    }
                    Reply::Answer(response)
                }
            };
            fixture = fixture.script(method, path, reply);
        }
        Ok(fixture)
    }

    /// Reads a script from a JSON file.
    pub fn load(path: &Path) -> Result<Fixture, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read the fixture {}: {error}", path.display()))?;
        Fixture::from_json(&text).map_err(|problem| format!("{}: {problem}", path.display()))
    }
}

impl Transport for Fixture {
    fn send(&mut self, request: &Request) -> Result<Response, TransportError> {
        let mut script = locked(&self.script);
        script.requests.push(request.clone());
        match script.scripted.iter_mut().find(|scripted| {
            !scripted.used && scripted.method == request.method && scripted.path == request.path
        }) {
            Some(scripted) => {
                scripted.used = true;
                match &scripted.reply {
                    Reply::Answer(response) => Ok(response.clone()),
                    Reply::Failure(error) => Err(error.clone()),
                }
            }
            None => {
                let line = line(&request.method, &request.path);
                script.unscripted.push(line.clone());
                Err(TransportError::Unavailable(format!(
                    "the fixture has no answer for {line}"
                )))
            }
        }
    }
}

impl FixtureLog {
    /// Every request received, in order.
    pub fn requests(&self) -> Vec<Request> {
        locked(&self.script).requests.clone()
    }

    /// Every request received, in order, as `METHOD path`.
    pub fn sent(&self) -> Vec<String> {
        locked(&self.script)
            .requests
            .iter()
            .map(|request| line(&request.method, &request.path))
            .collect()
    }

    /// The requests nothing was scripted for.
    pub fn unscripted(&self) -> Vec<String> {
        locked(&self.script).unscripted.clone()
    }

    /// The scripted answers no request asked for.
    pub fn unused(&self) -> Vec<String> {
        locked(&self.script)
            .scripted
            .iter()
            .filter(|scripted| !scripted.used)
            .map(|scripted| line(&scripted.method, &scripted.path))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn request(method: &str, path: &str, body: Option<Json>) -> Request {
        Request {
            method: method.to_string(),
            path: path.to_string(),
            body,
        }
    }

    fn exited(success: bool, stdout: &str) -> Ended {
        Ended::Exited {
            success,
            stdout: stdout.as_bytes().to_vec(),
            whole: true,
        }
    }

    #[test]
    fn request_paths_are_made_of_plain_url_characters() {
        for good in [
            "/repos/example-org/alpha",
            "/repos/example-org/alpha/issues?state=all&per_page=100&page=2",
            "/repos/example-org/.github/contents/docs/user%20guide.md?ref=release%2F1.0",
            "/user/repos?affiliation=owner%2Ccollaborator",
            "/graphql",
        ] {
            assert!(is_request_path(good), "{good}");
        }
        for bad in [
            "",
            "repos/example-org/alpha",
            "https://example.org/repos",
            "/repos/example-org/alpha?next=https://example.org/",
            "/repos/{owner}/{repo}/issues",
            "/repos/:owner/:repo/issues",
            "/repos/example-org/alpha?branch=:branch",
            "/repos/example-org/alpha?time=10:30",
            "/repos/example-org/alpha?at=a@b",
            "/repos/example-org/alpha issues",
            "/repos/example-org/alpha\n",
            "/repos/example-org/alpha#fragment",
            "/repos/example-org/../other",
            "/repos/example-org/./alpha",
            "/repos//alpha",
            "//example.org/repos",
            "/repos/example-org/alpha/",
            "/repos/example-org/alpha?x=%zz",
            "/repos/example-org/alpha?x=%4",
            "/repos/example-org/\u{e9}",
            "/repos/example-org/alpha?q=\"x\"",
        ] {
            assert!(!is_request_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_arguments_of_gh_are_built_from_the_request() {
        assert_eq!(
            GhCli::arguments(&request(
                "GET",
                "/repos/example-org/alpha/issues?state=all&per_page=100",
                None
            ))
            .unwrap(),
            [
                "api",
                "--include",
                "--method",
                "GET",
                "--header",
                "Accept: application/vnd.github+json",
                "--header",
                "X-GitHub-Api-Version: 2022-11-28",
                "/repos/example-org/alpha/issues?state=all&per_page=100",
            ]
        );
        // A body goes to the program's standard input, never into an argument.
        let write = GhCli::arguments(&request(
            "POST",
            "/repos/example-org/alpha/issues",
            Some(json!({"title": "--field secret=1"})),
        ))
        .unwrap();
        assert_eq!(
            write,
            [
                "api",
                "--include",
                "--method",
                "POST",
                "--header",
                "Accept: application/vnd.github+json",
                "--header",
                "X-GitHub-Api-Version: 2022-11-28",
                "--header",
                "Content-Type: application/json; charset=utf-8",
                "--input",
                "-",
                "/repos/example-org/alpha/issues",
            ]
        );
        assert!(write.iter().all(|argument| !argument.contains("secret")));
        // GraphQL is named, not addressed by path.
        let graphql =
            GhCli::arguments(&request("POST", "/graphql", Some(json!({"query": "{}"})))).unwrap();
        assert_eq!(graphql.last().map(String::as_str), Some("graphql"));
    }

    #[test]
    fn requests_gh_would_misread_are_not_sent() {
        for (method, path, body) in [
            // gh would put a repository of its own choosing in place of these.
            ("GET", "/repos/{owner}/{repo}/issues", None),
            ("GET", "/repos/:owner/:repo/issues", None),
            ("GET", "/repos/example-org/alpha/issues?x=:repo", None),
            // gh takes anything with a scheme for a complete address.
            (
                "GET",
                "/repos/example-org/alpha?u=https://example.org/",
                None,
            ),
            ("GET", "https://example.org/repos", None),
            ("GET", "--hostname", None),
            ("GET", "/repos/example-org/../alpha", None),
            ("get", "/repos/example-org/alpha", None),
            ("TRACE", "/repos/example-org/alpha", None),
            ("GET", "/repos/example-org/alpha", Some(json!({}))),
        ] {
            match GhCli::arguments(&request(method, path, body)) {
                // Refused before anything runs: nothing was sent.
                Err(TransportError::Unavailable(_)) => {}
                other => panic!("{method} {path}: {other:?}"),
            }
        }
    }

    #[test]
    fn printed_output_is_read_as_status_headers_and_body() {
        // Written by hand in the form `gh api --include` is understood to
        // print, not taken from a run: the status line ends with a line feed,
        // the header lines with a carriage return and a line feed.
        let printed = "HTTP/2.0 200 OK\nContent-Type: application/json; charset=utf-8\r\nLink: <https://api.github.com/repositories/1/issues?page=2>; rel=\"next\"\r\nX-Ratelimit-Remaining: 4999\r\n\r\n[{\"number\": 1}]\n\n{\"not\": \"a header\"}\n";
        let response = parse_response(printed.as_bytes()).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(
            response.headers,
            [
                (
                    "Content-Type".to_string(),
                    "application/json; charset=utf-8".to_string()
                ),
                (
                    "Link".to_string(),
                    "<https://api.github.com/repositories/1/issues?page=2>; rel=\"next\""
                        .to_string()
                ),
                ("X-Ratelimit-Remaining".to_string(), "4999".to_string()),
            ]
        );
        // Header names compare without regard to case.
        assert_eq!(response.header("x-ratelimit-remaining"), Some("4999"));
        assert_eq!(response.header("retry-after"), None);
        // The body is everything after the first empty line, untouched.
        assert_eq!(
            response.body,
            b"[{\"number\": 1}]\n\n{\"not\": \"a header\"}\n"
        );

        let created = parse_response(b"HTTP/1.1 201 Created\r\n\r\n{}").unwrap();
        assert_eq!((created.status, created.body.as_slice()), (201, &b"{}"[..]));
        let empty = parse_response(b"HTTP/2.0 204 No Content\nDate: today\r\n\r\n").unwrap();
        assert_eq!((empty.status, empty.body.len()), (204, 0));
    }

    #[test]
    fn output_that_is_not_a_response_is_not_read_as_one() {
        for printed in [
            "",
            "gh: To get started with GitHub CLI, please run:  gh auth login\n",
            "{\"message\": \"Not Found\"}\n",
            "HTTP/2.0 200 OK",
            // Cut short inside the headers.
            "HTTP/2.0 200 OK\nContent-Type: application/json\r\n",
            "HTTP/2.0 200 OK\nContent-Type: application/json\r\nLin",
            "HTTP/2.0 OK\n\r\n{}",
            "HTTP/2.0 20 OK\n\r\n{}",
            "HTTP/2.0 2000 OK\n\r\n{}",
            "HTTP/2.0 099 Early\n\r\n{}",
            "HTTP/2.0 600 Late\n\r\n{}",
            "FTP/1.0 200 OK\n\r\n{}",
            "HTTP/2.0 200 OK\nnot a header\r\n\r\n{}",
            "HTTP/2.0 200 OK\n: no name\r\n\r\n{}",
            "HTTP/2.0 200 OK\nBad Name: x\r\n\r\n{}",
        ] {
            assert_eq!(parse_response(printed.as_bytes()), None, "{printed:?}");
        }
    }

    #[test]
    fn a_response_is_the_answer_even_when_gh_reports_failure() {
        // gh is understood to end with a failure for every status that is not
        // a success.
        let not_found = interpret(
            "GET",
            exited(
                false,
                "HTTP/2.0 404 Not Found\n\r\n{\"message\":\"Not Found\"}",
            ),
        )
        .unwrap();
        assert_eq!(not_found.status, 404);
        let rejected = interpret(
            "POST",
            exited(
                false,
                "HTTP/2.0 422 Unprocessable Entity\n\r\n{\"message\":\"Validation Failed\"}",
            ),
        )
        .unwrap();
        assert_eq!(rejected.status, 422);
        let unavailable = interpret(
            "PATCH",
            exited(false, "HTTP/2.0 502 Bad Gateway\n\r\n<html>"),
        )
        .unwrap();
        assert_eq!(unavailable.status, 502);
        // A redirect it did not follow is a status that is not a success too.
        let moved = interpret(
            "GET",
            exited(
                false,
                "HTTP/2.0 301 Moved Permanently\nLocation: https://api.github.com/repositories/1001\r\n\r\n",
            ),
        )
        .unwrap();
        assert_eq!(moved.status, 301);
        // And for a GraphQL answer that carries errors with status 200.
        let graphql = interpret(
            "POST",
            exited(
                false,
                "HTTP/2.0 200 OK\n\r\n{\"errors\":[{\"type\":\"NOT_FOUND\"}]}",
            ),
        )
        .unwrap();
        assert_eq!(graphql.status, 200);
        let created = interpret(
            "POST",
            exited(true, "HTTP/2.0 201 Created\n\r\n{\"number\":5}"),
        )
        .unwrap();
        assert_eq!(created.status, 201);
    }

    #[test]
    fn a_write_without_a_usable_response_has_an_unknown_outcome() {
        let lost = |method: &str, ended: Ended| interpret(method, ended).unwrap_err();
        for method in ["POST", "PATCH", "PUT", "DELETE"] {
            // Whether gh reports failure or success: no response, no knowledge.
            assert!(matches!(
                lost(method, exited(false, "")),
                TransportError::NoResponse(_)
            ));
            assert!(matches!(
                lost(method, exited(true, "")),
                TransportError::NoResponse(_)
            ));
            assert!(matches!(
                lost(method, exited(false, "HTTP/2.0 201 Created\nContent-")),
                TransportError::NoResponse(_)
            ));
            // The status arrived, the body did not: the answer cannot be used.
            assert!(matches!(
                lost(
                    method,
                    exited(false, "HTTP/2.0 201 Created\n\r\n{\"number\":")
                ),
                TransportError::NoResponse(_)
            ));
            assert!(matches!(
                lost(method, Ended::TimedOut),
                TransportError::NoResponse(_)
            ));
            assert!(matches!(
                lost(
                    method,
                    Ended::Exited {
                        success: true,
                        stdout: b"HTTP/2.0 201 Created\n\r\n{}".to_vec(),
                        whole: false,
                    }
                ),
                TransportError::NoResponse(_)
            ));
            // Only a program that never started provably sent nothing.
            assert!(matches!(
                lost(method, Ended::NotStarted("not found".to_string())),
                TransportError::Unavailable(_)
            ));
        }
        // A request that only reads changed nothing, whatever became of it.
        for ended in [
            exited(false, ""),
            exited(true, "not a response"),
            exited(false, "HTTP/2.0 200 OK\n\r\n[{\"number\":"),
            Ended::TimedOut,
            Ended::NotStarted("not found".to_string()),
        ] {
            assert!(matches!(lost("GET", ended), TransportError::Unavailable(_)));
        }
    }

    #[test]
    fn what_gh_says_about_a_failure_is_shown_as_data() {
        let said = format!(
            "gh: \u{1b}[31mNot Found\u{1b}[0m (HTTP 404)\r\n\n   \nsecond\u{7}\nthird\nfourth\nfifth\nsixth\n{}\n",
            "x".repeat(400)
        );
        let lines = diagnostic_lines(said.as_bytes());
        assert_eq!(
            lines,
            [
                "prio: gh: gh: \\u{1b}[31mNot Found\\u{1b}[0m (HTTP 404)",
                "prio: gh: second\\u{7}",
                "prio: gh: third",
                "prio: gh: fourth",
                "prio: gh: fifth",
            ]
        );
        // A long line is cut, and bytes that are not UTF-8 are shown as such.
        let long = diagnostic_lines(format!("{}\n", "x".repeat(400)).as_bytes());
        assert_eq!(long, [format!("prio: gh: {}", "x".repeat(300))]);
        assert_eq!(diagnostic_lines(b"a\xffb\n"), ["prio: gh: a\u{fffd}b"]);
        assert!(diagnostic_lines(b"").is_empty());
    }

    #[test]
    fn a_program_that_cannot_be_started_sent_nothing() {
        let missing = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/prio-tests/no-such-directory/no-such-program");
        let mut transport = GhCli::with_program(missing);
        let error = transport
            .send(&request(
                "POST",
                "/repos/example-org/alpha/issues",
                Some(json!({"title": "t"})),
            ))
            .unwrap_err();
        match error {
            TransportError::Unavailable(detail) => {
                assert!(detail.contains("could not be started"), "{detail}");
                // The message goes on to the program: it names no path.
                assert!(!detail.contains("no-such"), "{detail}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The stand-in for `gh` that is checked in beside the tests. It is not
    /// `gh`. What these tests establish is that the host hands a program its
    /// arguments and the body, and reads what the program prints and how it
    /// ends; they say nothing about the real program.
    fn stand_in() -> GhCli {
        GhCli::with_program(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gh-stand-in.sh"))
    }

    #[test]
    fn a_request_goes_to_the_program_and_its_answer_comes_back() {
        let mut transport = stand_in();
        let write = request(
            "POST",
            "/stand-in/echo",
            Some(json!({"title": "A \"title\"", "body": "line one\nline two"})),
        );
        let echoed = transport.send(&write).unwrap();
        assert_eq!(echoed.status, 200);
        assert_eq!(echoed.header("content-type"), Some("text/plain"));
        let text = String::from_utf8(echoed.body).unwrap();
        // The program was run with exactly the arguments built for the
        // request, the body arrived on its standard input and not among them,
        // and it was told to print plainly and ask nothing.
        let arguments: Vec<&str> = text
            .lines()
            .filter_map(|line| line.strip_prefix("argument: "))
            .collect();
        assert_eq!(arguments, GhCli::arguments(&write).unwrap());
        assert!(
            text.contains(
                "body: {\"title\":\"A \\\"title\\\"\",\"body\":\"line one\\nline two\"}\n"
            ),
            "{text}"
        );
        assert!(
            text.ends_with("NO_COLOR=1 GH_PROMPT_DISABLED=1\n"),
            "{text}"
        );

        // A request without a body gives the program nothing to read.
        let read = transport
            .send(&request("GET", "/stand-in/echo", None))
            .unwrap();
        let text = String::from_utf8(read.body).unwrap();
        assert!(text.contains("argument: GET\n"), "{text}");
        assert!(text.contains("body: \n"), "{text}");
        assert!(!text.contains("--input"), "{text}");

        // The answer to a write is its status and whatever the program
        // printed after the headers, byte for byte.
        let created = transport
            .send(&request(
                "POST",
                "/stand-in/created",
                Some(json!({"title": "t"})),
            ))
            .unwrap();
        assert_eq!(created.status, 201);
        assert_eq!(
            created.body,
            b"{\"number\": 7, \"received\": {\"title\":\"t\"}}"
        );
        // GraphQL is asked for by name.
        let graphql = transport
            .send(&request("POST", "/graphql", Some(json!({"query": "{}"}))))
            .unwrap();
        assert_eq!(graphql.body, b"{\"data\": {\"asked\": \"graphql\"}}");
    }

    #[test]
    fn how_the_program_ends_decides_what_is_known_about_a_request() {
        let mut transport = stand_in();
        let body = || Some(json!({"title": "t"}));
        // A status that is not a success makes the program report failure.
        // What it printed is the answer all the same.
        for (method, path, status) in [
            ("GET", "/stand-in/missing", 404),
            ("PATCH", "/stand-in/missing", 404),
            ("GET", "/stand-in/moved", 301),
            ("POST", "/stand-in/moved", 301),
        ] {
            let payload = if method == "GET" { None } else { body() };
            let answer = transport.send(&request(method, path, payload)).unwrap();
            assert_eq!(answer.status, status, "{method} {path}");
        }
        // No answer: a request that only reads changed nothing; a write may
        // have been carried out.
        assert!(matches!(
            transport.send(&request("GET", "/stand-in/silent", None)),
            Err(TransportError::Unavailable(_))
        ));
        match transport.send(&request("POST", "/stand-in/silent", body())) {
            Err(TransportError::NoResponse(detail)) => {
                // What the program wrote about its failure is for whoever
                // runs the host. It is not in what goes on to the program.
                assert!(!detail.contains("was told to fail"), "{detail}");
            }
            other => panic!("{other:?}"),
        }
        // The status arrived and the body did not.
        assert!(matches!(
            transport.send(&request("POST", "/stand-in/cut-short", body())),
            Err(TransportError::NoResponse(_))
        ));
        // Something the stand-in has no answer for is a failure without one.
        assert!(matches!(
            transport.send(&request("PATCH", "/stand-in/unprepared", body())),
            Err(TransportError::NoResponse(_))
        ));
        // A program that does not finish is stopped, and nothing is known.
        let started = Instant::now();
        let mut hurried = stand_in().with_timeout(Duration::from_millis(300));
        assert!(matches!(
            hurried.send(&request("PATCH", "/stand-in/slow", body())),
            Err(TransportError::NoResponse(_))
        ));
        assert!(matches!(
            hurried.send(&request("GET", "/stand-in/slow", None)),
            Err(TransportError::Unavailable(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        command
    }

    #[test]
    fn a_process_gets_its_input_and_gives_its_output_and_status() {
        // A stand-in that prints a response head and then what it was given.
        let (ended, diagnostics) = run_process(
            shell(
                "printf 'HTTP/2.0 201 Created\\nContent-Type: application/json\\r\\n\\r\\n'; cat; echo note >&2; exit 1",
            ),
            Some(b"{\"title\":\"t\"}".to_vec()),
            Duration::from_secs(30),
        );
        let Ended::Exited {
            success,
            stdout,
            whole,
        } = ended
        else {
            panic!("{ended:?}")
        };
        assert!(!success);
        assert!(whole);
        assert_eq!(diagnostics, b"note\n");
        let response = parse_response(&stdout).unwrap();
        assert_eq!(response.status, 201);
        assert_eq!(response.body, b"{\"title\":\"t\"}");

        let (quiet, _) = run_process(shell("exit 0"), None, Duration::from_secs(30));
        assert_eq!(
            quiet,
            Ended::Exited {
                success: true,
                stdout: Vec::new(),
                whole: true
            }
        );
    }

    #[test]
    fn a_process_that_does_not_finish_is_stopped() {
        let started = Instant::now();
        let (ended, _) = run_process(shell("exec sleep 60"), None, Duration::from_millis(200));
        assert_eq!(ended, Ended::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_fixture_answers_from_its_script_and_records_every_request() {
        let mut fixture = Fixture::new()
            .get("/repos/example-org/alpha", json!({"name": "alpha"}))
            .answer(
                "post",
                "/repos/example-org/alpha/issues",
                Response::json(201, &json!({"number": 1})),
            )
            .answer(
                "POST",
                "/repos/example-org/alpha/issues",
                Response::json(201, &json!({"number": 2})),
            )
            .fail(
                "PATCH",
                "/repos/example-org/alpha/issues/1",
                TransportError::NoResponse("lost".to_string()),
            )
            .get("/repos/example-org/beta", json!({"name": "beta"}));
        let log = fixture.log();
        let post = request(
            "POST",
            "/repos/example-org/alpha/issues",
            Some(json!({"title": "t"})),
        );
        // Answers for one method and path come in the order scripted.
        assert_eq!(fixture.send(&post).unwrap().body, b"{\"number\":1}");
        assert_eq!(fixture.send(&post).unwrap().body, b"{\"number\":2}");
        // When they are used up, a further request is not answered.
        assert!(matches!(
            fixture.send(&post),
            Err(TransportError::Unavailable(_))
        ));
        assert_eq!(
            fixture.send(&request("PATCH", "/repos/example-org/alpha/issues/1", None)),
            Err(TransportError::NoResponse("lost".to_string()))
        );
        let read = fixture
            .send(&request("GET", "/repos/example-org/alpha", None))
            .unwrap();
        assert_eq!(read.status, 200);
        assert_eq!(
            read.header("Content-Type"),
            Some("application/json; charset=utf-8")
        );
        // A path that differs in anything is another request.
        assert!(
            fixture
                .send(&request("GET", "/repos/example-org/alpha?x=1", None))
                .is_err()
        );

        assert_eq!(
            log.sent(),
            [
                "POST /repos/example-org/alpha/issues",
                "POST /repos/example-org/alpha/issues",
                "POST /repos/example-org/alpha/issues",
                "PATCH /repos/example-org/alpha/issues/1",
                "GET /repos/example-org/alpha",
                "GET /repos/example-org/alpha?x=1",
            ]
        );
        assert_eq!(log.requests()[0].body, Some(json!({"title": "t"})));
        assert_eq!(
            log.unscripted(),
            [
                "POST /repos/example-org/alpha/issues",
                "GET /repos/example-org/alpha?x=1"
            ]
        );
        assert_eq!(log.unused(), ["GET /repos/example-org/beta"]);
    }

    #[test]
    fn a_fixture_can_be_read_from_json() {
        let mut fixture = Fixture::from_json(
            r#"[
                {"note": "the first page", "method": "GET", "path": "/repos/example-org/alpha/issues?per_page=100",
                 "status": 200, "headers": {"link": "<https://api.github.com/x?page=2>; rel=\"next\""}, "body": [{"number": 1}]},
                {"method": "get", "path": "/repos/example-org/alpha/readme", "status": 502, "text": "<html>bad gateway</html>"},
                {"method": "DELETE", "path": "/repos/example-org/alpha/issues/1/lock", "status": 204},
                {"method": "POST", "path": "/repos/example-org/alpha/issues", "error": "no_response", "message": "the line dropped"},
                {"method": "POST", "path": "/repos/example-org/beta/issues", "error": "unavailable"}
            ]"#,
        )
        .unwrap();
        let first = fixture
            .send(&request(
                "GET",
                "/repos/example-org/alpha/issues?per_page=100",
                None,
            ))
            .unwrap();
        assert_eq!(first.body, b"[{\"number\":1}]");
        assert_eq!(
            first.header("link"),
            Some("<https://api.github.com/x?page=2>; rel=\"next\"")
        );
        let page = fixture
            .send(&request("GET", "/repos/example-org/alpha/readme", None))
            .unwrap();
        assert_eq!(
            (page.status, page.body.as_slice()),
            (502, &b"<html>bad gateway</html>"[..])
        );
        let empty = fixture
            .send(&request(
                "DELETE",
                "/repos/example-org/alpha/issues/1/lock",
                None,
            ))
            .unwrap();
        assert_eq!((empty.status, empty.body.len()), (204, 0));
        assert_eq!(
            fixture.send(&request("POST", "/repos/example-org/alpha/issues", None)),
            Err(TransportError::NoResponse("the line dropped".to_string()))
        );
        assert!(matches!(
            fixture.send(&request("POST", "/repos/example-org/beta/issues", None)),
            Err(TransportError::Unavailable(_))
        ));
        assert!(fixture.log().unused().is_empty());
        assert!(fixture.log().unscripted().is_empty());
    }

    #[test]
    fn a_malformed_fixture_is_rejected() {
        for text in [
            "",
            "{}",
            "[1]",
            r#"[{"path": "/x", "status": 200}]"#,
            r#"[{"method": "GET", "status": 200}]"#,
            r#"[{"method": "GET", "path": "x", "status": 200}]"#,
            r#"[{"method": "GET", "path": "/x"}]"#,
            r#"[{"method": "GET", "path": "/x", "status": 99}]"#,
            r#"[{"method": "GET", "path": "/x", "status": "200"}]"#,
            r#"[{"method": "GET", "path": "/x", "status": 200, "stauts": 1}]"#,
            r#"[{"method": "GET", "path": "/x", "status": 200, "headers": ["a"]}]"#,
            r#"[{"method": "GET", "path": "/x", "status": 200, "headers": {"a": 1}}]"#,
            r#"[{"method": "GET", "path": "/x", "status": 200, "body": 1, "text": "1"}]"#,
            r#"[{"method": "GET", "path": "/x", "status": 200, "message": "m"}]"#,
            r#"[{"method": "GET", "path": "/x", "error": "lost"}]"#,
            r#"[{"method": "GET", "path": "/x", "error": "no_response", "status": 200}]"#,
            r#"[{"method": "GET", "path": "/x", "error": 1}]"#,
        ] {
            assert!(Fixture::from_json(text).is_err(), "{text}");
        }
        assert!(Fixture::load(Path::new("/nonexistent/fixture.json")).is_err());
    }
}
