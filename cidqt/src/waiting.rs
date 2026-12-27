//! Report how long each waiting ref (`refs/heads/queue/<lane>/<topic>`) has been waiting.
//!
//! Mirrors `queue-wait.sh`: asks the forge's Git API for `refs/heads/queue/` and for each
//! matching ref's tip commit timestamp, prints `<age> <ref>` lines oldest first, and exits:
//! - `0` when no waiting ref is older than `QUEUE_WAIT_MAX` (an empty queue is `0`),
//! - `1` when the oldest waiting ref has waited more than `QUEUE_WAIT_MAX` seconds,
//! - `2` when configuration is missing/invalid or the forge could not be queried.
use serde_json::Value;
use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// Default wait limit in seconds when `QUEUE_WAIT_MAX` is unset or empty.
pub const DEFAULT_WAIT_MAX: i64 = 7200;

/// HTTP timeout per request in seconds (matches `curl -m 30`).
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Ref prefix counted as waiting in the push queue.
const QUEUE_REF_PREFIX: &str = "refs/heads/queue/";

/// Run `queue-wait` using `env` for configuration, writing output to `stdout` and `stderr`.
pub fn run(
    env: &dyn Fn(&str) -> Option<String>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let Some(forge) = non_empty_env(env, "QUEUE_FORGE") else {
        let _ = writeln!(stderr, "queue-wait: missing QUEUE_FORGE");
        return 2;
    };
    let Some(repo) = non_empty_env(env, "QUEUE_REPO") else {
        let _ = writeln!(stderr, "queue-wait: missing QUEUE_REPO");
        return 2;
    };
    let limit = match non_empty_env(env, "QUEUE_WAIT_MAX") {
        Some(raw) => match raw.parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                let _ = writeln!(stderr, "queue-wait: invalid QUEUE_WAIT_MAX");
                return 2;
            }
        },
        None => DEFAULT_WAIT_MAX,
    };
    let Some(token_path) = non_empty_env(env, "QUEUE_READ_TOKEN_FILE") else {
        let _ = writeln!(
            stderr,
            "queue-wait: no read credential (QUEUE_READ_TOKEN_FILE=unset)"
        );
        return 2;
    };
    let Ok(raw_token) = std::fs::read_to_string(&token_path) else {
        let _ = writeln!(
            stderr,
            "queue-wait: no read credential (QUEUE_READ_TOKEN_FILE={token_path})"
        );
        return 2;
    };
    let token = raw_token.trim().to_owned();
    let now = match non_empty_env(env, "QUEUE_NOW") {
        Some(raw) => match raw.parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                let _ = writeln!(stderr, "queue-wait: invalid QUEUE_NOW");
                return 2;
            }
        },
        None => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0),
    };

    let client = Client::new(&forge, &repo, &token);
    let refs = match client.waiting_refs() {
        Ok(refs) => refs,
        Err(()) => {
            let _ = writeln!(
                stderr,
                "queue-wait: the forge could not be asked for the queue refs"
            );
            return 2;
        }
    };

    let mut rows: Vec<(i64, String)> = Vec::with_capacity(refs.len());
    let mut oldest: i64 = 0;
    let Ok(batches) = client.batch_records() else {
        let _ = writeln!(
            stderr,
            "queue-wait: the forge could not be asked for the batches"
        );
        return 2;
    };
    for (ref_name, sha) in &batches {
        let Ok((t, message)) = client.commit(sha) else {
            let _ = writeln!(
                stderr,
                "queue-wait: the forge could not be asked for the commit {sha} of {ref_name}"
            );
            return 2;
        };
        // A record whose entries all left the queue is a leftover, not a batch somebody waits for.
        if !names_one_of(&message, refs.iter().map(|(_, tip)| tip.as_str())) {
            continue;
        }
        let age = now.saturating_sub(t).max(0);
        oldest = oldest.max(age);
        let name = ref_name
            .strip_prefix("refs/queue-batches/")
            .unwrap_or(ref_name);
        let again: String = client
            .jobs_run_again(message.lines().next().unwrap_or_default().trim(), name)
            .into_iter()
            .map(|line| format!("; {line}"))
            .collect();
        rows.push((age, format!("{name} (a batch which is not settled{again})")));
    }
    for (ref_name, sha) in refs {
        let Ok((t, _)) = client.commit(&sha) else {
            let _ = writeln!(
                stderr,
                "queue-wait: the forge could not be asked for the commit {sha} of {ref_name}"
            );
            return 2;
        };
        let age = now.saturating_sub(t).max(0);
        let short = ref_name.strip_prefix("refs/heads/").unwrap_or(&ref_name);
        rows.push((age, short.to_owned()));
        if age > oldest {
            oldest = age;
        }
    }

    // Match `sort -rn`: oldest age first, then reverse lexical order on ties.
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (age, name) in &rows {
        let _ = writeln!(stdout, "{age} {name}");
    }
    // Set aside and kept: work which is nowhere else yet. Listed with its age, and counted against no limit.
    match client.rejected_refs() {
        Ok(rejected) => {
            for (ref_name, sha) in rejected {
                let Ok((t, _)) = client.commit(&sha) else {
                    let _ = writeln!(
                        stderr,
                        "queue-wait: the commit of {ref_name} cannot be read"
                    );
                    continue;
                };
                let age = now.saturating_sub(t).max(0);
                let short = ref_name.strip_prefix("refs/heads/").unwrap_or(&ref_name);
                let _ = writeln!(stdout, "queue-wait: rejected {age} {short}");
            }
        }
        Err(()) => {
            let _ = writeln!(stderr, "queue-wait: the rejected refs cannot be listed");
        }
    }
    if oldest > limit {
        let _ = writeln!(
            stderr,
            "queue-wait: the oldest ref has waited {oldest}s, more than {limit}s"
        );
        return 1;
    }
    let _ = writeln!(stdout, "queue-wait: ok (oldest {oldest}s, limit {limit}s)");
    0
}

