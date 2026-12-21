//! `cidq-fakeforge`: a scripted fake of the part of a Forgejo's HTTP interface the queue reads, for the tests and the proof of
//! this package. It answers from a script file and writes one line per request to a log, so a proof can compare what two
//! programs asked in order, method, path, query and credential.
//!
//! ```text
//! cidq-fakeforge SCRIPT.json LOG PORTFILE
//! ```
//!
//! The script is a JSON object:
//!
//! | Key | Meaning |
//! |---|---|
//! | `token` | the credential the requests must carry (`Authorization: token <value>` or `Bearer <value>`); another one is answered 401 |
//! | `runs` | an object from a commit id to the list of run objects the listing of that commit answers |
//! | `runs_status` | when set, every listing of runs answers this status with the body of `runs_body` (default empty) |
//! | `runs_body` | the raw body for `runs_status` |
//! | `protection` | the branch protection rule the single-rule endpoints answer (`GET` returns it, `PATCH` answers 200) |
//! | `protection_status` | when set, the `GET` of the protection answers this status with the body of `protection_body` |
//! | `protection_body` | the raw body for `protection_status` |
//! | `patch_status` | when set, every `PATCH` answers this status (default 200) |
//! | `patch_fail_after` | when set, the first `patch_fail_after` `PATCH`es answer 200 and later ones answer `patch_status` (so an open can succeed and the close fail) |
//! | `queue_refs` | JSON value (array or single object) returned by `GET /api/v1/repos/<o>/<n>/git/refs/heads/queue/` |
//! | `queue_refs_status` | when set, `GET .../git/refs/heads/queue/` answers this status with `queue_refs_body` (default empty) |
//! | `queue_refs_body` | the raw body for `queue_refs_status` |
//! | `commits` | an object from a commit sha to the JSON object returned by `GET /api/v1/repos/<o>/<n>/git/commits/<sha>` |
//! | `commits_status` | when set, every `GET .../git/commits/<sha>` answers this status with `commits_body` (default empty) |
//! | `commits_body` | the raw body for `commits_status` |
//! | `commit_statuses` | an object from a commit sha to a status code for that commit |
//! | `commit_bodies` | an object from a commit sha to the raw body for `commit_statuses[sha]` |
//! | `run_by_id` | an object from a run id to the run object `GET actions/runs/<id>` answers (absent: 404, gone) |
//! | `run_by_id_status` | when set, `GET actions/runs/<id>` answers this status with `run_by_id_body` |
//! | `jobs` | an object from a run id to the list of job objects `GET actions/runs/<id>/jobs` answers |
//! | `job_logs` | an object from a job id to the text `GET actions/jobs/<id>/logs` answers (absent: 404) |
//! | `dispatch_status` | when set, every workflow dispatch answers this status (default 204) |
//! | `cancel_status` | when set, every run cancel answers this status (default 200) |
//! | `rerun_status` | when set, every job rerun answers this status (default 204) |
//! | `status_post_status` | when set, every commit-status POST answers this status (default 201) |
//!
//! A listing honours `page` and `limit` when it is sent: page N holds runs (N-1)*`limit` up to N*`limit`; without
//! `page` the whole table answers, as a Forgejo 17 does. The single-rule protection endpoints answer from
//! `protection` (`GET /repos/<o>/<n>/branch_protections/<rule>`), and a `PATCH` to one logs three more lines: the
//! body between a line with only `BODY` and a line with only `END`. Every other path answers 404. The server listens on a free port of
//! 127.0.0.1, writes the port to PORTFILE and runs until it is killed. One line is logged per request:
//! `METHOD PATH?QUERY` and, after a tab, the value of the `Authorization` header.
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [script, log, port_file] = &args[..] else {
        eprintln!("usage: cidq-fakeforge SCRIPT.json LOG PORTFILE");
        std::process::exit(2);
    };
    let script: Value =
        serde_json::from_slice(&std::fs::read(script).expect("the script")).expect("a JSON script");
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let port = listener.local_addr().expect("an address").port();
    std::fs::write(port_file, format!("{port}\n")).expect("the port file");
    for stream in listener.incoming().flatten() {
        let _ = serve(stream, &script, log);
    }
}

