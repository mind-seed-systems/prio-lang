//! Trusted Git catalogue acquisition. A pinned worker definition binds a
//! declared project to one host-approved checkout; the worker's independent
//! Git capability allows the host to observe it through the confined adapter.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

use super::{watch, worker};
use crate::config::{ConnectionConfig, GitObservationConfig};
use crate::error::HostError;
use crate::modules::Context;
use crate::modules::git_observation::{
    GitCheckout, GitObservation, disjoint_checkouts, valid_binding, watch_roots,
};
use crate::policy::{Authority, Capabilities};

const MAX_AGE_SECONDS: i64 = 86_400;

pub struct Binding {
    project: String,
    checkout: String,
    checkout_kind: String,
    binding_sha256: String,
    max_age_seconds: i64,
}

fn argument(problem: &str) -> HostError {
    HostError::new("host.bad_argument", problem)
}

fn valid_key(value: &str) -> bool {
    valid_binding(value) && !matches!(value, "." | "..")
}

fn valid_project(value: &str) -> bool {
    if let Some(id) = value.strip_prefix("local:") {
        return valid_key(id);
    }
    value
        .strip_prefix("forge:")
        .and_then(|identity| identity.split_once(':'))
        .is_some_and(|(issuer, id)| {
            valid_key(issuer)
                && valid_key(id)
                && !issuer.bytes().any(|byte| byte.is_ascii_uppercase())
        })
}

impl Binding {
    pub fn parse(acquire: &Json) -> Result<Self, HostError> {
        let fields = acquire
            .as_object()
            .ok_or_else(|| argument("Git acquisition needs a definition object"))?;
        let allowed = [
            "kind",
            "project",
            "checkout",
            "checkout_kind",
            "binding_sha256",
            "max_age_seconds",
        ];
        if fields.keys().any(|key| !allowed.contains(&key.as_str())) || acquire["kind"] != "git" {
            return Err(argument(
                "the Git acquisition definition has an unknown kind or field",
            ));
        }
        let text = |key| fields.get(key).and_then(Json::as_str);
        let project = text("project")
            .filter(|value| valid_project(value))
            .ok_or_else(|| argument("Git acquisition needs a stable catalogue project ID"))?;
        let checkout = text("checkout")
            .filter(|value| valid_key(value))
            .ok_or_else(|| argument("Git acquisition needs a host checkout binding key"))?;
        let checkout_kind = text("checkout_kind")
            .filter(|value| matches!(*value, "primary" | "linked"))
            .ok_or_else(|| argument("checkout_kind must be 'primary' or 'linked'"))?;
        let binding_sha256 = text("binding_sha256")
            .filter(|value| {
                value.len() == 64
                    && value
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
            .ok_or_else(|| argument("Git acquisition needs a lowercase binding_sha256 digest"))?;
        let max_age_seconds = fields
            .get("max_age_seconds")
            .and_then(Json::as_i64)
            .filter(|age| (1..=MAX_AGE_SECONDS).contains(age))
            .ok_or_else(|| argument("max_age_seconds must be an integer from 1 to 86400"))?;
        Ok(Self {
            project: project.to_string(),
            checkout: checkout.to_string(),
            checkout_kind: checkout_kind.to_string(),
            binding_sha256: binding_sha256.to_string(),
            max_age_seconds,
        })
    }

    pub fn capability(&self) -> String {
        format!("git.read:{}", self.checkout)
    }

    fn configured_checkout<'a>(
        &self,
        config: &'a GitObservationConfig,
    ) -> Result<&'a GitCheckout, HostError> {
        let checkout = approved_checkout(config, &self.checkout)?;
        if digest(config, checkout) != self.binding_sha256 {
            return Err(HostError::new(
                "index.policy_denied",
                "the pinned Git acquisition does not match the host checkout binding",
            ));
        }
        let primary = checkout.git_dir == checkout.common_dir;
        if primary != (self.checkout_kind == "primary") {
            return Err(argument(
                "the Git binding and checkout declaration do not agree",
            ));
        }
        Ok(checkout)
    }
}