fn non_empty_env(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name).filter(|v| !v.is_empty())
}

struct Client {
    agent: ureq::Agent,
    base: String,
    token: String,
}

impl Client {
    fn new(forge: &str, repo: &str, token: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(HTTP_TIMEOUT))
            .user_agent(concat!("queue-wait/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        let base = format!("{}/api/v1/repos/{repo}", forge.trim_end_matches('/'));
        Self {
            agent,
            base,
            token: token.to_owned(),
        }
    }

    fn get(&self, path: &str) -> Result<(u16, Vec<u8>), ()> {
        let url = format!("{}/{path}", self.base);
        let response = self
            .agent
            .get(&url)
            .header("Authorization", format!("token {}", self.token))
            .call()
            .map_err(|_| ())?;
        let status = response.status().as_u16();
        let bytes = response.into_body().read_to_vec().map_err(|_| ())?;
        Ok((status, bytes))
    }

    fn waiting_refs(&self) -> Result<Vec<(String, String)>, ()> {
        let (status, body) = self.get("git/refs/heads/queue/")?;
        match status {
            200 => parse_waiting_refs(&body).ok_or(()),
            404 => Ok(Vec::new()),
            _ => Err(()),
        }
    }

    fn rejected_refs(&self) -> Result<Vec<(String, String)>, ()> {
        let (status, body) = self.get("git/refs/heads/queue-rejected/")?;
        match status {
            200 => parse_refs(&body, "refs/heads/queue-rejected/").ok_or(()),
            404 => Ok(Vec::new()),
            _ => Err(()),
        }
    }

    /// The records of the batches (`refs/queue-batches/**`) as `(ref_name, sha)`.
    fn batch_records(&self) -> Result<Vec<(String, String)>, ()> {
        let (status, body) = self.get("git/refs/queue-batches/")?;
        match status {
            200 => parse_refs(&body, "refs/queue-batches/").ok_or(()),
            404 => Ok(Vec::new()),
            _ => Err(()),
        }
    }

    /// The jobs of a batch's runs which are past their first attempt (a lost job which was run again, or one which did
    /// not run). What cannot be read is left out: this is a note beside the age, never the answer itself.
    fn jobs_run_again(&self, sha: &str, batch_ref: &str) -> Vec<String> {
        let json = |path: String| {
            let (status, body) = self.get(&path).ok()?;
            (status == 200)
                .then(|| serde_json::from_slice::<Value>(&body).ok())
                .flatten()
        };
        if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Vec::new();
        }
        let Some(listed) = json(format!("actions/runs?head_sha={sha}")) else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        for run in listed["workflow_runs"].as_array().into_iter().flatten() {
            let Some(id) = run["id"].as_u64() else {
                continue;
            };
            if run["prettyref"].as_str() != Some(batch_ref) {
                continue;
            }
            let Some(jobs) = json(format!("actions/runs/{id}/jobs")) else {
                continue;
            };
            for job in jobs.as_array().into_iter().flatten() {
                match (job["name"].as_str(), job["attempt"].as_u64()) {
                    (Some(name), Some(attempt)) if attempt > 1 => {
                        lines.push(format!("job {name} of run {id} at attempt {attempt}"));
                    }
                    _ => {}
                }
            }
        }
        lines
    }

