//! The host configuration: the database connections a host offers, where its
//! index is, and the capabilities it grants to the subagents of particular
//! documents.
//!
//! The file belongs to the person who runs the host. It holds addresses and
//! may hold credentials, so it lives outside any repository and nothing in it
//! reaches a program: a program names a connection, never what is behind it.
//!
//! ```toml
//! [connections.main]
//! url = "postgresql:///appdb?host=/run/example"
//! statement_timeout_ms = 30000
//!
//! [connections.index]
//! url = "postgresql:///prio_index?host=/run/example"
//!
//! [index]
//! connection = "index"
//!
//! [grants."example.ns/agent-name"]
//! source = "/srv/example/agents/agent.prio"
//! sha256 = "…"                                  # optional
//! capabilities = ["db:main", "clock", "fs.read:/srv/example/notes"]
//! ```
//!
//! A grant is bound to a document, not to the name a document gives its
//! subagent: anybody can write a document that declares any namespace and
//! name, so a name alone is no key to a grant. See [`HostConfig::standing`].
//!
//! A key the host does not know is an error, at the top level and inside
//! every table: a misspelt `conections` is never silently ignored.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use postgres::config::{Host as PostgresHost, SslMode};
use prio_lang::check::{CAPABILITY_CLASSES, split_capability};
use toml::Spanned;
use toml::de::{DeTable, DeValue};

use crate::modules::core::sha256_hex;
use crate::modules::git_observation::{
    GitCheckout, GitContentBinding, disjoint_checkouts, valid_binding,
};
use crate::policy::normalize_path;

/// The statement timeout of a connection that does not set one.
pub const DEFAULT_STATEMENT_TIMEOUT_MS: u64 = 30_000;

/// The longest statement timeout PostgreSQL accepts, in milliseconds.
const MAX_STATEMENT_TIMEOUT_MS: i64 = i32::MAX as i64;

/// How long opening a connection may take when its URL does not say.
const DEFAULT_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// One named database connection.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionConfig {
    /// A PostgreSQL connection URL or `key=value` string.
    pub url: String,
    /// Longest time one statement may run, in milliseconds. Zero means no
    /// limit.
    pub statement_timeout_ms: u64,
    /// A PEM bundle of trusted certificate authorities for verified TLS.
    pub tls_ca_file: Option<PathBuf>,
}

impl ConnectionConfig {
    /// A connection with the default statement timeout.
    pub fn new(url: impl Into<String>) -> ConnectionConfig {
        ConnectionConfig {
            url: url.into(),
            statement_timeout_ms: DEFAULT_STATEMENT_TIMEOUT_MS,
            tls_ca_file: None,
        }
    }

    /// The settings of the PostgreSQL client for this connection, or why the
    /// connection cannot be used. The message never repeats the URL, which
    /// may hold a password.
    pub fn client_config(&self) -> Result<postgres::Config, String> {
        let mut config = self.url.parse::<postgres::Config>().map_err(|error| {
            let cause = std::error::Error::source(&error)
                .map(|cause| format!(": {cause}"))
                .unwrap_or_default();
            format!("{error}{cause}")
        })?;
        if config.get_hosts().is_empty() && config.get_hostaddrs().is_empty() {
            return Err(
                "the connection names no host; give a host name or the directory of a Unix socket, for example host=/run/postgresql"
                    .to_string(),
            );
        }
        match &self.tls_ca_file {
            Some(path) => {
                if !path.is_absolute() {
                    return Err("'tls_ca_file' must name an absolute path".to_string());
                }
                if config.get_hosts().is_empty()
                    || config
                        .get_hosts()
                        .iter()
                        .any(|host| !matches!(host, PostgresHost::Tcp(_)))
                {
                    return Err("verified TLS needs a TCP 'host' for every address".to_string());
                }
                if config.get_ssl_mode() == SslMode::Disable {
                    return Err("'tls_ca_file' conflicts with sslmode=disable".to_string());
                }
                config.ssl_mode(SslMode::Require);
            }
            None => {
                if config.get_ssl_mode() == SslMode::Require {
                    return Err("sslmode=require needs a configured 'tls_ca_file'".to_string());
                }
                config.ssl_mode(SslMode::Disable);
            }
        }
        if self.statement_timeout_ms > MAX_STATEMENT_TIMEOUT_MS as u64 {
            return Err(format!(
                "a statement timeout is at most {MAX_STATEMENT_TIMEOUT_MS} milliseconds"
            ));
        }
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(DEFAULT_CONNECT_TIMEOUT);
        }
        Ok(config)
    }
}

impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The URL may hold a password; it is never printed.
        f.debug_struct("ConnectionConfig")
            .field("url", &"<redacted>")
            .field("statement_timeout_ms", &self.statement_timeout_ms)
            .field("verified_tls", &self.tls_ca_file.is_some())
            .finish()
    }
}

/// Capabilities the host grants, every time it runs it, to the subagent of
/// one document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// The document, as an absolute path with every symbolic link resolved.
    pub source: PathBuf,
    /// When set, the grant holds only while the document has exactly this
    /// content: the SHA-256 of its bytes, in lower-case hexadecimal.
    pub sha256: Option<String>,
    /// A separate pin over the source and resolved import closure.
    pub program_sha256: Option<String>,
    /// The capabilities, each once, in the order the file lists them.
    pub capabilities: Vec<String>,
}

/// What the configuration grants to one program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing<'a> {
    /// The configuration has no grant for a subagent of this name.
    Nothing,
    /// The grant applies to the program.
    Granted(&'a Grant),
    /// The configuration has a grant for a subagent of this name, and it
    /// does not apply to this program: why, for the person running it.
    Withheld(String),
}

/// Where the index lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexConfig {
    /// The name of the configured connection the index is kept in. It is the
    /// host's: `db.connect` does not offer it to programs.
    pub connection: String,
}