fn approved_checkout<'a>(
    config: &'a GitObservationConfig,
    checkout: &str,
) -> Result<&'a GitCheckout, HostError> {
    if !disjoint_checkouts(&config.checkouts) {
        return Err(argument(
            "Git acquisition requires independent checkout bindings",
        ));
    }
    config
        .checkouts
        .get(checkout)
        .ok_or_else(|| argument("the Git acquisition checkout is not configured"))
}

fn digest(config: &GitObservationConfig, checkout: &GitCheckout) -> String {
    let mut sha = Sha256::new();
    sha.update(b"prio.catalogue/git-binding/1\0");
    let mut path = |value: &Path| {
        let bytes = value.as_os_str().as_bytes();
        sha.update((bytes.len() as u64).to_be_bytes());
        sha.update(bytes);
    };
    for value in [
        &checkout.path,
        &checkout.git_dir,
        &checkout.common_dir,
        &config.program,
    ] {
        path(value);
    }
    // The paths are length-prefixed. The remaining fields are the runtimes
    // in configured order, so a change of order or list length changes the digest.
    for value in &config.runtime_files {
        path(value);
    }
    format!("{:x}", sha.finalize())
}

/// Bind the publisher definition to the exact approved Git adapter and
/// physical checkout definition. Computes only from config values.
pub fn binding_sha256(config: &GitObservationConfig, checkout: &str) -> Result<String, HostError> {
    Ok(digest(config, approved_checkout(config, checkout)?))
}

fn unavailable(error: &HostError) -> bool {
    matches!(error.kind.as_str(), "git.unavailable" | "git.unsupported")
}

/// Acquire a checked catalogue batch through the exact authorized Git adapter.
/// The publisher preserves its last verified value on an unavailable batch.
pub fn capture(
    binding: &Binding,
    config: &GitObservationConfig,
    ticket: &worker::Ticket,
    now: i64,
    cancel: &Arc<AtomicBool>,
) -> Result<Json, HostError> {
    let capability = binding.capability();
    ticket.require_acquisition(&capability)?;
    binding.configured_checkout(config)?;
    let expires_at = now
        .checked_add(binding.max_age_seconds)
        .filter(|_| now >= 0)
        .ok_or_else(|| argument("the Git observation clock cannot represent its expiry"))?;
    // The confined adapter also checks that its executable and runtime
    // files lie outside every configured checkout, including siblings.
    let adapter = GitObservation::new(
        config.checkouts.clone(),
        config.program.clone(),
        config.runtime_files.clone(),
    );
    let authority = Authority {
        requested: Capabilities::parse(&[capability]),
        granted: ticket.capabilities.clone(),
    };
    let context = Context {
        authority: &authority,
        manifest: &Json::Null,
        run_id: "catalogue-git",
        out_dir: None,
        open_transactions: &mut 0,
        cancel,
        document: None,
    };
    let deadline = Instant::now() + Duration::from_secs(ticket.max_seconds);
    let batch = match adapter.observe(&binding.checkout, &context, Some(deadline)) {
        Ok(report) => batch(binding, now, expires_at, Some(&report)),
        Err(error) if unavailable(&error) => batch(binding, now, expires_at, None),
        Err(error) => return Err(error),
    };
    if batch.to_string().len() > ticket.max_bytes {
        return Err(HostError::new(
            "index.budget",
            "Git observation exceeds the worker output budget",
        ));
    }
    Ok(batch)
}

fn batch(binding: &Binding, now: i64, expires_at: i64, report: Option<&Json>) -> Json {
    let (state, observations) = match report {
        Some(report) => (
            "available",
            vec![json!({
                "kind": "git", "project": binding.project, "checkout": binding.checkout,
                "branch": report["branch"], "revision": report["revision"], "dirty": report["dirty"],
                "shallow": report["shallow"], "divergence": report["divergence"],
                "source_time": report["observed_at"], "observed_at": now, "expires_at": expires_at,
            })],
        ),
        None => ("unavailable", Vec::new()),
    };
    json!({"version":"catalogue-observation/1", "kind":"git", "state":state,
           "checked_at":now, "observations":observations})
}