    /// The commit's time and message.
    fn commit(&self, sha: &str) -> Result<(i64, String), ()> {
        let (status, body) = self.get(&format!("git/commits/{sha}"))?;
        if status != 200 {
            return Err(());
        }
        let value: Value = serde_json::from_slice(&body).map_err(|_| ())?;
        let iso = extract_commit_date(&value).ok_or(())?;
        let message = value
            .get("commit")
            .and_then(|c| c.get("message"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok((parse_rfc3339(iso).ok_or(())?, message.to_owned()))
    }
}

/// Parse the response of `GET git/refs/heads/queue/` into `(ref_name, sha)` pairs.
///
/// Forgejo answers an array of ref objects, or a single object for an exact match.
/// Only refs starting with `refs/heads/queue/` are kept.
pub fn parse_waiting_refs(body: &[u8]) -> Option<Vec<(String, String)>> {
    parse_refs(body, QUEUE_REF_PREFIX)
}

/// Whether the `entries:` line of a batch record names one of the tips.
fn names_one_of<'a>(message: &str, mut tips: impl Iterator<Item = &'a str>) -> bool {
    let entries = message
        .lines()
        .find_map(|l| l.strip_prefix("entries:"))
        .unwrap_or_default();
    tips.any(|tip| entries.split_whitespace().any(|word| word == tip))
}

fn parse_refs(body: &[u8], prefix: &str) -> Option<Vec<(String, String)>> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let items: &[Value] = match &value {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(_) => std::slice::from_ref(&value),
        _ => return None,
    };
    let mut out = Vec::new();
    for item in items {
        let ref_name = item.get("ref").and_then(Value::as_str)?;
        if !ref_name.starts_with(prefix) {
            continue;
        }
        let sha = item
            .get("object")
            .and_then(|o| o.get("sha"))
            .and_then(Value::as_str)?;
        out.push((ref_name.to_owned(), sha.to_owned()));
    }
    Some(out)
}

/// Read `.commit.committer.date`, falling back to `.created` when absent, null, or empty.
pub fn extract_commit_date(value: &Value) -> Option<&str> {
    match value
        .get("commit")
        .and_then(|c| c.get("committer"))
        .and_then(|c| c.get("date"))
    {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        Some(Value::Null) | None | Some(Value::String(_)) => value
            .get("created")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty()),
        _ => None,
    }
}

/// Parse an RFC 3339 timestamp (`Z` or numeric offset such as `+01:00`) to UNIX seconds.
pub fn parse_rfc3339(input: &str) -> Option<i64> {
    OffsetDateTime::parse(input, &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp)
}