/// Trusted tools and checkout bindings for targeted Git observations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitObservationConfig {
    pub program: PathBuf,
    pub runtime_files: Vec<PathBuf>,
    pub checkouts: BTreeMap<String, GitCheckout>,
    pub content: BTreeMap<String, GitContentBinding>,
}

/// What a host is configured with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostConfig {
    /// The configured connections, by name.
    pub connections: BTreeMap<String, ConnectionConfig>,
    /// The index, when the host has one.
    pub index: Option<IndexConfig>,
    /// Optional Git observation tool and bindings. An absent configuration
    /// provides no Git acquisition authority.
    pub git: Option<GitObservationConfig>,
    /// Standing grants, by the `<namespace>/<name>` of the subagent.
    pub grants: BTreeMap<String, Grant>,
}

/// One-based line and column of a byte offset.
fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let before = &text.as_bytes()[..offset];
    let line = before.iter().filter(|byte| **byte == b'\n').count() + 1;
    let line_start = before
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map(|at| at + 1)
        .unwrap_or(0);
    let column = String::from_utf8_lossy(&before[line_start..])
        .chars()
        .count()
        + 1;
    (line, column)
}

/// Reads one configuration text.
struct Reader<'t> {
    text: &'t str,
}

type Entry<'a, 'i> = (
    &'a Spanned<toml::de::DeString<'i>>,
    &'a Spanned<DeValue<'i>>,
);

