//! Acquisition for GitHub index declarations. Listing coverage says which
//! absences a scan can establish. Files come from one commit per repository;
//! work observations describe the separate listings read during that scan.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::time::{Instant, SystemTime};

use serde_json::Value as Json;

use super::read::{
    PER_PAGE, belongs, branch, check_cancelled, document, encode_component, is_pull_request, issue,
    milestone, need_integer, need_text, pull, query, release, run, status_error, text, unexpected,
};
use super::{GitHub, Repo, base64, is_owner, is_repository_name};
use crate::error::HostError;
use crate::index::glob::Filter;
use crate::index::scan_fs::{Entry, Next, SKIPPED_DIRECTORIES, Unread};
use crate::modules::{Context, core::sha256_hex};

pub(crate) struct IndexRequest<'a> {
    pub owner: &'a str,
    pub repos: &'a [String],
    pub work: &'a [String],
    pub filter: &'a Filter,
    pub max_file_bytes: u64,
}

#[derive(Debug)]
pub(crate) struct IndexScan {
    pub repos: Vec<IndexRepo>,
    pub discovery_complete: bool,
    pub problems: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct IndexRepo {
    pub repository: String,
    pub repository_id: Option<u64>,
    pub revision: Option<String>,
    pub files_complete: bool,
    pub problems: Vec<String>,
    pub work: Vec<IndexWork>,
}

#[derive(Debug)]
pub(crate) struct IndexWork {
    pub kind: &'static str,
    pub complete: bool,
    pub observations: Vec<IndexObservation>,
    pub problems: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct IndexObservation {
    pub key: String,
    pub state: Option<String>,
    pub remote_version: String,
    pub retrieved_at: SystemTime,
    pub data: Json,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Work {
    Issue,
    Pull,
    Branch,
    Run,
    Release,
    Milestone,
}

impl Work {
    fn named(name: &str) -> Option<Work> {
        Some(match name {
            "issues" => Work::Issue,
            "pulls" => Work::Pull,
            "branches" => Work::Branch,
            "runs" => Work::Run,
            "releases" => Work::Release,
            "milestones" => Work::Milestone,
            _ => return None,
        })
    }

    fn kind(self) -> &'static str {
        match self {
            Work::Issue => "issue",
            Work::Pull => "pull",
            Work::Branch => "branch",
            Work::Run => "run",
            Work::Release => "release",
            Work::Milestone => "milestone",
        }
    }

    fn endpoint(self) -> (&'static str, &'static [(&'static str, &'static str)]) {
        match self {
            Work::Issue => ("issues", ALL_BY_CREATION),
            Work::Pull => ("pulls", ALL_BY_CREATION),
            Work::Branch => ("branches", &[]),
            Work::Run => ("actions/runs", &[]),
            Work::Release => ("releases", &[]),
            Work::Milestone => ("milestones", &[("state", "all")]),
        }
    }

    fn observation(
        self,
        repo: &Repo<'_>,
        repository: &str,
        repository_id: u64,
        item: &Json,
        doing: &str,
    ) -> Result<Option<IndexObservation>, HostError> {
        if self == Work::Issue && is_pull_request(item) {
            return Ok(None);
        }
        let addressed = if self == Work::Branch {
            &item["commit"]
        } else {
            item
        };
        if addressed.get("url").is_some() {
            belongs(repo, addressed, doing)?;
        }
        let mut data = match self {
            Work::Issue => issue(item, doing)?,
            Work::Pull => pull(item, doing)?,
            Work::Branch => branch(item, doing)?,
            Work::Run => run(item, doing)?,
            Work::Release => release(item, doing)?,
            Work::Milestone => milestone(item, doing)?,
        };
        let id = if self == Work::Branch {
            let name = need_text(&data, "name", doing)?;
            if name.is_empty() || name.chars().any(char::is_control) {
                return Err(unexpected(doing, "an item has an invalid branch name"));
            }
            name.to_string()
        } else {
            let id = match self {
                Work::Run | Work::Release => need_integer(item, "id", doing)?,
                _ => need_integer(&data, "number", doing)?,
            };
            if id <= 0 {
                return Err(unexpected(doing, "an item has an invalid numeric identity"));
            }
            id.to_string()
        };
        let state = match self {
            Work::Run => data["status"].as_str(),
            Work::Release => data["draft"]
                .as_bool()
                .map(|draft| if draft { "draft" } else { "published" }),
            _ => data["state"].as_str(),
        }
        .map(str::to_string);
        let version = if self == Work::Branch {
            Some(object_id(&data, doing)?.to_ascii_lowercase())
        } else {
            item["updated_at"]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        if matches!(self, Work::Release | Work::Milestone) {
            data["created_at"] = text(item, "created_at");
            data["updated_at"] = text(item, "updated_at");
        }
        if self == Work::Release {
            data["id"] = item["id"].clone();
        }
        data["repository"] = Json::from(repository);
        data["repository_id"] = Json::from(repository_id);
        // An update time is evidence when GitHub gives one. Otherwise, a
        // fingerprint records which version of the exposed fields we saw.
        let remote_version = version
            .unwrap_or_else(|| format!("sha256:{}", sha256_hex(data.to_string().as_bytes())));
        Ok(Some(IndexObservation {
            key: format!("{repository}/{id}"),
            state,
            remote_version,
            retrieved_at: SystemTime::now(),
            data,
        }))
    }
}

const ALL_BY_CREATION: &[(&str, &str)] =
    &[("state", "all"), ("sort", "created"), ("direction", "asc")];

type Visit<'a> = dyn FnMut(&str, u64, &str, Entry) -> Next + 'a;

fn declaration_problem(message: &str) -> HostError {
    HostError::new("index.bad_declaration", message)
}

fn repository_id(metadata: &Json) -> Option<u64> {
    metadata["id"].as_u64().filter(|id| *id != 0)
}

/// Listing errors limit the coverage that can be recorded. Cancellation
/// abandons the scan, including any result collected so far.
fn note(error: HostError, problems: &mut Vec<String>) -> Result<(), HostError> {
    if matches!(error.kind.as_str(), "cancelled" | "index.budget") {
        return Err(error);
    }
    problems.push(error.to_string());
    Ok(())
}

fn object_id<'a>(item: &'a Json, doing: &str) -> Result<&'a str, HostError> {
    let sha = need_text(item, "sha", doing)?;
    if sha.len() != 40 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(unexpected(doing, "it does not give a full Git object ID"));
    }
    Ok(sha)
}