/// Subscribe only after verifying the exact provisioned worker and its Git
/// acquisition grant. Missing or unsupported checkout roots are retried by
/// the normal durable schedule and do not imply absence of a project.
pub fn subscribe(
    connection: &ConnectionConfig,
    worker_binding: &worker::Binding<'_>,
    binding: &Binding,
    config: &GitObservationConfig,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<watch::Watch>, HostError> {
    let ticket = worker::authorize(connection, worker_binding, cancel)?;
    ticket.require_acquisition(&binding.capability())?;
    let checkout = binding.configured_checkout(config)?;
    match watch_roots(checkout) {
        Ok(roots) => Ok(watch::git(roots, cancel)),
        Err(error) if unavailable(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn publisher_definitions_are_exact_and_bind_stable_checkout_keys() {
        let fixture = json!({"kind":"git", "project":"forge:forge.example:immutable-42",
                             "checkout":"desk-review", "checkout_kind":"linked", "max_age_seconds":30,
                             "binding_sha256":"a".repeat(64)});
        let parsed = Binding::parse(&fixture).unwrap();
        assert_eq!(parsed.capability(), "git.read:desk-review");
        let unavailable = batch(&parsed, 100, 130, None);
        assert_eq!(
            unavailable,
            json!({"version":"catalogue-observation/1", "kind":"git",
            "state":"unavailable", "checked_at":100, "observations":[]})
        );
        for (field, invalid) in [
            ("checkout", json!("../another")),
            ("checkout_kind", json!("bare")),
            ("project", json!("forge:Forge.example:immutable-42")),
            ("project", json!("forge:forge.example:immutable-42:extra")),
            ("max_age_seconds", json!(0)),
            ("path", json!("/example/checkout")),
            ("binding_sha256", Json::Null),
            ("binding_sha256", json!("A".repeat(64))),
        ] {
            let mut input = fixture.clone();
            input[field] = invalid;
            assert!(Binding::parse(&input).is_err(), "invalid {field}");
        }
        let observed = batch(
            &parsed,
            100,
            130,
            Some(&json!({"branch":"review",
            "revision":"example-revision", "dirty":true, "shallow":false, "observed_at":"2026-01-02T03:04:05Z"})),
        );
        assert_eq!(observed["observations"][0]["checkout"], "desk-review");
        assert_eq!(observed["observations"][0]["dirty"], true);
        assert_eq!(observed["observations"][0]["expires_at"], 130);
    }

    #[test]
    fn publisher_pins_every_checkout_and_tool_path_before_opening_any_path() {
        let checkout = GitCheckout {
            path: "/example/review".into(),
            git_dir: "/example/main/.git/worktrees/review".into(),
            common_dir: "/example/main/.git".into(),
        };
        let config = GitObservationConfig {
            program: "/example/tools/git".into(),
            runtime_files: vec!["/example/lib/first".into(), "/example/lib/second".into()],
            checkouts: BTreeMap::from([("review".to_string(), checkout.clone())]),
            content: BTreeMap::new(),
        };
        let pin = binding_sha256(&config, "review").unwrap();
        let acquire = json!({"kind":"git", "project":"local:fixture", "checkout":"review",
                            "checkout_kind":"linked", "binding_sha256":pin, "max_age_seconds":30});
        let binding = Binding::parse(&acquire).unwrap();
        assert_eq!(binding.configured_checkout(&config).unwrap(), &checkout);

        let mut changes = vec![config.clone(); 6];
        changes[0].checkouts.get_mut("review").unwrap().path = "/example/elsewhere".into();
        changes[1].checkouts.get_mut("review").unwrap().git_dir =
            "/example/elsewhere/.git/private".into();
        changes[2].checkouts.get_mut("review").unwrap().common_dir =
            "/example/elsewhere/.git".into();
        changes[3].program = "/example/tools/other-git".into();
        changes[4].runtime_files.reverse();
        changes[5].runtime_files.push("/example/lib/third".into());
        for changed in &changes {
            assert_ne!(binding_sha256(changed, "review").unwrap(), pin);
            let error = binding.configured_checkout(changed).unwrap_err();
            assert_eq!(error.kind, "index.policy_denied");
        }
        let mut unrelated = config.clone();
        unrelated.checkouts.insert(
            "another".into(),
            GitCheckout {
                path: "/example/unrelated".into(),
                git_dir: "/example/unrelated/.git".into(),
                common_dir: "/example/unrelated/.git".into(),
            },
        );
        assert_eq!(binding_sha256(&unrelated, "review").unwrap(), pin);
    }
}