impl Reader<'_> {
    fn error(&self, span: Range<usize>, message: impl fmt::Display) -> String {
        let (line, column) = line_column(self.text, span.start);
        format!("{line}:{column}: {message}")
    }

    fn table<'a, 'i>(
        &self,
        value: &'a Spanned<DeValue<'i>>,
        what: &str,
    ) -> Result<&'a DeTable<'i>, String> {
        value.get_ref().as_table().ok_or_else(|| {
            self.error(
                value.span(),
                format!(
                    "{what} must be a table, not a {}",
                    value.get_ref().type_str()
                ),
            )
        })
    }

    /// The entries of a table whose keys must all be known.
    fn known<'a, 'i>(
        &self,
        table: &'a DeTable<'i>,
        what: &str,
        keys: &[&str],
    ) -> Result<Vec<Entry<'a, 'i>>, String> {
        let mut entries = Vec::new();
        for (key, value) in table {
            if !keys.contains(&key.get_ref().as_ref()) {
                return Err(self.error(
                    key.span(),
                    format!(
                        "unknown key '{}' in {what}; the keys are: {}",
                        key.get_ref(),
                        keys.join(", ")
                    ),
                ));
            }
            entries.push((key, value));
        }
        Ok(entries)
    }

    fn connection(
        &self,
        name: &Spanned<toml::de::DeString<'_>>,
        value: &Spanned<DeValue<'_>>,
    ) -> Result<ConnectionConfig, String> {
        let label = name.get_ref();
        let valid = !label.is_empty()
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
        if !valid {
            return Err(self.error(
                name.span(),
                format!(
                    "'{label}' is not a connection name; a name consists of letters, digits, '_', '-' and '.'"
                ),
            ));
        }
        let what = format!("connection '{label}'");
        let table = self.table(value, &what)?;
        let mut url = None;
        let mut statement_timeout_ms = DEFAULT_STATEMENT_TIMEOUT_MS;
        let mut tls_ca_file = None;
        for (key, value) in self.known(
            table,
            &what,
            &["url", "statement_timeout_ms", "tls_ca_file"],
        )? {
            match key.get_ref().as_ref() {
                "url" => match value.get_ref().as_str() {
                    Some(text) => url = Some((text.to_string(), value.span())),
                    None => return Err(self.error(value.span(), "'url' must be a string")),
                },
                "tls_ca_file" => tls_ca_file = Some(self.absolute_path(value, "tls_ca_file")?),
                _ => {
                    let milliseconds = value
                        .get_ref()
                        .as_integer()
                        .and_then(|number| i64::from_str_radix(number.as_str(), number.radix()).ok())
                        .filter(|number| (0..=MAX_STATEMENT_TIMEOUT_MS).contains(number))
                        .ok_or_else(|| {
                            self.error(
                                value.span(),
                                format!(
                                    "'statement_timeout_ms' must be a number of milliseconds from 0 to {MAX_STATEMENT_TIMEOUT_MS}"
                                ),
                            )
                        })?;
                    statement_timeout_ms = milliseconds as u64;
                }
            }
        }
        let Some((url, url_span)) = url else {
            return Err(self.error(value.span(), format!("{what} has no 'url'")));
        };
        let connection = ConnectionConfig {
            url,
            statement_timeout_ms,
            tls_ca_file,
        };
        connection
            .client_config()
            .map_err(|problem| self.error(url_span, format!("the 'url' of {what}: {problem}")))?;
        Ok(connection)
    }

    /// The `[index]` table: the name of the connection the index is kept
    /// in, and where it is written, to be checked once every connection is
    /// known.
    fn index(&self, value: &Spanned<DeValue<'_>>) -> Result<(String, Range<usize>), String> {
        let table = self.table(value, "'index'")?;
        let mut connection = None;
        for (_, value) in self.known(table, "'index'", &["connection"])? {
            match value.get_ref().as_str() {
                Some(name) => connection = Some((name.to_string(), value.span())),
                None => {
                    return Err(self.error(
                        value.span(),
                        "the 'connection' of 'index' must be a string: the name of a configured connection",
                    ));
                }
            }
        }
        connection.ok_or_else(|| {
            self.error(
                value.span(),
                "'index' has no 'connection': the name of the configured connection the index is kept in",
            )
        })
    }

    fn absolute_path(&self, value: &Spanned<DeValue<'_>>, key: &str) -> Result<PathBuf, String> {
        value
            .get_ref()
            .as_str()
            .map(PathBuf::from)
            .filter(|path| {
                path.is_absolute() && path != Path::new("/") && path == &normalize_path(path)
            })
            .ok_or_else(|| {
                self.error(
                    value.span(),
                    format!("'{key}' must be an absolute, normalized path"),
                )
            })
    }

    fn git_checkout(&self, value: &Spanned<DeValue<'_>>) -> Result<GitCheckout, String> {
        let table = self.table(value, "a Git checkout binding")?;
        let mut paths = BTreeMap::new();
        for (key, entry) in self.known(
            table,
            "a Git checkout binding",
            &["path", "git_dir", "common_dir"],
        )? {
            let key = key.get_ref().as_ref();
            paths.insert(key, self.absolute_path(entry, key)?);
        }
        let mut take = |key| {
            paths.remove(key).ok_or_else(|| {
                self.error(
                    value.span(),
                    format!("a Git checkout binding needs '{key}'"),
                )
            })
        };
        Ok(GitCheckout {
            path: take("path")?,
            git_dir: take("git_dir")?,
            common_dir: take("common_dir")?,
        })
    }

    fn git_content(&self, value: &Spanned<DeValue<'_>>) -> Result<GitContentBinding, String> {
        let what = "a Git content binding";
        let table = self.table(value, what)?;
        let entries = self.known(table, what, &["checkout", "commit", "paths"])?;
        let field = |key| {
            entries
                .iter()
                .find(|(name, _)| name.get_ref().as_ref() == key)
                .map(|(_, entry)| *entry)
                .ok_or_else(|| self.error(value.span(), format!("{what} needs '{key}'")))
        };
        let string = |key| {
            let entry = field(key)?;
            entry
                .get_ref()
                .as_str()
                .ok_or_else(|| self.error(entry.span(), format!("'{key}' must be a string")))
        };
        let paths = field("paths")?;
        let paths = paths.get_ref().as_array().ok_or_else(|| {
            self.error(
                paths.span(),
                "'paths' must be a list of repository-relative paths",
            )
        })?;
        let paths = paths
            .iter()
            .map(|path| {
                path.get_ref()
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| self.error(path.span(), "a Git content path must be a string"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        GitContentBinding::new(string("checkout")?, string("commit")?, paths)
            .map_err(|message| self.error(value.span(), message))
    }

    fn git(&self, value: &Spanned<DeValue<'_>>) -> Result<GitObservationConfig, String> {
        let table = self.table(value, "'git'")?;
        let mut program = None;
        let mut runtime_files = Vec::new();
        let mut checkouts = BTreeMap::new();
        let mut content = BTreeMap::new();
        for (key, entry) in self.known(
            table,
            "'git'",
            &["program", "runtime_files", "checkouts", "content"],
        )? {
            match key.get_ref().as_ref() {
                "program" => program = Some(self.absolute_path(entry, "program")?),
                "runtime_files" => {
                    let entries = entry.get_ref().as_array().ok_or_else(|| {
                        self.error(entry.span(), "'runtime_files' must be a list of paths")
                    })?;
                    if entries.len() > 32 {
                        return Err(
                            self.error(entry.span(), "'runtime_files' allows at most 32 files")
                        );
                    }
                    for entry in entries.iter() {
                        runtime_files.push(self.absolute_path(entry, "runtime_files")?);
                    }
                }
                "checkouts" => {
                    for (name, value) in self.table(entry, "'git.checkouts'")? {
                        let label = name.get_ref();
                        if !valid_binding(label) {
                            return Err(self.error(name.span(), "a Git checkout binding name must have 1–128 letters, digits, underscores, dots or hyphens"));
                        }
                        checkouts.insert(label.to_string(), self.git_checkout(value)?);
                    }
                }
                _ => {
                    for (name, value) in self.table(entry, "'git.content'")? {
                        let label = name.get_ref();
                        if !valid_binding(label) {
                            return Err(self.error(name.span(), "a Git content binding name must have 1–128 letters, digits, underscores, dots or hyphens"));
                        }
                        content.insert(label.to_string(), self.git_content(value)?);
                    }
                }
            }
        }
        let program = program
            .ok_or_else(|| self.error(value.span(), "'git' needs an absolute 'program' path"))?;
        if !disjoint_checkouts(&checkouts) {
            return Err(self.error(
                value.span(),
                "Git checkout roots must be distinct and nonoverlapping",
            ));
        }
        if content
            .values()
            .any(|binding| !checkouts.contains_key(binding.checkout()))
        {
            return Err(self.error(
                value.span(),
                "a Git content binding names an unknown checkout",
            ));
        }
        Ok(GitObservationConfig {
            program,
            runtime_files,
            checkouts,
            content,
        })
    }

    fn grant(
        &self,
        subagent: &Spanned<toml::de::DeString<'_>>,
        value: &Spanned<DeValue<'_>>,
    ) -> Result<Grant, String> {
        let label = subagent.get_ref();
        let named = matches!(
            label.split_once('/'),
            Some((namespace, name)) if !namespace.is_empty() && !name.is_empty() && !name.contains('/')
        );
        if !named {
            return Err(self.error(
                subagent.span(),
                format!(
                    "'{label}' does not name a subagent; grants are given to <namespace>/<name>"
                ),
            ));
        }
        let what = format!("the grants of '{label}'");
        let table = self.table(value, &what)?;
        let mut source = None;
        let mut sha256 = None;
        let mut program_sha256 = None;
        let mut capabilities = None;
        for (key, value) in self.known(
            table,
            &what,
            &["source", "sha256", "program-sha256", "capabilities"],
        )? {
            match key.get_ref().as_ref() {
                "source" => source = Some(self.source(value, &what)?),
                "sha256" => sha256 = Some(self.sha256(value, &what, "sha256")?),
                "program-sha256" => {
                    program_sha256 = Some(self.sha256(value, &what, "program-sha256")?)
                }
                _ => capabilities = Some(self.capabilities(value)?),
            }
        }
        let Some(source) = source else {
            return Err(self.error(
                value.span(),
                format!(
                    "{what} have no 'source': a grant names the document it is for, by its absolute path"
                ),
            ));
        };
        let Some(capabilities) = capabilities else {
            return Err(self.error(value.span(), format!("{what} have no 'capabilities'")));
        };
        Ok(Grant {
            source,
            sha256,
            program_sha256,
            capabilities,
        })
    }

    /// The document a grant is for: an absolute path, resolved to the file
    /// it leads to now.
    fn source(&self, value: &Spanned<DeValue<'_>>, what: &str) -> Result<PathBuf, String> {
        let problem = |message: String| self.error(value.span(), message);
        let text = value.get_ref().as_str().ok_or_else(|| {
            problem(format!(
                "the 'source' of {what} must be a string: the absolute path of a document"
            ))
        })?;
        let path = Path::new(text);
        if !path.is_absolute() {
            return Err(problem(format!(
                "the 'source' of {what} must be an absolute path, not '{text}'"
            )));
        }
        let resolved = std::fs::canonicalize(path).map_err(|e| {
            problem(format!(
                "the 'source' of {what}, {text}, cannot be used: {e}"
            ))
        })?;
        if !resolved.is_file() {
            return Err(problem(format!(
                "the 'source' of {what}, {text}, is not a file"
            )));
        }
        Ok(resolved)
    }

    fn sha256(
        &self,
        value: &Spanned<DeValue<'_>>,
        what: &str,
        field: &str,
    ) -> Result<String, String> {
        match value.get_ref().as_str() {
            Some(text) if text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit()) => {
                Ok(text.to_ascii_lowercase())
            }
            _ => Err(self.error(
                value.span(),
                format!(
                    "the '{field}' of {what} must be a SHA-256 digest in 64 hexadecimal digits"
                ),
            )),
        }
    }

    fn capabilities(&self, value: &Spanned<DeValue<'_>>) -> Result<Vec<String>, String> {
        let items = value
            .get_ref()
            .as_array()
            .ok_or_else(|| self.error(value.span(), "'capabilities' must be a list of strings"))?;
        let mut list = Vec::new();
        for item in items.iter() {
            let capability = item.get_ref().as_str().ok_or_else(|| {
                self.error(item.span(), "'capabilities' must be a list of strings")
            })?;
            check_capability(capability).map_err(|problem| self.error(item.span(), problem))?;
            if !list.iter().any(|held| held == capability) {
                list.push(capability.to_string());
            }
        }
        Ok(list)
    }
}

/// Whether a capability can ever cover a use: its class exists, and it has an
/// argument exactly when the class takes one.
fn check_capability(capability: &str) -> Result<(), String> {
    let (class, argument) = split_capability(capability);
    if class == "git.content" && !argument.is_some_and(valid_binding) {
        return Err("git.content needs one exact content binding identifier".to_owned());
    }
    let Some((_, takes_argument)) = CAPABILITY_CLASSES.iter().find(|(name, _)| *name == class)
    else {
        let classes: Vec<&str> = CAPABILITY_CLASSES.iter().map(|(name, _)| *name).collect();
        return Err(format!(
            "unknown capability '{capability}'; the classes are: {}",
            classes.join(", ")
        ));
    };
    match (takes_argument, argument) {
        (false, Some(_)) => Err(format!("capability '{class}' takes no argument")),
        (true, None | Some("")) => Err(format!(
            "capability '{class}' needs an argument: write {class}:<what it applies to>, or {class}:* for all"
        )),
        // A directory written here is relative to nothing the host could
        // name, so it could never cover a directory that is read.
        (true, Some(directory)) if class == "fs.read" && !Path::new(directory).is_absolute() => {
            Err(format!(
                "the directory of '{capability}' must be an absolute path; '/' covers every directory"
            ))
        }
        _ => Ok(()),
    }
}

/// Where the configuration is looked for when no path is given.
fn default_path_from(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    // A relative directory in either variable is invalid and is ignored.
    let absolute = |value: Option<OsString>| value.map(PathBuf::from).filter(|p| p.is_absolute());
    let base = absolute(xdg).or_else(|| absolute(home).map(|home| home.join(".config")))?;
    Some(base.join("prio").join("host.toml"))
}

impl HostConfig {
    /// Reads a configuration text. An error starts with `line:column:`. The
    /// `source` of each grant is looked up in the file system: a grant for a
    /// document that is not there is an error, not a grant that never
    /// applies.
    pub fn parse(text: &str) -> Result<HostConfig, String> {
        let reader = Reader { text };
        let document = DeTable::parse(text).map_err(|error| {
            let message = error.message().to_string();
            match error.span() {
                Some(span) => reader.error(span, message),
                None => message,
            }
        })?;
        let mut config = HostConfig::default();
        let mut index = None;
        for (key, value) in reader.known(
            document.get_ref(),
            "the configuration",
            &["connections", "index", "git", "grants"],
        )? {
            match key.get_ref().as_ref() {
                "connections" => {
                    for (name, entry) in reader.table(value, "'connections'")? {
                        let connection = reader.connection(name, entry)?;
                        config
                            .connections
                            .insert(name.get_ref().to_string(), connection);
                    }
                }
                "index" => index = Some(reader.index(value)?),
                "git" => config.git = Some(reader.git(value)?),
                _ => {
                    for (subagent, entry) in reader.table(value, "'grants'")? {
                        let grant = reader.grant(subagent, entry)?;
                        config.grants.insert(subagent.get_ref().to_string(), grant);
                    }
                }
            }
        }
        if let Some((connection, span)) = index {
            if !config.connections.contains_key(&connection) {
                return Err(reader.error(
                    span,
                    format!(
                        "the index is kept in the connection '{connection}', which is not configured; define it in [connections.{connection}]"
                    ),
                ));
            }
            config.index = Some(IndexConfig { connection });
        }
        Ok(config)
    }

    /// The connections a program can open with `db.connect`: all of them but
    /// the one the index is kept in, which is the host's own.
    pub fn program_connections(&self) -> BTreeMap<String, ConnectionConfig> {
        let mut connections = self.connections.clone();
        if let Some(index) = &self.index {
            connections.remove(&index.connection);
        }
        connections
    }

    /// The connection the index is kept in, when the host has an index.
    pub fn index_connection(&self) -> Option<&ConnectionConfig> {
        self.index
            .as_ref()
            .and_then(|index| self.connections.get(&index.connection))
    }

    /// Reads the configuration file at a path the caller chose. The file
    /// must exist.
    pub fn load(path: &Path) -> Result<HostConfig, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read the host configuration {}: {e}", path.display()))?;
        HostConfig::parse(&text).map_err(|problem| format!("{}:{problem}", path.display()))
    }

    /// `$XDG_CONFIG_HOME/prio/host.toml`, or `$HOME/.config/prio/host.toml`
    /// when the first variable is not set.
    pub fn default_path() -> Option<PathBuf> {
        default_path_from(
            std::env::var_os("XDG_CONFIG_HOME"),
            std::env::var_os("HOME"),
        )
    }

    /// Reads the configuration at the default path. A file that does not
    /// exist is the empty configuration; a file that exists and cannot be
    /// read or is wrong is an error.
    pub fn load_default() -> Result<HostConfig, String> {
        let Some(path) = HostConfig::default_path() else {
            return Ok(HostConfig::default());
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                HostConfig::parse(&text).map_err(|problem| format!("{}:{problem}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HostConfig::default()),
            Err(e) => Err(format!(
                "cannot read the host configuration {}: {e}",
                path.display()
            )),
        }
    }

    /// What the configuration grants to a program: the subagent that calls
    /// itself `namespace/name`, built from the document at `document`, whose
    /// bytes had the SHA-256 `built` when they were read for the build.
    ///
    /// The name a document gives its subagent is the document's to choose,
    /// so it is not enough: the grant applies only when the document is the
    /// one the grant names, its symbolic links resolved, and when it still
    /// has the content that was built (and the content the grant pins, if it
    /// pins one).
    pub fn standing(
        &self,
        namespace: &str,
        name: &str,
        document: &Path,
        built: &str,
    ) -> Standing<'_> {
        self.standing_program(namespace, name, document, built, None)
    }

    pub fn standing_program(
        &self,
        namespace: &str,
        name: &str,
        document: &Path,
        built: &str,
        program: Option<&str>,
    ) -> Standing<'_> {
        let Some(grant) = self.grants.get(&format!("{namespace}/{name}")) else {
            return Standing::Nothing;
        };
        let resolved = match std::fs::canonicalize(document) {
            Ok(resolved) => resolved,
            Err(e) => {
                return Standing::Withheld(format!(
                    "the document {} cannot be resolved: {e}",
                    document.display()
                ));
            }
        };
        if resolved != grant.source {
            return Standing::Withheld(format!(
                "they are for the document {}, and this program was built from {}",
                grant.source.display(),
                resolved.display()
            ));
        }
        // The file the grant names must hold what was built. Otherwise the
        // document changed after it was read, or the path that was read led
        // to another file at the time.
        let now = std::fs::read(&resolved).map(|bytes| sha256_hex(&bytes));
        if now.as_deref().ok() != Some(built) {
            return Standing::Withheld(format!(
                "the document {} is not the one that was built: it changed while the program was being built",
                resolved.display()
            ));
        }
        if let Some(pinned) = &grant.sha256
            && pinned != built
        {
            return Standing::Withheld(format!(
                "they are for the document with SHA-256 {pinned}, and this one has {built}"
            ));
        }
        if grant.program_sha256.as_deref() != program {
            return Standing::Withheld(match program {
                Some(_) => {
                    "imports require a matching 'program-sha256' pin in the host configuration"
                        .into()
                }
                None => "the standing grant is pinned to a linked program".into(),
            });
        }
        Standing::Granted(grant)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_bindings_are_optional_and_validated() {
        assert!(HostConfig::parse("").unwrap().git.is_none());
        let configured = r#"
[git]
program = "/tools/bin/git"
runtime_files = ["/tools/lib/libz.so"]

[git.checkouts.sample]
path = "/example/linked"
git_dir = "/example/source/.git/worktrees/linked"
common_dir = "/example/source/.git"

[git.content.catalogue]
checkout = "sample"
commit = "0123456789abcdef0123456789abcdef01234567"
paths = ["data/first.prio", "data/second.prio"]
"#;
        let git = HostConfig::parse(configured).unwrap().git.unwrap();
        assert_eq!(git.program, Path::new("/tools/bin/git"));
        assert_eq!(git.runtime_files, [Path::new("/tools/lib/libz.so")]);
        assert_eq!(git.checkouts["sample"].path, Path::new("/example/linked"));
        assert_eq!(git.content["catalogue"].checkout(), "sample");
        assert!(
            HostConfig::parse(
                &configured.replace("checkout = \"sample\"", "checkout = \"absent\"")
            )
            .is_err()
        );
        assert!(
            HostConfig::parse(&configured.replace("data/first.prio", "../first.prio")).is_err()
        );
        assert!(
            HostConfig::parse(&configured.replace("data/first.prio", "data/second.prio")).is_err()
        );
        assert!(
            HostConfig::parse(
                &configured.replace("0123456789abcdef0123456789abcdef01234567", "main")
            )
            .is_err()
        );
        assert!(check_capability("git.content:catalogue").is_ok());
        assert!(check_capability("git.content:*").is_err());
        assert!(
            HostConfig::parse(&configured.replace("/example/linked", "/example/../linked"))
                .is_err()
        );
        assert!(
            HostConfig::parse(
                &configured.replace("git.checkouts.sample", "git.checkouts.'private/name'")
            )
            .is_err()
        );
        assert!(HostConfig::parse(&configured.replace("common_dir", "unknown")).is_err());
    }

    /// A document under the workspace's `target/`, in a directory of the
    /// test's own. Returns its path with links resolved.
    fn document(test: &str, name: &str, text: &str) -> PathBuf {
        let directory = crate::test_scratch::scratch_root()
            .join("config")
            .join(test);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(name);
        std::fs::write(&path, text).unwrap();
        path.canonicalize().unwrap()
    }

    /// A path as a TOML string.
    fn quoted(path: &Path) -> String {
        let text = path.to_str().expect("a test path is UTF-8");
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    }

    /// A link at `link` to `target`, made afresh.
    fn link(target: &Path, link: &Path) {
        let _ = std::fs::remove_file(link);
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    fn example(source: &Path) -> String {
        format!(
            r#"
[connections.main]
url = "postgresql:///appdb?host=/run/example"

[connections."reports-2"]
url = "host=db.example dbname=reports user=reader connect_timeout=3"
statement_timeout_ms = 500

[grants."example.ns/agent-name"]
source = {}
capabilities = ["db:main", "clock", "github.read:example/*", "db:main"]
"#,
            quoted(source)
        )
    }

    #[test]
    fn a_configuration_is_read() {
        let source = document("read", "agent.prio", "a document\n");
        let config = HostConfig::parse(&example(&source)).unwrap();
        assert_eq!(
            config.connections.keys().collect::<Vec<_>>(),
            ["main", "reports-2"]
        );
        let main = &config.connections["main"];
        assert_eq!(main.url, "postgresql:///appdb?host=/run/example");
        assert_eq!(main.statement_timeout_ms, DEFAULT_STATEMENT_TIMEOUT_MS);
        assert_eq!(config.connections["reports-2"].statement_timeout_ms, 500);
        assert_eq!(
            config.grants.keys().collect::<Vec<_>>(),
            ["example.ns/agent-name"]
        );
        let grant = &config.grants["example.ns/agent-name"];
        assert_eq!(grant.source, source);
        assert_eq!(grant.sha256, None);
        // A capability listed twice is granted once.
        assert_eq!(
            grant.capabilities,
            ["db:main", "clock", "github.read:example/*"]
        );
        assert_eq!(HostConfig::parse("").unwrap(), HostConfig::default());
        assert_eq!(
            HostConfig::parse("[connections]\n[grants]\n").unwrap(),
            HostConfig::default()
        );
    }

    fn problem(text: &str) -> String {
        HostConfig::parse(text).unwrap_err()
    }

    #[test]
    fn unknown_keys_are_errors_wherever_they_are() {
        assert_eq!(
            problem("[conections.main]\nurl = \"host=/run/example\"\n"),
            "1:2: unknown key 'conections' in the configuration; the keys are: connections, index, git, grants"
        );
        assert_eq!(
            problem("[index]\nconnection = \"main\"\nschema = \"x\"\n"),
            "3:1: unknown key 'schema' in 'index'; the keys are: connection"
        );
        assert_eq!(
            problem("[connections.main]\nurl = \"host=/run/example\"\ntimeout = 5\n"),
            "3:1: unknown key 'timeout' in connection 'main'; the keys are: url, statement_timeout_ms, tls_ca_file"
        );
        assert_eq!(
            problem("[grants.\"a/b\"]\ncapabilities = []\ncapabilites = []\n"),
            "3:1: unknown key 'capabilites' in the grants of 'a/b'; the keys are: source, sha256, program-sha256, capabilities"
        );
        assert!(problem("title = \"x\"\n").starts_with("1:1: unknown key 'title'"));
    }

    #[test]
    fn values_of_the_wrong_shape_are_errors() {
        assert!(problem("connections = 5\n").contains("'connections' must be a table"));
        assert!(
            problem("[connections]\nmain = \"x\"\n").contains("connection 'main' must be a table")
        );
        assert!(problem("[connections.main]\nurl = 5\n").contains("'url' must be a string"));
        assert!(problem("[connections.main]\n").contains("connection 'main' has no 'url'"));
        assert!(
            problem("[connections.\"a b\"]\nurl = \"host=/run/example\"\n")
                .contains("'a b' is not a connection name")
        );
        assert!(
            problem("[connections.\"*\"]\nurl = \"host=/run/example\"\n")
                .contains("is not a connection name")
        );
        for timeout in ["-1", "2147483648", "1.5", "\"soon\""] {
            assert!(
                problem(&format!(
                    "[connections.main]\nurl = \"host=/run/example\"\nstatement_timeout_ms = {timeout}\n"
                ))
                .contains("'statement_timeout_ms' must be a number of milliseconds"),
                "{timeout}"
            );
        }
        assert!(
            problem("[grants.agent]\ncapabilities = []\n").contains("does not name a subagent")
        );
        assert!(
            problem("[grants.\"a/b/c\"]\ncapabilities = []\n").contains("does not name a subagent")
        );
        assert!(problem("[grants.\"a/b\"]\n").contains("have no 'source'"));
        assert!(
            problem("[grants.\"a/b\"]\ncapabilities = \"clock\"\n")
                .contains("must be a list of strings")
        );
        assert!(
            problem("[grants.\"a/b\"]\ncapabilities = [1]\n").contains("must be a list of strings")
        );
        // Text that is not TOML is reported with its position too.
        assert!(problem("[connections\n").starts_with("1:"));
    }

    #[test]
    fn grants_that_could_never_apply_are_errors() {
        let with = |capability: &str| {
            problem(&format!(
                "[grants.\"a/b\"]\ncapabilities = [\"{capability}\"]\n"
            ))
        };
        assert!(with("clokc").contains("unknown capability 'clokc'"));
        assert!(with("clock:utc").contains("capability 'clock' takes no argument"));
        assert!(with("db").contains("capability 'db' needs an argument"));
        assert!(with("db:").contains("capability 'db' needs an argument"));
        // A directory in the configuration is relative to nothing.
        for relative in ["fs.read:docs", "fs.read:./docs", "fs.read:*"] {
            assert!(
                with(relative).contains("must be an absolute path"),
                "{relative}: {}",
                with(relative)
            );
        }
        let source = document("never", "agent.prio", "a document\n");
        assert!(
            HostConfig::parse(&format!(
                "[grants.\"a/b\"]\nsource = {}\ncapabilities = [\"db:*\", \"fs.read:/srv/notes\", \"fs.read:/\"]\n",
                quoted(&source)
            ))
            .is_ok()
        );
    }

    #[test]
    fn the_index_is_kept_in_a_configured_connection_that_programs_do_not_get() {
        let config = HostConfig::parse(
            "[index]\nconnection = \"store\"\n\n[connections.main]\nurl = \"host=/run/example dbname=app\"\n\n[connections.store]\nurl = \"host=/run/example dbname=index\"\n",
        )
        .unwrap();
        assert_eq!(
            config.index,
            Some(IndexConfig {
                connection: "store".to_string()
            })
        );
        assert_eq!(
            config.index_connection().map(|c| c.url.as_str()),
            Some("host=/run/example dbname=index")
        );
        // The index's connection is the host's: a program cannot name it.
        assert_eq!(
            config
                .program_connections()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["main"]
        );
        // Without an index, every connection is a program's.
        let plain = HostConfig::parse("[connections.main]\nurl = \"host=/run/example\"\n").unwrap();
        assert_eq!(plain.index, None);
        assert_eq!(plain.index_connection(), None);
        assert_eq!(plain.program_connections().len(), 1);

        // The connection must be there, and be named.
        assert_eq!(
            problem("[index]\nconnection = \"store\"\n"),
            "2:14: the index is kept in the connection 'store', which is not configured; define it in [connections.store]"
        );
        assert!(problem("[index]\n").contains("'index' has no 'connection'"));
        assert!(problem("[index]\nconnection = 3\n").contains("must be a string"));
        assert!(problem("index = \"store\"\n").contains("'index' must be a table"));
    }

    #[test]
    fn a_grant_names_its_document() {
        let source = document("names", "agent.prio", "a document\n");
        let grant = |lines: &str| {
            HostConfig::parse(&format!(
                "[grants.\"a/b\"]\n{lines}capabilities = [\"clock\"]\n"
            ))
        };
        let source_of = |lines: &str| grant(lines).unwrap().grants["a/b"].source.clone();
        assert_eq!(
            source_of(&format!("source = {}\n", quoted(&source))),
            source
        );
        // A link leads to the document, and so does a path that goes round.
        let linked = source.with_file_name("link.prio");
        link(&source, &linked);
        assert_eq!(
            source_of(&format!("source = {}\n", quoted(&linked))),
            source
        );
        let roundabout = source
            .parent()
            .unwrap()
            .join("..")
            .join("names")
            .join("agent.prio");
        assert_eq!(
            source_of(&format!("source = {}\n", quoted(&roundabout))),
            source
        );
        // A grant without its document, or with a document that is not
        // there, is an error that names the table it is in.
        let problem = |lines: &str| grant(lines).unwrap_err();
        assert!(
            problem("").contains("the grants of 'a/b' have no 'source'"),
            "{}",
            problem("")
        );
        assert!(problem("source = \"agent.prio\"\n").contains("must be an absolute path"));
        assert!(problem("source = 7\n").contains("must be a string"));
        let missing = problem(&format!(
            "source = {}\n",
            quoted(&source.with_file_name("missing.prio"))
        ));
        assert!(
            missing.starts_with("2:10: the 'source' of the grants of 'a/b', ")
                && missing.contains("cannot be used"),
            "{missing}"
        );
        let directory = problem(&format!("source = {}\n", quoted(source.parent().unwrap())));
        assert!(directory.contains("is not a file"), "{directory}");
        // A link that leads nowhere is not a document either.
        let dangling = source.with_file_name("dangling.prio");
        link(&source.with_file_name("nothing.prio"), &dangling);
        assert!(problem(&format!("source = {}\n", quoted(&dangling))).contains("cannot be used"));
        assert!(
            HostConfig::parse(&format!("[grants.\"a/b\"]\nsource = {}\n", quoted(&source)))
                .unwrap_err()
                .contains("have no 'capabilities'")
        );

        // A grant may pin the document's content.
        let pin = |hash: &str| grant(&format!("source = {}\nsha256 = {hash}\n", quoted(&source)));
        let pinned = pin(&format!("\"{}\"", "AB".repeat(32))).unwrap();
        assert_eq!(
            pinned.grants["a/b"].sha256.as_deref(),
            Some("ab".repeat(32).as_str())
        );
        for hash in [
            "\"abc\"".to_string(),
            format!("\"{}\"", "g".repeat(64)),
            format!("\"{} \"", "a".repeat(63)),
            format!("\"{}\"", "a".repeat(65)),
            "64".to_string(),
        ] {
            assert!(
                pin(&hash)
                    .unwrap_err()
                    .contains("'sha256' of the grants of 'a/b' must be a SHA-256 digest"),
                "{hash}"
            );
        }
    }

    #[test]
    fn a_grant_applies_to_the_program_of_its_document_only() {
        let text = "the document\n";
        let source = document("standing", "agent.prio", text);
        let built = sha256_hex(text.as_bytes());
        let config = |extra: &str| {
            HostConfig::parse(&format!(
                "[grants.\"example.ns/agent\"]\nsource = {}\n{extra}capabilities = [\"clock\"]\n",
                quoted(&source)
            ))
            .unwrap()
        };
        let open = config("");
        let granted = |standing: Standing<'_>| match standing {
            Standing::Granted(grant) => grant.capabilities.clone(),
            other => panic!("expected the grant to apply: {other:?}"),
        };
        let withheld = |standing: Standing<'_>| match standing {
            Standing::Withheld(reason) => reason,
            other => panic!("expected the grant to be withheld: {other:?}"),
        };

        // The program of the document the grant names, built as it is.
        assert_eq!(
            granted(open.standing("example.ns", "agent", &source, &built)),
            ["clock"]
        );
        // Through a link, the document is the same document.
        let linked = source.with_file_name("link.prio");
        link(&source, &linked);
        assert_eq!(
            granted(open.standing("example.ns", "agent", &linked, &built)),
            ["clock"]
        );
        // A document elsewhere that claims the same subagent gets nothing,
        // even with the same text.
        let copy = document("standing", "copy.prio", text);
        let reason = withheld(open.standing("example.ns", "agent", &copy, &built));
        assert!(reason.contains("they are for the document"), "{reason}");
        // The grant's own document gets nothing under another name: the name
        // must match as well.
        assert_eq!(
            open.standing("example.ns", "other", &source, &built),
            Standing::Nothing
        );
        assert_eq!(
            open.standing("example", "ns/agent", &source, &built),
            Standing::Nothing
        );
        // What was built must be what the document holds.
        let reason = withheld(open.standing(
            "example.ns",
            "agent",
            &source,
            &sha256_hex(b"something else"),
        ));
        assert!(reason.contains("changed while the program"), "{reason}");
        let reason = withheld(open.standing(
            "example.ns",
            "agent",
            &source.with_file_name("gone.prio"),
            &built,
        ));
        assert!(reason.contains("cannot be resolved"), "{reason}");

        // A pinned grant holds for that content only.
        let pinned = config(&format!("sha256 = \"{built}\"\n"));
        assert_eq!(
            granted(pinned.standing("example.ns", "agent", &source, &built)),
            ["clock"]
        );
        let changed_text = "the document, changed\n";
        std::fs::write(&source, changed_text).unwrap();
        let changed = sha256_hex(changed_text.as_bytes());
        let reason = withheld(pinned.standing("example.ns", "agent", &source, &changed));
        assert!(reason.contains(&format!("SHA-256 {built}")), "{reason}");
        // A grant without a pin is for the document whatever it holds.
        assert_eq!(
            granted(open.standing("example.ns", "agent", &source, &changed)),
            ["clock"]
        );
    }

    #[test]
    fn a_connection_that_cannot_be_used_is_an_error_and_its_url_is_not_repeated() {
        let with = |url: &str| problem(&format!("[connections.main]\nurl = \"{url}\"\n"));
        let no_host = with("postgresql:///appdb");
        assert!(no_host.contains("names no host"), "{no_host}");
        let tls = with("host=db.example sslmode=require password=hunter2");
        assert!(tls.contains("needs a configured 'tls_ca_file'"), "{tls}");
        assert!(!tls.contains("hunter2"), "{tls}");
        let unknown = with("host=db.example password=hunter2 colour=blue");
        assert!(
            unknown.starts_with("2:7: the 'url' of connection 'main': "),
            "{unknown}"
        );
        assert!(unknown.contains("colour"), "{unknown}");
        assert!(!unknown.contains("hunter2"), "{unknown}");
        // Debug output does not hold the URL either.
        let config = ConnectionConfig::new("host=db.example password=hunter2");
        assert!(!format!("{config:?}").contains("hunter2"));
    }

    #[test]
    fn the_client_never_asks_for_tls_and_has_a_connect_timeout() {
        let config = ConnectionConfig::new("host=/run/example")
            .client_config()
            .unwrap();
        assert_eq!(config.get_ssl_mode(), SslMode::Disable);
        assert_eq!(config.get_connect_timeout(), Some(&DEFAULT_CONNECT_TIMEOUT));
        let config = ConnectionConfig::new("host=/run/example connect_timeout=3")
            .client_config()
            .unwrap();
        assert_eq!(
            config.get_connect_timeout(),
            Some(&std::time::Duration::from_secs(3))
        );
    }

    #[test]
    fn the_default_path_follows_the_xdg_convention() {
        let os = |text: &str| Some(OsString::from(text));
        assert_eq!(
            default_path_from(os("/xdg"), os("/home/user")),
            Some(PathBuf::from("/xdg/prio/host.toml"))
        );
        assert_eq!(
            default_path_from(None, os("/home/user")),
            Some(PathBuf::from("/home/user/.config/prio/host.toml"))
        );
        // An empty or relative directory is not a place.
        assert_eq!(
            default_path_from(os(""), os("/home/user")),
            Some(PathBuf::from("/home/user/.config/prio/host.toml"))
        );
        assert_eq!(
            default_path_from(os("relative"), os("/home/user")),
            Some(PathBuf::from("/home/user/.config/prio/host.toml"))
        );
        assert_eq!(default_path_from(None, None), None);
        assert_eq!(default_path_from(None, os("relative")), None);
    }

    #[test]
    fn a_path_given_explicitly_must_exist() {
        let missing = Path::new("target/prio-tests/no-such-directory/host.toml");
        let error = HostConfig::load(missing).unwrap_err();
        assert!(
            error.starts_with("cannot read the host configuration"),
            "{error}"
        );
    }

    #[test]
    fn positions_count_lines_and_characters() {
        assert_eq!(line_column("", 0), (1, 1));
        assert_eq!(line_column("ab\ncd", 0), (1, 1));
        assert_eq!(line_column("ab\ncd", 3), (2, 1));
        assert_eq!(line_column("ab\ncd", 4), (2, 2));
        assert_eq!(line_column("é = 1\nx", 3), (1, 3));
        assert_eq!(line_column("ab", 99), (1, 3));
    }
}