fn same_object(repo: &Repo<'_>, item: &Json, expected: &str, doing: &str) -> Result<(), HostError> {
    belongs(repo, item, doing)?;
    if !expected.eq_ignore_ascii_case(object_id(item, doing)?) {
        return Err(unexpected(doing, "it answers for a different Git object"));
    }
    Ok(())
}

const MAX_REPOSITORIES: usize = 512;
const MAX_INDEX_WORK_ITEMS: usize = 20_000;
const MAX_INDEX_LIST_BYTES: usize = 32 << 20;

#[derive(Clone, Copy)]
struct Deadline<'a> {
    cancel: &'a AtomicBool,
    end: Instant,
}

impl Deadline<'_> {
    fn check(self) -> Result<(), HostError> {
        check_cancelled(Some(self.cancel))?;
        if Instant::now() >= self.end {
            return Err(index_budget("time"));
        }
        Ok(())
    }
}

#[derive(Default)]
struct ListingBudget {
    items: usize,
    bytes: usize,
}

impl ListingBudget {
    fn record(
        &mut self,
        deadline: Deadline<'_>,
        item: &Json,
        max_items: usize,
    ) -> Result<(), HostError> {
        deadline.check()?;
        self.items += 1;
        self.bytes = self.bytes.saturating_add(item.to_string().len());
        if self.items > max_items || self.bytes > MAX_INDEX_LIST_BYTES {
            return Err(index_budget("listing"));
        }
        Ok(())
    }
}

fn index_budget(which: &str) -> HostError {
    HostError::new(
        "index.budget",
        format!("the GitHub acquisition exceeded its {which} budget"),
    )
}