/// How many `PATCH` requests the forge has answered so far (for `patch_fail_after`).
static PATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn serve(stream: TcpStream, script: &Value, log: &str) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut start = String::new();
    reader.read_line(&mut start)?;
    let mut auth = String::new();
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.to_ascii_lowercase().as_str() {
                "authorization" => auth = value.trim().to_owned(),
                "content-length" => length = value.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let mut parts = start.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let mut file = OpenOptions::new().create(true).append(true).open(log)?;
    let stamp = stamp_prefix(script);
    writeln!(file, "{stamp}{method} {target}\t{auth}")?;
    // A PATCH to a protection rule logs its body between markers, so a proof can compare it byte for byte.
    if method == "PATCH" && is_protection_path(target) {
        writeln!(file, "BODY")?;
        file.write_all(&body)?;
        if !body.ends_with(b"\n") {
            writeln!(file)?;
        }
        writeln!(file, "END")?;
    }
    // A POST that carries a body (a dispatch, a commit status) logs it the same way, so a proof can
    // compare the payload byte for byte; a bodyless POST (cancel, rerun) gets no markers.
    if method == "POST" && !body.is_empty() {
        writeln!(file, "BODY")?;
        file.write_all(&body)?;
        if !body.ends_with(b"\n") {
            writeln!(file)?;
        }
        writeln!(file, "END")?;
    }
    let (status, text) = answer(script, method, target, &auth, &body);
    let mut out = stream;
    write!(
        out,
        "HTTP/1.1 {status}\r\nContent-Type: application/json;charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    )?;
    out.flush()
}

/// The timestamp prefix for one log line: `<epoch-ms> `, or empty when the script sets `stamp: false`.
fn stamp_prefix(script: &Value) -> String {
    if script.get("stamp").and_then(Value::as_bool) == Some(false) {
        return String::new();
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{ms} ")
}

/// Whether `target` names one protection rule: `/repos/<o>/<n>/branch_protections/<rule>`.
fn is_protection_path(target: &str) -> bool {
    let (path, _) = target.split_once('?').unwrap_or((target, ""));
    let segments: Vec<&str> = path.split('/').collect();
    segments.len() == 8
        && segments[0].is_empty()
        && segments[3] == "repos"
        && segments[6] == "branch_protections"
        && !segments[7].is_empty()
}

/// Whether `path` names the queue ref listing: `/api/v1/repos/<o>/<n>/git/refs/heads/queue/`.
fn is_queue_refs_path(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    segments.len() == 11
        && segments[0].is_empty()
        && segments[1] == "api"
        && segments[2] == "v1"
        && segments[3] == "repos"
        && !segments[4].is_empty()
        && !segments[5].is_empty()
        && segments[6] == "git"
        && segments[7] == "refs"
        && segments[8] == "heads"
        && segments[9] == "queue"
        && segments[10].is_empty()
}

/// The commit sha from `/api/v1/repos/<o>/<n>/git/commits/<sha>`, if `path` matches.
fn commit_sha_from_path(path: &str) -> Option<&str> {
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() == 9
        && segments[0].is_empty()
        && segments[1] == "api"
        && segments[2] == "v1"
        && segments[3] == "repos"
        && !segments[4].is_empty()
        && !segments[5].is_empty()
        && segments[6] == "git"
        && segments[7] == "commits"
        && !segments[8].is_empty()
    {
        Some(segments[8])
    } else {
        None
    }
}

fn answer(
    script: &Value,
    method: &str,
    target: &str,
    auth: &str,
    _request_body: &[u8],
) -> (&'static str, String) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if let Some(token) = script.get("token").and_then(Value::as_str) {
        if auth != format!("token {token}") && auth != format!("Bearer {token}") {
            return (
                "401 Unauthorized",
                json!({"message": "token is required"}).to_string(),
            );
        }
    }
    // The queue-down set: every actions path fails (additive, for the break-glass proof).
    if script.get("actions_down").and_then(Value::as_bool) == Some(true)
        && path.contains("/actions/")
    {
        return ("500 Internal Server Error", "queue down".to_owned());
    }
    // ---- whole-run endpoints (additive, for the `cidq run` proof) ----
    // GET actions/runs/<id>: one run by id; absent from the script is gone (404).
    if method == "GET" {
        if let Some((id, tail)) = actions_run_tail(path) {
            if tail.is_empty() {
                if let Some(status) = script.get("run_by_id_status").and_then(Value::as_u64) {
                    let body = script
                        .get("run_by_id_body")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    return (reason(status), body.to_owned());
                }
                if let Some(run) = script.get("run_by_id").and_then(|m| m.get(id)) {
                    return ("200 OK", run.to_string());
                }
                return ("404 Not Found", json!({"message": "not found"}).to_string());
            }
            if tail == ["jobs"] {
                if let Some(jobs) = script.get("jobs").and_then(|m| m.get(id)) {
                    return ("200 OK", jobs.to_string());
                }
                return ("200 OK", "[]".to_owned());
            }
        }
        if let Some((job_id, tail)) = actions_job_tail(path) {
            if tail == "logs" {
                if let Some(text) = script
                    .get("job_logs")
                    .and_then(|m| m.get(job_id))
                    .and_then(Value::as_str)
                {
                    return ("200 OK", text.to_owned());
                }
                return ("404 Not Found", json!({"message": "not found"}).to_string());
            }
        }
    }
    // POST actions/workflows/<wf>/dispatches: start a workflow on a ref.
    if method == "POST" && path.contains("/actions/workflows/") && path.ends_with("/dispatches") {
        let status = script
            .get("dispatch_status")
            .and_then(Value::as_u64)
            .unwrap_or(204);
        let text = if status == 204 {
            String::new()
        } else {
            "boom".to_owned()
        };
        return (reason(status), text);
    }
    // POST actions/runs/<id>/cancel.
    if method == "POST" {
        if let Some((_id, tail)) = actions_run_tail(path) {
            if tail == ["cancel"] {
                let status = script
                    .get("cancel_status")
                    .and_then(Value::as_u64)
                    .unwrap_or(200);
                return (reason(status), "{}".to_owned());
            }
        }
        if let Some((_job_id, tail)) = actions_job_tail(path) {
            if tail == "rerun" {
                let status = script
                    .get("rerun_status")
                    .and_then(Value::as_u64)
                    .unwrap_or(204);
                let text = if status == 204 {
                    String::new()
                } else {
                    "boom".to_owned()
                };
                return (reason(status), text);
            }
        }
    }
    // POST statuses/<sha>: set a commit status. The answer cidf reads needs a state.
    if method == "POST" && path.contains("/statuses/") {
        let status = script
            .get("status_post_status")
            .and_then(Value::as_u64)
            .unwrap_or(201);
        if status != 201 && status != 200 {
            return (reason(status), "boom".to_owned());
        }
        let sha = path.rsplit('/').next().unwrap_or("");
        return (
            reason(status),
            json!({"state": "success", "context": "queue", "description": "", "target_url": "", "created_at": "2026-01-01T00:00:00Z", "sha": sha}).to_string(),
        );
    }
    if method == "GET" && path.ends_with("/api/v1/user") {
        if let Some(status) = script.get("user_status").and_then(Value::as_u64) {
            return (reason(status), "boom".to_owned());
        }
        let login = script.get("user").and_then(Value::as_str).unwrap_or("bob");
        return ("200 OK", json!({"login": login}).to_string());
    }
    if method == "GET" && path.ends_with("/actions/runs") {
        if let Some(status) = script.get("runs_status").and_then(Value::as_u64) {
            let body = script
                .get("runs_body")
                .and_then(Value::as_str)
                .unwrap_or("");
            return (reason(status), body.to_owned());
        }
        let pair = |name: &str| {
            query
                .split('&')
                .find_map(|p| p.strip_prefix(name).and_then(|r| r.strip_prefix('=')))
        };
        let all: Vec<Value> = pair("head_sha")
            .and_then(|sha| script.get("runs")?.get(sha)?.as_array().cloned())
            .unwrap_or_default();
        let page: usize = pair("page").and_then(|p| p.parse().ok()).unwrap_or(0);
        let limit: usize = pair("limit")
            .and_then(|p| p.parse().ok())
            .unwrap_or(usize::MAX);
        let shown: Vec<Value> = if page == 0 {
            all.clone()
        } else {
            all.iter()
                .skip((page - 1).saturating_mul(limit))
                .take(limit)
                .cloned()
                .collect()
        };
        return (
            "200 OK",
            json!({"total_count": all.len(), "workflow_runs": shown}).to_string(),
        );
    }
    if method == "GET" && is_queue_refs_path(path) {
        if let Some(status) = script.get("queue_refs_status").and_then(Value::as_u64) {
            let body = script
                .get("queue_refs_body")
                .and_then(Value::as_str)
                .unwrap_or("");
            return (reason(status), body.to_owned());
        }
        if let Some(refs) = script.get("queue_refs") {
            return ("200 OK", refs.to_string());
        }
    }
    if method == "GET" {
        if let Some(sha) = commit_sha_from_path(path) {
            if let Some(status) = script.get("commits_status").and_then(Value::as_u64) {
                let body = script
                    .get("commits_body")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return (reason(status), body.to_owned());
            }
            if let Some(status) = script
                .get("commit_statuses")
                .and_then(|m| m.get(sha))
                .and_then(Value::as_u64)
            {
                let body = script
                    .get("commit_bodies")
                    .and_then(|m| m.get(sha))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return (reason(status), body.to_owned());
            }
            if let Some(commit) = script.get("commits").and_then(|m| m.get(sha)) {
                return ("200 OK", commit.to_string());
            }
        }
    }
    if is_protection_path(target) {
        if method == "GET" {
            if let Some(status) = script.get("protection_status").and_then(Value::as_u64) {
                let body = script
                    .get("protection_body")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return (reason(status), body.to_owned());
            }
            let rule = script.get("protection").cloned().unwrap_or_else(|| {
                json!({"branch_name": "main", "rule_name": "main", "push_whitelist_usernames": []})
            });
            return ("200 OK", rule.to_string());
        }
        if method == "PATCH" {
            let n = PATCHES.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if script.get("patch_fail_first").and_then(Value::as_bool) == Some(true) && n == 1 {
                let status = script
                    .get("patch_status")
                    .and_then(Value::as_u64)
                    .unwrap_or(500);
                return (reason(status), "boom".to_owned());
            }
            if let Some(after) = script.get("patch_fail_after").and_then(Value::as_u64) {
                if n > after {
                    let status = script
                        .get("patch_status")
                        .and_then(Value::as_u64)
                        .unwrap_or(500);
                    return (reason(status), "boom".to_owned());
                }
            }
            if let Some(status) = script.get("patch_status").and_then(Value::as_u64) {
                // `patch_fail_after` was handled above: with it, the early PATCHes succeed.
                if script.get("patch_fail_after").is_none()
                    && script.get("patch_fail_first").is_none()
                {
                    return (reason(status), "boom".to_owned());
                }
            }
            return ("200 OK", "{}".to_owned());
        }
    }
    ("404 Not Found", json!({"message": "not found"}).to_string())
}

fn reason(status: u64) -> &'static str {
    match status {
        200 => "200 OK",
        201 => "201 Created",
        204 => "204 No Content",
        401 => "401 Unauthorized",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        422 => "422 Unprocessable Entity",
        500 => "500 Internal Server Error",
        502 => "502 Bad Gateway",
        _ => "500 Internal Server Error",
    }
}