impl GitHub {
    pub(crate) fn scan_index(
        &mut self,
        request: &IndexRequest<'_>,
        context: &Context<'_>,
        end: Instant,
        visit: &mut Visit<'_>,
    ) -> Result<IndexScan, HostError> {
        let owner = request.owner;
        if !is_owner(owner) {
            return Err(declaration_problem(
                "a GitHub index needs a valid account name",
            ));
        }
        let work: BTreeSet<Work> = request
            .work
            .iter()
            .map(|name| {
                Work::named(name).ok_or_else(|| declaration_problem("unknown GitHub work kind"))
            })
            .collect::<Result<_, _>>()?;
        let wildcard = request.repos.len() == 1 && request.repos[0] == "*";
        if !wildcard
            && (request.repos.is_empty()
                || request.repos.iter().any(|name| !is_repository_name(name)))
        {
            return Err(declaration_problem(
                "a GitHub index needs repository names or a single '*'",
            ));
        }
        let deadline = Deadline {
            cancel: context.cancel.as_ref(),
            end,
        };
        deadline.check()?;
        let mut work_budget = ListingBudget::default();
        let mut problems = Vec::new();
        let mut names = BTreeMap::new();
        if wildcard {
            context
                .authority
                .require("github.read", Some(&format!("{owner}/*")))?;
            let mut repository_budget = ListingBudget::default();
            let (records, outcome) =
                self.owner_repositories_checked(owner, Some(deadline.cancel), &mut |item| {
                    repository_budget.record(deadline, item, MAX_REPOSITORIES)
                });
            if let Err(error) = outcome {
                note(error, &mut problems)?;
            }
            for record in &records {
                let full = record["full_name"].as_str().unwrap_or_default();
                match full.split_once('/') {
                    Some((named_owner, name))
                        if named_owner.eq_ignore_ascii_case(owner) && is_repository_name(name) =>
                    {
                        names.insert(name.to_ascii_lowercase(), name.to_string());
                    }
                    _ => {
                        problems.push("GitHub listed a repository with an invalid name".to_string())
                    }
                }
            }
        } else {
            if request.repos.len() > MAX_REPOSITORIES {
                return Err(index_budget("repository count"));
            }
            for name in request.repos {
                context
                    .authority
                    .require("github.read", Some(&format!("{owner}/{name}")))?;
                names.insert(name.to_ascii_lowercase(), name.clone());
            }
        }
        let mut result = IndexScan {
            repos: Vec::new(),
            discovery_complete: problems.is_empty(),
            problems,
        };
        for name in names.values() {
            deadline.check()?;
            let full = format!("{owner}/{name}");
            context.authority.require("github.read", Some(&full))?;
            let repo = Repo {
                owner,
                name,
                full: &full,
            };
            result.repos.push(self.scan_index_repository(
                &repo,
                &work,
                request,
                deadline,
                &mut work_budget,
                visit,
            )?);
        }
        deadline.check()?;
        Ok(result)
    }

    fn scan_index_repository(
        &mut self,
        repo: &Repo<'_>,
        work: &BTreeSet<Work>,
        request: &IndexRequest<'_>,
        deadline: Deadline<'_>,
        work_budget: &mut ListingBudget,
        visit: &mut Visit<'_>,
    ) -> Result<IndexRepo, HostError> {
        let mut result = IndexRepo {
            repository: repo.full.to_ascii_lowercase(),
            repository_id: None,
            revision: None,
            files_complete: false,
            problems: Vec::new(),
            work: Vec::new(),
        };
        let doing = format!("reading the repository {}", repo.full);
        let raw = match self.read_repository(repo, &doing) {
            Ok(raw) => raw,
            Err(error) => {
                note(error, &mut result.problems)?;
                return Ok(result);
            }
        };
        let Some(repository_id) = repository_id(&raw) else {
            note(
                unexpected(&doing, "it does not give a repository ID"),
                &mut result.problems,
            )?;
            return Ok(result);
        };
        result.repository_id = Some(repository_id);
        if let Err(error) = self.scan_index_files(repo, &raw, request, &mut result, deadline, visit)
        {
            if error.kind == "index.scan_stopped" {
                return Err(error);
            }
            note(error, &mut result.problems)?;
        }
        for kind in work {
            result.work.push(self.scan_index_work(
                repo,
                &result.repository,
                repository_id,
                *kind,
                deadline,
                work_budget,
            )?);
        }
        // All requests above use the repository name. Check its identity
        // again before those reads or absences can be committed.
        deadline.check()?;
        self.verify_index_repository(repo, repository_id)?;
        Ok(result)
    }

    fn verify_index_repository(
        &mut self,
        repo: &Repo<'_>,
        expected_id: u64,
    ) -> Result<(), HostError> {
        let doing = format!("rechecking the repository {}", repo.full);
        let unverified = |problem: &str| {
            HostError::new(
                "index.repository_changed",
                format!(
                    "{doing}: could not confirm the same repository after acquisition: {problem}"
                ),
            )
            .with("repository", repo.full.to_ascii_lowercase())
        };
        // read_repository also verifies the canonical name in the response.
        let raw = self.read_repository(repo, &doing).map_err(|error| {
            let retryable = error.retryable;
            let result = unverified(&error.to_string());
            if retryable {
                result.retryable()
            } else {
                result
            }
        })?;
        match repository_id(&raw) {
            Some(id) if id == expected_id => Ok(()),
            Some(_) => Err(unverified("GitHub returned a different repository ID")),
            None => Err(unverified("GitHub returned no repository ID")),
        }
    }

    fn scan_index_files(
        &mut self,
        repo: &Repo<'_>,
        raw: &Json,
        request: &IndexRequest<'_>,
        result: &mut IndexRepo,
        deadline: Deadline<'_>,
        visit: &mut Visit<'_>,
    ) -> Result<(), HostError> {
        let doing = format!("reading the default branch of {}", repo.full);
        let repository_id = result
            .repository_id
            .ok_or_else(|| unexpected(&doing, "it has no repository ID"))?;
        let branch = need_text(raw, "default_branch", &doing)?;
        let encoded_branch = branch
            .split('/')
            .map(encode_component)
            .collect::<Vec<_>>()
            .join("/");
        deadline.check()?;
        let reference = format!("{}/git/ref/heads/{encoded_branch}", repo.api());
        let response = self.ask("GET", &reference, None, &doing)?;
        if response.status != 200 {
            // GitHub also returns 409 when a Git repository is unavailable.
            if response.status == 409
                && document(&response, &doing).is_ok_and(|answer| {
                    answer["message"].as_str().is_some_and(|message| {
                        message
                            .trim_end_matches('.')
                            .eq_ignore_ascii_case("Git Repository is empty")
                    })
                })
            {
                result.files_complete = true;
                return Ok(());
            }
            return Err(status_error(&response, &doing));
        }
        let reference = document(&response, &doing)?;
        belongs(repo, &reference, &doing)?;
        if reference["ref"].as_str() != Some(&format!("refs/heads/{branch}"))
            || reference["object"]["type"].as_str() != Some("commit")
        {
            return Err(unexpected(&doing, "it answers for a different reference"));
        }
        let revision = object_id(&reference["object"], &doing)?.to_ascii_lowercase();
        result.revision = Some(revision.clone());
        deadline.check()?;
        let commit = self.get(&format!("{}/git/commits/{revision}", repo.api()), &doing)?;
        same_object(repo, &commit, &revision, &doing)?;
        let tree_id = object_id(&commit["tree"], &doing)?;
        let doing = format!("reading the file tree of {} at {revision}", repo.full);
        deadline.check()?;
        let tree = self.get(
            &format!("{}/git/trees/{tree_id}?recursive=1", repo.api()),
            &doing,
        )?;
        same_object(repo, &tree, tree_id, &doing)?;
        match tree["truncated"].as_bool() {
            Some(false) => {}
            Some(true) => result
                .problems
                .push(format!("{doing}: GitHub truncated the tree")),
            None => return Err(unexpected(&doing, "it does not say whether it is complete")),
        }
        let entries = tree["tree"]
            .as_array()
            .ok_or_else(|| unexpected(&doing, "it lists no entries"))?;
        let mut seen = BTreeSet::new();
        for item in entries {
            deadline.check()?;
            let path = need_text(item, "path", &doing)?;
            if path.contains('\0')
                || path.split('/').any(|part| matches!(part, "" | "." | ".."))
                || !seen.insert(path)
            {
                return Err(unexpected(
                    &doing,
                    "an entry has an invalid or repeated path",
                ));
            }
            if path.rsplit_once('/').is_some_and(|(directory, _)| {
                directory
                    .split('/')
                    .any(|part| SKIPPED_DIRECTORIES.contains(&part))
            }) || !request.filter.selects(path)
            {
                continue;
            }
            let bytes = item["size"].as_u64().unwrap_or_default();
            let content = match (item["type"].as_str(), item["mode"].as_str()) {
                (Some("tree"), Some("040000")) => continue,
                (Some("commit"), Some("160000")) => Err(Unread::Submodule),
                (Some("blob"), Some("120000")) => Err(Unread::SymbolicLink),
                (Some("blob"), Some("100644" | "100755")) => {
                    let size = item["size"]
                        .as_u64()
                        .ok_or_else(|| unexpected(&doing, "a regular file has no size"))?;
                    if size > request.max_file_bytes {
                        Err(Unread::TooLarge)
                    } else {
                        self.read_index_blob(repo, item, path, size)
                            .map_err(|error| Unread::Error(error.to_string()))
                    }
                }
                _ => return Err(unexpected(&doing, "an entry has an unrecognized Git mode")),
            };
            if visit(
                &result.repository,
                repository_id,
                &revision,
                Entry {
                    path: path.to_string(),
                    bytes,
                    content,
                },
            ) == Next::Stop
            {
                deadline.check()?;
                return Err(HostError::new(
                    "index.scan_stopped",
                    "the index stopped receiving files",
                ));
            }
        }
        result.files_complete = result.problems.is_empty();
        Ok(())
    }