/// The `<id>` segment of `.../actions/runs/<id>` (and the tail after it), if `path` matches.
fn actions_run_tail(path: &str) -> Option<(&str, Vec<&str>)> {
    let seg: Vec<&str> = path.split('/').collect();
    // "", "api", "v1", "repos", owner, name, "actions", "runs", id, tail...
    if seg.len() >= 10
        && seg[0].is_empty()
        && seg[1] == "api"
        && seg[2] == "v1"
        && seg[3] == "repos"
        && !seg[4].is_empty()
        && !seg[5].is_empty()
        && seg[6] == "actions"
        && seg[7] == "runs"
        && !seg[8].is_empty()
    {
        Some((seg[8], seg[9..].to_vec()))
    } else {
        None
    }
}

/// The job id of `.../actions/jobs/<id>/logs|rerun`, if `path` matches.
fn actions_job_tail(path: &str) -> Option<(&str, &str)> {
    let seg: Vec<&str> = path.split('/').collect();
    if seg.len() == 10
        && seg[0].is_empty()
        && seg[1] == "api"
        && seg[2] == "v1"
        && seg[3] == "repos"
        && seg[7] == "jobs"
        && (seg[9] == "logs" || seg[9] == "rerun")
    {
        Some((seg[8], seg[9]))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn listing_script() -> (String, Value) {
        let sha = "a".repeat(40);
        let ids: Vec<Value> = (1..=5).map(|id| json!({"id": id})).collect();
        let mut runs = serde_json::Map::new();
        runs.insert(sha.clone(), Value::Array(ids));
        (sha, json!({"runs": runs}))
    }

    fn ids(listing: &Value) -> Vec<u64> {
        listing["workflow_runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn a_missing_or_wrong_token_is_refused_and_token_or_bearer_is_accepted() {
        let script = json!({"token": "s3cret"});
        let path = "/api/v1/repos/o/r/actions/runs";
        for auth in ["", "s3cret", "token wrong", "Bearer wrong"] {
            assert_eq!(
                answer(&script, "GET", path, auth, b"").0,
                "401 Unauthorized"
            );
        }
        for auth in ["token s3cret", "Bearer s3cret"] {
            assert_eq!(answer(&script, "GET", path, auth, b"").0, "200 OK");
        }
    }

    #[test]
    fn only_a_get_to_an_actions_runs_path_is_a_listing() {
        let (sha, script) = listing_script();
        let target = format!("/api/v1/repos/o/r/actions/runs?head_sha={sha}");
        let (status, body) = answer(&script, "GET", &target, "", b"");
        assert_eq!(status, "200 OK");
        let listing: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(listing["total_count"], 5);
        assert_eq!(ids(&listing), [1, 2, 3, 4, 5]);
        assert_eq!(answer(&script, "POST", &target, "", b"").0, "404 Not Found");
        assert_eq!(
            answer(&script, "GET", "/api/v1/repos/o/r/issues", "", b"").0,
            "404 Not Found"
        );
        assert_eq!(
            answer(&script, "GET", "/api/v1/repos/o/r/actions/runsx", "", b"").0,
            "404 Not Found"
        );
    }

    #[test]
    fn paging_slices_by_page_and_limit_and_no_page_lists_every_run() {
        let (sha, script) = listing_script();
        let page = |page: usize, limit: usize| {
            let target =
                format!("/api/v1/repos/o/r/actions/runs?head_sha={sha}&page={page}&limit={limit}");
            let (status, body) = answer(&script, "GET", &target, "", b"");
            assert_eq!(status, "200 OK");
            let listing: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(listing["total_count"], 5);
            ids(&listing)
        };
        assert_eq!(page(1, 1), [1]);
        assert_eq!(page(2, 1), [2]);
        assert_eq!(page(2, 2), [3, 4]);
        assert_eq!(page(3, 2), [5]);
        let target = format!("/api/v1/repos/o/r/actions/runs?head_sha={sha}&limit=2");
        let (status, body) = answer(&script, "GET", &target, "", b"");
        assert_eq!(status, "200 OK");
        let listing: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(ids(&listing), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_protection_rule_is_read_and_a_patch_logs_its_body() {
        PATCHES.store(0, std::sync::atomic::Ordering::SeqCst);
        let script = json!({
            "token": "tok",
            "protection": {"rule_name": "main", "push_whitelist_usernames": ["ann"]},
            "patch_fail_after": 1,
            "patch_status": 500
        });
        let get_path = "/api/v1/repos/O/N/branch_protections/main";
        let (status, body) = answer(&script, "GET", get_path, "token tok", b"");
        assert_eq!(status, "200 OK");
        let rule: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(rule["push_whitelist_usernames"], json!(["ann"]));
        // the list endpoint is not the single rule
        assert_eq!(
            answer(
                &script,
                "GET",
                "/api/v1/repos/O/N/branch_protections",
                "token tok",
                b""
            )
            .0,
            "404 Not Found"
        );
        // the first PATCH succeeds, the second fails (patch_fail_after)
        assert_eq!(
            answer(&script, "PATCH", get_path, "token tok", b"{}").0,
            "200 OK"
        );
        assert_eq!(
            answer(&script, "PATCH", get_path, "token tok", b"{}").0,
            "500 Internal Server Error"
        );
        // a PATCH that arrives with a failing status from the start
        let failing = json!({"patch_status": 500});
        assert_eq!(
            answer(&failing, "PATCH", get_path, "", b"{}").0,
            "500 Internal Server Error"
        );
        // a failing GET carries its status and body
        let bad_get = json!({"protection_status": 500, "protection_body": "boom"});
        assert_eq!(
            answer(&bad_get, "GET", get_path, "", b""),
            ("500 Internal Server Error", "boom".to_owned())
        );
        // the path test itself
        assert!(is_protection_path(
            "/api/v1/repos/O/N/branch_protections/main"
        ));
        assert!(!is_protection_path("/api/v1/repos/O/N/branch_protections"));
        assert!(!is_protection_path(
            "/api/v1/repos/O/N/branch_protections/main/extra"
        ));
    }

    #[test]
    fn serve_logs_a_patch_body_between_markers() {
        let script = json!({"token": "tok", "protection": {"push_whitelist_usernames": []}});
        let body = "{\n  \"push_whitelist_usernames\": [\n    \"ann\"\n  ]\n}";
        let request = format!(
            "PATCH /api/v1/repos/O/N/branch_protections/main HTTP/1.1\r\nHost: forge\r\nAuthorization: token tok\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let (response, logged) = round_trip(&script, &request);
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(
            logged.contains(&format!(
                "PATCH /api/v1/repos/O/N/branch_protections/main\ttoken tok\nBODY\n{body}\nEND\n"
            )),
            "{logged}"
        );
    }

    #[test]
    fn reason_names_the_http_statuses_it_maps() {
        assert_eq!(reason(200), "200 OK");
        assert_eq!(reason(401), "401 Unauthorized");
        assert_eq!(reason(403), "403 Forbidden");
        assert_eq!(reason(404), "404 Not Found");
        assert_eq!(reason(500), "500 Internal Server Error");
        assert_eq!(reason(502), "502 Bad Gateway");
        assert_eq!(reason(418), "500 Internal Server Error");
    }

    fn round_trip(script: &Value, request: &str) -> (String, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("requests.log");
        let log_name = log.to_string_lossy().into_owned();
        let script = script.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            serve(stream, &script, &log_name).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(request.as_bytes()).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        server.join().unwrap();
        let logged = std::fs::read_to_string(&log).unwrap_or_default();
        (response, logged)
    }

    #[test]
    fn serve_answers_a_request_and_logs_its_credentials_and_target() {
        let sha = "a".repeat(40);
        let script = json!({"token": "s3cret", "runs": {}});
        let target = format!("/api/v1/repos/o/r/actions/runs?head_sha={sha}");
        let request =
            format!("GET {target} HTTP/1.1\r\nHost: forge\r\nAuthorization: token s3cret\r\n\r\n");
        let (response, logged) = round_trip(&script, &request);
        // the log line is `<epoch-ms> METHOD TARGET\tcredential`
        let unstamped: String = logged
            .lines()
            .map(|l| l.split_once(' ').map(|(_, rest)| rest).unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            format!("{unstamped}\n"),
            format!("GET {target}\ttoken s3cret\n")
        );
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.contains("Content-Type: application/json;charset=utf-8\r\n"));
        assert!(response.contains("Connection: close\r\n"));
        let (_, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(response.contains(&format!("Content-Length: {}\r\n", body.len())));
        let listing: Value = serde_json::from_str(body).unwrap();
        assert_eq!(listing["total_count"], 0);
        assert_eq!(listing["workflow_runs"], json!([]));
    }

    #[test]
    fn serve_waits_for_the_body_the_request_declares() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log_name = dir
            .path()
            .join("requests.log")
            .to_string_lossy()
            .into_owned();
        let script = json!({});
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            serve(stream, &script, &log_name).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        client
            .write_all(b"POST /x HTTP/1.1\r\nHost: forge\r\nContent-Length: 4\r\n\r\n")
            .unwrap();
        let mut first = [0u8; 1];
        let early = client.read(&mut first);
        assert!(
            matches!(
                early,
                Err(ref e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut
            ),
            "serve answered before the declared body arrived: {early:?}"
        );
        client.write_all(b"body").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        server.join().unwrap();
        assert!(
            response.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{response}"
        );
    }

    #[test]
    fn the_fakeforge_program_runs_from_child_script_child_log_child_port() {
        if std::env::var_os("FAKEFORGE_MAIN_CHILD").is_some() {
            main();
        }
    }

    #[test]
    fn queue_refs_endpoint_serves_array_object_and_configured_status() {
        let arr_script = json!({
            "token": "tok",
            "queue_refs": [{"ref": "refs/heads/queue/a/b", "object": {"sha": "abc"}}]
        });
        let path = "/api/v1/repos/o/r/git/refs/heads/queue/";
        assert_eq!(
            answer(&arr_script, "GET", path, "", b"").0,
            "401 Unauthorized"
        );
        let (status, body) = answer(&arr_script, "GET", path, "token tok", b"");
        assert_eq!(status, "200 OK");
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed[0]["object"]["sha"], "abc");

        let obj_script = json!({
            "queue_refs": {"ref": "refs/heads/queue/a/b", "object": {"sha": "def"}}
        });
        let (status, body) = answer(&obj_script, "GET", path, "", b"");
        assert_eq!(status, "200 OK");
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["object"]["sha"], "def");

        let err_script = json!({"queue_refs_status": 502, "queue_refs_body": "bad"});
        assert_eq!(
            answer(&err_script, "GET", path, "", b""),
            ("502 Bad Gateway", "bad".to_owned())
        );

        let nf_script = json!({"queue_refs_status": 404});
        assert_eq!(
            answer(&nf_script, "GET", path, "", b""),
            ("404 Not Found", String::new())
        );
    }

    #[test]
    fn git_commits_endpoint_serves_commit_and_configured_errors() {
        let script = json!({
            "token": "tok",
            "commits": {"aaa": {"commit": {"committer": {"date": "2026-01-01T00:00:00Z"}}}},
            "commit_statuses": {"bbb": 500},
            "commit_bodies": {"bbb": "boom"}
        });
        assert_eq!(
            answer(&script, "GET", "/api/v1/repos/o/r/git/commits/aaa", "", b"").0,
            "401 Unauthorized"
        );
        let (status, body) = answer(
            &script,
            "GET",
            "/api/v1/repos/o/r/git/commits/aaa",
            "token tok",
            b"",
        );
        assert_eq!(status, "200 OK");
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            parsed["commit"]["committer"]["date"],
            "2026-01-01T00:00:00Z"
        );
        assert_eq!(
            answer(
                &script,
                "GET",
                "/api/v1/repos/o/r/git/commits/bbb",
                "token tok",
                b""
            ),
            ("500 Internal Server Error", "boom".to_owned())
        );
        assert_eq!(
            answer(
                &script,
                "GET",
                "/api/v1/repos/o/r/git/commits/missing",
                "token tok",
                b""
            )
            .0,
            "404 Not Found"
        );
        let down = json!({"commits_status": 502, "commits_body": "gw"});
        assert_eq!(
            answer(&down, "GET", "/api/v1/repos/o/r/git/commits/aaa", "", b""),
            ("502 Bad Gateway", "gw".to_owned())
        );
    }
}