    fn read_index_blob(
        &mut self,
        repo: &Repo<'_>,
        item: &Json,
        path: &str,
        size: u64,
    ) -> Result<Vec<u8>, HostError> {
        let doing = format!("reading {path} of {}", repo.full);
        let blob = object_id(item, &doing)?;
        let body = self.get(&format!("{}/git/blobs/{blob}", repo.api()), &doing)?;
        same_object(repo, &body, blob, &doing)?;
        if body["size"].as_u64() != Some(size) || body["encoding"].as_str() != Some("base64") {
            return Err(unexpected(
                &doing,
                "it does not give the listed blob in base64",
            ));
        }
        let content = base64::decode(need_text(&body, "content", &doing)?).map_err(|problem| {
            unexpected(&doing, &format!("its content is not base64: {problem}"))
        })?;
        if content.len() as u64 != size {
            return Err(unexpected(
                &doing,
                "its content does not have the size of the file",
            ));
        }
        Ok(content)
    }

    fn scan_index_work(
        &mut self,
        repo: &Repo<'_>,
        repository: &str,
        repository_id: u64,
        work: Work,
        deadline: Deadline<'_>,
        budget: &mut ListingBudget,
    ) -> Result<IndexWork, HostError> {
        let (endpoint, pairs) = work.endpoint();
        let doing = format!("listing {endpoint} of {}", repo.full);
        let path = format!("{}/{endpoint}", repo.api());
        let mut observations = BTreeMap::new();
        let mut duplicate = false;
        let mut observe = |item: &Json| -> Result<(), HostError> {
            budget.record(deadline, item, MAX_INDEX_WORK_ITEMS)?;
            if let Some(observation) =
                work.observation(repo, repository, repository_id, item, &doing)?
            {
                match observations.entry(observation.key.clone()) {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(observation);
                    }
                    std::collections::btree_map::Entry::Occupied(_) => duplicate = true,
                }
            }
            Ok(())
        };
        let mut total = 0;
        let outcome = if work == Work::Run {
            let first = query(&[("per_page", &PER_PAGE.to_string())]);
            self.walk_cancellable(&path, &first, &doing, Some(deadline.cancel), &mut |page| {
                deadline.check()?;
                let count = page["total_count"].as_u64().ok_or_else(|| {
                    unexpected(&doing, "a page does not say how many runs there are")
                })?;
                total = total.max(count);
                let items = page["workflow_runs"]
                    .as_array()
                    .ok_or_else(|| unexpected(&doing, "a page of the listing holds no runs"))?;
                for item in items {
                    observe(item)?;
                }
                Ok(true)
            })
        } else {
            self.list_pages(&path, pairs, &doing, Some(deadline.cancel), &mut observe)
        };
        let mut problems = Vec::new();
        if let Err(error) = outcome {
            note(error, &mut problems)?;
        } else if work == Work::Run && observations.len() as u64 != total {
            problems.push(format!(
                "{doing}: GitHub counts {total} runs and listed {}",
                observations.len()
            ));
        }
        if duplicate {
            problems.push(format!("{doing}: the listing repeated an item"));
        }
        Ok(IndexWork {
            kind: work.kind(),
            complete: problems.is_empty(),
            observations: observations.into_values().collect(),
            problems,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::effects::MemoryLedger;
    use crate::modules::github::{Fixture, Response};
    use crate::policy::{Authority, Capabilities};

    const REPOSITORY: &str = "/repos/example-org/alpha";
    const COMMIT: &str = "1111111111111111111111111111111111111111";
    const REPOSITORY_ID: u64 = 123;
    const TREE: &str = "2222222222222222222222222222222222222222";
    const BLOB: &str = "3333333333333333333333333333333333333333";
    const MISSING: &str = "4444444444444444444444444444444444444444";
    const CAP: &str = "github.read:example-org/alpha";
    const ISSUES: &str =
        "/repos/example-org/alpha/issues?state=all&sort=created&direction=asc&per_page=100";
    const RUNS: &str = "/repos/example-org/alpha/actions/runs?per_page=100";

    fn metadata(branch: &str) -> Json {
        json!({
            "id": REPOSITORY_ID, "name": "alpha", "full_name": "example-org/alpha",
            "default_branch": branch
        })
    }

    fn fixture_tree(fixture: Fixture, entries: Json, truncated: bool) -> Fixture {
        fixture
            .get(REPOSITORY, metadata("release/main"))
            .get(
                &format!("{REPOSITORY}/git/ref/heads/release/main"),
                json!({
                    "ref": "refs/heads/release/main",
                    "url": format!("https://api.github.com{REPOSITORY}/git/refs/heads/release/main"),
                    "object": {"type": "commit", "sha": COMMIT}
                }),
            )
            .get(
                &format!("{REPOSITORY}/git/commits/{COMMIT}"),
                json!({
                    "url": format!("https://api.github.com{REPOSITORY}/git/commits/{COMMIT}"),
                    "sha": COMMIT, "tree": {"sha": TREE}
                }),
            )
            .get(
                &format!("{REPOSITORY}/git/trees/{TREE}?recursive=1"),
                json!({
                    "url": format!("https://api.github.com{REPOSITORY}/git/trees/{TREE}"),
                    "sha": TREE, "truncated": truncated, "tree": entries
                }),
            )
            .get(REPOSITORY, metadata("release/main"))
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    fn scan(
        fixture: Fixture,
        repos: &[&str],
        work: &[&str],
        requested: &[&str],
        granted: &[&str],
        visit: &mut Visit<'_>,
    ) -> Result<IndexScan, HostError> {
        let filter = Filter::new(&[], &["excluded/**".to_string()]).unwrap();
        let request = IndexRequest {
            owner: "example-org",
            repos: &strings(repos),
            work: &strings(work),
            filter: &filter,
            max_file_bytes: 8,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let authority = Authority {
            requested: Capabilities::parse(requested),
            granted: Capabilities::parse(granted),
        };
        let context = Context {
            authority: &authority,
            manifest: &Json::Null,
            run_id: "synthetic",
            out_dir: None,
            open_transactions: &mut 0,
            cancel: &cancel,
            document: None,
        };
        GitHub::new(Box::new(fixture), Box::new(MemoryLedger::default())).scan_index(
            &request,
            &context,
            Instant::now() + std::time::Duration::from_secs(30),
            visit,
        )
    }

    #[test]
    fn files_come_from_the_selected_commit_without_following_links() {
        let fixture = fixture_tree(
            Fixture::new(),
            json!([
                {"path": "docs", "type": "tree", "mode": "040000"},
                {"path": "docs/bytes", "type": "blob", "mode": "100755", "size": 2, "sha": BLOB},
                {"path": "docs/missing", "type": "blob", "mode": "100644", "size": 2, "sha": MISSING},
                {"path": "docs/big", "type": "blob", "mode": "100644", "size": 9, "sha": BLOB},
                {"path": "docs/link", "type": "blob", "mode": "120000", "size": 2, "sha": BLOB},
                {"path": "docs/submodule", "type": "commit", "mode": "160000", "sha": COMMIT},
                {"path": ".git/settings", "type": "blob", "mode": "100644", "size": 1, "sha": BLOB},
                {"path": "excluded/secret", "type": "blob", "mode": "100644", "size": 1, "sha": BLOB}
            ]),
            false,
        )
        .get(
            &format!("{REPOSITORY}/git/blobs/{BLOB}"),
            json!({
                "url": format!("https://api.github.com{REPOSITORY}/git/blobs/{BLOB}"),
                "sha": BLOB, "encoding": "base64", "size": 2, "content": "AP8="
            }),
        )
        .answer(
            "GET",
            &format!("{REPOSITORY}/git/blobs/{MISSING}"),
            Response::json(404, &json!({"message": "Not Found"})),
        );
        let log = fixture.log();
        let mut files = BTreeMap::new();
        let scan = scan(
            fixture,
            &["alpha"],
            &[],
            &[CAP],
            &[CAP],
            &mut |repo, id, revision, file| {
                assert_eq!(repo, "example-org/alpha");
                assert_eq!(id, REPOSITORY_ID);
                assert_eq!(revision, COMMIT);
                files.insert(file.path.clone(), file);
                Next::Continue
            },
        )
        .unwrap();
        assert!(scan.discovery_complete);
        assert!(scan.repos[0].files_complete);
        assert_eq!(scan.repos[0].repository_id, Some(REPOSITORY_ID));
        assert_eq!(scan.repos[0].revision.as_deref(), Some(COMMIT));
        assert_eq!(files.len(), 5);
        assert_eq!(files["docs/bytes"].content, Ok(vec![0, 255]));
        assert_eq!(files["docs/big"].content, Err(Unread::TooLarge));
        assert_eq!(files["docs/big"].bytes, 9);
        assert_eq!(files["docs/link"].content, Err(Unread::SymbolicLink));
        assert_eq!(files["docs/submodule"].content, Err(Unread::Submodule));
        assert!(matches!(
            files["docs/missing"].content,
            Err(Unread::Error(_))
        ));
        assert_eq!(
            log.requests()
                .into_iter()
                .map(|request| request.path)
                .collect::<Vec<_>>(),
            [
                REPOSITORY.to_string(),
                format!("{REPOSITORY}/git/ref/heads/release/main"),
                format!("{REPOSITORY}/git/commits/{COMMIT}"),
                format!("{REPOSITORY}/git/trees/{TREE}?recursive=1"),
                format!("{REPOSITORY}/git/blobs/{BLOB}"),
                format!("{REPOSITORY}/git/blobs/{MISSING}"),
                REPOSITORY.to_string(),
            ],
        );
    }

    #[test]
    fn incomplete_listings_keep_seen_items_and_report_coverage_per_kind() {
        let fixture = fixture_tree(
            Fixture::new(),
            json!([{"path": "known", "type": "blob", "mode": "100644", "size": 9, "sha": BLOB}]),
            true,
        )
        .answer(
            "GET",
            ISSUES,
            Response::json(
                200,
                &json!([
                    {"number": 2, "state": "closed", "updated_at": "2026-01-02T00:00:00Z"},
                    {"number": 3, "pull_request": {}}
                ]),
            )
            .with_header(
                "link",
                "<https://api.github.com/repos/example-org/alpha/issues?page=2>; rel=\"next\"",
            ),
        )
        .answer(
            "GET",
            &format!("{REPOSITORY}/issues?page=2"),
            Response::json(503, &json!({})),
        )
        .get(
            RUNS,
            json!({"total_count": 2, "workflow_runs": [{"id": 18, "status": "in_progress"}]}),
        )
        .get(
            &format!("{REPOSITORY}/branches?per_page=100"),
            json!([{"name": "release/main", "commit": {"sha": COMMIT}, "protected": true}]),
        );
        let mut paths = Vec::new();
        let scan = scan(
            fixture,
            &["alpha"],
            &["issues", "branches", "runs"],
            &[CAP],
            &[CAP],
            &mut |_, _, _, file| {
                paths.push(file.path);
                Next::Continue
            },
        )
        .unwrap();
        assert_eq!(paths, ["known"]);
        let repo = &scan.repos[0];
        assert!(!repo.files_complete);
        assert!(repo.problems[0].contains("truncated"));
        let [issue, branch, run] = repo.work.as_slice() else {
            panic!("unexpected kinds");
        };
        assert_eq!(issue.kind, "issue");
        assert!(!issue.complete);
        assert!(issue.problems[0].contains("503"));
        assert_eq!(issue.observations.len(), 1);
        assert_eq!(issue.observations[0].key, "example-org/alpha/2");
        assert_eq!(
            issue.observations[0].data["repository"],
            "example-org/alpha"
        );
        assert_eq!(issue.observations[0].data["repository_id"], REPOSITORY_ID);
        assert_eq!(issue.observations[0].state.as_deref(), Some("closed"));
        assert_eq!(issue.observations[0].remote_version, "2026-01-02T00:00:00Z");
        assert_eq!(branch.kind, "branch");
        assert!(branch.complete);
        assert_eq!(branch.observations[0].key, "example-org/alpha/release/main");
        assert_eq!(branch.observations[0].remote_version, COMMIT);
        assert_eq!(run.kind, "run");
        assert!(!run.complete);
        assert_eq!(run.observations[0].key, "example-org/alpha/18");
    }

    #[test]
    fn work_identity_uses_provider_ids_and_retains_provider_state() {
        let fixture = fixture_tree(Fixture::new(), json!([]), false)
            .get(
                &format!("{REPOSITORY}/pulls?state=all&sort=created&direction=asc&per_page=100"),
                json!([{"number": 4, "state": "closed", "merged_at": "2026-01-02T00:00:00Z"}]),
            )
            .get(
                &format!("{REPOSITORY}/releases?per_page=100"),
                json!([
                    {"id": 21, "tag_name": "v1", "draft": true},
                    {"id": 22, "tag_name": "v1", "draft": false, "published_at": "2026-02-01T00:00:00Z"}
                ]),
            )
            .get(
                &format!("{REPOSITORY}/milestones?state=all&per_page=100"),
                json!([{"number": 13, "state": "open", "updated_at": "2026-02-01T00:00:00Z"}]),
            );
        let scan = scan(
            fixture,
            &["alpha"],
            &["pulls", "releases", "milestones"],
            &[CAP],
            &[CAP],
            &mut |_, _, _, _| Next::Continue,
        )
        .unwrap();
        let [pull, release, milestone] = scan.repos[0].work.as_slice() else {
            panic!("unexpected kinds");
        };
        assert!(pull.complete && release.complete && milestone.complete);
        assert_eq!(pull.observations[0].key, "example-org/alpha/4");
        assert_eq!(pull.observations[0].data["merged"], true);
        assert_eq!(release.observations[0].key, "example-org/alpha/21");
        assert_eq!(release.observations[0].state.as_deref(), Some("draft"));
        assert!(
            release.observations[0]
                .remote_version
                .starts_with("sha256:")
        );
        assert_eq!(release.observations[1].key, "example-org/alpha/22");
        assert_eq!(
            release.observations[1].data["published_at"],
            "2026-02-01T00:00:00Z"
        );
        assert_eq!(milestone.observations[0].key, "example-org/alpha/13");
        assert_eq!(
            milestone.observations[0].remote_version,
            "2026-02-01T00:00:00Z"
        );
    }

    #[test]
    fn agreement_to_read_the_whole_scope_is_required_before_any_request() {
        for repos in [&["*"][..], &["alpha", "beta"][..]] {
            let fixture = Fixture::new();
            let log = fixture.log();
            let error = scan(
                fixture,
                repos,
                &[],
                &["github.read:example-org/*"],
                &[CAP],
                &mut |_, _, _, _| Next::Continue,
            )
            .unwrap_err();
            assert_eq!(error.kind, "capability.denied");
            assert!(log.requests().is_empty());
        }
    }

    #[test]
    fn a_partial_discovery_scans_only_the_repositories_it_saw() {
        let fixture = fixture_tree(Fixture::new(), json!([]), false)
            .get(
                "/users/example-org",
                json!({"login": "Example-Org", "type": "Organization"}),
            )
            .answer(
                "GET",
                "/orgs/example-org/repos?type=all&sort=full_name&direction=asc&per_page=100",
                Response::json(200, &json!([metadata("release/main")])).with_header(
                    "link",
                    "<https://api.github.com/orgs/example-org/repos?page=2>; rel=\"next\"",
                ),
            )
            .answer(
                "GET",
                "/orgs/example-org/repos?page=2",
                Response::json(503, &json!({})),
            );
        let owner = ["github.read:example-org/*"];
        let scan = scan(fixture, &["*"], &[], &owner, &owner, &mut |_, _, _, _| {
            Next::Continue
        })
        .unwrap();
        assert!(!scan.discovery_complete);
        assert!(scan.problems[0].contains("503"));
        assert_eq!(scan.repos.len(), 1);
        assert!(scan.repos[0].files_complete);
    }

    #[test]
    fn a_repository_conflict_proves_emptiness_only_when_github_says_so() {
        for (message, complete) in [
            ("Git Repository is empty.", true),
            ("Repository unavailable", false),
        ] {
            let fixture = Fixture::new()
                .get(REPOSITORY, metadata("main"))
                .answer(
                    "GET",
                    &format!("{REPOSITORY}/git/ref/heads/main"),
                    Response::json(409, &json!({"message": message})),
                )
                .get(REPOSITORY, metadata("main"));
            let scan = scan(
                fixture,
                &["alpha"],
                &[],
                &[CAP],
                &[CAP],
                &mut |_, _, _, _| Next::Continue,
            )
            .unwrap();
            assert_eq!(scan.repos[0].files_complete, complete);
            assert!(scan.repos[0].revision.is_none());
        }
    }

    #[test]
    fn a_recheck_must_confirm_the_repository_name_and_id() {
        let mut moved = metadata("main");
        moved["full_name"] = json!("example-org/beta");
        for (response, retryable) in [
            (Response::json(200, &moved), false),
            (Response::json(503, &json!({})), true),
        ] {
            let fixture = Fixture::new()
                .get(REPOSITORY, metadata("main"))
                .answer(
                    "GET",
                    &format!("{REPOSITORY}/git/ref/heads/main"),
                    Response::json(409, &json!({"message": "Git Repository is empty."})),
                )
                .answer("GET", REPOSITORY, response);
            let error = scan(
                fixture,
                &["alpha"],
                &[],
                &[CAP],
                &[CAP],
                &mut |_, _, _, _| Next::Continue,
            )
            .unwrap_err();
            assert_eq!(error.kind, "index.repository_changed");
            assert_eq!(error.detail["repository"], "example-org/alpha");
            assert_eq!(error.retryable, retryable);
            assert!(!error.message.contains("beta"));
        }
    }
}
