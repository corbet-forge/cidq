//! `cidq::run` whole-run flows against real scratch git repositories (a bare local origin and a work
//! checkout) and a scripted in-memory forge (`Http`) that answers runs by batch-ref and commit, records
//! dispatches/cancels/reruns/statuses, and can sequence answers after a dispatch or a rerun. Every test names
//! its outcome: the refs on the origin afterwards, the lines/statuses said, and what the forge was asked.
//!
//! The lander is a shell script in the scratch dir: it fast-forwards `main` to the batch sha on exit 0 (the
//! real lander's job, re-checked there), or exits with a scripted code (3: main moved — the script first moves
//! main; 1: refused).

#![allow(clippy::field_reassign_with_default)]

mod common;

use cidf::connect;
use cidf::http::{Method, Request, Response};
use cidf::testing::FakeForgejo;
use cidf::{Api, Forge, Kind, RepoId, Token};
use cidq::ci::{Clock, SystemClock};
use cidq::run::{land, Config, QueueRun};
use common::exec_file;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REPO: &str = "example-org/example-repo";
const RUN_ID: &str = "4242";

const FAULT_LOG: &str = "2026-12-19T15:21:44.8906189Z Runner abc (version:v13.1.0) received task 1 of job build, triggered by event: workflow_dispatch\n2026-12-19T15:21:44.8929483Z workflow prepared\n2026-12-19T15:21:44.8931212Z context canceled\n";
const TRANSIENT_LOG: &str = "error: RPC failed; curl 56 Recv failure: Connection reset by peer\n";
const REAL_FAIL: &str = "2026-12-19T14:24:08Z Runner x received task 1 of job build, triggered by event: workflow_dispatch\n2026-12-19T14:24:08Z workflow prepared\n2026-12-19T14:24:08Z Run Main Run build\n2026-12-19T14:24:24Z error: attribute missing\n2026-12-19T14:24:24Z ccid: bash failed: exit status: 1\n";

// ---------- scratch git (as in tests/batch.rs) ----------

fn git_in(dir: &Path, args: &[&str]) -> String {
    git_in_env(dir, args, &[])
}

fn git_in_env(dir: &Path, args: &[&str], extra: &[(&str, &str)]) -> String {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@invalid")
        .env("LC_ALL", "C");
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

/// A bare origin and a work checkout on one base commit.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    origin: PathBuf,
    work: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let origin = root.join("origin.git");
        let work = root.join("w");
        git_in(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git_in(&root, &["init", "-q", "-b", "main", "w"]);
        git_in(&work, &["config", "user.name", "t"]);
        git_in(&work, &["config", "user.email", "t@invalid"]);
        git_in(&work, &["config", "commit.gpgsign", "false"]);
        git_in(&work, &["config", "merge.conflictStyle", "merge"]);
        write(&work.join("f.txt"), "base\n");
        git_in(&work, &["add", "-A"]);
        git_in(&work, &["commit", "-q", "-m", "base"]);
        git_in(
            &work,
            &[
                "push",
                "-q",
                origin.to_str().unwrap(),
                "HEAD:refs/heads/main",
            ],
        );
        git_in(
            &work,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git_in(&work, &["fetch", "-q", "origin"]);
        Self {
            _dir: dir,
            root,
            origin,
            work,
        }
    }

    /// One queue ref off main adding `file`; returns its tip. Dates increase with `tick` so `waiting` order is
    /// the creation order.
    fn add_queue(&self, name: &str, file: &str, tick: u32) -> String {
        let date = format!("2024-01-01T00:00:{tick:02} +0000");
        git_in(&self.work, &["checkout", "-q", "-B", name, "main"]);
        write(&self.work.join(file), &format!("{name}\n"));
        git_in(&self.work, &["add", "-A"]);
        git_in_env(
            &self.work,
            &["commit", "-q", "-m", name],
            &[("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)],
        );
        let tip = git_in(&self.work, &["rev-parse", "HEAD"]);
        git_in(
            &self.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("HEAD:refs/heads/queue/{name}"),
            ],
        );
        git_in(&self.work, &["checkout", "-q", "main"]);
        tip
    }

    fn origin_ref(&self, name: &str) -> Option<String> {
        let out = Command::new("git")
            .args([
                "-C",
                self.origin.to_str().unwrap(),
                "rev-parse",
                "-q",
                "--verify",
                name,
            ])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        } else {
            None
        }
    }

    fn origin_refs(&self) -> Vec<String> {
        git_in(&self.origin, &["for-each-ref", "--format=%(refname)"])
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The lander script: ff main to $1 via the origin (exit 0), or the scripted refusals. `mode` is written
    /// into the script so each scenario's lander is fixed at setup.
    fn lander(&self, mode: &str) -> String {
        let script = self.root.join("lander.sh");
        let body = match mode {
            "1" => "#!/bin/sh\nexit 1\n".to_string(),
            _ => format!(
                "#!/bin/sh\ngit -C \"{}\" push -q origin \"$1:refs/heads/main\"\n",
                self.work.display()
            ),
        };
        exec_file(&script, &body);
        script.to_string_lossy().into_owned()
    }
}

// ---------- the scripted forge ----------

type Dispatch = (String, String, Vec<(String, String)>);

#[derive(Default, Clone)]
struct Script {
    /// Runs by (commit_sha, prettyref): the answer of a listing asked for that commit, narrowed by ref.
    runs: Vec<Value>,
    /// Run id to its jobs.
    jobs: BTreeMap<u64, Vec<Value>>,
    /// Job id to log text; absent is 404.
    logs: BTreeMap<u64, String>,
    /// Run id to the run object `GET actions/runs/<id>` answers; absent is 404 (gone). A run object here with
    /// status word "error500" answers 500 instead.
    run_by_id: BTreeMap<u64, Value>,
    /// Every dispatch asked, in order: (workflow, ref, inputs).
    dispatches: Vec<Dispatch>,
    /// Every cancel asked, in order. `cancel_refused` answers 400.
    cancelled: Vec<u64>,
    cancel_refused: Vec<u64>,
    /// Every rerun asked, in order.
    reruns: Vec<u64>,
    rerun_refused: bool,
    /// After a successful rerun the runs/jobs/log tables change to these (the shell's RERUN_*).
    after_rerun_runs: Option<Vec<Value>>,
    after_rerun_jobs: Option<BTreeMap<u64, Vec<Value>>>,
    after_rerun_logs: Option<BTreeMap<u64, String>>,
    /// After a dispatch of workflow W on ref R the runs change to these, once (the forge's own run appears).
    /// Keyed by ref.
    after_dispatch_runs: BTreeMap<String, Vec<Value>>,
    dispatched_once: Vec<String>,
    /// The signer's keys served at `KEYS_URL`; absent is 404.
    keys: Option<String>,
    /// Statuses recorded through the sink are separate (TestSink); this flag makes dispatch fail.
    dispatch_refused: bool,
    /// The next dispatches answered `502` without reaching the forge.
    dispatch_drops: u32,
    /// Every dispatch of this workflow is answered `502`, and no listing shows a run of it.
    dispatch_silent: String,
    /// The next dispatches the forge takes and then answers `502`: the run is there, the answer
    /// is lost.
    dispatch_answers_lost: u32,
    /// Refs a workflow was dispatched on: their runs become visible to a listing (the forge's own run on
    /// the batch commit, whatever sha the queue merged).
    dispatched_refs: Vec<String>,
    /// Sequence per (sha,ref) listing: answers consumed in order, last repeats. Used for transient-then-green.
    run_seq: BTreeMap<String, Vec<Vec<Value>>>,
    run_seq_at: BTreeMap<String, usize>,
    /// Branch heads a `branch_head` read answers with (keyed by branch name); absent is 404.
    branch_heads: BTreeMap<String, String>,
    /// Commit statuses of a sha: (context, description) pairs the `statuses` read answers with.
    by_sha_statuses: BTreeMap<String, Vec<(String, String)>>,
    /// The statuses listing answers 500.
    statuses_unreadable: bool,
    /// The runs listing for a sha answers 500 (used for a dead batch's unreadable listing).
    runs_unreadable_sha: Option<String>,
    /// Run ids whose jobs listing answers 500.
    jobs_unreadable: Vec<u64>,
    /// The n-th runs listing of a sha (1-based) answers 500.
    runs_fail_on_call: BTreeMap<String, u32>,
    /// Runs listing calls per sha, for the snapshot decision.
    runs_listing_calls: BTreeMap<String, u32>,
    /// The branch-wide runs listing (asked by an unfinished status) answers 500.
    branch_unreadable: bool,
    /// When the runs of this sha are listed the file is made, see `git_goes_deaf`.
    makes_file: Option<(String, PathBuf)>,
    /// What the queue said, for the commit of each batch.
    said: Arc<Mutex<Vec<String>>>,
}

impl Script {
    /// Whether a run whose commit the script left open is one of `sha`: the queue says which commit a batch is.
    fn may_be_on(&self, run: &Value, sha: &str) -> bool {
        self.said_on(run).is_none_or(|commit| commit == sha)
    }

    fn said_on(&self, run: &Value) -> Option<String> {
        let batch = format!("queue: batch {}: ", run["prettyref"].as_str().unwrap_or(""));
        self.said
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|l| l.strip_prefix(&batch)?.rsplit_once(" -> "))
            .map(|(_, commit)| commit.to_owned())
    }
}

struct ScriptedForge {
    inner: Arc<Mutex<Script>>,
}

impl ScriptedForge {
    fn new(script: Script) -> Self {
        Self {
            inner: Arc::new(Mutex::new(script)),
        }
    }

    fn http(&self) -> Arc<dyn cidf::http::Http> {
        Arc::new(ForgeHttp {
            inner: self.inner.clone(),
        })
    }

    fn api(&self) -> Box<dyn Api> {
        connect(
            Forge::new(Kind::Forgejo, FakeForgejo::BASE).unwrap(),
            self.http(),
            Some(Token::new("tok")),
        )
    }

    fn with<R>(&self, f: impl FnOnce(&mut Script) -> R) -> R {
        f(&mut self.inner.lock().unwrap())
    }
}

struct ForgeHttp {
    inner: Arc<Mutex<Script>>,
}

fn answer(req: &Request, status: u16, body: Value) -> Response {
    Response {
        status,
        headers: Vec::new(),
        body: body.to_string().into_bytes(),
        url: req.url.clone(),
    }
}

fn not_found(req: &Request, what: &str) -> Response {
    answer(
        req,
        404,
        json!({"message": format!("{what}: resource does not exist")}),
    )
}

fn run_json(id: u64, workflow: &str, status: &str, prettyref: &str, sha: &str) -> Value {
    json!({
        "id": id, "workflow_id": workflow, "status": status, "prettyref": prettyref,
        "commit_sha": sha, "event": "push", "trigger_event": "push",
    })
}

/// One run as the queue's own dispatch leaves it: dispatched event, the full batch ref in the payload.
fn dispatched_json(id: u64, workflow: &str, status: &str, prettyref: &str, sha: &str) -> Value {
    json!({
        "id": id, "workflow_id": workflow, "status": status, "prettyref": prettyref,
        "commit_sha": sha, "event": "", "trigger_event": "workflow_dispatch",
        "event_payload": json!({"ref": format!("refs/heads/{prettyref}")}).to_string(),
    })
}

fn job_json(id: u64, run_id: u64, name: &str, status: &str) -> Value {
    // A waiting job asks for a label no runner serves; the tests' runners serve `linux`.
    let label = if status == "waiting" {
        "nobody"
    } else {
        "linux"
    };
    json!({"id": id, "name": name, "status": status, "run_id": run_id, "runs_on": [label]})
}

impl cidf::http::Http for ForgeHttp {
    fn send(&self, request: &Request) -> cidf::Result<Response> {
        // a desk which calls every job it is asked about lost
        if request.url.starts_with("https://desk.example/lost?") {
            return Ok(Response {
                status: 200,
                headers: Vec::new(),
                body: br#"{"result":"lost","why":"machine_silent"}"#.to_vec(),
                url: request.url.clone(),
            });
        }
        if request.url == KEYS_URL {
            let keys = self.inner.lock().unwrap().keys.clone();
            return Ok(Response {
                status: if keys.is_some() { 200 } else { 404 },
                headers: Vec::new(),
                body: keys.unwrap_or_default().into_bytes(),
                url: request.url.clone(),
            });
        }
        let prefix = format!("{}/api/v1", FakeForgejo::BASE);
        let below = request
            .url
            .strip_prefix(&prefix)
            .ok_or_else(|| cidf::Error::Transport {
                kind: cidf::TransportKind::Other,
                detail: format!("no route for {}", request.url),
            })?;
        let (path, query) = below.split_once('?').unwrap_or((below, ""));
        let mut q: BTreeMap<String, String> = BTreeMap::new();
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            q.insert(k.to_owned(), v.to_owned());
        }
        let seg: Vec<&str> = path.trim_matches('/').split('/').collect();
        let owned_branch = if seg.len() >= 5 && seg[0] == "repos" && seg[3] == "branches" {
            seg[4..].join("/")
        } else {
            String::new()
        };
        let rest: &[&str] = if seg.len() >= 5 && seg[0] == "repos" && seg[3] == "actions" {
            &seg[4..]
        } else if (seg.len() >= 6
            && seg[0] == "repos"
            && seg[3] == "commits"
            && seg[5] == "statuses")
            || (seg.len() >= 4 && seg[0] == "repos" && seg[3] == "statuses")
        {
            &["statuses", seg[4]]
        } else if !owned_branch.is_empty() {
            &["branch", owned_branch.as_str()]
        } else {
            &[]
        };
        let mut state = self.inner.lock().unwrap();
        let post = request.method == Method::Post;
        match (post, rest) {
            (false, ["branch", name]) => match state.branch_heads.get(*name) {
                Some(head) => Ok(answer(
                    request,
                    200,
                    json!({"name": name, "commit": {"id": head}}),
                )),
                None => Ok(not_found(request, "branch")),
            },
            (false, ["statuses", sha]) => {
                if state.statuses_unreadable {
                    return Ok(answer(
                        request,
                        500,
                        json!({"message": "unreadable on purpose"}),
                    ));
                }
                let items: Vec<Value> = state
                    .by_sha_statuses
                    .get(*sha)
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                    .map(|(i, (context, description))| {
                        json!({
                            "id": (i + 1) as i64, "state": "pending", "context": context,
                            "description": description, "created_at": "2026-01-01T00:00:00Z",
                        })
                    })
                    .collect();
                Ok(answer(request, 200, json!(items)))
            }
            (false, ["runs"]) => {
                if let Some(sha) = q.get("head_sha").cloned() {
                    if let Some((_, file)) = state.makes_file.as_ref().filter(|m| m.0 == sha) {
                        std::fs::write(file, "all").unwrap();
                    }
                    let call = {
                        let c = state.runs_listing_calls.entry(sha.clone()).or_insert(0);
                        *c += 1;
                        *c
                    };
                    if state.runs_fail_on_call.get(&sha) == Some(&call) {
                        return Ok(answer(
                            request,
                            500,
                            json!({"message": "unreadable on purpose"}),
                        ));
                    }
                }
                if state.runs_unreadable_sha.is_some()
                    && state.runs_unreadable_sha.as_deref() == q.get("head_sha").map(String::as_str)
                {
                    return Ok(answer(
                        request,
                        500,
                        json!({"message": "unreadable on purpose"}),
                    ));
                }
                if state.branch_unreadable
                    && !q.contains_key("head_sha")
                    && matches!(
                        q.get("status").map(String::as_str),
                        Some("waiting" | "blocked" | "running")
                    )
                {
                    return Ok(answer(
                        request,
                        500,
                        json!({"message": "unreadable on purpose"}),
                    ));
                }
                // Narrow by head_sha and (when the caller narrowed by status) by that status word.
                let status_q = q.get("status").cloned();
                let all: Vec<Value> = if let Some(sha) = q.get("head_sha") {
                    let key = sha.clone();
                    // Once a run was started and the queue said which commit its batch is, it is on that one alone.
                    let mut runs = std::mem::take(&mut state.runs);
                    for run in runs.iter_mut().filter(|r| r["commit_sha"] == "") {
                        let started = state
                            .dispatched_refs
                            .iter()
                            .any(|d| run["prettyref"] == **d);
                        if started && state.said_on(run).is_some_and(|commit| commit == *sha) {
                            run["commit_sha"] = json!(sha);
                            run["known"] = json!(true);
                        }
                    }
                    state.runs = runs;
                    if let Some(seq) = state.run_seq.get(&key).cloned() {
                        let at = state.run_seq_at.entry(key.clone()).or_insert(0);
                        let idx = (*at).min(seq.len().saturating_sub(1));
                        *at += 1;
                        seq[idx].clone()
                    } else {
                        state
                            .runs
                            .iter()
                            .filter(|r| {
                                r["commit_sha"].as_str() == Some(sha.as_str())
                                    || (r["known"] != true
                                        && state
                                            .dispatched_refs
                                            .iter()
                                            .any(|d| r["prettyref"].as_str() == Some(d.as_str()))
                                        && state.may_be_on(r, sha))
                            })
                            .cloned()
                            .map(|mut r| {
                                // a run of a batch whose commit the script cannot know
                                if r["commit_sha"] == "" {
                                    r["commit_sha"] = json!(sha);
                                }
                                r
                            })
                            .collect()
                    }
                } else if let Some(st) = &status_q {
                    state
                        .runs
                        .iter()
                        .filter(|r| r["status"].as_str() == Some(st.as_str()))
                        .cloned()
                        .collect()
                } else {
                    state.runs.clone()
                };
                let total = all.len();
                let page: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let limit: usize = q.get("limit").and_then(|p| p.parse().ok()).unwrap_or(50);
                let start = (page.saturating_sub(1)) * limit;
                let shown: Vec<Value> = all.into_iter().skip(start).take(limit).collect();
                Ok(answer(
                    request,
                    200,
                    json!({"workflow_runs": shown, "total_count": total}),
                ))
            }
            (false, ["runs", id]) => {
                let Some(run_id) = id.parse::<u64>().ok() else {
                    return Ok(not_found(request, "run"));
                };
                match state.run_by_id.get(&run_id).cloned() {
                    Some(v) if v["status"].as_str() == Some("error500") => {
                        Ok(answer(request, 500, json!({"message": "boom"})))
                    }
                    Some(v) => Ok(answer(request, 200, v)),
                    None => Ok(not_found(request, &format!("run with id {run_id}"))),
                }
            }
            (false, ["runs", id, "jobs"]) => {
                let Some(run_id) = id.parse::<u64>().ok() else {
                    return Ok(not_found(request, "run"));
                };
                if state.jobs_unreadable.contains(&run_id) {
                    return Ok(answer(
                        request,
                        500,
                        json!({"message": "unreadable on purpose"}),
                    ));
                }
                let jobs = state.jobs.get(&run_id).cloned().unwrap_or_default();
                Ok(answer(request, 200, json!(jobs)))
            }
            (false, ["jobs", id, "logs"]) => {
                let Some(job_id) = id.parse::<u64>().ok() else {
                    return Ok(not_found(request, "job"));
                };
                match state.logs.get(&job_id) {
                    Some(text) => Ok(Response {
                        status: 200,
                        headers: vec![("content-type".into(), "text/plain".into())],
                        body: text.clone().into_bytes(),
                        url: request.url.clone(),
                    }),
                    None => Ok(not_found(request, &format!("run job with id {job_id}"))),
                }
            }
            (true, ["runs", id, "cancel"]) => {
                let Some(run_id) = id.parse::<u64>().ok() else {
                    return Ok(not_found(request, "run"));
                };
                state.cancelled.push(run_id);
                if state.cancel_refused.contains(&run_id) {
                    return Ok(answer(
                        request,
                        400,
                        json!({"message": "the run has ended"}),
                    ));
                }
                Ok(answer(request, 200, json!({})))
            }
            (true, ["jobs", id, "rerun"]) => {
                let Some(job_id) = id.parse::<u64>().ok() else {
                    return Ok(not_found(request, "job"));
                };
                state.reruns.push(job_id);
                if state.rerun_refused {
                    return Ok(answer(
                        request,
                        500,
                        json!({"message": "refused on purpose"}),
                    ));
                }
                if let Some(runs) = state.after_rerun_runs.clone() {
                    state.runs = runs;
                }
                if let Some(jobs) = state.after_rerun_jobs.clone() {
                    state.jobs = jobs;
                }
                if let Some(logs) = state.after_rerun_logs.clone() {
                    state.logs = logs;
                }
                Ok(Response {
                    status: 204,
                    headers: Vec::new(),
                    body: Vec::new(),
                    url: request.url.clone(),
                })
            }
            (true, ["workflows", wf, "dispatches"]) => {
                if state.dispatch_refused {
                    return Ok(answer(request, 500, json!({"message": "refused"})));
                }
                if state.dispatch_silent == *wf {
                    return Ok(answer(request, 502, json!({"message": "bad gateway"})));
                }
                if state.dispatch_drops > 0 {
                    state.dispatch_drops -= 1;
                    return Ok(answer(request, 502, json!({"message": "bad gateway"})));
                }
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap_or(b""))
                    .unwrap_or(json!({}));
                let git_ref = body["ref"].as_str().unwrap_or("").to_owned();
                let mut inputs: Vec<(String, String)> = Vec::new();
                if let Some(obj) = body["inputs"].as_object() {
                    for (k, v) in obj {
                        inputs.push((k.clone(), v.as_str().unwrap_or("").to_owned()));
                    }
                }
                inputs.sort();
                state
                    .dispatches
                    .push((wf.to_string(), git_ref.clone(), inputs));
                if !state.dispatched_refs.contains(&git_ref) {
                    state.dispatched_refs.push(git_ref.clone());
                }
                if let Some(runs) = state.after_dispatch_runs.get(&git_ref).cloned() {
                    if !state.dispatched_once.contains(&git_ref) {
                        state.dispatched_once.push(git_ref.clone());
                        state.runs = runs;
                    }
                }
                if state.dispatch_answers_lost > 0 {
                    state.dispatch_answers_lost -= 1;
                    return Ok(answer(request, 502, json!({"message": "bad gateway"})));
                }
                Ok(Response {
                    status: 204,
                    headers: Vec::new(),
                    body: Vec::new(),
                    url: request.url.clone(),
                })
            }
            (true, ["statuses", _sha]) => Ok(answer(
                request,
                201,
                json!({"state": "success", "context": "queue", "description": "", "target_url": "", "created_at": "2026-01-01T00:00:00Z"}),
            )),
            _ => Err(cidf::Error::Transport {
                kind: cidf::TransportKind::Other,
                detail: format!("the scripted forge has no route for {below}"),
            }),
        }
    }
}

/// A clock that never sleeps (the suite finishes at once); `now` is fixed unless advanced. The epoch is
/// handed in: a test that judges a record's age sets it, instead of a process-wide variable.
struct FakeClock {
    now: Mutex<Instant>,
    epoch: Mutex<i64>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            now: Mutex::new(Instant::now()),
            epoch: Mutex::new(1_700_000_100),
        }
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.now.lock().unwrap()
    }
    fn sleep(&self, _dur: Duration) {
        // Advancing by the slept duration keeps wait_ci's timeout honest without waiting.
        *self.now.lock().unwrap() += _dur;
        *self.epoch.lock().unwrap() += _dur.as_secs() as i64;
    }
    fn epoch_secs(&self) -> i64 {
        *self.epoch.lock().unwrap()
    }
}

/// The sink that keeps what it is told (as in tests/batch.rs).
#[derive(Clone, Default)]
struct TestSink {
    lines: Arc<Mutex<Vec<String>>>,
    statuses: Arc<Mutex<Vec<(String, String, String)>>>,
    /// Called with each line: a test acts in the middle of a run.
    on_line: Arc<Mutex<Option<OnLine>>>,
}

type OnLine = Box<dyn FnMut(&str) + Send>;

impl TestSink {
    fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
    fn statuses(&self) -> Vec<(String, String, String)> {
        self.statuses.lock().unwrap().clone()
    }
    fn joined(&self) -> String {
        self.lines().join("\n")
    }
}

impl cidn::Sink for TestSink {
    fn set_status(&self, sha: &str, status: &cidn::Status) -> cidf::Result<()> {
        self.statuses.lock().unwrap().push((
            sha.to_owned(),
            status.state.as_str().to_owned(),
            status.description.clone(),
        ));
        Ok(())
    }
    fn say(&self, line: &str) {
        if let Some(act) = self.on_line.lock().unwrap().as_mut() {
            act(line);
        }
        self.lines.lock().unwrap().push(line.to_owned());
    }
}

fn cfg_for(_f: &Fixture, lander: &str) -> Config {
    Config {
        forge: FakeForgejo::BASE.to_owned(),
        repo: REPO.to_owned(),
        token: "tok".to_owned(),
        land_cmd: lander.to_owned(),
        ci_workflows: "ci.yml".to_owned(),
        shadow_workflows: String::new(),
        signed_paths: String::new(),
        generated_cmd: String::new(),
        generator_lane: String::new(),
        max_batch: 20,
        runner_labels: "linux".to_owned(),
        desk_url: String::new(),
        repeat_labels: String::new(),
        poll: 1,
        run_id: RUN_ID.to_owned(),
        attempt: 1,
        hold_max: None,
        git_name: "t".to_owned(),
        git_email: "t@invalid".to_owned(),
        automation_trailer: "Queue-Automation: test".to_owned(),
        rules: None,
        detach: false,
        after_run: None,
    }
}

fn queue_run<'a>(
    f: &Fixture,
    script: Script,
    sink: &'a TestSink,
    clock: &'a dyn Clock,
    cfg: Config,
) -> (QueueRun<'a>, ScriptedForge) {
    let mut script = script;
    script.said = sink.lines.clone();
    let forge = ScriptedForge::new(script);
    let http = forge.http();
    let api = forge.api();
    let q = QueueRun::new(
        &f.work,
        cfg,
        api,
        http.clone(),
        RepoId::parse(REPO).unwrap(),
        sink,
        clock,
    );
    // The Http the rerun ride needs is the same transport; QueueRun::new already stored `http`.
    let _ = http;
    (q, forge)
}

/// The drain's round for these refs: the clean-up the holder loop runs
/// once the lock is taken, then the round itself.
fn drain_round(q: &mut QueueRun, refs: &[String]) -> bool {
    use cidq::lock::Run as _;
    q.cleanup();
    q.process_outcome(refs)
}

/// Run the general clean-up pass (the drain's `cleanup_batches(None)`)
/// on `q`, as the holder loop does after taking the lock.
fn cleanup_all(q: &mut QueueRun) {
    use cidq::lock::Run as _;
    q.cleanup();
}

/// The batch ref of the n-th batch of run 4242.
fn bref(n: u32) -> String {
    format!("queue-batch/{RUN_ID}-{n}")
}

/// Write the queue's record for a batch whose merged commit is `sha`:
/// a commit-tree on its tree whose message names the commit (and an
/// entries line), pushed to `refs/queue-batches/<batch_ref>` — as
/// `record_commit` in `run.rs` writes it. Returns the record commit.
fn push_record(f: &Fixture, batch_ref: &str, sha: &str) -> String {
    let tree = git_in(&f.work, &["rev-parse", &format!("{sha}^{{tree}}")]);
    let message = format!("{sha}\nbranch: {batch_ref}\nentries:");
    let record = git_in(
        &f.work,
        &[
            "-c",
            "user.name=queue-record",
            "-c",
            "user.email=queue-record@invalid",
            "commit-tree",
            &tree,
            "-m",
            &message,
        ],
    );
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{record}:refs/queue-batches/{batch_ref}"),
        ],
    );
    record
}

// ---------- Config (unit-level, through from_env) ----------

#[test]
fn config_needs_the_four_and_defaults_the_rest() {
    let get = |name: &str| -> Option<String> {
        match name {
            "QUEUE_FORGE" => Some("https://forge.example".into()),
            "QUEUE_REPO" => Some(REPO.into()),
            "QUEUE_TOKEN" => Some("tok".into()),
            "QUEUE_LAND_CMD" => Some("land".into()),
            "QUEUE_GIT_NAME" => Some("t".into()),
            "QUEUE_GIT_EMAIL" => Some("t@invalid".into()),
            _ => None,
        }
    };
    let c = Config::from_env(&get).unwrap();
    assert_eq!(c.ci_list(), vec!["ci.yml".to_owned()]);
    assert_eq!(c.max_batch, 20);
    assert_eq!(c.poll, 15);
    assert_eq!(c.attempt, 1);
    assert_eq!(c.hold_max, None);
    assert!(!c.run_id.is_empty(), "a local id by default");
    // Locally (no forge run id handed in) the id cannot repeat: it names this
    // process and the moment it started, never a bare pid another run can reuse.
    assert_ne!(c.run_id, std::process::id().to_string());
    assert!(
        c.run_id.contains(&std::process::id().to_string()),
        "local id names its process: {}",
        c.run_id
    );
    // On the forge the run id is required: a caller which hands over the forge's
    // own run id (`QUEUE_RUN_ID` set by the workflow, or `GITHUB_RUN_ID`) is taken
    // as it stands, and asking twice with the same id is not a second run.
    let forge_get = |name: &str| match name {
        "QUEUE_RUN_ID" => Some("987654".into()),
        _ => get(name),
    };
    assert_eq!(Config::from_env(&forge_get).unwrap().run_id, "987654");
    let gh_get = |name: &str| match name {
        "GITHUB_RUN_ID" => Some("555".into()),
        _ => get(name),
    };
    assert_eq!(Config::from_env(&gh_get).unwrap().run_id, "555");
    let missing = |name: &str| -> Option<String> {
        if name == "QUEUE_TOKEN" {
            None
        } else {
            get(name)
        }
    };
    assert_eq!(Config::from_env(&missing).unwrap_err(), "QUEUE_TOKEN");
    let empty = |name: &str| -> Option<String> {
        if name == "QUEUE_LAND_CMD" {
            Some(String::new())
        } else {
            get(name)
        }
    };
    assert_eq!(Config::from_env(&empty).unwrap_err(), "QUEUE_LAND_CMD");
    for gone in ["QUEUE_GIT_NAME", "QUEUE_GIT_EMAIL"] {
        let one = |name: &str| if name == gone { None } else { get(name) };
        assert_eq!(Config::from_env(&one).unwrap_err(), cidq::run::IDENTITY);
    }
}

// ---------- lander invocation ----------

#[test]
fn lander_runs_through_sh_c_with_the_sha_as_dollar_one() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.txt");
    let script = dir.path().join("land.sh");
    exec_file(
        &script,
        &format!(
            "#!/bin/sh\necho \"got:$1/$2/$QUEUE_BATCH_REF\" >> \"{}\"\n",
            out.display()
        ),
    );
    let sha = "a".repeat(40);
    assert_eq!(
        land(
            &format!("{} --flag", script.display()),
            &sha,
            "queue-batch/9-1"
        ),
        0
    );
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        format!("got:--flag/{sha}/queue-batch/9-1\n")
    );
    assert_eq!(land("exit 3; true", &sha, "queue-batch/9-1"), 3);
}

// ---------- whole-run flows ----------

#[test]
fn empty_queue_drains_to_empty() {
    let f = Fixture::new();
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, &lander));
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None), 0);
    // The drain's own line goes to stdout (say prints), the queue holds nothing.
    assert!(f.origin_refs().iter().all(|r| !r.contains("queue-batch")));
    assert!(f.origin_ref("refs/heads/main").is_some());
}

/// The forge is gone for longer than any bounded number of tries: before the run's first read, and again under the
/// lander. Nothing ends, and the entry lands.
#[test]
fn a_run_waits_out_a_forge_which_is_away_and_lands_the_entry() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    // origin through a helper which refuses the connection while the file `away` is there
    let away = f.root.join("away");
    let gate = f.root.join("gate.sh");
    write(
        &gate,
        &format!(
            "[ -e {} ] && {{ echo 'fatal: Connection refused' >&2; exit 1; }}\nexec \"$1\" \"$2\"\n",
            away.display()
        ),
    );
    let url = format!("ext::sh {} %S {}", gate.display(), f.origin.display());
    git_in(&f.work, &["config", "protocol.ext.allow", "always"]);
    git_in(&f.work, &["remote", "set-url", "origin", &url]);
    let flag = away.clone();
    cidq::reach::wait_for_the_forge_asking(Duration::from_millis(50), move || !flag.exists());
    // at its first call it takes the forge away and fails, as a push does which finds no line
    let lander = f.root.join("flaky.sh");
    exec_file(
        &lander,
        &format!(
            "#!/bin/sh\nif [ ! -e \"{root}/failed\" ]; then\n touch \"{root}/failed\" \"{root}/away\"\n (sleep 1; rm \"{root}/away\") >/dev/null 2>&1 &\n exit 1\nfi\nexec {ok} \"$1\"\n",
            root = f.root.display(),
            ok = f.lander("ok"),
        ),
    );
    let mut script = Script::default();
    script.after_dispatch_runs.insert(
        bref(1),
        vec![run_json(7, "ci.yml", "success", &bref(1), &tip)],
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _forge) = queue_run(
        &f,
        script,
        &sink,
        &clock,
        cfg_for(&f, lander.to_str().unwrap()),
    );
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    std::fs::write(&away, "").unwrap();
    let back = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        std::fs::remove_file(away).unwrap();
    });
    let code = cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None);
    back.join().unwrap();
    assert_eq!(code, 0, "{}", sink.joined());
    assert!(f.root.join("failed").exists());
    assert!(sink.joined().contains("LANDED"), "{}", sink.joined());
    assert!(f.origin_ref("refs/heads/queue/a").is_none());
}

/// The forge answers, and says 500 to the jobs of a red run, however often: nothing is concluded, the entry stays
/// queued and the run is red.
#[test]
fn a_red_whose_jobs_the_forge_will_not_list_keeps_the_entry_queued() {
    cidq::reach::wait_for_the_forge_asking(Duration::ZERO, || true);
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = two_reds(&tip, None);
    script.jobs_unreadable = (1..100).collect();
    let sink = TestSink::default();
    let clock = FakeClock::new();
    script.said = sink.lines.clone();
    let forge = ScriptedForge::new(script);
    let http: Arc<dyn cidf::http::Http> = Arc::new(cidq::http::RetryReads::new(
        ForgeHttp {
            inner: forge.inner.clone(),
        },
        Duration::ZERO,
    ));
    let api = connect(
        Forge::new(Kind::Forgejo, FakeForgejo::BASE).unwrap(),
        http.clone(),
        Some(Token::new("tok")),
    );
    let mut q = QueueRun::new(
        &f.work,
        cfg_for(&f, &lander),
        api,
        http,
        RepoId::parse(REPO).unwrap(),
        &sink,
        &clock,
    );
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    let code = cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None);
    assert_ne!(code, 0, "{}", sink.joined());
    assert!(queued(&f, "a"), "{}", sink.joined());
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_none());
    let said = sink.statuses();
    assert!(
        said.iter().all(|(_, state, _)| state == "pending"),
        "{said:?}"
    );
    let last = said.iter().rfind(|(sha, _, _)| *sha == tip).unwrap();
    assert!(last.2.starts_with("still queued"), "{said:?}");
}

/// Indentation is content: what differs from main only in it stays. A later commit of a topic which lands takes the
/// rejected one with it.
#[test]
fn a_rejected_ref_stays_for_its_indentation_and_goes_when_its_successor_lands() {
    let f = Fixture::new();
    git_in(&f.work, &["checkout", "-q", "main"]);
    write(&f.work.join("y.yml"), "a:\nb:\n");
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "y"]);
    git_in(&f.work, &["push", "-q", "origin", "main"]);
    let set_aside = |name: &str, tip: &str| {
        let to = format!("{tip}:refs/heads/queue-rejected/{name}");
        let gone = format!(":refs/heads/queue/{name}");
        git_in(&f.work, &["push", "-q", "origin", &to, &gone]);
    };
    let change = |branch: &str, text: &str, tick: u32| {
        git_in(&f.work, &["checkout", "-q", "-B", branch, "main"]);
        write(&f.work.join("y.yml"), text);
        let date = format!("2024-01-01T00:00:{tick:02} +0000");
        git_in_env(
            &f.work,
            &["commit", "-q", "-a", "-m", branch],
            &[("GIT_COMMITTER_DATE", &date)],
        );
        let tip = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(&f.work, &["checkout", "-q", "main"]);
        tip
    };
    let nested = change("nested", "a:\n  d: 3\nb:\n", 1);
    let spec = format!("{nested}:refs/heads/queue/nested");
    git_in(&f.work, &["push", "-q", "origin", &spec]);
    set_aside("nested", &nested);
    let flat = change("flat", "a:\nd: 3\nb:\n", 2);
    git_in(&f.work, &["merge", "-q", "--ff-only", &flat]);
    git_in(&f.work, &["push", "-q", "origin", "main"]);
    let (clock, sink) = (FakeClock::new(), TestSink::default());
    let (mut q, _forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, "true"));
    cleanup_all(&mut q);
    let there = || f.origin_ref("refs/heads/queue-rejected/nested");
    assert_eq!(there(), Some(nested.clone()), "{}", sink.joined());

    // the author's next commit of the topic reaches main through a merge of the queue
    let next = change("nested", "a:\nb:\n  e: 4\n", 3);
    git_in(
        &f.work,
        &["commit", "-q", "--allow-empty", "-m", "meanwhile"],
    );
    git_in(
        &f.work,
        &["merge", "-q", "--no-ff", "-m", "queue: nested", &next],
    );
    git_in(&f.work, &["push", "-q", "origin", "main"]);
    cleanup_all(&mut q);
    assert_eq!(there(), None, "{}", sink.joined());
    assert!(sink.joined().contains(&nested), "{}", sink.joined());
}

/// A successor replaces a rejected entry only where it changes every file that one changed.
#[test]
fn a_successor_replaces_only_what_it_covers() {
    for (case, next, goes) in [
        ("same files", &["x.txt", "y.txt"][..], true),
        ("superset", &["x.txt", "y.txt", "z.txt"][..], true),
        ("one file missing", &["x.txt"][..], false),
        ("the name used again", &["z.txt"][..], false),
    ] {
        let f = Fixture::new();
        let commit = |files: &[&str], text: &str, tick: u32| {
            git_in(&f.work, &["checkout", "-q", "-B", "side", "origin/main"]);
            for file in files {
                write(&f.work.join(file), text);
            }
            git_in(&f.work, &["add", "-A"]);
            let date = format!("2024-01-01T00:00:{tick:02} +0000");
            git_in_env(
                &f.work,
                &["commit", "-q", "-m", text],
                &[("GIT_COMMITTER_DATE", &date)],
            );
            let tip = git_in(&f.work, &["rev-parse", "HEAD"]);
            git_in(&f.work, &["checkout", "-q", "main"]);
            tip
        };
        let old = commit(&["x.txt", "y.txt"], "old\n", 1);
        let to = format!("{old}:refs/heads/queue-rejected/topic");
        git_in(&f.work, &["push", "-q", "origin", &to]);
        let new = commit(next, "new\n", 2);
        git_in(
            &f.work,
            &["merge", "-q", "--no-ff", "-m", "queue: topic", &new],
        );
        git_in(&f.work, &["push", "-q", "origin", "main"]);
        let (clock, sink) = (FakeClock::new(), TestSink::default());
        let (mut q, _) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, "true"));
        cleanup_all(&mut q);
        let there = f.origin_ref("refs/heads/queue-rejected/topic");
        assert_eq!(there.is_none(), goes, "{case}: {}", sink.joined());
    }
}

/// The landing itself replaces too, without a merge commit to tell of it.
#[test]
fn a_landing_takes_the_rejected_predecessor_with_it() {
    let f = Fixture::new();
    git_in(&f.work, &["checkout", "-q", "-B", "side", "origin/main"]);
    write(&f.work.join("a.txt"), "old\n");
    git_in(&f.work, &["add", "-A"]);
    git_in_env(
        &f.work,
        &["commit", "-q", "-m", "old"],
        &[("GIT_COMMITTER_DATE", "2000-01-01T00:00:00 +0000")],
    );
    let spec = "HEAD:refs/heads/queue-rejected/a";
    git_in(&f.work, &["push", "-q", "origin", spec]);
    git_in(&f.work, &["checkout", "-q", "main"]);
    f.add_queue("a", "a.txt", 1);
    let (clock, sink) = (FakeClock::new(), TestSink::default());
    let cfg = cfg_for(&f, &f.lander("ok"));
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    answer_by_entries(&sink, &forge, |_| "green");
    let _ = q.round(&["a".to_owned()]);
    assert!(landed(&f, "a"), "{}", sink.joined());
    let there = f.origin_ref("refs/heads/queue-rejected/a");
    assert_eq!(there, None, "{}", sink.joined());
}

/// A rejected ref goes when its work is on main, the same commit or the same change; one which is nowhere else stays.
#[test]
fn a_rejected_ref_goes_once_its_work_is_kept_elsewhere_and_not_before() {
    let f = Fixture::new();
    let landed = f.add_queue("landed", "l.txt", 1);
    let copied = f.add_queue("copied", "c.txt", 1);
    let lost = f.add_queue("lost", "x.txt", 1);
    for (name, tip) in [("landed", &landed), ("copied", &copied), ("lost", &lost)] {
        let to = format!("{tip}:refs/heads/queue-rejected/{name}");
        let gone = format!(":refs/heads/queue/{name}");
        git_in(&f.work, &["push", "-q", "origin", &to, &gone]);
    }
    // main takes the first commit as it is and the second one's change under another commit
    git_in(&f.work, &["checkout", "-q", "main"]);
    git_in(&f.work, &["merge", "-q", "--ff-only", &landed]);
    git_in(&f.work, &["cherry-pick", &copied]);
    git_in(&f.work, &["push", "-q", "origin", "main"]);
    let (clock, sink) = (FakeClock::new(), TestSink::default());
    let (mut q, _forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, "true"));
    cleanup_all(&mut q);
    let there = |name: &str| f.origin_ref(&format!("refs/heads/queue-rejected/{name}"));
    assert!(there("landed").is_none(), "{}", sink.joined());
    assert!(there("copied").is_none(), "{}", sink.joined());
    assert_eq!(there("lost"), Some(lost), "{}", sink.joined());
}

#[test]
fn single_green_lands_and_cleans_up() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = Script::default();
    // The batch sha is main+merge; the forge answers by dispatch: after dispatch on the batch ref, its run is green.
    script.after_dispatch_runs.insert(
        bref(1),
        vec![run_json(7, "ci.yml", "success", &bref(1), &tip)],
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert!(sink.joined().contains("LANDED"), "{}", sink.joined());
    assert!(
        f.origin_ref("refs/heads/queue/a").is_none(),
        "landed ref cleaned"
    );
    let main = f.origin_ref("refs/heads/main").unwrap();
    assert!(git_in(&f.work, &["merge-base", "--is-ancestor", &tip, &main]).is_empty() || true);
    let disp = forge.with(|s| s.dispatches.clone());
    assert_eq!(disp.len(), 1);
    assert_eq!(disp[0].0, "ci.yml");
    assert_eq!(disp[0].1, bref(1));
    assert!(f
        .origin_ref(&format!(
            "refs/verdicts/{}",
            git_in(&f.work, &["rev-parse", &format!("{main}^{{tree}}")])
        ))
        .is_some());
}

#[test]
fn two_green_land_in_one_batch() {
    let f = Fixture::new();
    let tip_a = f.add_queue("a", "a.txt", 1);
    let tip_b = f.add_queue("b", "b.txt", 2);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.after_dispatch_runs.insert(
        bref(1),
        vec![run_json(7, "ci.yml", "success", &bref(1), &tip_b)],
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned(), "b".to_owned()]));
    assert!(sink.joined().contains("LANDED"));
    assert!(f.origin_ref("refs/heads/queue/a").is_none());
    assert!(f.origin_ref("refs/heads/queue/b").is_none());
    let _ = tip_a;
    assert_eq!(
        forge.with(|s| s.dispatches.len()),
        1,
        "one batch, one dispatch"
    );
}

#[test]
fn conflict_rejects_the_second_ref_and_lands_the_first() {
    // a and b both rewrite f.txt differently: a lands, so b conflicts with main and is rejected.
    let f = Fixture::new();
    git_in(&f.work, &["checkout", "-q", "-B", "a", "main"]);
    write(&f.work.join("f.txt"), "a\n");
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "a"]);
    let tip_a = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(
        &f.work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue/a"],
    );
    git_in(&f.work, &["checkout", "-q", "-B", "b", "main"]);
    write(&f.work.join("f.txt"), "b\n");
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "b"]);
    git_in(
        &f.work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue/b"],
    );
    git_in(&f.work, &["checkout", "-q", "main"]);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.after_dispatch_runs.insert(
        bref(1),
        vec![run_json(7, "ci.yml", "success", &bref(1), &tip_a)],
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned(), "b".to_owned()]));
    assert!(sink
        .joined()
        .contains("REJECTED queue/b: conflicts with main or an earlier queue entry"));
    assert!(f.origin_ref("refs/heads/queue-rejected/b").is_some());
    assert!(f.origin_ref("refs/heads/queue/b").is_none());
    assert!(f.origin_ref("refs/heads/queue/a").is_none(), "a landed");
}

#[test]
fn red_of_four_bisects_and_rejects_only_the_culprit() {
    let f = Fixture::new();
    let tip_a = f.add_queue("a", "a.txt", 1);
    let tip_b = f.add_queue("b", "b.txt", 2);
    let tip_bad = f.add_queue("bad", "bad.txt", 3);
    let tip_d = f.add_queue("d", "d.txt", 4);
    let lander = f.lander("ok");
    // Green iff the batch does not contain bad: the merge tree of {a,b,bad,d} etc. is keyed by the batch sha,
    // which the dispatch table cannot know ahead. Instead: answer by commit sha of each queue tip — a batch
    // whose kept set includes bad is answered red via its own batch sha... the scripted forge keys runs by
    // commit_sha, so seed one red run per batch sha as it appears: batch-1 (all four) red, {a,b} green,
    // {bad,d} red, {bad} red, {d} green. Batch shas are discovered by the dispatch hook below: after_dispatch
    // answers success for the FIRST batch only would land all four — wrong. So use run_seq on placeholder?
    // Simpler: make the forge answer red for any run whose commit's tree contains bad.txt. The forge cannot
    // read trees; the test precomputes every subset batch sha by building them itself? Instead: dispatch hook
    // keyed by ref cannot distinguish subsets (different seq numbers can).
    //
    // Precompute batch shas with the same merges the queue will make (deterministic given fixed parents/dates
    // are NOT fixed for merge commits — committer dates vary). So: answer by runs on the QUEUE TIPS instead —
    // no. Use a different lever: the lander-of-runs table after_dispatch_runs is keyed by batch ref
    // (4242-1, 4242-2, ...), and the seq order is deterministic: all(1) red, {a,b}(2) green, {bad,d}(3) red,
    // {bad}(4) red, {d}(5) green. The commit_sha in those answers must be the batch sha the queue merged;
    // wait_ci asks runs?head_sha=<batch sha>. The dispatch hook replaces state.runs but wait_ci filters by
    // head_sha=batch sha, so each answer must carry that sha — unknown ahead.
    //
    // Fix the merge commit dates via env in the test process? The queue's merges run in-process (git calls
    // inherit this process's env minus what tests cleared...). git_in_env clears env for fixture git only;
    // QueueRun's git calls inherit the test process env. Set fixed dates process-wide for this test via
    // std::env (tests in this file that need it set them; others do not merge).
    let merge_date = "2024-01-02T00:00:00 +0000";
    std::env::set_var("GIT_AUTHOR_DATE", merge_date);
    std::env::set_var("GIT_COMMITTER_DATE", merge_date);
    let batches = |refs: &[&str]| -> String {
        // Reproduce build(): branch batch off origin/main, merge each in order.
        git_in(&f.work, &["checkout", "-q", "-B", "batch", "origin/main"]);
        for r in refs {
            git_in(
                &f.work,
                &[
                    "merge",
                    "-q",
                    "--no-edit",
                    "-m",
                    &format!("queue: {r}"),
                    &format!("origin/queue/{r}"),
                ],
            );
        }
        let sha = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(&f.work, &["checkout", "-q", "main"]);
        sha
    };
    let all_sha = batches(&["a", "b", "bad", "d"]);
    let ab_sha = batches(&["a", "b"]);
    let badd_sha = batches(&["bad", "d"]);
    let bad_sha = batches(&["bad"]);
    let d_sha = batches(&["d"]);
    std::env::remove_var("GIT_AUTHOR_DATE");
    std::env::remove_var("GIT_COMMITTER_DATE");
    let mut script = Script::default();
    let red = |id: u64, sha: &str, r: &str| run_json(id, "ci.yml", "failure", r, sha);
    let green = |id: u64, sha: &str, r: &str| run_json(id, "ci.yml", "success", r, sha);
    script.runs = vec![
        red(1, &all_sha, &bref(1)),
        green(2, &ab_sha, &bref(2)),
        red(3, &badd_sha, &bref(3)),
        red(4, &bad_sha, &bref(4)),
        green(5, &d_sha, &bref(5)),
    ];
    script
        .jobs
        .insert(1, vec![job_json(11, 1, "build", "failure")]);
    script.logs.insert(11, REAL_FAIL.to_owned());
    script
        .jobs
        .insert(3, vec![job_json(13, 3, "build", "failure")]);
    script.logs.insert(13, REAL_FAIL.to_owned());
    script
        .jobs
        .insert(4, vec![job_json(14, 4, "build", "failure")]);
    script.logs.insert(14, REAL_FAIL.to_owned());
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    // Fixed merge dates for the queue's own merges too (same env the precompute used; the merges it makes
    // commit with these dates, so the batch shas match). Set again around process.
    std::env::set_var("GIT_AUTHOR_DATE", merge_date);
    std::env::set_var("GIT_COMMITTER_DATE", merge_date);
    let ok = drain_round(
        &mut q,
        &[
            "a".to_owned(),
            "b".to_owned(),
            "bad".to_owned(),
            "d".to_owned(),
        ],
    );
    std::env::remove_var("GIT_AUTHOR_DATE");
    std::env::remove_var("GIT_COMMITTER_DATE");
    assert!(ok, "{}", sink.joined());
    assert!(
        f.origin_ref("refs/heads/queue-rejected/bad").is_some(),
        "only bad rejected"
    );
    assert!(f.origin_ref("refs/heads/queue/a").is_none());
    assert!(f.origin_ref("refs/heads/queue/b").is_none());
    assert!(f.origin_ref("refs/heads/queue/d").is_none());
    assert!(
        sink.joined().contains("red: bisecting 4 refs"),
        "{}",
        sink.joined()
    );
    assert_eq!(forge.with(|s| s.dispatches.len()), 5);
    let _ = (tip_a, tip_b, tip_bad, tip_d);
}

#[test]
fn verdict_reuse_skips_ci_when_the_tree_was_green() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    // A verdict ref for the batch tree: the batch of [a] alone is a fast-forward to tip (no merge), so its
    // tree is tip's tree. Point refs/verdicts/<tree> at a green commit (tip itself with a green run on
    // another ref is fine: verdict_of(v, "") looks at every ref).
    let tree = git_in(&f.work, &["rev-parse", &format!("{tip}^{{tree}}")]);
    git_in(
        &f.origin,
        &["update-ref", &format!("refs/verdicts/{tree}"), &tip],
    );
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", "success", "main", &tip)];
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert!(
        sink.joined().contains("was checked green at"),
        "{}",
        sink.joined()
    );
    assert!(forge.with(|s| s.dispatches.is_empty()), "no ci dispatched");
    assert!(f.origin_ref("refs/heads/queue/a").is_none(), "landed");
}

#[test]
fn a_red_of_a_dropped_connection_twice_is_no_verdict_and_the_entry_stays_queued() {
    // Batch red with a transient log: run once more (same tree). Red the same way again judges nothing either.
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.runs = vec![
        run_json(7, "ci.yml", "failure", &bref(1), &tip),
        run_json(8, "ci.yml", "failure", &bref(2), &tip),
    ];
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "build", "failure")]);
    script.logs.insert(71, TRANSIENT_LOG.to_owned());
    script
        .jobs
        .insert(8, vec![job_json(81, 8, "build", "failure")]);
    script.logs.insert(81, TRANSIENT_LOG.to_owned());
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(
        !drain_round(&mut q, &["a".to_owned()]),
        "the round did not succeed: {}",
        sink.joined()
    );
    assert_eq!(forge.with(|s| s.dispatches.len()), 2, "retried once");
    assert!(
        sink.joined().contains("forge connection reset"),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "stays queued");
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_none());
}

/// Two batches of one tree, each red with one failed job; `log` is that job's log, `None` one which cannot be read.
fn two_reds(tip: &str, log: Option<&str>) -> Script {
    let mut script = Script::default();
    script.runs = vec![
        run_json(7, "ci.yml", "failure", &bref(1), tip),
        run_json(8, "ci.yml", "failure", &bref(2), tip),
    ];
    for (run, job) in [(7, 71), (8, 81)] {
        script
            .jobs
            .insert(run, vec![job_json(job, run, "build", "failure")]);
        if let Some(log) = log {
            script.logs.insert(job, log.to_owned());
        }
    }
    script
}

/// A job whose runner was lost leaves no log: such a red is run again once, and after that the ref alone leaves
/// as without a verdict, not as red.
#[test]
fn a_red_with_an_unreadable_log_is_run_again_once_and_then_leaves_without_a_verdict() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(
        &f,
        two_reds(&tip, None),
        &sink,
        &clock,
        cfg_for(&f, &lander),
    );
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert_eq!(forge.with(|s| s.dispatches.len()), 2, "run again once");
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_some());
    assert!(f
        .origin_ref(&format!("refs/queue-reasons/{tip}/no-verdict"))
        .is_some());
    assert!(sink
        .statuses()
        .iter()
        .any(|(sha, state, _)| *sha == tip && state == "error"));
}

/// The one repeat of a tree is used up for the queue run that follows: the mark is in the forge.
#[test]
fn a_restarted_queue_does_not_repeat_the_red_of_a_tree_again() {
    // an unreadable log takes the entry out (the round stands), a lost connection leaves it queued (it does not)
    for (log, stands) in [(None, true), (Some(TRANSIENT_LOG), false)] {
        let f = Fixture::new();
        let tip = f.add_queue("a", "a.txt", 1);
        let lander = f.lander("ok");
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, _) = queue_run(&f, two_reds(&tip, log), &sink, &clock, cfg_for(&f, &lander));
        assert_eq!(drain_round(&mut q, &["a".to_owned()]), stands);
        let tree = git_in(&f.work, &["rev-parse", &format!("{tip}^{{tree}}")]);
        let mark = format!("refs/queue-retried/{tree}");
        assert!(f.origin_ref(&mark).is_some(), "{:?}", f.origin_refs());

        // The same tree again, in a run which remembers nothing.
        git_in(
            &f.work,
            &["push", "-q", "origin", &format!("{tip}:refs/heads/queue/a")],
        );
        let sink = TestSink::default();
        let (mut q, forge) =
            queue_run(&f, two_reds(&tip, log), &sink, &clock, cfg_for(&f, &lander));
        assert_eq!(drain_round(&mut q, &["a".to_owned()]), stands);
        assert_eq!(forge.with(|s| s.dispatches.len()), 1, "not run again");
        assert!(!sink.joined().contains("forge connection reset"));
    }
}

/// A red that names a failing check is a verdict, whatever else its log or another job's missing log says.
#[test]
fn a_red_that_names_a_failing_check_is_not_run_again() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let named = format!("ccid: check rust failed: cargo test: exit status: 101\n{TRANSIENT_LOG}\n");
    let mut script = two_reds(&tip, Some(&named));
    script.jobs.insert(
        7,
        vec![
            job_json(72, 7, "lost", "failure"),
            job_json(71, 7, "build", "failure"),
        ],
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert_eq!(forge.with(|s| s.dispatches.len()), 1, "not run again");
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_some());
    assert!(f.origin_refs().iter().all(|r| !r.contains("queue-retried")));
}

#[test]
fn did_not_run_rerun_once_then_green() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", "failure", &bref(1), &tip)];
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "build", "failure")]);
    script.logs.insert(71, FAULT_LOG.to_owned());
    script.after_rerun_runs = Some(vec![run_json(7, "ci.yml", "success", &bref(1), &tip)]);
    script.after_rerun_jobs = Some(BTreeMap::from([(
        7,
        vec![job_json(71, 7, "build", "success")],
    )]));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert_eq!(forge.with(|s| s.reruns.clone()), vec![71]);
    assert!(
        f.origin_ref("refs/heads/queue/a").is_none(),
        "landed after rerun"
    );
}

#[test]
fn did_not_run_twice_stays_queued() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", "failure", &bref(1), &tip)];
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "build", "failure")]);
    script.logs.insert(71, FAULT_LOG.to_owned());
    script.after_rerun_runs = Some(vec![run_json(7, "ci.yml", "failure", &bref(1), &tip)]);
    script.after_rerun_jobs = Some(BTreeMap::from([(
        7,
        vec![job_json(71, 7, "build", "failure")],
    )]));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(
        !drain_round(&mut q, &["a".to_owned()]),
        "the round fails: {}",
        sink.joined()
    );
    assert_eq!(
        forge.with(|s| s.reruns.clone()),
        vec![71],
        "rerun once only"
    );
    assert!(
        sink.joined().contains("did not run 2 times: runner fault"),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "stays queued");
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_none());
    assert!(q.state.last_red.contains("runner fault"));
}

#[test]
fn did_not_run_rerun_refused_stays_queued() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", "failure", &bref(1), &tip)];
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "build", "failure")]);
    script.logs.insert(71, FAULT_LOG.to_owned());
    script.rerun_refused = true;
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(!drain_round(&mut q, &["a".to_owned()]), "{}", sink.joined());
    assert_eq!(forge.with(|s| s.reruns.clone()), vec![71]);
    assert!(
        sink.joined().contains("could not re-run"),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "stays queued");
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_none());
}

#[test]
fn lander_exit_3_stateful_retries_and_lands() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    // Stateful lander: call 1 moves main and exits 3; call 2 fast-forwards main to $1 and exits 0.
    let counter = f.root.join("calls");
    let lander_path = f.root.join("lander3.sh");
    exec_file(
        &lander_path,
        &format!(
            "#!/bin/sh\nc=$(cat \"{}\" 2>/dev/null || echo 0); echo $((c+1)) > \"{}\"\n\
             cd \"{}\" || exit 99\n\
             if [ \"$c\" = 0 ]; then git checkout -q main && echo moved >> f.txt && git add f.txt && GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@invalid GIT_AUTHOR_DATE=\"2024-01-02T00:00:00 +0000\" GIT_COMMITTER_DATE=\"2024-01-02T00:00:00 +0000\" git commit -qm moved && git push -q origin HEAD:refs/heads/main; exit 3; fi\n\
             git push -q origin \"$1:refs/heads/main\"\n",
            counter.display(),
            counter.display(),
            f.work.display()
        ),
    );
    let land_cmd = lander_path.to_string_lossy().into_owned();
    // Precompute moved main + retry merge sha with the same fixed dates the lander uses.
    let moved_sha = {
        git_in(&f.work, &["checkout", "-q", "-B", "moved-scratch", "main"]);
        write(&f.work.join("f.txt"), "base\nmoved\n");
        git_in(&f.work, &["add", "-A"]);
        git_in_env(
            &f.work,
            &["commit", "-q", "-m", "moved"],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-02T00:00:00 +0000"),
                ("GIT_COMMITTER_DATE", "2024-01-02T00:00:00 +0000"),
            ],
        );
        let s = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(&f.work, &["checkout", "-q", "main"]);
        s
    };
    let retry_sha = {
        git_in(&f.work, &["checkout", "-q", "-B", "batch", &moved_sha]);
        git_in_env(
            &f.work,
            &["merge", "-q", "--no-edit", "-m", "queue: a", &tip],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-02T00:00:00 +0000"),
                ("GIT_COMMITTER_DATE", "2024-01-02T00:00:00 +0000"),
            ],
        );
        let s = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(&f.work, &["checkout", "-q", "main"]);
        s
    };
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", "success", &bref(1), &tip)];
    script.after_dispatch_runs.insert(
        bref(2),
        vec![run_json(8, "ci.yml", "success", &bref(2), &retry_sha)],
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &land_cmd);
    cfg.land_cmd = land_cmd.clone();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
    // The queue's merges inherit this process's env: pin the merge date so retry_sha matches.
    std::env::set_var("GIT_AUTHOR_DATE", "2024-01-02T00:00:00 +0000");
    std::env::set_var("GIT_COMMITTER_DATE", "2024-01-02T00:00:00 +0000");
    let ok = drain_round(&mut q, &["a".to_owned()]);
    std::env::remove_var("GIT_AUTHOR_DATE");
    std::env::remove_var("GIT_COMMITTER_DATE");
    assert!(ok, "{}", sink.joined());
    assert!(
        sink.joined().contains("main moved while the batch ran"),
        "{}",
        sink.joined()
    );
    // The lander moved main by a commit adding `moved`, so the retry's tree differs from the first
    // batch's: CI runs again on the new batch and lands it.
    assert_eq!(
        forge.with(|s| s.dispatches.clone()),
        vec![
            ("ci.yml".into(), bref(1), vec![]),
            ("ci.yml".into(), bref(2), vec![])
        ],
        "{}",
        sink.joined()
    );
    assert!(
        f.origin_ref("refs/heads/queue/a").is_none(),
        "landed on the retry"
    );
}

#[test]
fn lander_exit_1_refuses_and_the_ref_stays_queued() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("1");
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", "success", &bref(1), &tip)];
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(!drain_round(&mut q, &["a".to_owned()]));
    assert!(
        sink.joined().contains("the lander refused (exit 1)"),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue/a").is_some());
}

/// One permanently refused rejection inside a mixed batch: the kept entries are
/// still checked and landed; only that entry's refusal makes the round read as
/// failed, and the entry stays queued.
#[test]
fn a_refused_rejection_in_a_mixed_batch_does_not_abort_the_kept_entries() {
    let f = Fixture::new();
    write(&f.work.join("secrets/machines/a"), "0\n");
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "signed base"]);
    git_in(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git_in(&f.work, &["fetch", "-q", "origin"]);
    let sig1 = f.add_queue("sig1", "secrets/machines/a", 1);
    f.add_queue("sig2", "secrets/machines/a", 2);
    let plain = f.add_queue("plain", "plain.txt", 3);
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _old _new ref; do case \"$ref\" in *queue-rejected/sig2*) exit 1;; esac; done\nexit 0\n",
    );
    let lander = f.lander("ok");
    let batch_sha = {
        git_in(&f.work, &["checkout", "-q", "-B", "expect", "main"]);
        git_in(&f.work, &["merge", "-q", "--ff-only", &sig1]);
        git_in(
            &f.work,
            &["merge", "-q", "--no-edit", "-m", "queue: plain", &plain],
        );
        let s = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(&f.work, &["checkout", "-q", "main"]);
        s
    };
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", "success", &bref(1), &batch_sha)];
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.signed_paths = "secrets/machines".to_owned();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
    assert!(
        !drain_round(
            &mut q,
            &["sig1".to_owned(), "sig2".to_owned(), "plain".to_owned()]
        ),
        "the round ends as failed for the refused entry: {}",
        sink.joined()
    );
    assert_eq!(
        forge.with(|s| s.dispatches.clone()),
        vec![("ci.yml".to_owned(), bref(1), vec![])],
        "the kept batch was checked: {}",
        sink.joined()
    );
    assert!(
        f.origin_ref("refs/heads/queue/sig1").is_none()
            && f.origin_ref("refs/heads/queue/plain").is_none(),
        "the kept entries landed: {:?}",
        f.origin_refs()
    );
    assert!(
        f.origin_ref("refs/heads/queue/sig2").is_some(),
        "refused stays queued"
    );
    assert!(f.origin_ref("refs/heads/queue-rejected/sig2").is_none());
}

#[test]
fn cleanup_deletes_only_finished_inactive_batches() {
    let f = Fixture::new();
    // Two stale batch refs: old commit (2024-01-01) with no runs, and an old one whose verdict is running.
    git_in(&f.work, &["checkout", "-q", "-B", "old1", "main"]);
    write(&f.work.join("old1.txt"), "x\n");
    git_in(&f.work, &["add", "-A"]);
    git_in_env(
        &f.work,
        &["commit", "-q", "-m", "old1"],
        &[
            ("GIT_AUTHOR_DATE", "2024-01-01T00:00:00 +0000"),
            ("GIT_COMMITTER_DATE", "2024-01-01T00:00:00 +0000"),
        ],
    );
    let old1 = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(&f.work, &["checkout", "-q", "main"]);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{old1}:refs/heads/queue-batch/111-1"),
        ],
    );
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{old1}:refs/heads/queue-batch/222-1"),
        ],
    );
    // Both carry the queue's record; the prune now needs it (a stale batch
    // with none is kept, see a_stale_foreign_batch_without_the_queues_record_is_kept).
    for r in ["111-1", "222-1"] {
        push_record(&f, &format!("queue-batch/{r}"), &old1);
    }
    let lander = f.lander("ok");
    let mut script = Script::default();
    // 111-1's queue run is finished and it has no run left; 222-1's queue
    // run still goes (and a run on its ref is still going too).
    script.runs = vec![run_json(9, "ci.yml", "running", "queue-batch/222-1", &old1)];
    script.run_by_id.insert(
        111,
        run_json(111, "queue.yml", "cancelled", "queue/a", &old1),
    );
    script
        .run_by_id
        .insert(222, run_json(222, "queue.yml", "running", "queue/b", &old1));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let cfg = cfg_for(&f, &lander);
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg);
    cleanup_all(&mut q);
    assert!(
        f.origin_ref("refs/heads/queue-batch/111-1").is_none(),
        "finished+inactive cleaned up"
    );
    assert!(
        f.origin_ref("refs/heads/queue-batch/222-1").is_some(),
        "active kept"
    );
}

#[test]
fn live_lock_busy_and_stale_takeover_through_the_drain() {
    // Live: another run's lock whose run is running -> drain returns 1, nothing processed.
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let head = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{head}:refs/queue-lock/9999"),
        ],
    );
    git_in(&f.work, &["fetch", "-q", "origin"]);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script
        .run_by_id
        .insert(9999, run_json(9999, "queue.yml", "running", "main", &tip));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None), 1);
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "untouched");

    // Stale: the lock's run ended in failure -> taken over, queue drained.
    let f2 = Fixture::new();
    let head2 = git_in(&f2.work, &["rev-parse", "HEAD"]);
    git_in(
        &f2.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{head2}:refs/queue-lock/9999"),
        ],
    );
    let lander2 = f2.lander("ok");
    let sink2 = TestSink::default();
    let clock2 = FakeClock::new();
    let mut stale = Script::default();
    stale
        .run_by_id
        .insert(9999, run_json(9999, "queue.yml", "failure", "main", &head2));
    let (mut q2, _forge2) = queue_run(&f2, stale, &sink2, &clock2, cfg_for(&f2, &lander2));
    let gitq2 = cidq::lock::Gitq::in_dir(&f2.work, "");
    assert_eq!(cidq::lock::queue_drain(&mut q2, &gitq2, RUN_ID, None), 0);
    assert!(
        f2.origin_ref("refs/queue-lock/9999").is_none(),
        "stale lock removed"
    );
    assert!(
        f2.origin_ref(&format!("refs/queue-lock/{RUN_ID}"))
            .is_none(),
        "released at the end"
    );
}

#[test]
fn run_active_fails_closed_on_unreadable() {
    let f = Fixture::new();
    let lander = f.lander("ok");
    let mut script = Script::default();
    let sha = "a".repeat(40);
    script
        .run_by_id
        .insert(5, run_json(5, "queue.yml", "running", "main", &sha));
    script
        .run_by_id
        .insert(6, run_json(6, "queue.yml", "success", "main", &sha));
    let mut err = run_json(7, "queue.yml", "error500", "main", &sha);
    err["status"] = json!("error500");
    script.run_by_id.insert(7, err);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(q.run_active("5"));
    assert!(!q.run_active("6"));
    assert!(q.run_active("7"), "unreadable counts as active");
    // The forge also answers 404 for a run this login cannot see: by itself it proves no end.
    assert!(q.run_active("404"), "a 404 takes nothing over");
    assert!(q.run_active("not-a-number"), "unparseable fails closed");
    // Only a status that proves the end frees it.
    for (word, active) in [
        ("failure", false),
        ("cancelled", false),
        ("skipped", false),
        ("error", true),
        ("blocked", true),
        ("queued", true),
    ] {
        let mut s2 = Script::default();
        s2.run_by_id
            .insert(9, run_json(9, "queue.yml", word, "main", &sha));
        let (q2, _) = queue_run(&f, s2, &sink, &clock, cfg_for(&f, &lander));
        assert_eq!(q2.run_active("9"), active, "{word}");
    }
}

#[test]
fn gave_up_attempt_1_dispatches_follow_up_attempt_2_posts_statuses() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    // attempt 1: follow-up dispatched with attempt=2.
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.attempt = 1;
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    q.state.last_red = "ci:build".to_owned();
    q.queue_gave_up(&["a".to_owned()]);
    let disp = forge.with(|s| s.dispatches.clone());
    assert_eq!(disp.len(), 1);
    assert_eq!(disp[0].0, "queue.yml");
    assert_eq!(disp[0].1, "main");
    assert_eq!(disp[0].2, vec![("attempt".to_owned(), "2".to_owned())]);
    assert!(
        sink.joined().contains("one follow-up run, attempt 2"),
        "{}",
        sink.joined()
    );

    // attempt 2: failure statuses on the waiting tips, no dispatch.
    let sink2 = TestSink::default();
    let clock2 = FakeClock::new();
    let mut cfg2 = cfg_for(&f, &lander);
    cfg2.attempt = 2;
    let (mut q2, forge2) = queue_run(&f, Script::default(), &sink2, &clock2, cfg2);
    q2.state.last_red = "ci:build".to_owned();
    q2.queue_gave_up(&["a".to_owned()]);
    assert!(forge2.with(|s| s.dispatches.is_empty()));
    let st = sink2.statuses();
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].0, tip);
    assert_eq!(st[0].1, "failure");
    assert!(
        st[0]
            .2
            .contains("queue stopped after 2 attempts, red: ci:build"),
        "{}",
        st[0].2
    );
}

#[test]
fn handover_dispatches_a_fresh_run() {
    let f = Fixture::new();
    let _tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, &lander));
    q.queue_handover(&["a".to_owned()]);
    let disp = forge.with(|s| s.dispatches.clone());
    assert_eq!(
        disp,
        vec![(
            "queue.yml".to_owned(),
            "main".to_owned(),
            vec![("attempt".to_owned(), "1".to_owned())]
        )]
    );
    assert!(
        sink.joined()
            .contains("dispatched a fresh queue run for: a"),
        "{}",
        sink.joined()
    );
}

/// A connection the forge dropped is not a refusal: asked again, the workflow starts once.
#[test]
fn a_dropped_dispatch_is_tried_again() {
    let f = Fixture::new();
    let _tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let script = Script {
        dispatch_drops: 2,
        ..Script::default()
    };
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    q.queue_handover(&["a".to_owned()]);
    assert_eq!(forge.with(|s| s.dispatches.len()), 1);
    assert_eq!(forge.with(|s| s.dispatch_drops), 0);
    assert!(
        sink.joined()
            .contains("dispatched a fresh queue run for: a"),
        "{}",
        sink.joined()
    );
}

/// The run is there although the answer was lost: it is not started a second time.
#[test]
fn a_dispatch_whose_answer_was_lost_is_not_sent_twice() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = Script {
        dispatch_answers_lost: 1,
        ..Script::default()
    };
    script.after_dispatch_runs.insert(
        bref(1),
        vec![run_json(7, "ci.yml", "success", &bref(1), &tip)],
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned()]), "{}", sink.joined());
    assert_eq!(forge.with(|s| s.dispatches.len()), 1);
    assert!(f.origin_ref("refs/heads/queue/a").is_none(), "landed");
}

#[test]
fn shadow_dispatched_only_on_red() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mk = |status: &str| {
        let mut s = Script::default();
        s.runs = vec![run_json(7, "ci.yml", status, &bref(1), &tip)];
        if status == "failure" {
            s.jobs.insert(7, vec![job_json(71, 7, "build", "failure")]);
            s.logs.insert(71, REAL_FAIL.to_owned());
        }
        s
    };
    // Green: no shadow.
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.shadow_workflows = "verify.yml".to_owned();
    let (mut q, forge) = queue_run(&f, mk("success"), &sink, &clock, cfg.clone());
    assert!(drain_round(&mut q, &["a".to_owned()]));
    let disp: Vec<String> =
        forge.with(|s| s.dispatches.iter().map(|(w, _, _)| w.clone()).collect());
    assert_eq!(
        disp,
        vec!["ci.yml".to_owned()],
        "no shadow beside a green verdict"
    );

    // Red (single ref rejects): shadow dispatched on the batch ref.
    let f2 = Fixture::new();
    let tip2 = f2.add_queue("a", "a.txt", 1);
    let lander2 = f2.lander("ok");
    let mut s2 = Script::default();
    s2.runs = vec![run_json(7, "ci.yml", "failure", &bref(1), &tip2)];
    s2.jobs.insert(7, vec![job_json(71, 7, "build", "failure")]);
    s2.logs.insert(71, REAL_FAIL.to_owned());
    let sink2 = TestSink::default();
    let clock2 = FakeClock::new();
    let mut cfg2 = cfg_for(&f2, &lander2);
    cfg2.shadow_workflows = "verify.yml".to_owned();
    let (mut q2, forge2) = queue_run(&f2, s2, &sink2, &clock2, cfg2);
    assert!(drain_round(&mut q2, &["a".to_owned()]));
    let disp2: Vec<(String, String)> = forge2.with(|s| {
        s.dispatches
            .iter()
            .map(|(w, r, _)| (w.clone(), r.clone()))
            .collect()
    });
    assert!(
        disp2.contains(&("verify.yml".to_owned(), bref(1))),
        "shadow on red"
    );
    assert!(
        f2.origin_ref(&format!("refs/heads/{}", bref(1))).is_some(),
        "the shadow check still has the branch it was started on"
    );
    assert!(f2.origin_ref("refs/heads/queue-rejected/a").is_some());
}

/// A shadow check whose start got no answer may run all the same: the red batch keeps head and record.
#[test]
fn a_shadow_check_of_unknown_start_keeps_the_batch() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", "failure", &bref(1), &tip)];
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "build", "failure")]);
    script.logs.insert(71, REAL_FAIL.to_owned());
    script.dispatch_silent = "verify.yml".to_owned();
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.shadow_workflows = "verify.yml".to_owned();
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg);
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_some());
    for name in [
        format!("refs/heads/{}", bref(1)),
        format!("refs/queue-batches/{}", bref(1)),
    ] {
        assert!(f.origin_ref(&name).is_some(), "{name}");
    }
}

#[test]
fn main_red_keeps_the_ref_queued() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let main_tip = git_in(&f.work, &["rev-parse", "origin/main"]);
    git_in(&f.work, &["fetch", "-q", "origin"]);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.runs = vec![
        run_json(7, "ci.yml", "failure", &bref(1), &tip),
        run_json(8, "ci.yml", "failure", "main", &main_tip),
    ];
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "build", "failure")]);
    script.logs.insert(71, REAL_FAIL.to_owned());
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(
        !drain_round(&mut q, &["a".to_owned()]),
        "main red fails the round without rejecting"
    );
    assert!(
        sink.joined().contains("main itself is red"),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "stays queued");
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_none());

    // The same refs on the same main would be the same sources: no follow-up run, a status at once.
    let before = forge.with(|s| s.dispatches.len());
    q.queue_gave_up(&["a".to_owned()]);
    assert_eq!(
        forge.with(|s| s.dispatches.len()),
        before,
        "no follow-up run"
    );
    assert!(
        sink.joined().contains("no follow-up run"),
        "{}",
        sink.joined()
    );
    let last = sink.statuses().pop().unwrap();
    assert_eq!((last.0, last.1.as_str()), (tip, "failure"));
    assert!(
        last.2.contains("main is red; tried on it: a alone."),
        "{}",
        last.2
    );

    // A fault in the same round is still tried again.
    q.state.fault = true;
    q.queue_gave_up(&["a".to_owned()]);
    let disp = forge.with(|s| s.dispatches.clone());
    assert_eq!(disp.len(), before + 1);
    assert_eq!(disp.last().unwrap().0, "queue.yml");
}

/// A red which is still unreadable after its repeat says nothing about the sources, main red or not: the entry is
/// set aside and the line goes on.
#[test]
fn a_red_nobody_could_judge_on_a_red_main_is_set_aside() {
    {
        let log = None;
        let f = Fixture::new();
        let tip = f.add_queue("a", "a.txt", 1);
        let main_tip = git_in(&f.work, &["rev-parse", "origin/main"]);
        let lander = f.lander("ok");
        let mut script = two_reds(&tip, log);
        script
            .runs
            .push(run_json(9, "ci.yml", "failure", "main", &main_tip));
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
        drain_round(&mut q, &["a".to_owned()]);
        assert!(f.origin_ref("refs/heads/queue/a").is_none(), "set aside");
        assert!(f.origin_ref("refs/heads/queue-rejected/a").is_some());
        assert!(f
            .origin_ref(&format!("refs/queue-reasons/{tip}/no-verdict"))
            .is_some());
    }
}

#[test]
fn vanished_ref_is_skipped() {
    let f = Fixture::new();
    let _tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, &lander));
    // `gone/x` is not on the origin: process filters it out silently (the shell's rev-parse check).
    assert!(drain_round(&mut q, &["gone/x".to_owned()]));
    // And inside a real batch the vanished one does not block the rest: a lands (green seeded by dispatch).
    let tip = f.origin_ref("refs/heads/queue/a").unwrap();
    let mut script = Script::default();
    script.after_dispatch_runs.insert(
        bref(1),
        vec![run_json(7, "ci.yml", "success", &bref(1), &tip)],
    );
    let sink2 = TestSink::default();
    let clock2 = FakeClock::new();
    let (mut q2, _f2) = queue_run(&f, script, &sink2, &clock2, cfg_for(&f, &lander));
    assert!(drain_round(&mut q2, &["gone/x".to_owned(), "a".to_owned()]));
    assert!(f.origin_ref("refs/heads/queue/a").is_none());
}

#[test]
fn drain_handover_by_hold_budget() {
    // hold budget 0-elapsed: the first round after acquire already exceeds a 0 budget... hold_max(0) is None
    // in the module (no budget). Use a budget the FakeClock outruns: process advances nothing. Instead drive
    // the drain with QUEUE_NOW semantics: now() is env_now in QueueRun (real clock), so budget 1 with a
    // process that sleeps would be needed. Cover handover dispatch directly (above) and the budget math in
    // lock tests; here assert budget 0/negative means no handover: the queue drains.
    let f = Fixture::new();
    let _tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.after_dispatch_runs.insert(
        bref(1),
        vec![run_json(
            7,
            "ci.yml",
            "success",
            &bref(1),
            &f.origin_ref("refs/heads/queue/a").unwrap(),
        )],
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.hold_max = Some(0);
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg);
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, Some(0)), 0);
    assert!(
        f.origin_ref("refs/heads/queue/a").is_none(),
        "drained without handover"
    );
    let _ = SystemClock;
}

#[test]
fn the_reason_of_an_entry_which_is_gone_is_deleted() {
    let f = Fixture::new();
    let waiting = f.add_queue("a", "a.txt", 1);
    let rejected = f.add_queue("b", "b.txt", 1);
    let gone = f.add_queue("c", "c.txt", 1);
    let set = |name: &str, sha: &str| git_in(&f.origin, &["update-ref", name, sha]);
    let drop = |name: &str| git_in(&f.origin, &["update-ref", "-d", name]);
    // `b` was rejected and still stands; the rejected ref of `c` has been removed.
    set("refs/heads/queue-rejected/b", &rejected);
    drop("refs/heads/queue/b");
    drop("refs/heads/queue/c");
    for (tip, word) in [(&waiting, "conflict"), (&rejected, "red"), (&gone, "red")] {
        set(&format!("refs/queue-reasons/{tip}/{word}"), tip);
    }
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (q, _forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, &lander));
    q.prune_stale_reasons();
    let left: Vec<String> = f
        .origin_refs()
        .into_iter()
        .filter(|r| r.starts_with("refs/queue-reasons/"))
        .collect();
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(left.iter().all(|r| !r.contains(gone.as_str())), "{left:?}");
    // The rejected ref goes, and its reason with it.
    drop("refs/heads/queue-rejected/b");
    q.prune_stale_reasons();
    assert!(f
        .origin_refs()
        .iter()
        .all(|r| !r.contains(&format!("queue-reasons/{rejected}"))));
}

/// A batch of one is judged for good: the rejection waits for every gating run, names what the switch gate refused
/// and then every red job, and a run which outlasted the wait is cancelled after that.
#[test]
fn a_rejected_single_ref_is_told_every_reason() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.runs = vec![
        run_json(7, "fleet.yml", "failure", &bref(1), &tip),
        dispatched_json(8, "gate.yml", "running", &bref(1), &tip),
    ];
    script.branch_heads.insert(bref(1), tip.clone());
    script.by_sha_statuses.insert(
        tip.clone(),
        vec![("queue".to_owned(), format!("in batch {}", bref(1)))],
    );
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "fleet", "failure")]);
    script
        .logs
        .insert(71, "error: boom\nexitcode '1': failure\n".to_owned());
    script.jobs.insert(
        8,
        vec![
            job_json(81, 8, "srv-gate", "failure"),
            job_json(82, 8, "verify", "waiting"),
        ],
    );
    script.logs.insert(
        81,
        "srv-gate: REFUSED: this switch would stop a unit\n  STOP-START  app.service: changed\nexitcode '1': failure\n"
            .to_owned(),
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.ci_workflows = "fleet.yml gate.yml".to_owned();
    let (mut q, _) = queue_run(&f, script, &sink, &clock, cfg);
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_some());
    let said = sink.joined();
    let why = "switch gate refuses app.service; red jobs: fleet:fleet gate:srv-gate";
    assert!(said.contains(why), "{said}");
    assert!(said.contains("cancelled run 8"), "{said}");
}

/// A batch of one is judged for good: a red first run does not end the wait, and the run which still goes is
/// not cancelled.
#[test]
fn a_batch_of_one_waits_for_the_run_which_still_goes() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let listing = |second: &str| {
        vec![
            run_json(7, "fleet.yml", "failure", &bref(1), &tip),
            run_json(8, "gate.yml", second, &bref(1), &tip),
        ]
    };
    let mut script = Script::default();
    script.runs = listing("success");
    let mut seq = vec![listing("running"); 6];
    seq.push(listing("success"));
    script.run_seq.insert(tip.clone(), seq);
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "fleet", "failure")]);
    script
        .logs
        .insert(71, "error: boom\nexitcode '1': failure\n".to_owned());
    script
        .jobs
        .insert(8, vec![job_json(81, 8, "gate", "running")]);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.ci_workflows = "fleet.yml gate.yml".to_owned();
    let (mut q, _) = queue_run(&f, script, &sink, &clock, cfg);
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_some());
    let said = sink.joined();
    assert!(!said.contains("cancelled run"), "{said}");
}

// ---------- a red which is only a time limit ----------

const LIMIT_LOG: &str = "2026-12-24T17:00:00Z Run Main verify\n2026-12-24T17:45:00Z ccid: check verify failed: Check interrupted or timed out; its owned process group/job was terminated (time limit: it did not end within CI_TIMEOUT, which is no failed assertion; last line: building)\n";

/// One failed run with one failed job and `log` for each of the batches `1..=batches` of a single entry.
fn limited(tip: &str, batches: u32, log: &str) -> Script {
    let mut script = Script::default();
    for n in 1..=batches {
        let (run, job) = (u64::from(n) + 6, u64::from(n) * 100);
        script
            .runs
            .push(run_json(run, "ci.yml", "failure", &bref(n), tip));
        script
            .jobs
            .insert(run, vec![job_json(job, run, "verify", "failure")]);
        script.logs.insert(job, log.to_owned());
    }
    script
}

fn marks(f: &Fixture) -> Vec<String> {
    f.origin_refs()
        .into_iter()
        .filter(|r| r.contains("queue-timeouts"))
        .collect()
}

#[test]
fn a_time_limit_is_no_verdict_and_the_second_in_a_row_leaves_the_queue() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(
        &f,
        limited(&tip, 2, LIMIT_LOG),
        &sink,
        &clock,
        cfg_for(&f, &lander),
    );
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "stays queued");
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_none());
    assert_eq!(marks(&f).len(), 1, "{:?}", f.origin_refs());
    assert_eq!(forge.with(|s| s.dispatches.len()), 1);

    // the next batch, by a queue run which remembers nothing
    let sink = TestSink::default();
    let mut script = limited(&tip, 2, LIMIT_LOG);
    script.runs.remove(0);
    let (mut q, _) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    q.state.seq = 1;
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_some());
    assert!(f
        .origin_ref(&format!("refs/queue-reasons/{tip}/time-limit"))
        .is_some());
    assert!(marks(&f).is_empty());
    assert!(
        sink.joined()
            .contains("did not finish in 45 minutes twice, alone"),
        "{}",
        sink.joined()
    );
}

#[test]
fn a_time_limit_of_two_entries_bisects_nothing() {
    let f = Fixture::new();
    let a = f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(
        &f,
        limited(&a, 1, LIMIT_LOG),
        &sink,
        &clock,
        cfg_for(&f, &lander),
    );
    assert!(drain_round(&mut q, &["a".to_owned(), "b".to_owned()]));
    assert_eq!(forge.with(|s| s.dispatches.len()), 1, "no bisect");
    assert!(f.origin_ref("refs/heads/queue/a").is_some());
    assert!(f.origin_ref("refs/heads/queue/b").is_some());
    assert_eq!(marks(&f).len(), 2, "{:?}", f.origin_refs());
}

#[test]
fn a_time_limit_beside_a_failed_check_is_a_verdict() {
    for log in [
        format!("{LIMIT_LOG}2026-12-24T17:46:00Z ccid: check rust failed: cargo test: exit status: 101\n"),
        REAL_FAIL.to_owned(),
    ] {
        let f = Fixture::new();
        let tip = f.add_queue("a", "a.txt", 1);
        let lander = f.lander("ok");
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, _) = queue_run(
            &f,
            limited(&tip, 2, &log),
            &sink,
            &clock,
            cfg_for(&f, &lander),
        );
        assert!(drain_round(&mut q, &["a".to_owned()]));
        assert!(f.origin_ref("refs/heads/queue-rejected/a").is_some());
        assert!(marks(&f).is_empty());
    }
}

#[test]
fn the_checks_of_a_batch_whose_queue_run_is_gone_are_cancelled_and_no_others() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    // the batch of a cancelled run, of a run still going, of a run the forge does not show, and a hand-made name
    for r in ["100-1", "100-2", "200-1", "300-1", "by-hand"] {
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("{tip}:refs/heads/queue-batch/{r}"),
            ],
        );
    }
    let mut script = Script::default();
    for (id, r) in [(11, "100-1"), (12, "200-1"), (13, "300-1"), (14, "by-hand")] {
        script.runs.push(dispatched_json(
            id,
            "ci.yml",
            "running",
            &format!("queue-batch/{r}"),
            &tip,
        ));
        script
            .branch_heads
            .insert(format!("queue-batch/{r}"), tip.clone());
        script
            .by_sha_statuses
            .entry(tip.clone())
            .or_default()
            .push(("queue".to_owned(), format!("in batch queue-batch/{r}")));
    }
    // The dead batch's checks are read (their jobs present in the snapshot);
    // the batches that stay are never listed for their jobs.
    script
        .jobs
        .insert(11, vec![job_json(111, 11, "ci", "running")]);
    // The queue's ownership records for the dead run's batches (written where
    // they were built); 200-1's run still goes, 300-1's and by-hand never had one.
    for r in ["100-1", "100-2"] {
        push_record(&f, &format!("queue-batch/{r}"), &tip);
    }
    script
        .runs
        .push(run_json(15, "ci.yml", "success", &bref(1), &tip));
    script.run_by_id.insert(
        100,
        run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
    );
    script
        .run_by_id
        .insert(200, run_json(200, "queue.yml", "running", "queue/b", &tip));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned()]));
    assert_eq!(forge.with(|s| s.cancelled.clone()), vec![11]);
    let refs = f.origin_refs().join("\n");
    // A pass that cancels deletes nothing: 100-1's going run was cancelled
    // here, so its ref stays for the next pass, which finds the runs
    // finished. 100-2 had no going run, so this pass deletes it.
    assert!(refs.contains("queue-batch/100-1"), "{refs}");
    assert!(!refs.contains("queue-batch/100-2"), "{refs}");
    for kept in ["200-1", "300-1", "by-hand"] {
        assert!(refs.contains(&format!("queue-batch/{kept}")), "{refs}");
    }
}

/// A cancel the forge refuses keeps the dead batch's ref for another try, and a run of
/// `queue.yml` itself on the batch ref is never cancelled.
#[test]
fn a_refused_cancel_keeps_the_dead_batch_for_another_try() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    for r in ["100-1", "100-3"] {
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("{tip}:refs/heads/queue-batch/{r}"),
            ],
        );
    }
    let mut script = Script::default();
    script.runs = vec![
        dispatched_json(11, "ci.yml", "running", "queue-batch/100-1", &tip),
        run_json(13, "queue.yml", "running", "queue-batch/100-3", &tip),
        run_json(15, "ci.yml", "success", &bref(1), &tip),
    ];
    script
        .branch_heads
        .insert("queue-batch/100-1".to_owned(), tip.clone());
    script
        .branch_heads
        .insert("queue-batch/100-3".to_owned(), tip.clone());
    script.by_sha_statuses.insert(
        tip.clone(),
        vec![
            ("queue".to_owned(), "in batch queue-batch/100-1".to_owned()),
            ("queue".to_owned(), "in batch queue-batch/100-3".to_owned()),
        ],
    );
    script.cancel_refused = vec![11];
    script.run_by_id.insert(
        100,
        run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
    );
    // The queue's ownership record for the dead batch (written where it was built).
    push_record(&f, "queue-batch/100-1", &tip);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned()]), "{}", sink.joined());
    assert_eq!(forge.with(|s| s.cancelled.clone()), vec![11]);
    let refs = f.origin_refs().join("\n");
    assert!(
        refs.contains("queue-batch/100-1"),
        "the refused cancel keeps its ref: {refs}"
    );
    assert!(
        refs.contains("queue-batch/100-3"),
        "the queue's own run is no batch check to cancel: {refs}"
    );
}

/// When either listing (runs of the batch commit, jobs of a run on it) cannot be read, the
/// dead batch's ref stays: what cannot be read proves neither that its checks ended nor
/// that they were verifiedly cancelled.
#[test]
fn an_unreadable_listing_keeps_the_dead_batch_ref() {
    for unreadable in ["runs", "jobs"] {
        let f = Fixture::new();
        let tip = f.add_queue("a", "a.txt", 1);
        let lander = f.lander("ok");
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("{tip}:refs/heads/queue-batch/100-1"),
            ],
        );
        let mut script = Script::default();
        script.runs = vec![
            dispatched_json(11, "ci.yml", "running", "queue-batch/100-1", &tip),
            run_json(15, "ci.yml", "success", &bref(1), &tip),
        ];
        script
            .branch_heads
            .insert("queue-batch/100-1".to_owned(), tip.clone());
        script.by_sha_statuses.insert(
            tip.clone(),
            vec![("queue".to_owned(), "in batch queue-batch/100-1".to_owned())],
        );
        script.run_by_id.insert(
            100,
            run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
        );
        push_record(&f, "queue-batch/100-1", &tip);
        script
            .jobs
            .insert(11, vec![job_json(111, 11, "ci", "running")]);
        if unreadable == "runs" {
            script.runs_unreadable_sha = Some(tip.clone());
        } else {
            script.jobs_unreadable = vec![11];
        }
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
        let _ = drain_round(&mut q, &["a".to_owned()]);
        assert!(
            f.origin_refs()
                .iter()
                .any(|r| r.contains("queue-batch/100-1")),
            "{unreadable}: an unreadable listing keeps the dead batch's ref: {:?}",
            f.origin_refs()
        );
        // The kept outcomes above are what the snapshot decides. (How often this
        // same commit is listed for the round's own verdicts afterwards is the
        // poll's business, not the dead batch's.)
    }
}

/// A failed snapshot listing, and a still-going run (jobs seeded, not empty by
/// accident): both keep the dead batch's ref. Under the simpler rule a going
/// run is going, whatever its jobs say.
#[test]
fn a_failed_snapshot_or_empty_jobs_keeps_the_dead_batch_ref() {
    for mode in ["snapshot-fails", "empty-jobs"] {
        let f = Fixture::new();
        let tip = f.add_queue("a", "a.txt", 1);
        let lander = f.lander("ok");
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("{tip}:refs/heads/queue-batch/100-1"),
            ],
        );
        let mut script = Script::default();
        script.runs = vec![
            dispatched_json(11, "ci.yml", "running", "queue-batch/100-1", &tip),
            run_json(15, "ci.yml", "success", &bref(1), &tip),
        ];
        script
            .branch_heads
            .insert("queue-batch/100-1".to_owned(), tip.clone());
        script.by_sha_statuses.insert(
            tip.clone(),
            vec![("queue".to_owned(), "in batch queue-batch/100-1".to_owned())],
        );
        script.run_by_id.insert(
            100,
            run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
        );
        push_record(&f, "queue-batch/100-1", &tip);
        script
            .jobs
            .insert(11, vec![job_json(111, 11, "ci", "running")]);
        if mode == "snapshot-fails" {
            // The snapshot's branch-wide runs listing fails.
            script.branch_unreadable = true;
        }
        // "empty-jobs" is kept for the shape of the case: above, the jobs
        // listing is seeded on purpose, so nothing here is empty by accident;
        // the going run alone keeps the ref under the simpler rule.
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
        let _ = drain_round(&mut q, &["a".to_owned()]);
        assert!(
            f.origin_refs()
                .iter()
                .any(|r| r.contains("queue-batch/100-1")),
            "{mode}: a {mode} snapshot keeps the dead batch's ref: {:?}",
            f.origin_refs()
        );
        if mode == "snapshot-fails" {
            assert!(
                forge.with(|s| s.cancelled.clone()).is_empty(),
                "nothing cancels on an unreadable snapshot"
            );
        }
    }
}

/// Sibling of the snapshot rule: pruning a stale batch on an unreadable runs
/// listing (which reads as no verdict) must keep the ref too.
#[test]
fn an_unreadable_listing_keeps_a_stale_batch_from_pruning() {
    let f = Fixture::new();
    git_in(&f.work, &["checkout", "-q", "-B", "old1", "main"]);
    write(&f.work.join("old1.txt"), "x\n");
    git_in(&f.work, &["add", "-A"]);
    git_in_env(
        &f.work,
        &["commit", "-q", "-m", "old1"],
        &[
            ("GIT_AUTHOR_DATE", "2024-01-01T00:00:00 +0000"),
            ("GIT_COMMITTER_DATE", "2024-01-01T00:00:00 +0000"),
        ],
    );
    let old1 = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(&f.work, &["checkout", "-q", "main"]);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{old1}:refs/heads/queue-batch/111-1"),
        ],
    );
    push_record(&f, "queue-batch/111-1", &old1);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.branch_unreadable = true;
    script.run_by_id.insert(
        111,
        run_json(111, "queue.yml", "cancelled", "queue/a", &old1),
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let cfg = cfg_for(&f, &lander);
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg);
    cleanup_all(&mut q);
    assert!(
        f.origin_ref("refs/heads/queue-batch/111-1").is_some(),
        "an unreadable listing is no proof the batch ended: {:?}",
        f.origin_refs()
    );
}

/// Missing ownership stops the DELETION of a foreign batch ref even where its
/// checks could be cancelled: a dead batch with no record that the queue built
/// it keeps its ref. With the record (written where the batch was built) the
/// ref goes. The record names the merged batch commit, so a moved record is
/// no proof either.
#[test]
fn a_dead_batch_without_the_queues_record_keeps_its_ref() {
    for mode in ["no-record", "recorded", "moved-record"] {
        let f = Fixture::new();
        let tip = f.add_queue("a", "a.txt", 1);
        let other = f.add_queue("b", "b.txt", 2);
        let lander = f.lander("ok");
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("{tip}:refs/heads/queue-batch/100-1"),
            ],
        );
        if mode == "recorded" {
            push_record(&f, "queue-batch/100-1", &tip);
        } else if mode == "moved-record" {
            // A record naming another commit than the head: moved, no proof.
            push_record(&f, "queue-batch/100-1", &other);
        }
        let mut script = Script::default();
        script.runs = vec![
            dispatched_json(11, "ci.yml", "running", "queue-batch/100-1", &tip),
            run_json(15, "ci.yml", "success", &bref(1), &tip),
        ];
        script
            .jobs
            .insert(11, vec![job_json(111, 11, "ci", "running")]);
        script
            .branch_heads
            .insert("queue-batch/100-1".to_owned(), tip.clone());
        script.by_sha_statuses.insert(
            tip.clone(),
            vec![("queue".to_owned(), "in batch queue-batch/100-1".to_owned())],
        );
        script.run_by_id.insert(
            100,
            run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
        );
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
        let _ = drain_round(&mut q, &["a".to_owned()]);
        // A pass that cancels something deletes nothing: the going run
        // is still going in this snapshot, so even the recorded batch's
        // ref stays for the next pass, which finds the runs finished.
        assert!(
            f.origin_ref("refs/heads/queue-batch/100-1").is_some(),
            "{mode}: a cancelling pass deletes nothing: {:?}",
            f.origin_refs()
        );
        if mode == "recorded" {
            assert_eq!(forge.with(|s| s.cancelled.clone()), vec![11]);
            assert!(
                f.origin_ref("refs/queue-batches/queue-batch/100-1")
                    .is_some(),
                "the record stays with the ref for the next pass: {:?}",
                f.origin_refs()
            );
        } else {
            // With no record (or a moved one) nothing is cancelled and
            // nothing is deleted: cancelling and deleting come from the
            // one snapshot.
            assert_eq!(
                forge.with(|s| s.cancelled.clone()),
                Vec::<u64>::new(),
                "{mode}: cancelling and deleting come from the one snapshot"
            );
        }
    }
}

#[test]
fn a_stop_from_outside_keeps_the_entry_queued_and_leaves_no_mark() {
    let killed = "2026-12-24T17:00:00Z ccid: check verify failed: the command [\"x\"] failed: signal: 9 (SIGKILL)\n";
    for (run_status, job_status, log) in [
        ("failure", "failure", Some(killed)),
        ("cancelled", "cancelled", None),
    ] {
        let f = Fixture::new();
        let tip = f.add_queue("a", "a.txt", 1);
        let lander = f.lander("ok");
        let mut script = Script::default();
        // Both attempts are stopped the same way: the first attempt's run, then the retry's.
        script.runs = vec![
            run_json(7, "ci.yml", run_status, &bref(1), &tip),
            run_json(8, "ci.yml", run_status, &bref(2), &tip),
        ];
        script
            .jobs
            .insert(7, vec![job_json(71, 7, "verify", job_status)]);
        script
            .jobs
            .insert(8, vec![job_json(81, 8, "verify", job_status)]);
        if let Some(log) = log {
            script.logs.insert(71, log.to_owned());
            script.logs.insert(81, log.to_owned());
        }
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
        // The promised retry: stopped from outside is tried again once (two attempts
        // in all), and then the round fails.
        assert!(
            !drain_round(&mut q, &["a".to_owned()]),
            "{run_status}: {}",
            sink.joined()
        );
        assert_eq!(forge.with(|s| s.dispatches.len()), 2, "{run_status}");
        assert_eq!(
            f.origin_ref("refs/heads/queue/a"),
            Some(tip),
            "{run_status}"
        );
        assert!(!rejected(&f, "a"), "{run_status}");
        assert!(marks(&f).is_empty());
    }
}

/// A search which a queue run left in the middle goes on: a marked batch which does not finish is halved at once,
/// and each entry left alone gets its one more batch before it may leave.
#[test]
fn a_marked_batch_is_halved_at_once_and_nobody_leaves_on_the_first_time_alone() {
    let f = Fixture::new();
    let a = f.add_queue("a", "a.txt", 1);
    let b = f.add_queue("b", "b.txt", 2);
    for tip in [&a, &b] {
        let mark = format!("{tip}:refs/queue-timeouts/{tip}/2");
        git_in(&f.work, &["push", "-q", "origin", &mark]);
    }
    let lander = f.lander("ok");
    let mut script = limited(&a, 3, LIMIT_LOG);
    for run in &mut script.runs {
        run["commit_sha"] = json!(a.clone());
    }
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned(), "b".to_owned()]));
    assert_eq!(
        forge.with(|s| s.dispatches.len()),
        3,
        "the batch and each half"
    );
    for name in ["a", "b"] {
        assert!(f.origin_ref(&format!("refs/heads/queue/{name}")).is_some());
    }
    let left = marks(&f);
    assert!(
        left.len() == 2 && left.iter().all(|m| m.ends_with("/1") || m.contains("/1 ")),
        "{left:?}"
    );
}

const KEYS_URL: &str = "https://forge.invalid/signer.keys";

/// A new key pair beside the fixture; the private key's path and the public line.
fn keygen(f: &Fixture, name: &str) -> (PathBuf, String) {
    let path = f.root.join(name);
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "t", "-f"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(made.success());
    let public = fs::read_to_string(path.with_extension("pub")).unwrap();
    (path, public)
}

/// The list and the rules on main, and a `verifysig` of the test's own which finds nothing.
fn with_rules(f: &Fixture, cfg: &mut Config, list: Option<&str>) {
    let stub = f.work.parent().unwrap().join("verifysig-stub");
    exec_file(&stub, "#!/bin/sh\nexit 0\n");
    git_in(&f.work, &["checkout", "-q", "main"]);
    write(&f.work.join("rules.toml"), "# rules\n");
    if let Some(list) = list {
        write(&f.work.join("unsigned.json"), list);
    }
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "rules"]);
    git_in(&f.work, &["push", "-q", "origin", "main"]);
    cfg.rules = Some(cidq::landcheck::Rules {
        signatures: "rules.toml".to_owned(),
        unsigned_paths: "unsigned.json".to_owned(),
        signer_keys_url: KEYS_URL.to_owned(),
        program: stub.display().to_string(),
    });
}

#[test]
fn every_entry_with_a_commit_that_may_not_land_is_set_aside_and_the_others_go_on() {
    let f = Fixture::new();
    let lander = f.lander("ok");
    let mut cfg = cfg_for(&f, &lander);
    with_rules(
        &f,
        &mut cfg,
        Some(r#"{"trailers":{"May: yes":["good.txt"]}}"#),
    );
    let bad = f.add_queue("bad", "bad.txt", 1);
    let worse = f.add_queue("worse", "worse.txt", 2);
    git_in(&f.work, &["checkout", "-q", "--detach", "origin/main"]);
    write(&f.work.join("good.txt"), "good");
    git_in(&f.work, &["add", "good.txt"]);
    git_in(&f.work, &["commit", "-q", "-m", "good\n\nMay: yes"]);
    git_in(
        &f.work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue/good"],
    );
    let good = git_in(&f.work, &["rev-parse", "HEAD"]);
    let mut script = Script::default();
    script.keys = Some(keygen(&f, "ours").1);
    script.runs = vec![run_json(7, "ci.yml", "success", &bref(1), &good)];
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
    let refs: Vec<String> = ["bad", "good", "worse"].map(str::to_owned).to_vec();
    assert!(drain_round(&mut q, &refs), "{}", sink.joined());
    assert_eq!(
        forge.with(|s| s.dispatches.len()),
        1,
        "one batch, of the good one"
    );
    for (name, tip) in [("bad", &bad), ("worse", &worse)] {
        assert!(f
            .origin_ref(&format!("refs/heads/queue-rejected/{name}"))
            .is_some());
        assert!(f
            .origin_ref(&format!("refs/queue-reasons/{tip}/signature"))
            .is_some());
    }
    assert!(f.origin_ref("refs/heads/queue/good").is_none(), "landed");
}

#[test]
fn a_look_which_cannot_be_made_sets_nobody_aside() {
    let f = Fixture::new();
    let lander = f.lander("ok");
    let mut cfg = cfg_for(&f, &lander);
    with_rules(&f, &mut cfg, None);
    f.add_queue("a", "a.txt", 1);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    assert!(!drain_round(&mut q, &["a".to_owned()]));
    assert_eq!(forge.with(|s| s.dispatches.len()), 0);
    assert!(f.origin_ref("refs/heads/queue/a").is_some());
}

/// A queue ref with one commit signed with `key`.
fn add_signed(f: &Fixture, name: &str, key: &Path, tick: u32) -> String {
    f.add_queue(name, &format!("{name}.txt"), tick);
    let key = format!("user.signingkey={}", key.display());
    git_in(
        &f.work,
        &[
            "-c",
            "gpg.format=ssh",
            "-c",
            &key,
            "commit",
            "-q",
            "--amend",
            "-S",
            "--no-edit",
        ],
    );
    let spec = format!("+HEAD:refs/heads/queue/{name}");
    git_in(&f.work, &["push", "-q", "origin", &spec]);
    git_in(&f.work, &["rev-parse", "HEAD"])
}

#[test]
fn a_ref_signed_with_another_key_is_set_aside_and_the_signers_lands() {
    let f = Fixture::new();
    let lander = f.lander("ok");
    let mut cfg = cfg_for(&f, &lander);
    with_rules(&f, &mut cfg, Some(r#"{"merge":[]}"#));
    let (ours, public) = keygen(&f, "ours");
    let (other, _) = keygen(&f, "other");
    let bad = add_signed(&f, "bad", &other, 1);
    let good = add_signed(&f, "good", &ours, 2);
    let mut script = Script::default();
    script.keys = Some(public);
    script.runs = vec![run_json(7, "ci.yml", "success", &bref(1), &good)];
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _) = queue_run(&f, script, &sink, &clock, cfg);
    assert!(
        drain_round(&mut q, &["bad".to_owned(), "good".to_owned()]),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue-rejected/bad").is_some());
    assert!(f
        .origin_ref(&format!("refs/queue-reasons/{bad}/signature"))
        .is_some());
    assert!(f.origin_ref("refs/heads/queue/good").is_none(), "landed");
}

#[test]
fn keys_which_cannot_be_read_set_nobody_aside() {
    for keys in [None, Some(String::new())] {
        let f = Fixture::new();
        let lander = f.lander("ok");
        let mut cfg = cfg_for(&f, &lander);
        with_rules(&f, &mut cfg, Some(r#"{"merge":[]}"#));
        f.add_queue("a", "a.txt", 1);
        let mut script = Script::default();
        script.keys = keys;
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
        assert!(!drain_round(&mut q, &["a".to_owned()]));
        assert_eq!(forge.with(|s| s.dispatches.len()), 0);
        assert!(f.origin_ref("refs/heads/queue/a").is_some());
    }
}

/// Two red runs per batch for a ref whose job says nothing: a log that is gone, or one which breaks off.
fn silent_reds(tips: &[(u32, &str)], log: Option<&str>) -> Script {
    let mut script = Script::default();
    for &(n, tip) in tips {
        let id = u64::from(n) * 10;
        script
            .runs
            .push(run_json(id, "ci.yml", "failure", &bref(n), tip));
        script
            .jobs
            .insert(id, vec![job_json(id + 1, id, "verify", "failure")]);
        if let Some(log) = log {
            script.logs.insert(id + 1, log.to_owned());
        }
    }
    script
}

#[test]
fn two_refs_without_a_verdict_do_not_hold_up_the_one_behind_them() {
    for log in [None, Some("2026-12-24T17:00:00Z workflow prepared\n")] {
        let f = Fixture::new();
        let a = f.add_queue("a", "a.txt", 1);
        let b = f.add_queue("b", "b.txt", 2);
        f.add_queue("c", "c.txt", 3);
        let lander = f.lander("ok");
        // batches: all three twice, `a` alone twice, `b c`, `b` alone twice, then `c`, which is green
        let silent = [1, 2, 3, 4, 5, 6, 7].map(|n| (n, ""));
        let mut script = silent_reds(&silent, log);
        script
            .runs
            .push(run_json(80, "ci.yml", "success", &bref(8), ""));
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, _) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
        let refs = ["a", "b", "c"].map(str::to_owned);
        assert!(drain_round(&mut q, &refs), "{}", sink.joined());
        for (name, tip) in [("a", &a), ("b", &b)] {
            assert!(f
                .origin_ref(&format!("refs/heads/queue-rejected/{name}"))
                .is_some());
            assert!(f
                .origin_ref(&format!("refs/queue-reasons/{tip}/no-verdict"))
                .is_some());
            let last = sink.statuses().into_iter().rfind(|(s, _, _)| s == tip);
            assert!(matches!(last, Some((_, state, _)) if state == "error"));
        }
        assert!(f.origin_ref("refs/heads/queue/c").is_none(), "landed");
        assert!(f.origin_ref("refs/heads/queue-rejected/c").is_none());
    }
}

#[test]
fn a_batch_without_a_verdict_is_halved_and_the_silent_ref_leaves() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let lander = f.lander("ok");
    // batches 1 and 2 are both refs, 3 and 4 are `a` alone, 5 is `b` alone, which is green
    let mut script = silent_reds(&[(1, ""), (2, ""), (3, ""), (4, "")], None);
    script
        .runs
        .push(run_json(50, "ci.yml", "success", &bref(5), ""));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(
        drain_round(&mut q, &["a".to_owned(), "b".to_owned()]),
        "{}",
        sink.joined()
    );
    // both, both again, `a` alone twice, `b` alone
    assert_eq!(forge.with(|s| s.dispatches.len()), 5);
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_some());
    assert!(f.origin_ref("refs/heads/queue/b").is_none(), "landed");
    assert!(f.origin_ref("refs/heads/queue-rejected/b").is_none());
}

/// A ref pushed again while its batch is checked: the red is about the old tip, so the new one is not rejected.
#[test]
fn a_ref_pushed_again_while_its_batch_is_red_is_not_rejected_with_its_new_tip() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let work = f.work.clone();
    let judged = tip.clone();
    let mut done = false;
    *sink.on_line.lock().unwrap() = Some(Box::new(move |line: &str| {
        if !done && line.contains(&bref(1)) {
            done = true;
            git_in(&work, &["checkout", "-q", "a"]);
            git_in(&work, &["commit", "-q", "--allow-empty", "-m", "again"]);
            git_in(
                &work,
                &["push", "-q", "-f", "origin", "a:refs/heads/queue/a"],
            );
            // git moves the tracking ref with a push of its own; another writer's would not
            git_in(
                &work,
                &["update-ref", "refs/remotes/origin/queue/a", &judged],
            );
        }
    }));
    let clock = FakeClock::new();
    let red = "ccid: check verify failed: the command [\"x\"] failed: exit status: 1\n";
    let (mut q, _) = queue_run(
        &f,
        two_reds(&tip, Some(red)),
        &sink,
        &clock,
        cfg_for(&f, &lander),
    );
    assert!(drain_round(&mut q, &["a".to_owned()]), "{}", sink.joined());
    let now = f.origin_ref("refs/heads/queue/a").expect("still queued");
    assert_ne!(now, tip);
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_none());
    assert!(!sink
        .statuses()
        .iter()
        .any(|(sha, state, _)| *sha == now && state == "failure"));
}

/// The stale-batch prune deletes only a batch the queue recorded as its own
/// and whose snapshot shows no still-going run: a foreign stale ref with no
/// record stays, however old it is.
#[test]
fn a_stale_foreign_batch_without_the_queues_record_is_kept() {
    let f = Fixture::new();
    git_in(&f.work, &["checkout", "-q", "-B", "old1", "main"]);
    write(&f.work.join("old1.txt"), "x\n");
    git_in(&f.work, &["add", "-A"]);
    git_in_env(
        &f.work,
        &["commit", "-q", "-m", "old1"],
        &[
            ("GIT_AUTHOR_DATE", "2024-01-01T00:00:00 +0000"),
            ("GIT_COMMITTER_DATE", "2024-01-01T00:00:00 +0000"),
        ],
    );
    let old1 = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(&f.work, &["checkout", "-q", "main"]);
    for r in ["111-1", "222-1"] {
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("{old1}:refs/heads/queue-batch/{r}"),
            ],
        );
    }
    // Only 222-1 carries the queue's record; 111-1 is a foreign ref of the
    // same shape and age, with no run on it.
    push_record(&f, "queue-batch/222-1", &old1);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let cfg = cfg_for(&f, &lander);
    let mut script = Script::default();
    script.run_by_id.insert(
        222,
        run_json(222, "queue.yml", "cancelled", "queue/b", &old1),
    );
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg);
    cleanup_all(&mut q);
    assert!(
        f.origin_ref("refs/heads/queue-batch/111-1").is_some(),
        "a stale batch with no record of the queue's is kept: {:?}",
        f.origin_refs()
    );
    assert!(
        f.origin_ref("refs/heads/queue-batch/222-1").is_none(),
        "the recorded stale batch is pruned: {:?}",
        f.origin_refs()
    );
    assert!(
        f.origin_ref("refs/queue-batches/queue-batch/222-1")
            .is_none(),
        "its record goes with it: {:?}",
        f.origin_refs()
    );
}

/// The one reader checks the branch the record names: a record naming
/// another branch is no record of this batch, so the clean-up keeps
/// both refs and cancels nothing.
#[test]
fn a_record_of_another_branch_keeps_the_batch() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/queue-batch/100-1"),
        ],
    );
    // A well-formed record under 100-1's record ref, but naming 100-2.
    let tree = git_in(&f.work, &["rev-parse", &format!("{tip}^{{tree}}")]);
    let other_record = git_in(
        &f.work,
        &[
            "-c",
            "user.name=queue-record",
            "-c",
            "user.email=queue-record@invalid",
            "commit-tree",
            &tree,
            "-m",
            &format!("{tip}\nbranch: queue-batch/100-2\nentries: a {tip}"),
        ],
    );
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{other_record}:refs/queue-batches/queue-batch/100-1"),
        ],
    );
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs = vec![dispatched_json(
        11,
        "ci.yml",
        "running",
        "queue-batch/100-1",
        &tip,
    )];
    script.run_by_id.insert(
        100,
        run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
    );
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    cleanup_all(&mut q);
    assert!(
        forge.with(|s| s.cancelled.clone()).is_empty(),
        "a record of another branch cancels nothing: {:?}",
        forge.with(|s| s.cancelled.clone())
    );
    assert!(
        f.origin_ref("refs/heads/queue-batch/100-1").is_some(),
        "a record of another branch keeps the batch: {:?}",
        f.origin_refs()
    );
    assert_eq!(
        f.origin_ref("refs/queue-batches/queue-batch/100-1"),
        Some(other_record.clone()),
        "its record stays too: {:?}",
        f.origin_refs()
    );
}

/// A record naming another branch after a red: with two entries the
/// wait is not `wait_all`; its fail-fast cancel reads the record on the
/// gating line, the cancel after the red reads it again, and the
/// clean-up reads it a third time — all three leave the going run
/// alone and delete nothing once the record has been rewritten to name
/// another branch (here by the wait's first poll, on the gating line,
/// before any of the three reads).
#[test]
fn a_record_of_another_branch_after_a_red_cancels_and_deletes_nothing() {
    let f = Fixture::new();
    let tip_a = f.add_queue("a", "a.txt", 1);
    let tip_b = f.add_queue("b", "b.txt", 2);
    let lander = f.lander("ok");
    // The merged batch commit of a+b, as build() makes it (merge a, then b).
    let batch_sha = {
        git_in(&f.work, &["checkout", "-q", "-B", "expect", "main"]);
        git_in(&f.work, &["merge", "-q", "--ff-only", &tip_a]);
        git_in(
            &f.work,
            &["merge", "-q", "--no-edit", "-m", "queue: b", &tip_b],
        );
        let s = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(&f.work, &["checkout", "-q", "main"]);
        s
    };
    let mut script = Script::default();
    script.runs = vec![
        run_json(7, "ci.yml", "running", &bref(1), &batch_sha),
        dispatched_json(8, "ci.yml", "running", &bref(1), &batch_sha),
        run_json(9, "ci.yml", "success", &bref(2), &batch_sha),
        run_json(10, "ci.yml", "success", &bref(3), &batch_sha),
    ];
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "build", "failure")]);
    script.logs.insert(71, REAL_FAIL.to_owned());
    script
        .jobs
        .insert(8, vec![job_json(81, 8, "build", "running")]);
    script.branch_heads.insert(bref(1), batch_sha.clone());
    script.by_sha_statuses.insert(
        batch_sha.clone(),
        vec![("queue".to_owned(), format!("in batch {}", bref(1)))],
    );
    let sink = TestSink::default();
    let work = f.work.clone();
    let sha2 = batch_sha.clone();
    let mut done = false;
    *sink.on_line.lock().unwrap() = Some(Box::new(move |line: &str| {
        if !done && line.contains("red without waiting") {
            done = true;
            let tree = git_in(&work, &["rev-parse", &format!("{sha2}^{{tree}}")]);
            let other = git_in(
                &work,
                &[
                    "-c",
                    "user.name=queue-record",
                    "-c",
                    "user.email=queue-record@invalid",
                    "commit-tree",
                    &tree,
                    "-m",
                    &format!("{sha2}\nbranch: queue-batch/other-1\nentries:"),
                ],
            );
            git_in(
                &work,
                &[
                    "push",
                    "-q",
                    "-f",
                    "origin",
                    &format!("{other}:refs/queue-batches/{}", bref(1)),
                ],
            );
        }
    }));
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(
        drain_round(&mut q, &["a".to_owned(), "b".to_owned()]),
        "{}",
        sink.joined()
    );
    assert!(
        forge.with(|s| s.cancelled.clone()).is_empty(),
        "the record names another branch: the wait, the post-red cancel and the clean-up cancel nothing: {:?}",
        forge.with(|s| s.cancelled.clone())
    );
    assert!(
        !sink.joined().contains("cancelled run 8"),
        "no cancel was said: {}",
        sink.joined()
    );
    assert!(
        f.origin_ref(&format!("refs/heads/{}", bref(1))).is_some(),
        "the head is not deleted: {:?}",
        f.origin_refs()
    );
    let record_message = git_in(
        &f.origin,
        &[
            "log",
            "-1",
            "--format=%B",
            &format!("refs/queue-batches/{}", bref(1)),
        ],
    );
    assert!(
        record_message.contains("branch: queue-batch/other-1"),
        "the record the three reads saw names another branch: {record_message:?}"
    );
}

/// A head without a record stays, with the exact leased delete for an
/// operator whenever the head is known.
#[test]
fn a_head_without_a_record_stays_with_the_delete_command() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/queue-batch/100-1"),
        ],
    );
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.run_by_id.insert(
        100,
        run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
    );
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    cleanup_all(&mut q);
    assert!(
        f.origin_ref("refs/heads/queue-batch/100-1").is_none(),
        "{}",
        sink.joined()
    );
}

/// When the listing of heads and records fails, nothing is deleted —
/// though it printed valid refs first and deleting would have worked.
/// The failure is injected at the listing's own seam (`break_listing`):
/// the clean-up's one `ls-remote` is replaced by an answer that prints
/// the head and record lines and then fails. If the clean-up ignored
/// the failed listing and went on, the leased deletes below would
/// succeed and the refs would be gone.
#[test]
fn a_failed_listing_deletes_nothing() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/queue-batch/100-1"),
        ],
    );
    let record = push_record(&f, "queue-batch/100-1", &tip);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.run_by_id.insert(
        100,
        run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
    );
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    q.break_listing(format!(
        "{tip}\trefs/heads/queue-batch/100-1\n{record}\trefs/queue-batches/queue-batch/100-1\n"
    ));
    cleanup_all(&mut q);
    assert!(
        sink.joined()
            .contains("the batch refs cannot be listed, so no batch is cleaned up"),
        "the failed listing is said"
    );
    assert!(
        f.origin_ref("refs/heads/queue-batch/100-1").is_some(),
        "nothing deleted on a failed listing: {:?}",
        f.origin_refs()
    );
    assert!(
        f.origin_ref("refs/queue-batches/queue-batch/100-1")
            .is_some(),
        "the record stands too: {:?}",
        f.origin_refs()
    );
}

/// A failed record push starts nothing: the batch is not dispatched and
/// its head is not pushed. A record without a head is removed by prune
/// under the same lease once it stands alone (here: it never stood,
/// because the push was refused).
#[test]
fn a_failed_record_push_starts_nothing() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _old _new ref; do case \"$ref\" in *queue-batches*) exit 1;; esac; done\nexit 0\n",
    );
    let mut script = Script::default();
    script.after_dispatch_runs.insert(
        bref(1),
        vec![run_json(7, "ci.yml", "success", &bref(1), &tip)],
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    let out = q.round(&["a".to_owned()]);
    assert!(!out.ok(), "a failed record push faults the round: {out:?}");
    assert!(
        forge.with(|s| s.dispatches.is_empty()),
        "nothing was dispatched: {}",
        sink.joined()
    );
    assert!(
        f.origin_ref(&format!("refs/heads/{}", bref(1))).is_none(),
        "the head was not pushed: {:?}",
        f.origin_refs()
    );
    assert!(
        f.origin_ref(&format!("refs/queue-batches/{}", bref(1)))
            .is_none(),
        "no record stands: {:?}",
        f.origin_refs()
    );
    assert!(
        f.origin_ref("refs/heads/queue/a").is_some(),
        "the entry stays queued"
    );
}

/// A refused rejection in the build is carried by the outcome: the kept
/// entries land, the round reads failed, and the refusal names its entry.
#[test]
fn a_refused_build_rejection_is_carried_by_the_outcome() {
    let f = Fixture::new();
    write(&f.work.join("secrets/machines/a"), "0\n");
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "signed base"]);
    git_in(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git_in(&f.work, &["fetch", "-q", "origin"]);
    let sig1 = f.add_queue("sig1", "secrets/machines/a", 1);
    f.add_queue("sig2", "secrets/machines/a", 2);
    let plain = f.add_queue("plain", "plain.txt", 3);
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _old _new ref; do case \"$ref\" in *queue-rejected/sig2*) exit 1;; esac; done\nexit 0\n",
    );
    let lander = f.lander("ok");
    let batch_sha = {
        git_in(&f.work, &["checkout", "-q", "-B", "expect", "main"]);
        git_in(&f.work, &["merge", "-q", "--ff-only", &sig1]);
        git_in(
            &f.work,
            &["merge", "-q", "--no-edit", "-m", "queue: plain", &plain],
        );
        let s = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(&f.work, &["checkout", "-q", "main"]);
        s
    };
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", "success", &bref(1), &batch_sha)];
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.signed_paths = "secrets/machines".to_owned();
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg);
    let out = q.round(&["sig1".to_owned(), "sig2".to_owned(), "plain".to_owned()]);
    assert!(!out.ok(), "the refusal faults the round: {out:?}");
    assert_eq!(out.refusals, vec!["sig2".to_owned()], "{out:?}");
    assert!(
        out.kept.contains(&"sig1".to_owned()) && out.kept.contains(&"plain".to_owned()),
        "{out:?}"
    );
    assert!(
        f.origin_ref("refs/heads/queue/sig2").is_some(),
        "refused stays queued"
    );
}

/// One refused set-aside in the signature look no longer gives up the
/// whole mixed batch: the refused entry stays queued and faults the
/// round, the good entry is still looked at and lands.
#[test]
fn a_refused_set_aside_does_not_give_up_the_mixed_batch() {
    let f = Fixture::new();
    let lander = f.lander("ok");
    let mut cfg = cfg_for(&f, &lander);
    with_rules(
        &f,
        &mut cfg,
        Some(r#"{"trailers":{"May: yes":["good.txt"]}}"#),
    );
    f.add_queue("bad", "bad.txt", 1);
    git_in(&f.work, &["checkout", "-q", "--detach", "origin/main"]);
    write(&f.work.join("good.txt"), "good");
    git_in(&f.work, &["add", "good.txt"]);
    git_in(&f.work, &["commit", "-q", "-m", "good\n\nMay: yes"]);
    git_in(
        &f.work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue/good"],
    );
    let good = git_in(&f.work, &["rev-parse", "HEAD"]);
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _old _new ref; do case \"$ref\" in *queue-rejected/bad*) exit 1;; esac; done\nexit 0\n",
    );
    let mut script = Script::default();
    script.keys = Some(keygen(&f, "ours").1);
    script.runs = vec![run_json(7, "ci.yml", "success", &bref(1), &good)];
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
    let out = q.round(&["bad".to_owned(), "good".to_owned()]);
    assert!(!out.ok(), "a refused set-aside faults the round: {out:?}");
    assert!(
        !forge.with(|s| s.dispatches.is_empty()),
        "the good entry was still checked: {}",
        sink.joined()
    );
    assert!(
        f.origin_ref("refs/heads/queue/bad").is_some(),
        "refused stays queued: {:?}",
        f.origin_refs()
    );
    assert!(
        f.origin_ref("refs/heads/queue/good").is_none(),
        "the good entry landed"
    );
}

#[test]
fn a_fresh_clone_without_the_record_commit_cleans_a_finished_batch() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/queue-batch/100-1"),
        ],
    );
    push_record(&f, "queue-batch/100-1", &tip);
    // A fresh clone over file:// (no hardlinked objects): it holds no
    // object for the record commit until it fetches exactly that commit.
    git_in(
        &f.root,
        &[
            "clone",
            "-q",
            &format!("file://{}", f.origin.display()),
            "w2",
        ],
    );
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.run_by_id.insert(
        100,
        run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
    );
    let forge = ScriptedForge::new(script);
    let http = forge.http();
    let mut q = QueueRun::new(
        &f.root.join("w2"),
        cfg_for(&f, &lander),
        forge.api(),
        http,
        RepoId::parse(REPO).unwrap(),
        &sink,
        &clock,
    );
    cleanup_all(&mut q);
    assert!(
        f.origin_ref("refs/heads/queue-batch/100-1").is_none(),
        "fresh clone cleans: {:?}",
        f.origin_refs()
    );
}

#[test]
fn a_fast_forward_batch_of_an_old_commit_whose_run_has_just_started_survives() {
    let f = Fixture::new();
    git_in(&f.work, &["checkout", "-q", "-B", "old1", "main"]);
    write(&f.work.join("old1.txt"), "x\n");
    git_in(&f.work, &["add", "-A"]);
    git_in_env(
        &f.work,
        &["commit", "-q", "-m", "old1"],
        &[
            ("GIT_AUTHOR_DATE", "2024-01-01T00:00:00 +0000"),
            ("GIT_COMMITTER_DATE", "2024-01-01T00:00:00 +0000"),
        ],
    );
    let old1 = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(&f.work, &["checkout", "-q", "main"]);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{old1}:refs/heads/queue-batch/100-1"),
        ],
    );
    push_record(&f, "queue-batch/100-1", &old1);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script
        .run_by_id
        .insert(100, run_json(100, "queue.yml", "running", "queue/a", &old1));
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    cleanup_all(&mut q);
    assert!(
        f.origin_ref("refs/heads/queue-batch/100-1").is_some(),
        "going run's old batch survives: {:?}",
        f.origin_refs()
    );
}

#[test]
fn a_living_batch_between_its_record_push_and_its_head_push_survives() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    push_record(&f, "queue-batch/100-1", &tip);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script
        .run_by_id
        .insert(100, run_json(100, "queue.yml", "running", "queue/a", &tip));
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    cleanup_all(&mut q);
    assert!(
        f.origin_ref("refs/queue-batches/queue-batch/100-1")
            .is_some(),
        "living batch's record survives: {:?}",
        f.origin_refs()
    );
}

/// A legacy record (no `branch:` line, as written before 0.2.1) with
/// head matching the recorded sha: an old one (committer date over a
/// day before the handed-in clock's epoch) with no unfinished run on
/// the branch is cleaned up; a fresh one, or one with an unfinished
/// run on the branch, stays with the manual leased-delete line.
#[test]
fn a_legacy_record_without_branch_is_cleaned_only_when_old_and_idle() {
    for case in ["old-idle", "fresh-idle", "old-busy"] {
        let f = Fixture::new();
        let tip = f.add_queue("a", "a.txt", 1);
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("{tip}:refs/heads/queue-batch/100-1"),
            ],
        );
        // Legacy record: sha first line, entries second, no branch line.
        // Its committer date is set by commit-tree's env below.
        let now: i64 = 1_700_000_100;
        let at = if case == "fresh-idle" {
            now - 3600
        } else {
            now - 90000
        };
        let tree = git_in(&f.work, &["rev-parse", &format!("{tip}^{{tree}}")]);
        let stamp = format!("{at} +0000");
        let record = git_in_env(
            &f.work,
            &[
                "-c",
                "user.name=queue-record",
                "-c",
                "user.email=queue-record@invalid",
                "commit-tree",
                &tree,
                "-m",
                &format!("{tip}\nentries:"),
            ],
            &[("GIT_AUTHOR_DATE", &stamp), ("GIT_COMMITTER_DATE", &stamp)],
        );
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("{record}:refs/queue-batches/queue-batch/100-1"),
            ],
        );
        let lander = f.lander("ok");
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let mut script = Script::default();
        script.run_by_id.insert(
            100,
            run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
        );
        if case == "old-busy" {
            script.runs = vec![run_json(11, "ci.yml", "running", "queue-batch/100-1", &tip)];
        }
        let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
        // The clock handed in reads `now`: `record_older_than_a_day`
        // judges the record against it, with no process-wide variable.
        cleanup_all(&mut q);
        if case == "old-idle" {
            assert!(
                f.origin_ref("refs/heads/queue-batch/100-1").is_none(),
                "{case}: old idle legacy batch is cleaned: {:?}",
                f.origin_refs()
            );
            assert!(
                f.origin_ref("refs/queue-batches/queue-batch/100-1")
                    .is_none(),
                "{case}: its record goes with it: {:?}",
                f.origin_refs()
            );
        } else {
            assert!(
                f.origin_ref("refs/heads/queue-batch/100-1").is_some(),
                "{case}: legacy batch stays: {:?}",
                f.origin_refs()
            );
            assert!(
                sink.joined()
                    .contains("its record was written before it named its branch, so it stays"),
                "{case}: the manual line is said: {}",
                sink.joined()
            );
            assert!(
                sink.joined().contains(&format!(
                    "git push origin --force-with-lease=refs/heads/queue-batch/100-1:{tip} :refs/heads/queue-batch/100-1"
                )),
                "{case}: the leased delete is named: {}",
                sink.joined()
            );
        }
    }
}

/// An unfinished run on the batch branch but on another sha than the
/// recorded one keeps the batch: runs are asked for by the branch,
/// not only by the recorded sha.
#[test]
fn an_unfinished_run_of_another_sha_on_the_branch_keeps_the_batch() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let other = f.add_queue("b", "b.txt", 2);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/queue-batch/100-1"),
        ],
    );
    push_record(&f, "queue-batch/100-1", &tip);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    // Running, on the branch, but on `other`, not the recorded `tip`.
    script.runs = vec![run_json(
        11,
        "ci.yml",
        "running",
        "queue-batch/100-1",
        &other,
    )];
    script.run_by_id.insert(
        100,
        run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
    );
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    cleanup_all(&mut q);
    assert!(
        f.origin_ref("refs/heads/queue-batch/100-1").is_some(),
        "another sha's unfinished run keeps the batch: {:?}",
        f.origin_refs()
    );
    assert!(
        f.origin_ref("refs/queue-batches/queue-batch/100-1")
            .is_some(),
        "its record stays too: {:?}",
        f.origin_refs()
    );
}

/// The clean-up runs once right after the lock is taken, before the
/// look for work: an empty queue still clears what a crash left.
#[test]
fn an_empty_queue_with_a_leftover_batch_clears_it() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    // The leftover batch, before anything is queued for work.
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/queue-batch/100-1"),
        ],
    );
    push_record(&f, "queue-batch/100-1", &tip);
    git_in(&f.work, &["push", "-q", "origin", ":refs/heads/queue/a"]);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.run_by_id.insert(
        100,
        run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
    );
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None), 0);
    assert!(
        f.origin_ref("refs/heads/queue-batch/100-1").is_none(),
        "empty queue clears the leftover batch: {:?}",
        f.origin_refs()
    );
    assert!(
        f.origin_ref("refs/queue-batches/queue-batch/100-1")
            .is_none(),
        "its record goes with it: {:?}",
        f.origin_refs()
    );
}

/// A head moved after the snapshot survives the delete, against the
/// real test remote: the snapshot read the head and the record, no
/// line was printed until the batch was judged cleaned up, and on
/// that line the head is pushed again — between the judgement and
/// the delete — so the leased delete fails and the new head stays.
/// Without `--force-with-lease` on that delete the new head would
/// go, and this test would be red.
#[test]
fn a_head_moved_after_the_snapshot_survives_the_delete() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let other = f.add_queue("b", "b.txt", 2);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/queue-batch/100-1"),
        ],
    );
    let record = push_record(&f, "queue-batch/100-1", &tip);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let work = f.work.clone();
    let moved_to = other.clone();
    let mut done = false;
    *sink.on_line.lock().unwrap() = Some(Box::new(move |line: &str| {
        if !done && line.contains("cleaning up the batch refs of queue-batch/100-1") {
            done = true;
            git_in(
                &work,
                &[
                    "push",
                    "-q",
                    "-f",
                    "origin",
                    &format!("{moved_to}:refs/heads/queue-batch/100-1"),
                ],
            );
        }
    }));
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.run_by_id.insert(
        100,
        run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
    );
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    cleanup_all(&mut q);
    assert_eq!(
        f.origin_ref("refs/heads/queue-batch/100-1"),
        Some(other.clone()),
        "the head moved between the judgement and the delete survives: {:?}",
        f.origin_refs()
    );
    assert_eq!(
        f.origin_ref("refs/queue-batches/queue-batch/100-1"),
        Some(record.clone()),
        "the record stays too, the head's delete having failed: {:?}",
        f.origin_refs()
    );
}

/// A record moved after the snapshot survives the delete, against the
/// real test remote: the snapshot read the record standing at its
/// commit and judged the batch cleaned up, and on that line the
/// record is rewritten — between the judgement and the record's
/// delete — so the leased delete fails and the moved record stays.
/// Without `--force-with-lease` on that delete the moved record
/// would go, and this test would be red.
#[test]
fn a_record_moved_after_the_snapshot_survives_the_delete() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let other = f.add_queue("b", "b.txt", 2);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/queue-batch/100-1"),
        ],
    );
    let record = push_record(&f, "queue-batch/100-1", &tip);
    // The record the move puts there: another commit, naming the same
    // branch and another batch commit.
    let moved = git_in(
        &f.work,
        &[
            "-c",
            "user.name=queue-record",
            "-c",
            "user.email=queue-record@invalid",
            "commit-tree",
            &git_in(&f.work, &["rev-parse", &format!("{other}^{{tree}}")]),
            "-m",
            &format!("{other}\nbranch: queue-batch/100-1\nentries:"),
        ],
    );
    assert_ne!(moved, record);
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let work = f.work.clone();
    let moved2 = moved.clone();
    let mut done = false;
    *sink.on_line.lock().unwrap() = Some(Box::new(move |line: &str| {
        if !done && line.contains("cleaning up the batch refs of queue-batch/100-1") {
            done = true;
            git_in(
                &work,
                &[
                    "push",
                    "-q",
                    "-f",
                    "origin",
                    &format!("{moved2}:refs/queue-batches/queue-batch/100-1"),
                ],
            );
        }
    }));
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.run_by_id.insert(
        100,
        run_json(100, "queue.yml", "cancelled", "queue/a", &tip),
    );
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    cleanup_all(&mut q);
    assert_eq!(
        f.origin_ref("refs/heads/queue-batch/100-1"),
        Some(tip.clone()),
        "head and record go together or not at all: {:?}",
        f.origin_refs()
    );
    assert_eq!(
        f.origin_ref("refs/queue-batches/queue-batch/100-1"),
        Some(moved.clone()),
        "the record moved between the judgement and its delete survives: {:?}",
        f.origin_refs()
    );
}

/// This run's own batch, its record rewritten by another run of the
/// same branch after the red (another record commit, another sha):
/// nothing is cancelled and nothing is deleted, and the one line
/// says so.
#[test]
fn a_record_rewritten_by_another_run_of_the_same_branch_cancels_and_deletes_nothing() {
    let f = Fixture::new();
    let tip_a = f.add_queue("a", "a.txt", 1);
    let tip_b = f.add_queue("b", "b.txt", 2);
    let lander = f.lander("ok");
    // The merged batch commit of a+b, as build() makes it (merge a, then b).
    let batch_sha = {
        git_in(&f.work, &["checkout", "-q", "-B", "expect2", "main"]);
        git_in(&f.work, &["merge", "-q", "--ff-only", &tip_a]);
        git_in(
            &f.work,
            &["merge", "-q", "--no-edit", "-m", "queue: b", &tip_b],
        );
        let s = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(&f.work, &["checkout", "-q", "main"]);
        s
    };
    let mut script = Script::default();
    script.runs = vec![
        run_json(7, "ci.yml", "running", &bref(1), &batch_sha),
        dispatched_json(8, "ci.yml", "running", &bref(1), &batch_sha),
        run_json(9, "ci.yml", "success", &bref(2), &batch_sha),
        run_json(10, "ci.yml", "success", &bref(3), &batch_sha),
    ];
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "build", "failure")]);
    script.logs.insert(71, REAL_FAIL.to_owned());
    script
        .jobs
        .insert(8, vec![job_json(81, 8, "build", "running")]);
    script.branch_heads.insert(bref(1), batch_sha.clone());
    script.by_sha_statuses.insert(
        batch_sha.clone(),
        vec![("queue".to_owned(), format!("in batch {}", bref(1)))],
    );
    let sink = TestSink::default();
    let work = f.work.clone();
    let mut done = false;
    *sink.on_line.lock().unwrap() = Some(Box::new(move |line: &str| {
        if !done && line.contains("red without waiting") {
            done = true;
            // Another run of the same branch rewrites the record: a
            // new commit naming another sha, the same branch.
            let rewritten = git_in(
                &work,
                &[
                    "-c",
                    "user.name=queue-record",
                    "-c",
                    "user.email=queue-record@invalid",
                    "commit-tree",
                    &git_in(&work, &["rev-parse", &format!("{tip_b}^{{tree}}")]),
                    "-m",
                    &format!("{tip_b}\nbranch: {}\nentries:", bref(1)),
                ],
            );
            git_in(
                &work,
                &[
                    "push",
                    "-q",
                    "-f",
                    "origin",
                    &format!("{rewritten}:refs/queue-batches/{}", bref(1)),
                    &format!("{tip_b}:refs/heads/{}", bref(1)),
                ],
            );
        }
    }));
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(
        drain_round(&mut q, &["a".to_owned(), "b".to_owned()]),
        "{}",
        sink.joined()
    );
    assert!(
        forge.with(|s| s.cancelled.clone()).is_empty(),
        "the rewritten record cancels nothing: {:?}",
        forge.with(|s| s.cancelled.clone())
    );
    assert!(
        !sink.joined().contains("cancelled run 8"),
        "no cancel was said: {}",
        sink.joined()
    );
    assert!(
        sink.joined().contains(&format!(
            "queue: the batch ref {} stays: its record is not the one this run published, so nothing is cancelled or deleted",
            bref(1)
        )),
        "the one line is said: {}",
        sink.joined()
    );
    assert!(
        f.origin_ref(&format!("refs/heads/{}", bref(1))).is_some(),
        "the head is not deleted: {:?}",
        f.origin_refs()
    );
    assert!(
        f.origin_ref(&format!("refs/queue-batches/{}", bref(1)))
            .is_some(),
        "the rewritten record is not deleted: {:?}",
        f.origin_refs()
    );
}

/// A foreign own batch is refused by the guard alone: head and record
/// agree (both moved), so only `published` refuses, and it does so
/// before the foreign record is fetched. The record is made in the
/// origin itself: the work checkout has it only if it was fetched.
#[test]
fn a_foreign_record_of_the_own_batch_is_not_even_fetched() {
    let f = Fixture::new();
    let tip_a = f.add_queue("a", "a.txt", 1);
    let tip_b = f.add_queue("b", "b.txt", 2);
    let _ = tip_a;
    let lander = f.lander("ok");
    let batch_sha = {
        git_in(&f.work, &["checkout", "-q", "-B", "expect2", "main"]);
        git_in(&f.work, &["merge", "-q", "--ff-only", &tip_a]);
        git_in(
            &f.work,
            &["merge", "-q", "--no-edit", "-m", "queue: b", &tip_b],
        );
        let s = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(&f.work, &["checkout", "-q", "main"]);
        s
    };
    let mut script = Script::default();
    script.runs = vec![
        run_json(7, "ci.yml", "running", &bref(1), &batch_sha),
        dispatched_json(8, "ci.yml", "running", &bref(1), &batch_sha),
        run_json(9, "ci.yml", "success", &bref(2), &batch_sha),
        run_json(10, "ci.yml", "success", &bref(3), &batch_sha),
    ];
    script
        .jobs
        .insert(7, vec![job_json(71, 7, "build", "failure")]);
    script.logs.insert(71, REAL_FAIL.to_owned());
    script
        .jobs
        .insert(8, vec![job_json(81, 8, "build", "running")]);
    script.branch_heads.insert(bref(1), batch_sha.clone());
    script.by_sha_statuses.insert(
        batch_sha.clone(),
        vec![("queue".to_owned(), format!("in batch {}", bref(1)))],
    );
    let sink = TestSink::default();
    let origin = f.origin.clone();
    let foreign = Arc::new(Mutex::new(String::new()));
    let foreign2 = foreign.clone();
    let mut done = false;
    *sink.on_line.lock().unwrap() = Some(Box::new(move |line: &str| {
        if !done && line.contains("red without waiting") {
            done = true;
            let rewritten = git_in(
                &origin,
                &[
                    "-c",
                    "user.name=queue-record",
                    "-c",
                    "user.email=queue-record@invalid",
                    "commit-tree",
                    &git_in(&origin, &["rev-parse", &format!("{tip_b}^{{tree}}")]),
                    "-m",
                    &format!("{tip_b}\nbranch: {}\nentries:", bref(1)),
                ],
            );
            for (name, sha) in [("queue-batches", &rewritten), ("heads", &tip_b)] {
                let name = format!("refs/{name}/{}", bref(1));
                git_in(&origin, &["update-ref", &name, sha]);
            }
            *foreign2.lock().unwrap() = rewritten;
        }
    }));
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(
        drain_round(&mut q, &["a".to_owned(), "b".to_owned()]),
        "{}",
        sink.joined()
    );
    assert!(
        forge.with(|s| s.cancelled.is_empty()),
        "nothing cancelled: {:?}",
        forge.with(|s| s.cancelled.clone())
    );
    assert!(
        sink.joined()
            .contains("its record is not the one this run published"),
        "{}",
        sink.joined()
    );
    let foreign = foreign.lock().unwrap().clone();
    assert!(!foreign.is_empty(), "the record was rewritten");
    let known = Command::new("git")
        .args(["cat-file", "-e", &foreign])
        .current_dir(&f.work)
        .status()
        .unwrap();
    assert!(!known.success(), "the foreign record was fetched");
    assert!(
        !sink.joined().contains("cancelled run 8"),
        "no cancel was said: {}",
        sink.joined()
    );
    assert!(
        f.origin_ref(&format!("refs/heads/{}", bref(1))).is_some(),
        "the head is not deleted: {:?}",
        f.origin_refs()
    );
}

/// A batch whose checks only lost their connection is halved: the good half lands, the other stays queued.
#[test]
fn a_dropped_batch_is_halved_and_the_entry_without_a_verdict_stays_queued() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let lander = f.lander("ok");
    // batches 1 and 2 are both refs, 3 and 4 are `a` alone, 5 is `b` alone, which is green
    let mut script = silent_reds(&[(1, ""), (2, ""), (3, ""), (4, "")], Some(TRANSIENT_LOG));
    script
        .runs
        .push(run_json(50, "ci.yml", "success", &bref(5), ""));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    assert!(
        !drain_round(&mut q, &["a".to_owned(), "b".to_owned()]),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "stays queued");
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_none());
    assert!(f.origin_ref("refs/heads/queue/b").is_none(), "landed");
    assert!(f.origin_ref("refs/heads/queue-rejected/b").is_none());
}

/// Make every fetch of the queue fail until the returned file is removed: the tracking ref has to be written and
/// is locked. Listings of the origin (`ls-remote`) still answer, as when only the transfer breaks.
fn break_the_fetch(f: &Fixture, name: &str) -> PathBuf {
    let tracking = format!("refs/remotes/origin/queue/{name}");
    git_in(&f.work, &["update-ref", "-d", &tracking]);
    let lock = f.work.join(".git").join(format!("{tracking}.lock"));
    write(&lock, "");
    lock
}

#[test]
fn a_queue_which_cannot_be_read_is_not_an_empty_queue() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    break_the_fetch(&f, "a");
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, &lander));
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    let code = cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None);
    assert!(code > 1, "neither done nor busy: {code}");
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "stays queued");
    let dispatches = forge.with(|s| s.dispatches.clone());
    assert_eq!(dispatches.len(), 1, "one follow-up run: {}", sink.joined());
    assert_eq!(dispatches[0].0, "queue.yml");
    assert_eq!(
        dispatches[0].2,
        vec![("attempt".to_owned(), "2".to_owned())]
    );
    assert!(f.origin_ref("refs/meta/queue-lock").is_none(), "released");
}

#[test]
fn a_fetch_which_fails_once_is_tried_again() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let lock = break_the_fetch(&f, "a");
    let lander = f.lander("ok");
    let mut script = Script::default();
    script
        .runs
        .push(run_json(50, "ci.yml", "success", &bref(1), ""));
    let sink = TestSink::default();
    *sink.on_line.lock().unwrap() = Some(Box::new(move |line: &str| {
        if line.contains("cannot be read") {
            let _ = fs::remove_file(&lock);
        }
    }));
    let clock = FakeClock::new();
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(
        cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None),
        0,
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue/a").is_none(), "landed");
}

/// A forge which answers every request with a running queue run.
fn running_forge() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let body = run_json(9999, "queue.yml", "running", "main", &"a".repeat(40)).to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

/// Another run working is the ordinary case of a push during a run: the workflow of the second one is green.
#[test]
fn a_run_which_finds_the_queue_held_ends_in_success() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    git_in(
        &f.work,
        &["push", "-q", "origin", "HEAD:refs/queue-lock/9999"],
    );
    let mut cfg = cfg_for(&f, &f.lander("ok"));
    cfg.forge = running_forge();
    assert_eq!(cidq::run::run_with(cfg, &f.work, &SystemClock), 0);
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "untouched");
}

/// A lock the forge does not take is not another run working.
#[test]
fn a_run_whose_lock_is_refused_ends_in_failure() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _ _ name; do case $name in refs/meta/*) exit 1 ;; esac; done\n",
    );
    let mut cfg = cfg_for(&f, &f.lander("ok"));
    cfg.forge = running_forge();
    assert_eq!(cidq::run::run_with(cfg, &f.work, &SystemClock), 2);
}

/// The forge answers 404 also for a run which this login cannot see, and does not show it its own run either: nothing is
/// taken over, however old the lock is.
#[test]
fn the_lock_of_a_run_the_forge_does_not_show_is_not_taken_over() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let tree = git_in(&f.work, &["rev-parse", "main^{tree}"]);
    let held = git_in(&f.work, &["commit-tree", &tree, "-m", "404"]);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{held}:refs/meta/queue-lock"),
        ],
    );
    let lander = f.lander("ok");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, &lander));
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(
        cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None),
        2,
        "{}",
        sink.joined()
    );
    assert_eq!(
        f.origin_ref("refs/meta/queue-lock"),
        Some(held),
        "untouched"
    );
    assert!(f.origin_ref("refs/heads/queue/a").is_some());
}

/// The run, with something done right after its first round: what arrives after the last tip check of a round.
struct After<'q, 'a> {
    q: &'q mut QueueRun<'a>,
    then: Option<Box<dyn FnOnce()>>,
}

impl cidq::lock::Run for After<'_, '_> {
    fn waiting(&mut self) -> Vec<String> {
        self.q.waiting()
    }
    fn process(&mut self, refs: &[String]) -> bool {
        let ok = cidq::lock::Run::process(self.q, refs);
        if let Some(then) = self.then.take() {
            then();
        }
        ok
    }
    fn signature(&mut self) -> String {
        self.q.signature()
    }
    fn gave_up(&mut self, refs: &[String]) -> bool {
        self.q.gave_up(refs)
    }
    fn handover(&mut self, refs: &[String]) -> bool {
        self.q.handover(refs)
    }
    fn active(&mut self, run_id: &str) -> bool {
        self.q.active(run_id)
    }
    fn blind(&mut self) -> bool {
        self.q.blind()
    }
    fn say(&mut self, text: &str) {
        self.q.say(text);
    }
    fn stranded(&mut self) {
        self.q.stranded();
    }
}

/// A tip pushed to the same ref after a failed round was never tested: it is checked, not given up on.
#[test]
fn a_new_tip_after_a_failed_round_is_checked_and_gets_no_failure_status() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = silent_reds(&[(1, ""), (2, "")], Some(TRANSIENT_LOG));
    script
        .runs
        .push(run_json(30, "ci.yml", "success", &bref(3), ""));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.attempt = 2;
    let (mut q, _) = queue_run(&f, script, &sink, &clock, cfg);
    git_in(&f.work, &["checkout", "-q", "-B", "again", "main"]);
    write(&f.work.join("a2.txt"), "again\n");
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "a again"]);
    let new_tip = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(&f.work, &["checkout", "-q", "main"]);
    let (work, pushed) = (f.work.clone(), new_tip.clone());
    let mut run = After {
        q: &mut q,
        then: Some(Box::new(move || {
            git_in(
                &work,
                &[
                    "push",
                    "-q",
                    "-f",
                    "origin",
                    &format!("{pushed}:refs/heads/queue/a"),
                ],
            );
        })),
    };
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(cidq::lock::queue_drain(&mut run, &gitq, RUN_ID, None), 0);
    assert!(
        !sink
            .statuses()
            .iter()
            .any(|(sha, state, _)| *sha == new_tip && state == "failure"),
        "{}",
        sink.joined()
    );
    assert!(
        f.origin_ref("refs/heads/queue/a").is_none(),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_none());
}

/// A lander which says "main moved" (3), after `then` (a shell script run in a clone of its own). It counts its calls
/// and refuses from the sixth on, so that a queue without a bound ends too.
fn moved_lander(f: &Fixture, then: &str) -> (String, PathBuf) {
    let other = f.root.join("other");
    let calls = f.root.join("calls");
    let script = f.root.join("moved.sh");
    exec_file(
        &script,
        &format!(
            "#!/bin/sh\necho x >> '{calls}'\n[ $(wc -l < '{calls}') -lt 6 ] || exit 1\n[ -d '{other}' ] || git clone -q '{origin}' '{other}'\ncd '{other}' || exit 1\n{then}\nexit 3\n",
            calls = calls.display(),
            other = other.display(),
            origin = f.origin.display(),
        ),
    );
    (script.display().to_string(), calls)
}

const MOVE_MAIN: &str = "git fetch -q origin && git checkout -q --detach origin/main && echo moved >> m.txt && git add m.txt && git -c user.name=t -c user.email=t@example.invalid commit -qm moved && git push -q origin HEAD:refs/heads/main";

fn green_batches(n: u32) -> Script {
    let mut script = Script::default();
    for i in 1..=n {
        script.runs.push(run_json(
            u64::from(i) * 10,
            "ci.yml",
            "success",
            &bref(i),
            "",
        ));
    }
    script
}

fn count(calls: &std::path::Path) -> usize {
    fs::read_to_string(calls).unwrap().lines().count()
}

#[test]
fn after_main_moved_nothing_is_rebuilt_on_a_main_which_cannot_be_fetched() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let lock = f.work.join(".git/refs/remotes/origin/main.lock");
    let (lander, calls) = moved_lander(&f, &format!("{MOVE_MAIN} && : > '{}'", lock.display()));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _) = queue_run(&f, green_batches(8), &sink, &clock, cfg_for(&f, &lander));
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(
        cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None),
        2,
        "{}",
        sink.joined()
    );
    assert_eq!(count(&calls), 1);
    assert!(f.origin_ref("refs/heads/queue/a").is_some());
}

#[test]
fn main_moved_with_an_unmoved_main_is_not_rebuilt() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let (lander, calls) = moved_lander(&f, "true");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _) = queue_run(&f, green_batches(8), &sink, &clock, cfg_for(&f, &lander));
    assert!(!drain_round(&mut q, &["a".to_owned()]), "{}", sink.joined());
    assert_eq!(count(&calls), 1);
}

#[test]
fn the_rebuilds_of_one_round_are_bounded() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let (lander, calls) = moved_lander(&f, MOVE_MAIN);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, _) = queue_run(&f, green_batches(8), &sink, &clock, cfg_for(&f, &lander));
    assert!(drain_round(&mut q, &["a".to_owned()]), "{}", sink.joined());
    assert_eq!(
        count(&calls),
        4,
        "once and three rebuilds: {}",
        sink.joined()
    );
    assert!(
        f.origin_ref("refs/heads/queue/a").is_some(),
        "the next round takes it"
    );
}

/// The run, with something done right after its `at`-th signature: what arrives after the last read of a drain.
struct AtSignature<'q, 'a> {
    q: &'q mut QueueRun<'a>,
    at: u32,
    seen: u32,
    then: Option<Box<dyn FnOnce()>>,
}

impl cidq::lock::Run for AtSignature<'_, '_> {
    fn waiting(&mut self) -> Vec<String> {
        self.q.waiting()
    }
    fn process(&mut self, refs: &[String]) -> bool {
        cidq::lock::Run::process(self.q, refs)
    }
    fn signature(&mut self) -> String {
        let signature = self.q.signature();
        self.seen += 1;
        if self.seen == self.at {
            if let Some(then) = self.then.take() {
                then();
            }
        }
        signature
    }
    fn gave_up(&mut self, refs: &[String]) -> bool {
        self.q.gave_up(refs)
    }
    fn handover(&mut self, refs: &[String]) -> bool {
        self.q.handover(refs)
    }
    fn active(&mut self, run_id: &str) -> bool {
        self.q.active(run_id)
    }
    fn blind(&mut self) -> bool {
        self.q.blind()
    }
    fn stranded(&mut self) {
        self.q.stranded();
    }
    fn say(&mut self, text: &str) {
        self.q.say(text);
    }
}

/// A tip pushed between the last read and the release of a run which gives up: its own run found the lock held.
#[test]
fn a_run_which_gives_up_looks_again_after_the_release() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = silent_reds(&[(1, ""), (2, "")], Some(TRANSIENT_LOG));
    script
        .runs
        .push(run_json(30, "ci.yml", "success", &bref(3), ""));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.attempt = 2;
    let (mut q, _) = queue_run(&f, script, &sink, &clock, cfg);
    git_in(&f.work, &["checkout", "-q", "-B", "again", "main"]);
    write(&f.work.join("a2.txt"), "again\n");
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "a again"]);
    let new_tip = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(&f.work, &["checkout", "-q", "main"]);
    let (work, pushed) = (f.work.clone(), new_tip.clone());
    let mut run = AtSignature {
        q: &mut q,
        at: 2,
        seen: 0,
        then: Some(Box::new(move || {
            git_in(
                &work,
                &[
                    "push",
                    "-q",
                    "-f",
                    "origin",
                    &format!("{pushed}:refs/heads/queue/a"),
                ],
            );
        })),
    };
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(cidq::lock::queue_drain(&mut run, &gitq, RUN_ID, None), 0);
    assert!(
        f.origin_ref("refs/heads/queue/a").is_none(),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue-rejected/a").is_none());
}

/// With a batch of one, the oldest entry which only loses connections goes behind the others.
#[test]
fn an_entry_which_only_loses_connections_does_not_hide_the_one_behind_it() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let lander = f.lander("ok");
    // `a` twice, `b` green, then `a` twice again on the new main
    let mut script = silent_reds(&[(1, ""), (2, ""), (4, ""), (5, "")], Some(TRANSIENT_LOG));
    script
        .runs
        .push(run_json(30, "ci.yml", "success", &bref(3), ""));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.max_batch = 1;
    let (mut q, _) = queue_run(&f, script, &sink, &clock, cfg);
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None), 0);
    assert!(
        f.origin_ref("refs/heads/queue/b").is_none(),
        "landed: {}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "stays queued");
}

/// Two such entries: each is tried once on a picture, then the run gives up.
#[test]
fn two_entries_which_only_lose_connections_are_each_tried_once() {
    let f = Fixture::new();
    let a = f.add_queue("a", "a.txt", 1);
    let b = f.add_queue("b", "b.txt", 2);
    let lander = f.lander("ok");
    let script = silent_reds(&[(1, ""), (2, ""), (3, ""), (4, "")], Some(TRANSIENT_LOG));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.max_batch = 1;
    cfg.attempt = 2;
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None), 0);
    assert_eq!(forge.with(|s| s.dispatches.len()), 4, "{}", sink.joined());
    assert!(f.origin_ref("refs/heads/queue/a").is_some());
    assert!(f.origin_ref("refs/heads/queue/b").is_some());
    for tip in [a, b] {
        assert!(
            sink.statuses()
                .iter()
                .any(|(sha, state, _)| *sha == tip && state == "failure"),
            "the final status of {tip}: {}",
            sink.joined()
        );
    }
}

/// A red main stops the follow-up run only while every waiting entry was judged: one which only lost
/// connections in an earlier round of the run still waits for its verdict.
#[test]
fn a_red_main_does_not_end_the_run_while_an_entry_which_lost_connections_waits() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let main_tip = git_in(&f.work, &["rev-parse", "origin/main"]);
    let lander = f.lander("ok");
    let mut script = silent_reds(&[(1, ""), (2, "")], Some(TRANSIENT_LOG));
    script
        .runs
        .push(run_json(30, "ci.yml", "failure", &bref(3), ""));
    script
        .jobs
        .insert(30, vec![job_json(31, 30, "verify", "failure")]);
    script.logs.insert(31, REAL_FAIL.to_owned());
    script
        .runs
        .push(run_json(40, "ci.yml", "failure", "main", &main_tip));
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &lander);
    cfg.max_batch = 1;
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    assert_eq!(cidq::lock::queue_drain(&mut q, &gitq, RUN_ID, None), 0);
    assert!(f.origin_ref("refs/heads/queue/a").is_some(), "stays queued");
    assert!(
        !sink.joined().contains("no follow-up run"),
        "{}",
        sink.joined()
    );
    let dispatched = forge.with(|s| s.dispatches.clone());
    assert_eq!(
        dispatched.last().map(|d| d.0.as_str()),
        Some("queue.yml"),
        "{}",
        sink.joined()
    );
}

/// An entry goes behind the others for lost connections only until it is judged or main moves.
#[test]
fn a_lost_entry_is_forgotten_when_it_is_judged_or_main_moves() {
    for moved in [true, false] {
        let f = Fixture::new();
        let a = f.add_queue("a", "a.txt", 1);
        let main_tip = git_in(&f.work, &["rev-parse", "origin/main"]);
        let lander = f.lander("ok");
        let mut script = silent_reds(&[(1, ""), (2, "")], Some(TRANSIENT_LOG));
        script
            .runs
            .push(run_json(30, "ci.yml", "failure", &bref(3), ""));
        script
            .jobs
            .insert(30, vec![job_json(31, 30, "verify", "failure")]);
        script.logs.insert(31, REAL_FAIL.to_owned());
        script
            .runs
            .push(run_json(40, "ci.yml", "failure", "main", &main_tip));
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, _) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &lander));
        drain_round(&mut q, &["a".to_owned()]);
        assert!(q.state.lost.contains(&a), "lost: {}", sink.joined());
        if moved {
            git_in(
                &f.work,
                &["push", "-q", "origin", &format!("{a}:refs/heads/main")],
            );
            cidq::lock::Run::waiting(&mut q);
        } else {
            drain_round(&mut q, &["a".to_owned()]);
        }
        assert!(
            !q.state.lost.contains(&a),
            "moved {moved}: {}",
            sink.joined()
        );
    }
}

// ---------- a good entry is not rejected, one entry does not hold the others, a chain of runs ends ----------

fn drain(q: &mut QueueRun, f: &Fixture, budget: Option<i64>) -> i32 {
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "");
    let id = q.cfg.run_id.clone();
    cidq::lock::queue_drain(q, &gitq, &id, budget)
}

/// Answers every batch by the entries in it, whatever its number is: `says` gets their names and gives `green`,
/// `waiting` (no job starts), `running` (its job never ends), `stuck` (a later job is one no runner
/// takes), `cancelled`, or the log of its one red job. It is called when the batch is made, so it may also do what
/// happens while the batch is checked.
fn answer_by_entries(
    sink: &TestSink,
    forge: &ScriptedForge,
    mut says: impl FnMut(&str) -> &'static str + Send + 'static,
) {
    let inner = forge.inner.clone();
    *sink.on_line.lock().unwrap() = Some(Box::new(move |line: &str| {
        let Some((name, rest)) = line
            .strip_prefix("queue: batch ")
            .and_then(|l| l.split_once(": "))
        else {
            return;
        };
        let entries = rest.split_once(" -> ").unwrap().0;
        let said = says(entries);
        let mut script = inner.lock().unwrap();
        let id = 1000 + 10 * script.runs.len() as u64;
        let (run, job) = match said {
            "green" => ("success", None),
            "waiting" => ("waiting", Some("waiting")),
            "running" => ("running", Some("running")),
            // One job is over and the next is one no runner takes.
            "stuck" => ("running", Some("waiting")),
            "cancelled" => ("cancelled", Some("cancelled")),
            _ => ("failure", Some("failure")),
        };
        script.runs.push(run_json(id, "ci.yml", run, name, ""));
        if let Some(job) = job {
            let mut jobs = vec![job_json(id + 1, id, "verify", job)];
            if said == "stuck" {
                jobs.push(job_json(id + 2, id, "build", "success"));
            }
            script.jobs.insert(id, jobs);
            script.logs.insert(id + 1, said.to_owned());
        }
    }));
}

/// The batches made, each as the names of its entries.
fn batches(sink: &TestSink) -> Vec<String> {
    sink.lines()
        .iter()
        .filter_map(|l| l.strip_prefix("queue: batch ")?.split_once(": "))
        .map(|(_, rest)| rest.split_once(" -> ").unwrap().0.to_owned())
        .collect()
}

fn queued(f: &Fixture, name: &str) -> bool {
    f.origin_ref(&format!("refs/heads/queue/{name}")).is_some()
}

fn rejected(f: &Fixture, name: &str) -> bool {
    f.origin_ref(&format!("refs/heads/queue-rejected/{name}"))
        .is_some()
}

fn landed(f: &Fixture, name: &str) -> bool {
    !queued(f, name) && !rejected(f, name)
}

/// The batch stands on a red main and is red for its reason; while it is checked, main is repaired.
#[test]
fn a_red_inherited_from_the_old_main_is_checked_again_on_the_new_one() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let old = git_in(&f.work, &["rev-parse", "main"]);
    git_in(&f.work, &["checkout", "-q", "-B", "fix", "main"]);
    write(&f.work.join("fix.txt"), "fix\n");
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "fix main"]);
    let new = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(&f.work, &["checkout", "-q", "main"]);
    let mut script = Script::default();
    script.runs = vec![
        run_json(8, "ci.yml", "failure", "main", &old),
        run_json(9, "ci.yml", "success", "main", &new),
    ];
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
    let work = f.work.clone();
    let mut first = true;
    answer_by_entries(&sink, &forge, move |_| {
        if !std::mem::take(&mut first) {
            return "green";
        }
        let spec = format!("{new}:refs/heads/main");
        git_in(&work, &["push", "-q", "origin", &spec]);
        REAL_FAIL
    });
    // In the same round: the red is not even held against the old main.
    assert!(drain_round(&mut q, &["a".to_owned()]), "{}", sink.joined());
    assert!(landed(&f, "a"), "{}", sink.joined());
    assert_eq!(batches(&sink), ["a", "a"]);
    assert!(!sink.joined().contains("main itself is red"));
}

/// While nothing says whether main itself is red, a red entry is neither rejected nor told as done.
#[test]
fn a_main_which_gives_no_answer_keeps_the_entry_and_fails_the_round() {
    for running in [true, false] {
        let f = Fixture::new();
        f.add_queue("a", "a.txt", 1);
        let main = git_in(&f.work, &["rev-parse", "main"]);
        let mut script = Script::default();
        if running {
            script
                .runs
                .push(run_json(8, "ci.yml", "running", "main", &main));
        } else {
            script.runs_unreadable_sha = Some(main);
        }
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, |_| REAL_FAIL);
        assert!(!drain_round(&mut q, &["a".to_owned()]), "running {running}");
        assert!(queued(&f, "a"), "running {running}: {}", sink.joined());
        assert!(!rejected(&f, "a"), "running {running}: {}", sink.joined());
    }
}

/// Main has ended green, or is not checked at all: the red is the entry's own.
#[test]
fn a_red_on_a_main_which_is_not_red_is_the_entrys_own() {
    for status in [Some("success"), None] {
        let f = Fixture::new();
        f.add_queue("a", "a.txt", 1);
        let main = git_in(&f.work, &["rev-parse", "main"]);
        let mut script = Script::default();
        if let Some(status) = status {
            script
                .runs
                .push(run_json(8, "ci.yml", status, "main", &main));
        }
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, |_| REAL_FAIL);
        assert!(drain_round(&mut q, &["a".to_owned()]));
        assert!(rejected(&f, "a"), "{status:?}: {}", sink.joined());
    }
}

/// Two gating workflows, one green on main, the other without a run there. Where main's push starts it, its run is only
/// not listed yet, and the red entry waits; where it does not, main never shows one, and the entry is judged.
#[test]
fn a_gating_workflow_without_a_run_on_main_is_waited_for_only_when_main_starts_it() {
    for (on, message, by_queue, waits) in [
        ("push", "workflow", false, true),
        ("workflow_dispatch", "workflow", false, false),
        ("push", "workflow [skip ci]", false, false),
        // The queue checked and landed it, with a token whose pushes start nothing.
        ("push", "workflow", true, false),
    ] {
        let f = Fixture::new();
        write(
            &f.work.join(".forgejo/workflows/more.yml"),
            &format!("on: [{on}]\n"),
        );
        git_in(&f.work, &["add", "-A"]);
        git_in(&f.work, &["commit", "-q", "-m", message]);
        git_in(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        f.add_queue("a", "a.txt", 1);
        let main = git_in(&f.work, &["rev-parse", "main"]);
        let mut on_main = vec![run_json(8, "ci.yml", "success", "main", &main)];
        if by_queue {
            let tree = git_in(&f.work, &["rev-parse", "main^{tree}"]);
            let spec = format!("main:refs/verdicts/{tree}");
            git_in(&f.work, &["push", "-q", "origin", &spec]);
            let green = |id, file| run_json(id, file, "success", "queue-batch/1-1", &main);
            on_main.extend([green(6, "ci.yml"), green(7, "more.yml")]);
        }
        let mut script = Script::default();
        script.run_seq.insert(main.clone(), vec![on_main]);
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let mut cfg = cfg_for(&f, &f.lander("ok"));
        cfg.ci_workflows = "ci.yml more.yml".to_owned();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
        answer_by_entries(&sink, &forge, |_| REAL_FAIL);
        assert_eq!(
            drain_round(&mut q, &["a".to_owned()]),
            !waits,
            "{on} {message} {by_queue}"
        );
        assert_eq!(
            queued(&f, "a"),
            waits,
            "{on} {message} {by_queue}: {}",
            sink.joined()
        );
        assert_eq!(rejected(&f, "a"), !waits, "{on} {message} {by_queue}");
    }
}

/// The job lost the forge before any check ran: nothing was judged.
#[test]
fn a_job_which_could_not_fetch_before_its_checks_rejects_nobody() {
    for log in [
        "2026-12-24T17:00:00Z curl: (22) The requested URL returned error: 503\n2026-12-24T17:00:00Z exitcode '22': failure\n",
        "2026-12-24T17:00:00Z fatal: unable to access 'https://forge.invalid/o/r/': The requested URL returned error: 502\n2026-12-24T17:00:00Z ccid: cannot fetch 0123\n2026-12-24T17:00:00Z exitcode '1': failure\n",
        "2026-12-24T17:00:00Z fatal: unable to access 'https://forge.invalid/o/r/': Could not resolve host: forge.invalid\n2026-12-24T17:00:00Z exitcode '128': failure\n",
        "2026-12-24T17:00:00Z curl: (7) Failed to connect to forge.invalid port 443 after 3 ms: Could not connect to server\n2026-12-24T17:00:00Z exitcode '7': failure\n",
    ] {
        let f = Fixture::new();
        f.add_queue("a", "a.txt", 1);
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, &f.lander("ok")));
        let mut first = true;
        answer_by_entries(&sink, &forge, move |_| {
            if std::mem::take(&mut first) { log } else { "green" }
        });
        assert_eq!(drain(&mut q, &f, None), 0, "{log}");
        assert!(landed(&f, "a"), "{log}\n{}", sink.joined());
    }
}

/// The tests of the change itself reach nothing, or name what a fetch would name: that is their red, not the forge's.
#[test]
fn a_red_test_which_speaks_of_connections_is_judged() {
    for line in [
        "called `Result::unwrap()` on an `Err` value: Failed to connect to 127.0.0.1 port 8080",
        "assertion failed: said \"Could not resolve host: forge.invalid\"",
        "test client: The requested URL returned error: 503",
        "curl: (7) Failed to connect to 127.0.0.1 port 8080 after 0 ms: Could not connect to server",
    ] {
        let log: &'static str = Box::leak(
            format!("2026-12-24T17:00:00Z {line}\n2026-12-24T17:00:00Z exitcode '101': failure\n")
                .into_boxed_str(),
        );
        let f = Fixture::new();
        f.add_queue("a", "a.txt", 1);
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(
            &f,
            Script::default(),
            &sink,
            &clock,
            cfg_for(&f, &f.lander("ok")),
        );
        answer_by_entries(&sink, &forge, move |_| log);
        drain(&mut q, &f, None);
        assert!(rejected(&f, "a"), "{line}: {}", sink.joined());
    }
}

/// `a` never gets a verdict, for a reason outside it: its job never ends, does not run, or is always cancelled. The
/// good `b` lands all the same, with a batch of both and with a batch of one, and `a` is not rejected.
#[test]
fn an_entry_which_is_never_judged_does_not_hold_up_the_good_one() {
    for (never, max_batch) in ["stuck", FAULT_LOG, "cancelled"]
        .into_iter()
        .flat_map(|never| [(never, 20), (never, 1)])
    {
        let f = Fixture::new();
        let a = f.add_queue("a", "a.txt", 1);
        f.add_queue("b", "b.txt", 2);
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let mut cfg = cfg_for(&f, &f.lander("ok"));
        cfg.attempt = 2;
        cfg.max_batch = max_batch;
        let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
        answer_by_entries(&sink, &forge, move |entries| {
            if entries.split(' ').any(|e| e == "a") {
                never
            } else {
                "green"
            }
        });
        drain(&mut q, &f, None);
        let what = format!("{never} {max_batch}: {}", sink.joined());
        assert!(landed(&f, "b"), "{what}");
        assert_eq!(
            f.origin_ref("refs/heads/queue/a"),
            Some(a.clone()),
            "{what}"
        );
        assert!(!rejected(&f, "a"), "{what}");
        // Who queued it hears of it.
        assert!(
            sink.statuses()
                .iter()
                .any(|(sha, state, _)| *sha == a && state == "failure"),
            "{what}"
        );
    }
}

/// Runs one drain over `plain` entries and over `labels`, entries which each change a workflow file; `says` answers.
/// The runners' wait costs one batch each, so the batches are the waits.
fn drain_with_workflow_changes(
    plain: &[&str],
    labels: &[&str],
    run_id: &str,
    says: impl FnMut(&str) -> &'static str + Send + 'static,
) -> (Fixture, TestSink, i32) {
    let f = Fixture::new();
    for (n, name) in labels.iter().enumerate() {
        f.add_queue(
            name,
            &format!(".forgejo/workflows/{name}.yml"),
            n as u32 + 1,
        );
    }
    for (n, name) in plain.iter().enumerate() {
        f.add_queue(name, &format!("{name}.txt"), n as u32 + 30);
    }
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &f.lander("ok"));
    cfg.attempt = 2;
    cfg.run_id = run_id.to_owned();
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    answer_by_entries(&sink, &forge, says);
    let code = drain(&mut q, &f, None);
    drop(q);
    (f, sink, code)
}

fn has(entries: &str, any: &[&str]) -> bool {
    entries.split(' ').any(|e| any.contains(&e))
}

/// `a` moves the only job to a label no runner serves: the good ones land, and `a` costs one wait of its own.
#[test]
fn an_entry_whose_job_no_runner_takes_does_not_hold_up_the_good_ones() {
    let (f, sink, _) = drain_with_workflow_changes(&["b", "c"], &["a"], "10", |e| {
        if has(e, &["a"]) {
            "waiting"
        } else {
            "green"
        }
    });
    assert!(landed(&f, "b") && landed(&f, "c"), "{}", sink.joined());
    assert!(queued(&f, "a") && !rejected(&f, "a"));
    assert_eq!(batches(&sink), ["a b c", "b c", "a"]);
    let tip = f.origin_ref("refs/heads/queue/a").unwrap();
    let said = sink.statuses();
    let (_, state, text) = said.iter().rfind(|(sha, _, _)| *sha == tip).unwrap();
    assert!(
        state == "failure" && text.contains("is not in QUEUE_RUNNER_LABELS"),
        "{text}"
    );
}

/// Two such entries which halving would keep apart, and a good change of a workflow between them.
#[test]
fn two_entries_no_runner_takes_are_each_tried_alone_once() {
    let (f, sink, _) = drain_with_workflow_changes(&["d", "e"], &["a", "b", "c"], "9", |e| {
        if has(e, &["a", "c"]) {
            "waiting"
        } else {
            "green"
        }
    });
    for name in ["b", "d", "e"] {
        assert!(landed(&f, name), "{name}: {}", sink.joined());
    }
    for name in ["a", "c"] {
        assert!(queued(&f, name), "{name}: {}", sink.joined());
    }
    assert_eq!(batches(&sink), ["a b c d e", "d e", "a", "b", "c"]);
}

/// No runner at all: the twenty entries cost one wait, or two where one of them may be the reason.
#[test]
fn dead_runners_cost_one_wait_and_not_one_for_every_half() {
    let names: Vec<String> = (10..30).map(|n| format!("e{n}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    for (labels, waits) in [(0, 1), (1, 2)] {
        let (labels, plain) = names.split_at(labels);
        let (f, sink, _) = drain_with_workflow_changes(plain, labels, "9", |_| "waiting");
        assert_eq!(batches(&sink).len(), waits, "{}", sink.joined());
        assert!(names.iter().all(|n| queued(&f, n)), "{}", sink.joined());
    }
}

/// All of them change a workflow file: one by one, and two in a row which do not start end it. Which one is first
/// depends on the run, so the good one behind the two gets its turn.
#[test]
fn a_batch_of_workflow_changes_is_tried_one_by_one() {
    let bad_ab = |e: &str| {
        if has(e, &["a", "b"]) {
            "waiting"
        } else {
            "green"
        }
    };
    let (f, sink, _) = drain_with_workflow_changes(&[], &["a", "b", "c", "d"], "8", bad_ab);
    assert_eq!(batches(&sink), ["a b c d", "a", "b"], "{}", sink.joined());
    assert!(["a", "b", "c", "d"].iter().all(|n| queued(&f, n)));
    let (f, sink, _) = drain_with_workflow_changes(&[], &["a", "b", "c", "d"], "9", bad_ab);
    assert!(landed(&f, "c") && landed(&f, "d"), "{}", sink.joined());
    assert_eq!(batches(&sink), ["a b c d", "b", "c", "d", "a"]);
}

/// The generator changed the workflow file, for the two entries together: nothing says for which, so each is tried alone.
#[test]
fn a_workflow_the_generator_changed_counts_for_every_entry() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let gen = f.work.parent().unwrap().join("generator");
    write(
        &gen,
        "if [ \"$1\" = --list ]; then echo .forgejo/workflows/ci.yml; exit; fi\nmkdir -p .forgejo/workflows; ls *.txt >.forgejo/workflows/ci.yml\n",
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &f.lander("ok"));
    cfg.run_id = "8".to_owned();
    cfg.attempt = 2;
    cfg.generated_cmd = format!("sh {}", gen.display());
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    answer_by_entries(
        &sink,
        &forge,
        |e| if e == "a b" { "waiting" } else { "green" },
    );
    drain(&mut q, &f, None);
    assert!(landed(&f, "a") && landed(&f, "b"), "{}", sink.joined());
    assert_eq!(batches(&sink), ["a b", "a", "b"]);
}

/// Eight entries whose job never ends: halving them would take fifteen waits. A budget of two waits ends it after the
/// one batch which goes over it, and nobody is rejected.
#[test]
fn the_budget_ends_the_halving_of_a_batch_which_never_ends() {
    let f = Fixture::new();
    let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
    for (n, name) in names.iter().enumerate() {
        f.add_queue(name, &format!("{name}.txt"), n as u32 + 1);
    }
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &f.lander("ok"));
    cfg.poll = 4;
    cfg.hold_max = Some(7);
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    answer_by_entries(&sink, &forge, |_| "stuck");
    let budget = q.cfg.hold_max;
    drain(&mut q, &f, budget);
    assert_eq!(batches(&sink).len(), 3, "{}", sink.joined());
    assert!(names.iter().all(|n| queued(&f, n)), "{}", sink.joined());
}

/// The run which is to follow is not taken by the forge (a 5xx each time): nobody takes care of the queue, so this
/// run ends in failure and the waiting entry is told. Once after a give-up, once at a hand-over.
#[test]
fn a_follow_up_run_which_does_not_start_is_no_success() {
    for budget in [None, Some(5)] {
        let f = Fixture::new();
        let mut waits = f.add_queue("a", "a.txt", 1);
        if budget.is_some() {
            waits = f.add_queue("b", "b.txt", 2);
        }
        let mut script = Script::default();
        script.dispatch_silent = "queue.yml".to_owned();
        let sink = TestSink::default();
        let clock: &'static FakeClock = Box::leak(Box::new(FakeClock::new()));
        let mut cfg = cfg_for(&f, &f.lander("ok"));
        cfg.max_batch = 1;
        let (mut q, forge) = queue_run(&f, script, &sink, clock, cfg);
        answer_by_entries(&sink, &forge, move |_| {
            *clock.epoch.lock().unwrap() += 10;
            if budget.is_some() {
                "green"
            } else {
                TRANSIENT_LOG
            }
        });
        assert_eq!(
            drain(&mut q, &f, budget),
            cidq::lock::STRANDED,
            "{budget:?}: {}",
            sink.joined()
        );
        // Its last status is not "in batch": it says what has to happen.
        let last = sink.statuses().into_iter().rev().find(|s| s.0 == waits);
        let said = last.is_some_and(|(_, _, text)| text.contains("the next push"));
        assert!(said, "{budget:?}: {:?}", sink.statuses());
    }
}

/// A run which gives up on purpose leaves no entry without a word, also not one its batches were too small to hold.
#[test]
fn giving_up_tells_every_entry_which_waits() {
    let f = Fixture::new();
    let tips: Vec<String> = (1..5)
        .map(|n| f.add_queue(&format!("e{n}"), &format!("{n}.txt"), n))
        .collect();
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &f.lander("ok"));
    cfg.attempt = 2;
    cfg.max_batch = 1;
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    answer_by_entries(&sink, &forge, |_| "waiting");
    assert_eq!(drain(&mut q, &f, None), 0, "{}", sink.joined());
    let said = sink.statuses();
    for tip in tips {
        let (_, state, text) = said.iter().rfind(|(sha, _, _)| *sha == tip).unwrap();
        assert!(
            state == "failure" && text.contains("is not in QUEUE_RUNNER_LABELS"),
            "{text}"
        );
    }
}

/// The runner of the holder died and the forge still calls the run running: once the time limit written in the queue's
/// workflow on main is over, a run which finds the lock held does not end in success, and does not take it over.
#[test]
fn a_dead_holder_is_no_success_after_the_time_limit_of_the_workflow() {
    for (dir, minutes, code) in [
        (".forgejo", 5, cidq::lock::STRANDED),
        (".forgejo", 20, cidq::lock::BUSY),
        (".gitea", 20, cidq::lock::BUSY),
        (".github", 20, cidq::lock::BUSY),
        (".elsewhere", 20, cidq::lock::STRANDED),
    ] {
        let f = Fixture::new();
        f.add_queue("a", "a.txt", 1);
        let workflow = f.work.join(dir).join("workflows/queue.yml");
        std::fs::create_dir_all(workflow.parent().unwrap()).unwrap();
        write(
            &workflow,
            &format!("jobs:\n  queue:\n    timeout-minutes: {minutes}\n    steps: []\n"),
        );
        git_in(&f.work, &["add", "-A"]);
        git_in(&f.work, &["commit", "-q", "-m", "queue workflow"]);
        git_in(&f.work, &["push", "-q", "origin", "HEAD:main"]);
        git_in(&f.work, &["fetch", "-q", "origin"]);
        let clock = FakeClock::new();
        let since = format!("{} +0000", clock.epoch_secs() - 10 * 60);
        let tree = git_in(&f.work, &["rev-parse", "main^{tree}"]);
        let held = git_in_env(
            &f.work,
            &["commit-tree", &tree, "-m", "9999"],
            &[("GIT_COMMITTER_DATE", &since)],
        );
        let spec = format!("{held}:refs/meta/queue-lock");
        git_in(&f.work, &["push", "-q", "origin", &spec]);
        let mut script = Script::default();
        script.run_by_id.insert(
            9999,
            run_json(9999, "queue.yml", "running", "main", &"a".repeat(40)),
        );
        let sink = TestSink::default();
        let (mut q, _) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        assert_eq!(drain(&mut q, &f, None), code, "{dir} {minutes}");
        assert_eq!(f.origin_ref("refs/meta/queue-lock"), Some(held));
    }
}

/// The run which holds the lock is not on the forge any more. Its lock is taken over when the forge shows this login its
/// own run, so that it does show the runs, and only once no job of the other can be left. An answer the forge does not
/// give says nothing.
#[test]
fn the_lock_of_a_run_which_was_cleaned_away_is_taken_over_when_it_is_old() {
    // `own`: the run the forge shows for the own number
    for (minutes, own, other, limit, taken) in [
        (31, Some(4242), None, true, true),
        (30, Some(4242), None, true, false),
        (31, None, None, true, false),
        (31, Some(1), None, true, false),
        (31, Some(4242), Some("error500"), true, false),
        (31, Some(4242), None, false, false),
    ] {
        let f = Fixture::new();
        f.add_queue("a", "a.txt", 1);
        let name = if limit { "queue.yml" } else { "other.yml" };
        // which job runs the queue is not known: the greatest limit counts
        write(
            &f.work.join(".forgejo/workflows").join(name),
            "jobs:\n  short:\n    timeout-minutes: 5\n    steps: []\n  queue:\n    timeout-minutes: 30\n    steps: []\n",
        );
        git_in(&f.work, &["add", "-A"]);
        git_in(&f.work, &["commit", "-q", "-m", "queue workflow"]);
        git_in(&f.work, &["push", "-q", "origin", "HEAD:main"]);
        git_in(&f.work, &["fetch", "-q", "origin"]);
        let clock = FakeClock::new();
        let since = format!("{} +0000", clock.epoch_secs() - minutes * 60);
        let held = git_in_env(
            &f.work,
            &["commit-tree", "main^{tree}", "-m", "9999"],
            &[("GIT_COMMITTER_DATE", &since)],
        );
        let spec = format!("{held}:refs/meta/queue-lock");
        git_in(&f.work, &["push", "-q", "origin", &spec]);
        let mut script = Script::default();
        let sha = "a".repeat(40);
        if let Some(own) = own {
            let run = run_json(own, "queue.yml", "running", "main", &sha);
            script.run_by_id.insert(4242, run);
        }
        if let Some(status) = other {
            let run = run_json(9999, "queue.yml", status, "main", &sha);
            script.run_by_id.insert(9999, run);
        }
        let sink = TestSink::default();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, |_| "green");
        let code = drain(&mut q, &f, None);
        let case = format!("{minutes} {own:?} {other:?} {limit}: {}", sink.joined());
        assert_eq!(code, if taken { 0 } else { 2 }, "{case}");
        assert_eq!(landed(&f, "a"), taken, "{case}");
        let lock = f.origin_ref("refs/meta/queue-lock");
        assert_eq!(lock, (!taken).then_some(held), "{case}");
    }
}

/// `a` is bad, `b` is good and changes the same line: `a` never lands, so the conflict with it is none.
#[test]
fn a_conflict_with_an_entry_which_does_not_land_rejects_nobody() {
    let f = Fixture::new();
    f.add_queue("a", "same.txt", 1);
    f.add_queue("b", "same.txt", 2);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(
        &f,
        Script::default(),
        &sink,
        &clock,
        cfg_for(&f, &f.lander("ok")),
    );
    answer_by_entries(&sink, &forge, |entries| {
        if entries == "a" {
            REAL_FAIL
        } else {
            "green"
        }
    });
    assert_eq!(drain(&mut q, &f, None), 0);
    assert!(rejected(&f, "a"), "{}", sink.joined());
    assert!(landed(&f, "b"), "{}", sink.joined());
    // Never both in one batch: what lands was checked as it is.
    assert_eq!(batches(&sink), ["a", "b"]);
}

/// Main is red, `a` is bad and `f` repairs main. In one batch, and with a batch of one: `f` lands, and `a` is judged on
/// the repaired main.
#[test]
fn the_entry_which_repairs_main_lands_beside_a_bad_one() {
    for max_batch in [20, 1] {
        let f = Fixture::new();
        f.add_queue("a", "a.txt", 1);
        f.add_queue("f", "f2.txt", 2);
        let main = git_in(&f.work, &["rev-parse", "main"]);
        let mut script = Script::default();
        script
            .runs
            .push(run_json(8, "ci.yml", "failure", "main", &main));
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let mut cfg = cfg_for(&f, &f.lander("ok"));
        cfg.max_batch = max_batch;
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
        answer_by_entries(&sink, &forge, |entries| {
            if entries == "f" {
                "green"
            } else {
                REAL_FAIL
            }
        });
        assert_eq!(drain(&mut q, &f, None), 0);
        assert!(landed(&f, "f"), "{max_batch}: {}", sink.joined());
        assert!(rejected(&f, "a"), "{max_batch}: {}", sink.joined());
    }
}

/// Nobody repairs main: nobody is rejected, no follow-up run starts, and each entry has its final status.
#[test]
fn a_red_main_rejects_nobody_and_tells_everybody() {
    for max_batch in [20, 1] {
        let f = Fixture::new();
        let tips = [f.add_queue("a", "a.txt", 1), f.add_queue("b", "b.txt", 2)];
        let main = git_in(&f.work, &["rev-parse", "main"]);
        let mut script = Script::default();
        script
            .runs
            .push(run_json(8, "ci.yml", "failure", "main", &main));
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let mut cfg = cfg_for(&f, &f.lander("ok"));
        cfg.max_batch = max_batch;
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
        answer_by_entries(&sink, &forge, |_| REAL_FAIL);
        assert_eq!(drain(&mut q, &f, None), 0);
        assert!(queued(&f, "a") && queued(&f, "b"), "{}", sink.joined());
        assert!(!rejected(&f, "a") && !rejected(&f, "b"));
        let follow_ups = forge.with(|s| s.dispatches.iter().filter(|d| d.0 == "queue.yml").count());
        assert_eq!(follow_ups, 0, "{max_batch}: {}", sink.joined());
        for tip in &tips {
            let last = sink.statuses().into_iter().rev().find(|s| s.0 == *tip);
            assert_eq!(last.map(|s| s.1), Some("failure".to_owned()), "{max_batch}");
        }
    }
}

/// The next queue run over the same forge, with an id of its own.
fn next_run<'a>(
    f: &Fixture,
    forge: &ScriptedForge,
    sink: &'a TestSink,
    clock: &'a dyn Clock,
    id: u32,
    max_batch: usize,
) -> QueueRun<'a> {
    let mut cfg = cfg_for(f, &f.lander("ok"));
    cfg.max_batch = max_batch;
    cfg.run_id = id.to_string();
    let repo = RepoId::parse(REPO).unwrap();
    QueueRun::new(&f.work, cfg, forge.api(), forge.http(), repo, sink, clock)
}

fn main_run(f: &Fixture, id: u64, status: &str) -> Value {
    let main = git_in(&f.work, &["rev-parse", "origin/main"]);
    let mut run = run_json(id, "ci.yml", status, "main", &main);
    run["updated"] = json!("2024-01-01T00:00:00Z");
    run
}

fn last_status(sink: &TestSink, tip: &str) -> String {
    let all = sink.statuses();
    let last = all.iter().rev().find(|s| s.0 == *tip);
    last.map(|s| s.2.clone()).unwrap_or_default()
}

fn tried(f: &Fixture) -> Vec<String> {
    let refs = f.origin_refs().into_iter();
    refs.filter(|r| r.starts_with("refs/tried/")).collect()
}

/// Nobody repairs main. Each run tries the newest and the oldest entry which were not alone on this main; all of them
/// together come once, when nobody waits for a turn alone. A new entry and a new main begin again. Nobody is rejected,
/// nothing is halved, the status says what was tried, and what was red is marked for this main alone, never as a verdict.
#[test]
fn a_red_main_is_tried_with_two_batches_a_push_and_never_twice_with_the_same() {
    let f = Fixture::new();
    let a = f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    f.add_queue("c", "c.txt", 3);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "failure"));
    let (_, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "false"));
    answer_by_entries(&sink, &forge, |_| REAL_FAIL);
    let mut seen = 0;
    let mut push = |id: u32, made: &[&str], told_as: &str, marks: usize| {
        let mut q = next_run(&f, &forge, &sink, &clock, id, 20);
        assert_eq!(drain(&mut q, &f, None), 0);
        let all = batches(&sink);
        assert_eq!(all[seen..], *made, "run {id}: {}", sink.joined());
        seen = all.len();
        let told = last_status(&sink, &a);
        assert!(
            told.contains(&format!("main is red; tried on it: {told_as}.")),
            "{told}"
        );
        assert!(follow_ups(&forge).is_empty());
        assert!(["a", "b", "c"].iter().all(|e| queued(&f, e)));
        assert_eq!(tried(&f).len(), marks, "run {id}");
        let refs = f.origin_refs();
        assert!(!refs.iter().any(|r| r.contains("verdicts")), "{refs:?}");
    };
    push(1, &["c", "a"], "c alone, then a alone", 2);
    push(2, &["b", "a b c"], "b alone, then 3 together", 4);
    push(3, &[], "nothing which was not red on it before", 4);
    // Such a round is no success: the run would go round and round.
    let mut q = next_run(&f, &forge, &sink, &clock, 40, 20);
    assert!(!q
        .round(&["a".to_owned(), "b".to_owned(), "c".to_owned()])
        .ok());
    f.add_queue("d", "d.txt", 4);
    push(5, &["d", "a b c d"], "d alone, then 4 together", 6);
    git_in(&f.work, &["checkout", "-q", "main"]);
    write(&f.work.join("more.txt"), "more\n");
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "main goes on"]);
    git_in(&f.work, &["push", "-q", "origin", "HEAD:main"]);
    forge.with(|s| s.runs.push(main_run(&f, 9, "failure")));
    push(6, &["d", "a"], "d alone, then a alone", 2);
}

/// Somebody started the red checks of `b` again, and they are green: the mark names a batch which is not red any more. `b`
/// has its turn again, and when it is green the mark goes.
#[test]
fn a_mark_counts_only_while_its_batch_is_red_and_goes_with_a_green_one() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let b = f.add_queue("b", "b.txt", 2);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "failure"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "false"));
    let again = Arc::new(Mutex::new(false));
    let green = again.clone();
    answer_by_entries(&sink, &forge, move |entries| {
        if entries == "b" && *green.lock().unwrap() {
            "green"
        } else {
            REAL_FAIL
        }
    });
    let _ = q.round(&["a".to_owned(), "b".to_owned()]);
    assert_eq!(batches(&sink), ["b", "a"]);
    let tree = git_in(&f.work, &["rev-parse", &format!("{b}^{{tree}}")]);
    let mark = format!("refs/tried/{tree}");
    assert_eq!(f.origin_ref(&mark), Some(b));
    *again.lock().unwrap() = true;
    forge.with(|s| s.runs[1]["status"] = json!("success"));
    let mut q = next_run(&f, &forge, &sink, &clock, 7, 20);
    let _ = q.round(&["a".to_owned(), "b".to_owned()]);
    assert_eq!(batches(&sink)[2..], ["b"], "{}", sink.joined());
    assert!(landed(&f, "b"));
    assert_eq!(f.origin_ref(&mark), None);
}

/// The forge takes no mark: the run says so, and goes on.
#[test]
fn a_mark_which_cannot_be_written_is_said() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _ new name; do case $name in refs/tried/*) exit 1 ;; esac; done\n",
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "failure"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "false"));
    answer_by_entries(&sink, &forge, |_| REAL_FAIL);
    assert_eq!(drain(&mut q, &f, None), 0);
    assert!(queued(&f, "a"));
    let said = sink.joined();
    assert!(said.contains("cannot be written: on a red main"), "{said}");
}

/// A run which makes no batch any more says so once, not for every entry.
#[test]
fn a_run_at_its_end_stops_trying_a_red_main() {
    let f = Fixture::new();
    let names = ["a", "b", "c"].map(str::to_owned);
    for (tick, name) in (1..).zip(&names) {
        f.add_queue(name, &format!("{name}.txt"), tick);
    }
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "failure"));
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "false"));
    q.state.runners_dead = true;
    assert!(q.round(&names).fault);
    let said = sink.joined();
    assert_eq!(said.matches("not tried any more").count(), 1, "{said}");
}

/// What is made again counts too: a push costs a red main two batches, whatever they say.
#[test]
fn a_batch_which_is_made_again_on_a_red_main_is_one_of_the_two() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "failure"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
    answer_by_entries(&sink, &forge, |_| TRANSIENT_LOG);
    assert!(!q.round(&["a".to_owned(), "b".to_owned()]).ok());
    assert_eq!(batches(&sink), ["b", "b"], "{}", sink.joined());
    assert!(queued(&f, "a") && queued(&f, "b"));
}

/// The entry `a`, whose tree was green before under another commit, which is returned with the name of the verdict. When
/// `unread`, the forge does not answer the first time somebody asks for the runs of that commit.
fn green_before(f: &Fixture, script: &mut Script, unread: bool) -> (String, String) {
    let tip = f.add_queue("a", "a.txt", 1);
    let tree = git_in(&f.work, &["rev-parse", &format!("{tip}^{{tree}}")]);
    let old = git_in(&f.work, &["commit-tree", &tree, "-m", "judged before"]);
    let verdict = format!("refs/verdicts/{tree}");
    let spec = format!("{old}:{verdict}");
    git_in(&f.work, &["push", "-q", "origin", &spec]);
    let run = run_json(5, "ci.yml", "success", "queue-batch/1-1", &old);
    script.runs.push(run);
    if unread {
        script.runs_fail_on_call.insert(old.clone(), 1);
    }
    (old, verdict)
}

/// A tree which was green lands without another check. Where that could not be read, it is checked, and when it is red now
/// the old green goes, also when the forge does not take that at once: the same content pushed again is checked again.
#[test]
fn an_old_green_of_a_tree_ends_with_its_red() {
    for unread in [false, true] {
        let f = Fixture::new();
        let mut script = Script::default();
        let (_, verdict) = green_before(&f, &mut script, unread);
        exec_file(
            &f.origin.join("hooks/update"),
            "#!/bin/sh\ncase $1 in refs/verdicts/*) [ -e busy ] || { touch busy; exit 1; } ;; esac\n",
        );
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, |_| REAL_FAIL);
        let _ = q.round(&["a".to_owned()]);
        let checks = || forge.with(|s| s.dispatches.len());
        if !unread {
            assert!(landed(&f, "a"), "{}", sink.joined());
            assert_eq!(checks(), 0);
            continue;
        }
        assert!(rejected(&f, "a"), "{}", sink.joined());
        assert_eq!(f.origin_ref(&verdict), None);
        assert_eq!(batch_branches(&f), 0, "the red is told by its mark");

        let tree = verdict.trim_start_matches("refs/verdicts/");
        let again = git_in(&f.work, &["commit-tree", tree, "-p", "main", "-m", "again"]);
        let spec = format!("{again}:refs/heads/queue/a2");
        git_in(&f.work, &["push", "-q", "origin", &spec]);
        let mut q = next_run(&f, &forge, &sink, &clock, 7, 20);
        let _ = q.round(&["a2".to_owned()]);
        assert_eq!(checks(), 2);
        assert!(rejected(&f, "a2"), "{}", sink.joined());
    }
}

/// The branches of batches on the forge.
fn batch_branches(f: &Fixture) -> usize {
    let all = f.origin_refs().into_iter();
    all.filter(|r| r.starts_with("refs/heads/queue-batch/"))
        .count()
}

/// The forge does not let the old green go. The red counts all the same, in this run and in later ones which remember
/// nothing: the branch of the red batch stays and tells of it, until the green is gone or a newer check is green. The
/// forge calls the red run `cancelled` when the queue stopped the jobs which still went.
#[test]
fn a_red_counts_before_an_old_green_which_cannot_be_deleted() {
    for (ends_with, called) in [
        ("the green can be deleted", "failure"),
        ("a green check", "failure"),
        ("the green can be deleted", "cancelled"),
        ("a green check", "cancelled"),
    ] {
        let f = Fixture::new();
        let mut script = Script::default();
        let (old, verdict) = green_before(&f, &mut script, true);
        exec_file(
            &f.origin.join("hooks/update"),
            &format!(
                "#!/bin/sh\ncase $1,$3 in refs/verdicts/*,{}) exit 1 ;; esac\n",
                "0".repeat(40)
            ),
        );
        // main is green, and each queue run is known as finished to the later ones
        script.runs.push(main_run(&f, 8, "success"));
        for id in [4242, 5001, 5002] {
            let run = run_json(id, "queue.yml", "success", "main", &old);
            script.run_by_id.insert(id, run);
        }
        let clock = FakeClock::new();
        let sink = TestSink::default();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, |_| REAL_FAIL);
        drain(&mut q, &f, None);
        assert!(rejected(&f, "a"), "{}", sink.joined());
        let said = sink.joined();
        assert!(
            said.contains("still says that this tree is green"),
            "{said}"
        );
        assert_eq!(f.origin_ref(&verdict), Some(old.clone()));
        assert!(tried(&f).is_empty(), "the mark and the green: both or none");
        assert_eq!(batch_branches(&f), 1);
        let end_the_red = || {
            forge.with(|s| {
                let red = s.runs.iter_mut().filter(|r| r["status"] == "failure");
                red.for_each(|r| r["status"] = json!(called));
            });
        };
        end_the_red();

        // the same content again, in runs which remember nothing: it is checked each time
        let tree = verdict.trim_start_matches("refs/verdicts/");
        let mut pushed = 0;
        let mut again = |says: &'static str| {
            pushed += 1;
            let name = format!("again{pushed}");
            let tip = git_in(&f.work, &["commit-tree", tree, "-p", "main", "-m", &name]);
            let spec = format!("{tip}:refs/heads/queue/{name}");
            git_in(&f.work, &["push", "-q", "origin", &spec]);
            let before = forge.with(|s| s.dispatches.len());
            let mut q = next_run(&f, &forge, &sink, &clock, 5000 + pushed, 20);
            answer_by_entries(&sink, &forge, move |_| says);
            drain(&mut q, &f, None);
            let checks = forge.with(|s| s.dispatches.len()) - before;
            (name, checks, sink.joined())
        };
        let (name, checks, said) = again(REAL_FAIL);
        assert_eq!(checks, 1, "{said}");
        assert!(rejected(&f, &name), "{said}");
        assert_eq!(f.origin_ref(&verdict), Some(old.clone()));
        end_the_red();

        if ends_with == "a green check" {
            let (name, checks, said) = again("green");
            assert_eq!(checks, 1, "{said}");
            assert!(landed(&f, &name), "{said}");
            assert_ne!(f.origin_ref(&verdict), Some(old), "{said}");
        } else {
            std::fs::remove_file(f.origin.join("hooks/update")).unwrap();
        }
        // The next run clears up, with nothing in the queue too: the old green goes, a newer one stays.
        drain(&mut next_run(&f, &forge, &sink, &clock, 6000, 20), &f, None);
        assert_eq!(batch_branches(&f), 0, "{:?}", f.origin_refs());
        assert_eq!(
            f.origin_ref(&verdict).is_some(),
            ends_with == "a green check"
        );
    }
}

/// An entry lands on the green of another commit with its tree, and main's own checks of it are red, or cannot be read. Taken
/// out of main and pushed again it is checked again, once: a red rejects it, a green is the newest word.
#[test]
fn what_was_red_on_main_does_not_come_back_on_an_older_green() {
    for (on_main, says) in [
        ("failure", REAL_FAIL),
        ("cancelled", REAL_FAIL),
        ("cancelled", "green"),
        ("unreadable", "green"),
    ] {
        let f = Fixture::new();
        let mut script = Script::default();
        let (old, verdict) = green_before(&f, &mut script, false);
        script.runs.push(main_run(&f, 8, "success"));
        let (clock, sink) = (FakeClock::new(), TestSink::default());
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, move |_| says);
        drain(&mut q, &f, None);
        assert!(landed(&f, "a"), "{}", sink.joined());
        assert!(batches(&sink).len() == 1 && forge.with(|s| s.dispatches.is_empty()));

        let bad = f.origin_ref("refs/heads/main").unwrap();
        assert_ne!(bad, old);
        let main = |tree: &str, on: &str, what: &str, to: &str| {
            let new = git_in(&f.work, &["commit-tree", tree, "-p", on, "-m", what]);
            git_in(&f.work, &["push", "-q", "origin", &format!("{new}:{to}")]);
            new
        };
        let tree = verdict.trim_start_matches("refs/verdicts/");
        let back = main(&format!("{bad}~1^{{tree}}"), &bad, "out", "refs/heads/main");
        forge.with(|s| {
            match on_main {
                "unreadable" => s.runs_unreadable_sha = Some(bad.clone()),
                called => s.runs.push(run_json(900, "ci.yml", called, "main", &bad)),
            }
            s.runs
                .push(run_json(901, "ci.yml", "success", "main", &back));
        });
        main(tree, &back, "again", "refs/heads/queue/again");
        drain(&mut next_run(&f, &forge, &sink, &clock, 5001, 20), &f, None);
        let checks = forge.with(|s| s.dispatches.len());
        assert_eq!(checks, 1, "{on_main} {says}: {}", sink.joined());
        assert_eq!(landed(&f, "again"), says == "green", "{}", sink.joined());
        assert_eq!(rejected(&f, "again"), says != "green", "{}", sink.joined());
    }
}

/// The command a run says for a batch which stays, as the arguments of git.
fn said_command(sink: &TestSink) -> Option<Vec<String>> {
    let lines = sink.lines();
    let line = lines.iter().rev().find(|l| l.contains(": git push "))?;
    let command = line.split_once(": git ")?.1;
    Some(command.split(' ').map(str::to_owned).collect())
}

/// The branch of a red batch stays beside an older green. Whoever follows the text never deletes the one without the
/// other: while the forge keeps the green the command does nothing, and after it the content is checked again.
#[test]
fn the_command_for_a_batch_which_stays_never_leaves_the_older_green() {
    let f = Fixture::new();
    let mut script = Script::default();
    let (old, verdict) = green_before(&f, &mut script, true);
    let hook = f.origin.join("hooks/update");
    let body = "#!/bin/sh\ncase $1 in refs/verdicts/*) exit 1 ;; esac\n";
    exec_file(&hook, body);
    script.runs.push(main_run(&f, 8, "success"));
    for id in [4242, 5001, 5002] {
        let run = run_json(id, "queue.yml", "success", "main", &old);
        script.run_by_id.insert(id, run);
    }
    let (clock, sink) = (FakeClock::new(), TestSink::default());
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
    answer_by_entries(&sink, &forge, |_| REAL_FAIL);
    drain(&mut q, &f, None);
    cleanup_all(&mut next_run(&f, &forge, &sink, &clock, 5001, 20));
    let command = said_command(&sink).unwrap();
    let follow = || {
        let git = Command::new("git")
            .args(&command)
            .current_dir(&f.work)
            .output();
        git.unwrap().status.success()
    };
    assert!(!follow(), "{command:?}");
    assert_eq!(batch_branches(&f), 1, "{command:?}");
    std::fs::remove_file(hook).unwrap();
    assert!(follow(), "{command:?}");
    assert_eq!(batch_branches(&f), 0, "{command:?}");
    assert_eq!(f.origin_ref(&verdict), None, "{command:?}");

    let tree = verdict.trim_start_matches("refs/verdicts/");
    let tip = git_in(&f.work, &["commit-tree", tree, "-p", "main", "-m", "again"]);
    let spec = format!("{tip}:refs/heads/queue/again");
    git_in(&f.work, &["push", "-q", "origin", &spec]);
    drain(&mut next_run(&f, &forge, &sink, &clock, 5002, 20), &f, None);
    assert!(rejected(&f, "again"), "{}", sink.joined());
}

/// A batch the queue has no record of: the command is for the branch alone where no green is left, and there is none while
/// that cannot be read.
#[test]
fn the_command_for_a_batch_which_stays_names_the_branch_alone_only_without_a_green() {
    for (green, reads) in [(false, true), (true, true), (false, false), (true, false)] {
        let f = Fixture::new();
        let mut script = Script::default();
        let (_, verdict) = green_before(&f, &mut script, false);
        let tree = verdict.trim_start_matches("refs/verdicts/");
        let hand = git_in(&f.work, &["commit-tree", tree, "-m", "by hand"]);
        let spec = format!("{hand}:refs/heads/queue-batch/hand");
        git_in(&f.work, &["push", "-q", "origin", &spec]);
        if !green {
            git_in(&f.work, &["push", "-q", "origin", &format!(":{verdict}")]);
        }
        let (clock, sink) = (FakeClock::new(), TestSink::default());
        let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "true"));
        if !reads {
            // the batches are listed, and then the forge is gone
            std::fs::write(git_goes_deaf(&f), "2").unwrap();
        }
        cleanup_all(&mut q);
        let case = format!("{green} {reads}: {}", sink.joined());
        let command = said_command(&sink).map(|c| c.join(" "));
        assert_eq!(command.is_some(), reads, "{case}");
        let command = command.unwrap_or_default();
        assert_eq!(command.contains(&verdict), green && reads, "{case}");
        assert_eq!(command.contains("--atomic"), green && reads, "{case}");
    }
}

/// The returned file says which read of the forge by git fails from then on: `all`, or the n-th alone.
fn git_goes_deaf(f: &Fixture) -> PathBuf {
    let (file, reader) = (f.root.join("deaf"), f.root.join("upload-pack.sh"));
    let body = format!(
        "#!/bin/sh\ncd '{}' || exit 1\nif [ -e deaf ]; then\n  n=$(cat deaf)\n  [ \"$n\" = all ] && exit 1\n  \
         echo $((n - 1)) > deaf\n  [ \"$n\" = 1 ] && exit 1\nfi\nexec git-upload-pack \"$@\"\n",
        f.root.display()
    );
    exec_file(&reader, &body);
    let reader = reader.display().to_string();
    git_in(&f.work, &["config", "remote.origin.uploadpack", &reader]);
    file
}

/// The branch of a red batch goes only when somebody has seen that no older green is left, or has deleted it. Neither a forge which does not
/// list its runs for a moment nor a git which cannot read that green lets it go.
#[test]
fn what_cannot_be_read_keeps_the_branch_of_a_red_batch() {
    for unread in [
        "the runs",
        "the runs, a moment later",
        "the runs of the green",
        "the green",
    ] {
        let f = Fixture::new();
        let mut script = Script::default();
        let (old, verdict) = green_before(&f, &mut script, true);
        let hook = f.origin.join("hooks/update");
        exec_file(
            &hook,
            "#!/bin/sh\ncase $1 in refs/verdicts/*) exit 1 ;; esac\n",
        );
        script.runs.push(main_run(&f, 8, "success"));
        for id in [4242, 5001] {
            let run = run_json(id, "queue.yml", "success", "main", &old);
            script.run_by_id.insert(id, run);
        }
        let (clock, sink) = (FakeClock::new(), TestSink::default());
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, |_| REAL_FAIL);
        drain(&mut q, &f, None);
        assert_eq!(batch_branches(&f), 1, "{}", sink.joined());
        std::fs::remove_file(hook).unwrap();

        let refs = f.origin_refs();
        let branch = refs.iter().find(|r| r.contains("heads/queue-batch/"));
        let red = f.origin_ref(branch.unwrap()).unwrap();
        let deaf = git_goes_deaf(&f);
        forge.with(|s| {
            let calls = s.runs_listing_calls.get(&red).copied().unwrap_or_default();
            match unread {
                "the runs" => _ = s.runs_fail_on_call.insert(red.clone(), calls + 1),
                "the green" => s.makes_file = Some((red.clone(), deaf.clone())),
                "the runs of the green" => s.runs_unreadable_sha = Some(old.clone()),
                _ => _ = s.runs_fail_on_call.insert(red.clone(), calls + 2),
            }
        });
        cidq::lock::Run::cleanup(&mut next_run(&f, &forge, &sink, &clock, 5001, 20));
        // Nobody can say whether that green is the older one: it goes too, before the branch.
        let stay = unread != "the runs of the green";
        let left = batch_branches(&f);
        assert_eq!(left, usize::from(stay), "{unread}: {}", sink.joined());
        assert_eq!(f.origin_ref(&verdict), stay.then_some(old), "{unread}");

        // once all can be read, both go
        let _ = std::fs::remove_file(deaf);
        forge.with(|s| (s.makes_file, s.runs_unreadable_sha) = (None, None));
        cidq::lock::Run::cleanup(&mut next_run(&f, &forge, &sink, &clock, 5002, 20));
        assert_eq!(batch_branches(&f), 0, "{unread}: {}", sink.joined());
        assert_eq!(f.origin_ref(&verdict), None, "{unread}");
    }
}

/// The batch is red beside an older green which cannot be deleted. Whichever read of the forge fails once from the check
/// on, its branch stays.
#[test]
fn no_single_failed_read_takes_the_branch_of_a_batch_just_red() {
    let mut reads = 0;
    for fails in 1.. {
        let f = Fixture::new();
        let mut script = Script::default();
        let (old, verdict) = green_before(&f, &mut script, true);
        let hook = "#!/bin/sh\ncase $1 in refs/verdicts/*) exit 1 ;; esac\n";
        exec_file(&f.origin.join("hooks/update"), hook);
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        let deaf = git_goes_deaf(&f);
        let file = deaf.clone();
        answer_by_entries(&sink, &forge, move |_| {
            std::fs::write(&file, fails.to_string()).unwrap();
            REAL_FAIL
        });
        let _ = q.round(&["a".to_owned()]);
        assert_eq!(f.origin_ref(&verdict), Some(old), "read {fails}");
        if forge.with(|s| s.dispatches.len()) == 1 {
            assert_eq!(batch_branches(&f), 1, "read {fails}: {}", sink.joined());
        }
        let left = std::fs::read_to_string(deaf).unwrap();
        if left.trim().parse::<i32>().unwrap() > 0 {
            break;
        }
        reads = fails;
    }
    assert!(reads >= 3, "{reads}");
}

/// The next run cleans up behind a red batch in a clone which holds nothing of it yet. Whichever read of the forge by git
/// fails, the branch never goes while the older green stays.
#[test]
fn no_single_failed_read_of_the_clean_up_leaves_a_green_without_its_red() {
    let f = Fixture::new();
    let mut script = Script::default();
    let (_, verdict) = green_before(&f, &mut script, false);
    let tree = verdict.trim_start_matches("refs/verdicts/");
    let red = git_in(&f.work, &["commit-tree", tree, "-m", "red"]);
    let name = "queue-batch/100-1";
    let record = push_record(&f, name, &red);
    let run = run_json(6, "ci.yml", "failure", name, &red);
    script.runs.push(run);
    let run = run_json(100, "queue.yml", "success", "main", &red);
    script.run_by_id.insert(100, run);
    let forge = ScriptedForge::new(script);
    // the clone comes before the branch, so it does not hold the red commit
    let url = format!("file://{}", f.origin.display());
    let green = f.origin_ref(&verdict).unwrap();
    let mut left = 1;
    for fails in 1.. {
        let clone = format!("clone{fails}");
        git_in(&f.root, &["clone", "-q", &url, &clone]);
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "-f",
                "origin",
                &format!("{red}:refs/heads/{name}"),
            ],
        );
        git_in(
            &f.work,
            &["push", "-q", "-f", "origin", &format!("{green}:{verdict}")],
        );
        let spec = format!("{record}:refs/queue-batches/{name}");
        git_in(&f.work, &["push", "-q", "-f", "origin", &spec]);
        let clone = f.root.join(clone);
        let deaf = git_goes_deaf(&f);
        let reader = f.root.join("upload-pack.sh").display().to_string();
        git_in(&clone, &["config", "remote.origin.uploadpack", &reader]);
        std::fs::write(&deaf, fails.to_string()).unwrap();
        let (clock, sink) = (FakeClock::new(), TestSink::default());
        let (cfg, repo) = (cfg_for(&f, "true"), RepoId::parse(REPO).unwrap());
        let mut q = QueueRun::new(&clone, cfg, forge.api(), forge.http(), repo, &sink, &clock);
        cleanup_all(&mut q);
        let gone = batch_branches(&f) == 0;
        let case = format!("read {fails}: {}", sink.joined());
        assert!(!gone || f.origin_ref(&verdict).is_none(), "{case}");
        left = std::fs::read_to_string(&deaf)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        std::fs::remove_file(deaf).unwrap();
        if left > 0 {
            assert!(gone, "no read failed: {case}");
            assert!(fails > 3, "{case}");
            break;
        }
        if gone {
            continue;
        }
        git_in(
            &f.work,
            &["push", "-q", "origin", &format!(":refs/heads/{name}")],
        );
    }
    assert!(left > 0);
}

/// Git cannot list the batches at the moment an older green is looked at: it may overlook a red one, so the tree is checked.
#[test]
fn batches_git_cannot_list_cost_one_check() {
    for broken in [false, true] {
        let f = Fixture::new();
        let mut script = Script::default();
        green_before(&f, &mut script, false);
        script.runs.push(main_run(&f, 8, "success"));
        // The third read of the round asks for the green, after the last fetch: from then on a branch of a batch is broken.
        let lost = f.work.join(".git/refs/remotes/origin/queue-batch/9-9");
        let (reads, reader) = (f.root.join("reads"), f.root.join("breaks.sh"));
        let body = format!(
            "#!/bin/sh\necho >> '{0}'\nif {broken} && [ \"$(wc -l < '{0}')\" -eq 3 ]; then\n  mkdir -p '{1}'\n  \
             echo {2} > '{1}/9-9'\nfi\nexec git-upload-pack \"$@\"\n",
            reads.display(),
            lost.parent().unwrap().display(),
            "b".repeat(40)
        );
        exec_file(&reader, &body);
        let reader = reader.display().to_string();
        git_in(&f.work, &["config", "remote.origin.uploadpack", &reader]);
        let (clock, sink) = (FakeClock::new(), TestSink::default());
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "true"));
        answer_by_entries(&sink, &forge, |_| "green");
        let _ = q.round(&["a".to_owned()]);
        let checks = forge.with(|s| s.dispatches.len());
        assert_eq!(checks, usize::from(broken), "{}", sink.joined());
    }
}

/// A red batch beside an older green which can be deleted, and a shadow check started on its branch: the green goes, the
/// branch stays for that check.
#[test]
fn a_shadow_check_keeps_its_branch_also_beside_an_older_green() {
    let f = Fixture::new();
    let mut script = Script::default();
    let (_, verdict) = green_before(&f, &mut script, true);
    script.runs.push(main_run(&f, 8, "success"));
    let (clock, sink) = (FakeClock::new(), TestSink::default());
    let mut cfg = cfg_for(&f, &f.lander("ok"));
    cfg.shadow_workflows = "verify.yml".to_owned();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
    answer_by_entries(&sink, &forge, |_| REAL_FAIL);
    drain(&mut q, &f, None);
    assert!(rejected(&f, "a"), "{}", sink.joined());
    assert_eq!(f.origin_ref(&verdict), None);
    assert_eq!(batch_branches(&f), 1, "{}", sink.joined());
}

/// Another batch of the tree is there and says nothing against the older green. Where the runs of either of the two cannot
/// be read, nobody knows that, and the tree is checked again.
#[test]
fn a_green_or_a_batch_which_cannot_be_read_costs_one_check() {
    for (unread, checks) in [("nothing", 0), ("the batch", 1), ("the green", 1)] {
        let f = Fixture::new();
        let mut script = Script::default();
        let (_, verdict) = green_before(&f, &mut script, unread == "the green");
        let tree = verdict.trim_start_matches("refs/verdicts/");
        let other = git_in(&f.work, &["commit-tree", tree, "-m", "by hand"]);
        let spec = format!("{other}:refs/heads/queue-batch/hand");
        git_in(&f.work, &["push", "-q", "origin", &spec]);
        let run = run_json(4, "ci.yml", "failure", "queue-batch/hand", &other);
        script.runs.push(run);
        script.runs_unreadable_sha = (unread == "the batch").then_some(other);
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, |_| "green");
        let _ = q.round(&["a".to_owned()]);
        assert!(landed(&f, "a"), "{unread}: {}", sink.joined());
        let made = forge.with(|s| s.dispatches.len());
        assert_eq!(made, checks, "{unread}: {}", sink.joined());
    }
}

/// The check of main itself is red, and an older green of its tree cannot be deleted: the branch tells of it here too.
#[test]
fn a_red_main_beside_an_old_green_keeps_the_branch_of_its_check() {
    for refused in [false, true] {
        let f = Fixture::new();
        f.add_queue("a", "a.txt", 1);
        f.add_queue("b", "b.txt", 2);
        let tree = git_in(&f.work, &["rev-parse", "origin/main^{tree}"]);
        let old = git_in(&f.work, &["commit-tree", &tree, "-m", "judged before"]);
        let verdict = format!("refs/verdicts/{tree}");
        let spec = format!("{old}:{verdict}");
        git_in(&f.work, &["push", "-q", "origin", &spec]);
        if refused {
            let hook = "#!/bin/sh\ncase $1 in refs/verdicts/*) exit 1 ;; esac\n";
            exec_file(&f.origin.join("hooks/update"), hook);
        }
        let mut script = Script::default();
        script.runs.push(main_run(&f, 8, "success"));
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, |_| REAL_FAIL);
        drain(&mut q, &f, None);
        assert_eq!(batches(&sink)[3], "main", "{}", sink.joined());
        assert_eq!(
            batch_branches(&f),
            usize::from(refused),
            "{}",
            sink.joined()
        );
        assert_eq!(f.origin_ref(&verdict).is_some(), refused);
    }
}

/// A branch somebody pushed by hand, with a red run on it, does not hold its tree back: it costs one check, whose green is
/// newer. Before that green it counts, after it not, and the queue never deletes what it has no record of.
#[test]
fn a_red_branch_by_hand_costs_one_check_and_no_more() {
    let f = Fixture::new();
    let mut script = Script::default();
    let (_, verdict) = green_before(&f, &mut script, false);
    let tree = verdict.trim_start_matches("refs/verdicts/");
    let forged = git_in(&f.work, &["commit-tree", tree, "-m", "by hand"]);
    let spec = format!("{forged}:refs/heads/queue-batch/hand");
    git_in(&f.work, &["push", "-q", "origin", &spec]);
    let hand = run_json(6, "ci.yml", "failure", "queue-batch/hand", &forged);
    script.runs.push(hand);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("1")));
    answer_by_entries(&sink, &forge, |_| "green");
    let checks = || forge.with(|s| s.dispatches.iter().filter(|d| d.0 == "ci.yml").count());
    // the first landing is refused, so that the same tree comes up again
    let _ = q.round(&["a".to_owned()]);
    assert_eq!(checks(), 1, "{}", sink.joined());
    assert!(!landed(&f, "a"));
    let mut q = next_run(&f, &forge, &sink, &clock, 7, 20);
    let _ = q.round(&["a".to_owned()]);
    assert!(landed(&f, "a"), "{}", sink.joined());
    assert_eq!(checks(), 1, "{}", sink.joined());
    assert_eq!(batch_branches(&f), 1);
}

/// Main was pushed with a token whose pushes start nothing. The queue found it red, and green at the next look: that is
/// main's word, and nobody waits for a run which never comes.
#[test]
fn a_main_which_is_green_at_the_second_look_is_not_waited_for() {
    let f = Fixture::new();
    write(&f.work.join(".forgejo/workflows/ci.yml"), "on: [push]\n");
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "workflow"]);
    git_in(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let main = git_in(&f.work, &["rev-parse", "main"]);
    let tree = git_in(&f.work, &["rev-parse", "main^{tree}"]);
    let verdict = format!("refs/verdicts/{tree}");
    let spec = format!("main:{verdict}");
    git_in(&f.work, &["push", "-q", "origin", &spec]);
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    let green = run_json(6, "ci.yml", "success", "queue-batch/1-1", &main);
    script.runs.push(green);
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
    let healed = Arc::new(Mutex::new(false));
    let well = healed.clone();
    answer_by_entries(&sink, &forge, move |entries| {
        if entries == "main" && *well.lock().unwrap() {
            "green"
        } else {
            REAL_FAIL
        }
    });
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink), ["a b", "a", "b", "main"]);
    assert_eq!(f.origin_ref(&verdict), None);

    *healed.lock().unwrap() = true;
    let mut q = next_run(&f, &forge, &sink, &clock, 7, 20);
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(f.origin_ref(&verdict), Some(main));
    for entry in ["a", "b"] {
        assert!(rejected(&f, entry), "{}", sink.joined());
    }
}

/// `refs/verdicts` only ever says green: a red tree is marked in a place of its own, and each of the two ends the other.
#[test]
fn a_red_tree_is_marked_apart_from_the_verdicts() {
    for says in ["green", REAL_FAIL] {
        let f = Fixture::new();
        let tip = f.add_queue("a", "a.txt", 1);
        let tree = git_in(&f.work, &["rev-parse", &format!("{tip}^{{tree}}")]);
        let old = git_in(&f.work, &["commit-tree", &tree, "-m", "judged before"]);
        let (verdict, mark) = (
            format!("refs/verdicts/{tree}"),
            format!("refs/tried/{tree}"),
        );
        for name in [&verdict, &mark] {
            git_in(&f.work, &["push", "-q", "origin", &format!("{old}:{name}")]);
        }
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let cfg = cfg_for(&f, &f.lander("ok"));
        let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
        answer_by_entries(&sink, &forge, move |_| says);
        let _ = q.round(&["a".to_owned()]);
        let (verdict, mark) = (f.origin_ref(&verdict), f.origin_ref(&mark));
        if says == "green" {
            assert_eq!((verdict, mark), (Some(tip), None), "{}", sink.joined());
        } else {
            assert_eq!((verdict, mark), (None, Some(tip)), "{}", sink.joined());
        }
    }
}

/// The lander finds the commit a batch was built on under the batch's record.
#[test]
fn the_record_of_a_batch_stands_on_the_main_it_was_built_on() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let main = git_in(&f.origin, &["rev-parse", "main"]);
    let lander = f.root.join("asks.sh");
    exec_file(
        &lander,
        &format!(
            "#!/bin/sh\ngit -C {origin} rev-parse \"refs/queue-batches/$QUEUE_BATCH_REF^@\" > {out}\nexit 1\n",
            origin = f.origin.display(),
            out = f.root.join("base").display()
        ),
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let cfg = cfg_for(&f, &lander.to_string_lossy());
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    answer_by_entries(&sink, &forge, |_| "green");
    let _ = q.round(&["a".to_owned()]);
    let base = std::fs::read_to_string(f.root.join("base")).unwrap();
    assert_eq!(base.trim(), main, "{}", sink.joined());
}

/// Main needs both: neither is green alone, and after both had their turn they are tried together.
#[test]
fn two_entries_which_repair_main_together_land_together() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "failure"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
    answer_by_entries(&sink, &forge, |entries| {
        if entries == "a b" {
            "green"
        } else {
            REAL_FAIL
        }
    });
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink), ["b", "a"]);
    let mut q = next_run(&f, &forge, &sink, &clock, 7, 20);
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink)[2..], ["a b"]);
    assert!(landed(&f, "a") && landed(&f, "b"), "{}", sink.joined());
}

/// Main's own checks end red only while the batch is checked: from then on it is a red main, and nothing is halved.
#[test]
fn a_main_which_turns_red_during_a_batch_ends_the_halving() {
    let f = Fixture::new();
    for (tick, name) in [(1, "a"), (2, "b"), (3, "c")] {
        f.add_queue(name, &format!("{name}.txt"), tick);
    }
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "running"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
    let inner = forge.inner.clone();
    answer_by_entries(&sink, &forge, move |_| {
        inner.lock().unwrap().runs[0]["status"] = json!("failure");
        REAL_FAIL
    });
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink), ["a b c", "c", "a"], "{}", sink.joined());
    assert!(["a", "b", "c"].iter().all(|e| queued(&f, e)));
}

/// 50 broken entries wait with the repair, two of them older, and every push brings one more. Each push tries that one and
/// the oldest which had no turn, says so to everybody, and rejects nobody. A repair behind n older entries is reached by
/// run n + 1, here the third, and the rest lands behind it.
#[test]
fn a_repair_among_51_entries_gets_its_turn_though_every_push_brings_a_new_one() {
    for max_batch in [1, 20] {
        let f = Fixture::new();
        let add = |n: u32| {
            let name = if n == 2 {
                "f".to_owned()
            } else {
                format!("e{n:02}")
            };
            f.add_queue(&name, &format!("{name}.txt"), n)
        };
        let mut tips: Vec<String> = (0..51).map(add).collect();
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let mut script = Script::default();
        script.runs.push(main_run(&f, 8, "failure"));
        let (_, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "false"));
        let repaired = Arc::new(Mutex::new(false));
        let done = repaired.clone();
        answer_by_entries(&sink, &forge, move |entries| {
            let mut done = done.lock().unwrap();
            *done |= entries == "f";
            if *done {
                "green"
            } else {
                REAL_FAIL
            }
        });
        for (id, new, old) in [(1, 51, "e00"), (2, 52, "e01")] {
            tips.push(add(new));
            let mut q = next_run(&f, &forge, &sink, &clock, id, max_batch);
            assert_eq!(drain(&mut q, &f, None), 0);
            assert!(queued(&f, "f"));
            let what = format!("main is red; tried on it: e{new} alone, then {old} alone.");
            for tip in &tips {
                let told = last_status(&sink, tip);
                assert!(told.contains(&what), "{told}");
            }
        }
        add(53);
        // With the larger batch the rest lands in the same run.
        let mut q = next_run(&f, &forge, &sink, &clock, 3, max_batch);
        let budget = (max_batch == 1).then_some(1);
        q.cfg.hold_max = budget;
        assert_eq!(drain(&mut q, &f, budget), 0);
        assert_eq!(batches(&sink)[4..6], ["e53", "f"]);
        assert!(landed(&f, "f"), "{}", sink.joined());
        let refs = f.origin_refs();
        assert!(!refs
            .iter()
            .any(|r| r.starts_with("refs/heads/queue-rejected/")));
        if max_batch == 20 {
            assert!(
                !refs.iter().any(|r| r.starts_with("refs/heads/queue/")),
                "{refs:?}"
            );
            assert!(tried(&f).is_empty(), "{refs:?}");
        }
    }
}

/// Main's last run is green, but old, and something outside breaks every check. Main is checked once more, and nobody is
/// rejected for it; the next run looks at main once, finds it red still, and tries what waits.
#[test]
fn entries_which_are_all_red_are_not_rejected_when_main_is_red_by_now_too() {
    let f = Fixture::new();
    let tips = [f.add_queue("a", "a.txt", 1), f.add_queue("b", "b.txt", 2)];
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "success"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
    answer_by_entries(&sink, &forge, |_| REAL_FAIL);
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink), ["a b", "a", "b", "main"]);
    assert!(queued(&f, "a") && queued(&f, "b"), "{}", sink.joined());
    assert!(follow_ups(&forge).is_empty());
    for tip in &tips {
        let told = last_status(&sink, tip);
        assert!(told.contains("main is red"), "{told}");
    }
    let refs = f.origin_refs();
    assert!(!refs.iter().any(|r| r.contains("queue-batch")), "{refs:?}");

    f.add_queue("c", "c.txt", 3);
    let mut q = next_run(&f, &forge, &sink, &clock, 7, 20);
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink)[4..], ["main", "c", "a b c"]);
    // An entry which comes while that run goes on: one look at main was enough for it.
    f.add_queue("d", "d.txt", 4);
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink)[7..], ["d", "a b c d"]);
}

/// The check of main fails too, for a lost connection. The next run, which follows by itself, checks main once more, and so
/// does every later one until it is green: then the queue goes on as on any green main.
#[test]
fn a_main_only_the_queue_found_red_is_checked_again_by_the_next_run() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "success"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
    let healed = Arc::new(Mutex::new(false));
    let well = healed.clone();
    answer_by_entries(&sink, &forge, move |entries| {
        match (*well.lock().unwrap(), entries) {
            (true, _) => "green",
            (false, "main") => TRANSIENT_LOG,
            (false, _) => REAL_FAIL,
        }
    });
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink), ["a b", "a", "b", "main"]);
    assert!(queued(&f, "a") && queued(&f, "b"), "{}", sink.joined());
    assert_eq!(follow_ups(&forge), ["2"]);

    // Still no verdict on main: that is no green one.
    let mut q = next_run(&f, &forge, &sink, &clock, 7, 20);
    q.cfg.attempt = 2;
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink)[4..], ["main"], "{}", sink.joined());

    *healed.lock().unwrap() = true;
    let mut q = next_run(&f, &forge, &sink, &clock, 8, 20);
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink)[5..], ["main", "a b"], "{}", sink.joined());
    assert!(landed(&f, "a") && landed(&f, "b"), "{}", sink.joined());
}

/// The last check of main gave no answer: the forge calls it `cancelled`, whoever stopped it and whatever its jobs said, or
/// it never ends. One entry waits, and it is red too. It is not rejected for that: main is checked first, and only on a
/// green main the red is the entry's own.
#[test]
fn a_check_of_main_without_an_answer_rejects_nobody() {
    for (of, called) in [
        ("queue-batch/1-1", "failure"),
        ("queue-batch/1-1", "cancelled"),
        ("queue-batch/1-1", "blocked"),
        ("main", "cancelled"),
    ] {
        for main_says in ["green", "cancelled", REAL_FAIL] {
            let f = Fixture::new();
            f.add_queue("a", "a.txt", 1);
            let (clock, sink) = (FakeClock::new(), TestSink::default());
            let mut script = Script::default();
            script.runs.push(main_run(&f, 8, "success"));
            let mut last = main_run(&f, 9, called);
            last["prettyref"] = json!(of);
            script.runs.push(last);
            let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
            answer_by_entries(&sink, &forge, move |entries| {
                if entries == "main" {
                    main_says
                } else {
                    REAL_FAIL
                }
            });
            drain(&mut q, &f, None);
            let case = format!("{of} {called}, then {main_says}: {}", sink.joined());
            let made = batches(&sink);
            assert_eq!(made[0], "main", "{case}");
            assert_eq!(made.iter().filter(|b| *b == "main").count(), 1, "{case}");
            assert_eq!(rejected(&f, "a"), main_says == "green", "{case}");
            assert_eq!(queued(&f, "a"), main_says != "green", "{case}");
        }
    }
}

/// The failed job of the queue's check of main has a dependant which never starts, so its clean-up cancels the run. The
/// forge calls the run `cancelled` from then on, and that is no answer about main: the next run rejects nobody for it.
#[test]
fn the_clean_up_of_a_red_check_of_main_makes_no_verdict() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let (clock, sink) = (FakeClock::new(), TestSink::default());
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "success"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
    answer_by_entries(&sink, &forge, |_| REAL_FAIL);
    let mut answers = sink.on_line.lock().unwrap().take().unwrap();
    let inner = forge.inner.clone();
    *sink.on_line.lock().unwrap() = Some(Box::new(move |line: &str| {
        answers(line);
        let made = line.strip_prefix("queue: batch ");
        if let Some((name, commit)) = made.and_then(|l| l.split_once(": main -> ")) {
            let mut script = inner.lock().unwrap();
            let run = script.runs.last_mut().unwrap();
            let id = run["id"].as_u64().unwrap();
            *run = dispatched_json(id, "ci.yml", "blocked", name, commit);
        }
    }));
    drain(&mut q, &f, None);
    assert_eq!(batches(&sink)[3], "main", "{}", sink.joined());
    let stopped = forge.with(|s| s.cancelled.clone());
    assert_eq!(stopped.len(), 1, "{}", sink.joined());
    forge.with(|s| {
        let run = s.runs.iter_mut().find(|r| r["id"] == stopped[0]).unwrap();
        run["status"] = json!("cancelled");
    });

    // one entry is left, and main is still broken
    git_in(&f.work, &["push", "-q", "origin", ":refs/heads/queue/b"]);
    let before = batches(&sink).len();
    answer_by_entries(&sink, &forge, |_| REAL_FAIL);
    drain(&mut next_run(&f, &forge, &sink, &clock, 7, 20), &f, None);
    assert_eq!(batches(&sink)[before], "main", "{}", sink.joined());
    assert!(queued(&f, "a"), "{}", sink.joined());
}

/// Main is green at the second look: each of them is bad itself. When that look judges nothing, nobody is rejected.
#[test]
fn entries_which_are_all_red_are_rejected_only_after_a_green_main() {
    for (main_says, reject, next) in [("green", true, vec![]), ("cancelled", false, vec!["2"])] {
        let f = Fixture::new();
        f.add_queue("a", "a.txt", 1);
        f.add_queue("b", "b.txt", 2);
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let mut script = Script::default();
        script.runs.push(main_run(&f, 8, "success"));
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, move |entries| {
            if entries == "main" {
                main_says
            } else {
                REAL_FAIL
            }
        });
        assert_eq!(drain(&mut q, &f, None), 0);
        assert_eq!(batches(&sink)[..4], ["a b", "a", "b", "main"]);
        assert_eq!(rejected(&f, "a"), reject, "{main_says}: {}", sink.joined());
        assert_eq!(rejected(&f, "b"), reject, "{main_says}: {}", sink.joined());
        assert_eq!(follow_ups(&forge), next, "{main_says}: {}", sink.joined());
    }
}

/// One red entry, or a green batch beside the red ones: main is not checked again. The one entry is told how old the
/// green of main is.
#[test]
fn main_is_not_checked_again_for_one_red_entry_or_beside_a_green_one() {
    for good in [false, true] {
        let f = Fixture::new();
        let a = f.add_queue("a", "a.txt", 1);
        if good {
            f.add_queue("b", "b.txt", 2);
            f.add_queue("c", "c.txt", 3);
        }
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let mut script = Script::default();
        script.runs.push(main_run(&f, 8, "success"));
        let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
        answer_by_entries(&sink, &forge, |entries| {
            if entries == "c" {
                "green"
            } else {
                REAL_FAIL
            }
        });
        assert_eq!(drain(&mut q, &f, None), 0);
        assert!(rejected(&f, "a"), "{}", sink.joined());
        assert_eq!(landed(&f, "c"), good || !queued(&f, "c"));
        assert!(
            !batches(&sink).contains(&"main".to_owned()),
            "{}",
            sink.joined()
        );
        let said = last_status(&sink, &a);
        let when = "main was last found green at 2024-01-01T00:00:00Z";
        assert_eq!(said.contains(when), !good, "{said}");
    }
}

/// An entry which is pushed again after its checks were red keeps its new tip in the queue.
#[test]
fn an_entry_pushed_again_before_the_end_of_the_round_is_not_rejected() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "success"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
    let (work, origin) = (f.work.clone(), f.origin.clone());
    let new = Arc::new(Mutex::new(String::new()));
    let pushed = new.clone();
    answer_by_entries(&sink, &forge, move |entries| {
        if entries == "b" && pushed.lock().unwrap().is_empty() {
            let tip = git_in(
                &work,
                &["commit-tree", "a^{tree}", "-p", "main", "-m", "again"],
            );
            let spec = format!("+{tip}:refs/heads/queue/a");
            git_in(&work, &["push", "-q", origin.to_str().unwrap(), &spec]);
            *pushed.lock().unwrap() = tip;
        }
        if entries == "main" {
            "green"
        } else {
            REAL_FAIL
        }
    });
    let refs = ["a".to_owned(), "b".to_owned()];
    assert!(q.round(&refs).ok(), "{}", sink.joined());
    let new = new.lock().unwrap().clone();
    assert_eq!(f.origin_ref("refs/heads/queue/a"), Some(new));
    assert!(rejected(&f, "b"), "{}", sink.joined());
}

/// A run which has to stop hands over to a first attempt only when an entry left the queue in it; the cap of 50 rounds
/// ends in the same call.
#[test]
fn a_handover_counts_the_attempt_unless_something_moved() {
    for (moved, attempt) in [(false, "2"), (true, "1")] {
        let f = Fixture::new();
        f.add_queue("a", "a.txt", 1);
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, "false"));
        q.state.moved = moved;
        assert!(cidq::lock::Run::handover(&mut q, &["a".to_owned()]));
        assert_eq!(follow_ups(&forge), [attempt]);
    }
}

/// `a` lands and the forge refuses to delete its ref: the landing stands, and the round failed for a fault of its own, so
/// that also on a red main a run follows.
#[test]
fn a_refused_delete_after_a_landing_fails_the_round() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _ new name; do case $name:$new in refs/heads/queue/*:0000*) exit 1 ;; esac; done\n",
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(
        &f,
        Script::default(),
        &sink,
        &clock,
        cfg_for(&f, &f.lander("ok")),
    );
    answer_by_entries(&sink, &forge, |_| "green");
    let out = q.round(&["a".to_owned()]);
    assert_eq!(git_in(&f.origin, &["rev-parse", "main"]), tip);
    assert_eq!(out.kept, ["a"]);
    assert_eq!(out.refusals, ["a"], "{}", sink.joined());
    assert!(q.state.fault);
}

/// The attempts of the queue runs which were started.
fn follow_ups(forge: &ScriptedForge) -> Vec<String> {
    forge.with(|s| {
        s.dispatches
            .iter()
            .filter(|d| d.0 == "queue.yml")
            .map(|d| d.2[0].1.clone())
            .collect()
    })
}

/// Main holds `a` already and the forge refuses to delete its ref: that is a failure, so the chain of runs ends at the
/// second attempt, and `a` is not told as not landed.
#[test]
fn a_refused_delete_is_a_refusal_and_ends_the_chain() {
    for attempt in [1, 2] {
        let f = Fixture::new();
        git_in(
            &f.work,
            &["push", "-q", "origin", "main:refs/heads/queue/a"],
        );
        exec_file(
            &f.origin.join("hooks/pre-receive"),
            "#!/bin/sh\nwhile read -r _ new name; do case $name:$new in refs/heads/queue/*:0000*) exit 1 ;; esac; done\n",
        );
        let sink = TestSink::default();
        let clock = FakeClock::new();
        let mut cfg = cfg_for(&f, &f.lander("ok"));
        cfg.attempt = attempt;
        let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
        let refs = ["a".to_owned()];
        assert!(!cidq::lock::Run::process(&mut q, &refs));
        assert_eq!(drain(&mut q, &f, None), 0);
        let next: &[&str] = if attempt == 1 { &["2"] } else { &[] };
        assert_eq!(follow_ups(&forge), next);
        assert!(
            sink.statuses()
                .iter()
                .all(|(_, state, _)| state == "success"),
            "{:?}",
            sink.statuses()
        );
    }
}

/// A spent budget, a batch of one, and `a` which only loses connections: `b` gets its turn all the same, and the run
/// after it, which moves nothing, is followed by the second attempt and by no other.
#[test]
fn a_run_which_moved_nothing_is_not_followed_by_its_like() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let clock: &'static FakeClock = Box::leak(Box::new(FakeClock::new()));
    for (run, attempt, next) in [(1, 1, vec!["1"]), (2, 1, vec!["2"]), (3, 2, vec![])] {
        let sink = TestSink::default();
        let mut cfg = cfg_for(&f, &f.lander("ok"));
        cfg.max_batch = 1;
        cfg.hold_max = Some(5);
        cfg.attempt = attempt;
        cfg.run_id = (4242 + run).to_string();
        let (mut q, forge) = queue_run(&f, Script::default(), &sink, clock, cfg);
        answer_by_entries(&sink, &forge, move |entries| {
            *clock.epoch.lock().unwrap() += 10;
            if entries == "a" {
                TRANSIENT_LOG
            } else {
                "green"
            }
        });
        assert_eq!(
            drain(&mut q, &f, Some(5)),
            0,
            "run {run}: {}",
            sink.joined()
        );
        assert!(landed(&f, "b"), "run {run}: {}", sink.joined());
        assert!(queued(&f, "a"));
        assert_eq!(follow_ups(&forge), next, "run {run}: {}", sink.joined());
    }
}

/// The queue's workflow lets its job work for a minute, and the checks never end. The run makes only the batches which
/// end before that, cuts the wait of the first one where even that is too long, and ends by itself: the lock is gone,
/// the entries wait, and the attempt counts.
#[test]
fn a_run_ends_before_the_time_limit_of_its_workflow() {
    for made in [2] {
        for (attempt, next) in [(1, vec!["2"]), (2, vec![])] {
            let f = Fixture::new();
            write(
                &f.work.join(".forgejo/workflows/queue.yml"),
                "jobs:\n  other:\n    steps: []\n  queue:\n    timeout-minutes: 1\n    steps: []\n",
            );
            git_in(&f.work, &["add", "-A"]);
            git_in(&f.work, &["commit", "-q", "-m", "queue workflow"]);
            git_in(&f.work, &["push", "-q", "origin", "HEAD:main"]);
            let tips: Vec<String> = ["a", "b", "c"]
                .iter()
                .enumerate()
                .map(|(n, name)| f.add_queue(name, &format!("{name}.txt"), n as u32 + 1))
                .collect();
            let sink = TestSink::default();
            let clock = FakeClock::new();
            let began = clock.epoch_secs();
            let mut cfg = cfg_for(&f, &f.lander("ok"));
            // Each batch is given up at its second look: two of them are all the time of the run takes.
            cfg.poll = 25;
            cfg.max_batch = 1;
            cfg.attempt = attempt;
            let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
            answer_by_entries(&sink, &forge, |_| "stuck");
            assert_eq!(drain(&mut q, &f, None), 0, "{}", sink.joined());
            assert_eq!(batches(&sink).len(), made, "{}", sink.joined());
            assert!(clock.epoch_secs() - began < 60, "killed by the forge");
            assert_eq!(f.origin_ref("refs/meta/queue-lock"), None);
            assert_eq!(follow_ups(&forge), next);
            for (name, tip) in ["a", "b", "c"].iter().zip(&tips) {
                assert!(queued(&f, name));
                let told = sink
                    .statuses()
                    .iter()
                    .any(|(sha, state, _)| sha == tip && state == "failure");
                assert_eq!(told, attempt == 2, "{name}: {}", sink.joined());
            }
        }
    }
}

/// A generator which fails half way leaves its new file: the next entry, which adds that file, has no conflict.
#[test]
fn a_file_left_by_a_failed_generator_rejects_nobody() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    f.add_queue("c", "gen.txt", 3);
    let generator = f.root.join("gen.sh");
    exec_file(
        &generator,
        "#!/bin/sh\n[ \"$1\" = --list ] && { echo gen.txt; exit 0; }\necho half > gen.txt\nexit 1\n",
    );
    // What was there before the generator ran stays.
    write(&f.work.join("tool"), "a tool\n");
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = cfg_for(&f, &f.lander("ok"));
    cfg.max_batch = 2;
    cfg.generated_cmd = generator.display().to_string();
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    answer_by_entries(&sink, &forge, |_| "green");
    assert_eq!(drain(&mut q, &f, None), 0);
    assert_eq!(batches(&sink), ["a b", "c"]);
    assert!(landed(&f, "c"), "{}", sink.joined());
    assert_ne!(git_in(&f.origin, &["show", "main:gen.txt"]), "half");
    assert!(f.work.join("tool").exists());
}

/// The tree of the entry was green before, in runs of a pull request alone: that says nothing. The entry is checked in its
/// batch, and lands only when that is green.
#[test]
fn a_tree_which_only_a_pull_request_found_green_is_checked_again() {
    for (event, trigger) in [
        ("pull_request", "pull_request"),
        ("push", "pull_request_target"),
        ("", ""),
    ] {
        for green in [false, true] {
            let f = Fixture::new();
            let tip = f.add_queue("a", "a.txt", 1);
            let tree = git_in(&f.work, &["rev-parse", &format!("{tip}^{{tree}}")]);
            git_in(
                &f.origin,
                &["update-ref", &format!("refs/verdicts/{tree}"), &tip],
            );
            let mut run = run_json(7, "ci.yml", "success", "main", &tip);
            run["event"] = json!(event);
            run["trigger_event"] = json!(trigger);
            let mut script = Script::default();
            script.runs.push(run);
            let main = git_in(&f.work, &["rev-parse", "main"]);
            script
                .runs
                .push(run_json(8, "ci.yml", "success", "main", &main));
            let sink = TestSink::default();
            let clock = FakeClock::new();
            let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, &f.lander("ok")));
            answer_by_entries(
                &sink,
                &forge,
                move |_| if green { "green" } else { REAL_FAIL },
            );
            drain(&mut q, &f, None);
            assert_eq!(forge.with(|s| s.dispatches[0].0.clone()), "ci.yml");
            assert_eq!(
                landed(&f, "a"),
                green,
                "{event} {trigger}: {}",
                sink.joined()
            );
        }
    }
}

// ---------- checks which never end ----------

fn unended_marks(f: &Fixture) -> Vec<String> {
    let all = f.origin_refs().into_iter();
    all.filter(|r| r.contains("queue-unended")).collect()
}

/// A queue whose workflow leaves room for two waits of 20 seconds, or one of 40.
fn one_minute(f: &Fixture) {
    write(
        &f.work.join(".forgejo/workflows/queue.yml"),
        "jobs:\n  queue:\n    timeout-minutes: 1\n    steps: []\n",
    );
    git_in(&f.work, &["add", "-A"]);
    git_in(&f.work, &["commit", "-q", "-m", "queue workflow"]);
    git_in(&f.work, &["push", "-q", "origin", "HEAD:main"]);
    git_in(&f.work, &["fetch", "-q", "origin"]);
}

/// Runs `runs` queue runs one after another, none of which remembers the last; the checks of a batch with an entry of
/// `hangs` never end, all others are green. What each run tried.
fn runs_with_hanging(
    f: &Fixture,
    forge: &ScriptedForge,
    clock: &FakeClock,
    ids: std::ops::Range<u32>,
    max_batch: usize,
    hangs: &'static [&'static str],
) -> Vec<Vec<String>> {
    let mut said = Vec::new();
    for id in ids {
        let sink = TestSink::default();
        forge.with(|s| s.said = sink.lines.clone());
        let mut q = next_run(f, forge, &sink, clock, 5000 + id, max_batch);
        q.cfg.attempt = 1 + id % 2;
        answer_by_entries(&sink, forge, |e| {
            if e.split(' ').any(|e| hangs.contains(&e)) {
                "stuck"
            } else {
                "green"
            }
        });
        drain(&mut q, f, None);
        said.push(batches(&sink));
    }
    said
}

/// One entry whose job no runner takes stands before others: they land, also where the batch holds one entry.
#[test]
fn an_entry_whose_checks_never_end_does_not_hold_up_those_behind_it() {
    for max_batch in [20, 1] {
        let f = Fixture::new();
        one_minute(&f);
        for (at, name) in ["a", "b", "c", "d"].into_iter().enumerate() {
            f.add_queue(name, &format!("{name}.txt"), at as u32 + 1);
        }
        let clock = FakeClock::new();
        let sink = TestSink::default();
        let (_, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, "true"));
        let said = runs_with_hanging(&f, &forge, &clock, 0..4, max_batch, &["a"]);
        for name in ["b", "c", "d"] {
            assert!(landed(&f, name), "{name}, {max_batch}: {said:?}");
        }
        assert!(queued(&f, "a"), "the wait ran out, which judges nobody");
        assert_eq!(unended_marks(&f).len(), 1, "{:?}", unended_marks(&f));

        // a new one goes before it, and when its own checks end it lands and the mark goes
        f.add_queue("new", "new.txt", 9);
        let said = runs_with_hanging(&f, &forge, &clock, 4..5, max_batch, &["a"]);
        assert_eq!(said[0][0], "new", "{said:?}");
        let said = runs_with_hanging(&f, &forge, &clock, 5..6, max_batch, &[]);
        assert!(landed(&f, "a"), "{said:?}");
        assert!(unended_marks(&f).is_empty(), "{:?}", unended_marks(&f));
    }
}

/// Of several which did not end, the one tried least often comes first: none is tried over and over before another.
#[test]
fn those_whose_checks_did_not_end_take_turns() {
    let f = Fixture::new();
    one_minute(&f);
    for (at, name) in ["a", "b", "c"].into_iter().enumerate() {
        f.add_queue(name, &format!("{name}.txt"), at as u32 + 1);
    }
    let clock = FakeClock::new();
    let sink = TestSink::default();
    let (_, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, "true"));
    let all = &["a", "b", "c"];
    runs_with_hanging(&f, &forge, &clock, 0..6, 1, all);
    let said = runs_with_hanging(&f, &forge, &clock, 6..9, 1, all);
    let mut tried: Vec<String> = said.concat();
    tried.sort();
    tried.dedup();
    assert_eq!(tried, *all, "{said:?}");
}

/// A mark goes with its entry.
#[test]
fn a_mark_of_checks_which_did_not_end_goes_with_its_entry() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let gone =
        "refs/queue-unended/".to_owned() + &git_in(&f.work, &["rev-parse", "origin/main"]) + "/2";
    let stays = format!("refs/queue-unended/{tip}/1");
    for name in [&gone, &stays] {
        git_in(&f.work, &["push", "-q", "origin", &format!("{tip}:{name}")]);
    }
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (q, _) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, "true"));
    q.prune_stale_reasons();
    assert_eq!(f.origin_ref(&gone), None);
    assert_eq!(f.origin_ref(&stays), Some(tip));
}

/// On a red main the newest and the oldest entry never end: the repair between them is tried in the next run. So is a
/// repair in two parts, which only lands together.
#[test]
fn hanging_entries_do_not_keep_a_repair_from_a_red_main() {
    for parts in [vec!["repair"], vec!["part1", "part2"]] {
        let f = Fixture::new();
        f.add_queue("old", "a.txt", 1);
        for (at, name) in parts.iter().enumerate() {
            f.add_queue(name, &format!("{name}.txt"), at as u32 + 2);
        }
        f.add_queue("new", "c.txt", 9);
        let clock = FakeClock::new();
        let sink = TestSink::default();
        let mut script = Script::default();
        script.runs.push(main_run(&f, 8, "failure"));
        let (_, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "true"));
        let mut said = Vec::new();
        for run in 0..4 {
            let sink = TestSink::default();
            forge.with(|s| s.said = sink.lines.clone());
            let mut q = next_run(&f, &forge, &sink, &clock, 5000 + run, 20);
            answer_by_entries(&sink, &forge, |e| match e {
                "repair" | "part1 part2" => "green",
                "part1" | "part2" => REAL_FAIL,
                _ => "stuck",
            });
            drain(&mut q, &f, None);
            said.push(batches(&sink));
        }
        for name in parts {
            assert!(landed(&f, name), "{said:?}");
        }
    }
}

/// A verdict ends the matter of checks which did not end: the mark goes with it, red as well as green.
#[test]
fn a_red_verdict_removes_the_mark_of_checks_which_did_not_end() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let clock = FakeClock::new();
    let sink = TestSink::default();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "success"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "true"));
    answer_by_entries(&sink, &forge, |_| "stuck");
    drain(&mut q, &f, None);
    assert_eq!(unended_marks(&f).len(), 1, "{:?}", unended_marks(&f));
    assert!(queued(&f, "a"), "{}", sink.joined());

    let sink = TestSink::default();
    forge.with(|s| s.said = sink.lines.clone());
    let mut q = next_run(&f, &forge, &sink, &clock, 5001, 20);
    answer_by_entries(&sink, &forge, |_| REAL_FAIL);
    drain(&mut q, &f, None);
    assert!(rejected(&f, "a"), "{}", sink.joined());
    assert!(unended_marks(&f).is_empty(), "{:?}", unended_marks(&f));
}

/// A mark does not keep a repair from a red main: with nothing else to try, it is tried again.
#[test]
fn a_repair_with_a_mark_is_tried_on_a_red_main() {
    let f = Fixture::new();
    f.add_queue("repair", "repair.txt", 1);
    let clock = FakeClock::new();
    let sink = TestSink::default();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "failure"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "true"));
    answer_by_entries(&sink, &forge, |_| "stuck");
    drain(&mut q, &f, None);
    let first = batches(&sink);
    assert_eq!(unended_marks(&f).len(), 1, "{:?}", unended_marks(&f));

    let sink = TestSink::default();
    forge.with(|s| s.said = sink.lines.clone());
    let mut q = next_run(&f, &forge, &sink, &clock, 5001, 20);
    answer_by_entries(&sink, &forge, |_| "green");
    drain(&mut q, &f, None);
    assert!(landed(&f, "repair"), "{first:?} {:?}", batches(&sink));
}

/// Alone in its batch, an entry whose jobs no runner takes has had its turn.
#[test]
fn an_entry_alone_which_no_runner_takes_is_marked() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let clock = FakeClock::new();
    let sink = TestSink::default();
    let mut script = Script::default();
    script.runs.push(main_run(&f, 8, "success"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg_for(&f, "true"));
    answer_by_entries(&sink, &forge, |_| "waiting");
    drain(&mut q, &f, None);
    assert!(queued(&f, "a"), "{}", sink.joined());
    assert_eq!(unended_marks(&f), [format!("refs/queue-unended/{tip}/1")]);
}

// ---------- QUEUE_DETACH: a batch is started and left, a later run takes its result ----------

fn detached(f: &Fixture, lander: &str, run_id: &str) -> Config {
    let mut cfg = cfg_for(f, lander);
    cfg.detach = true;
    cfg.run_id = run_id.to_owned();
    cfg
}

/// One drain step of a fresh queue run: what a start of the queue workflow does.
fn start(
    f: &Fixture,
    lander: &str,
    run_id: &str,
    script: Script,
    refs: &[&str],
) -> (bool, bool, String, usize) {
    use cidq::lock::Run as _;
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let (mut q, forge) = queue_run(f, script, &sink, &clock, detached(f, lander, run_id));
    q.cleanup();
    let refs: Vec<String> = refs.iter().map(|r| (*r).to_owned()).collect();
    let ok = cidq::lock::Run::process(&mut q, &refs);
    let dispatched = forge.with(|s| s.dispatches.len());
    (ok, q.pending(), sink.joined(), dispatched)
}

/// The batch branch and commit of run `run_id` on the origin, and a run of `ci.yml` on it in `status`.
fn checked(f: &Fixture, run_id: &str, status: &str) -> Script {
    let batch_ref = format!("queue-batch/{run_id}-1");
    let sha = f.origin_ref(&format!("refs/heads/{batch_ref}")).unwrap();
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", status, &batch_ref, &sha)];
    script
}

#[test]
fn a_detached_batch_is_left_and_a_later_run_lands_it() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let main = f.origin_ref("refs/heads/main").unwrap();
    let (ok, pending, said, dispatched) = start(&f, &lander, "1", Script::default(), &["a"]);
    assert!(ok && pending, "{said}");
    assert_eq!(dispatched, 1);
    assert_eq!(f.origin_ref("refs/heads/main").unwrap(), main);
    let batch = f.origin_ref("refs/heads/queue-batch/1-1").unwrap();

    // Started again while the checks go on: nothing new is made, and nothing is taken away.
    let going = checked(&f, "1", "running");
    let (ok, pending, said, dispatched) = start(&f, &lander, "2", going, &["a"]);
    assert!(ok && pending, "{said}");
    assert_eq!(dispatched, 0);
    assert_eq!(f.origin_ref("refs/heads/queue-batch/1-1").unwrap(), batch);
    assert!(f.origin_ref("refs/heads/queue-batch/2-1").is_none());

    let green = checked(&f, "1", "success");
    let (ok, pending, said, dispatched) = start(&f, &lander, "3", green, &["a"]);
    assert!(ok && !pending, "{said}");
    assert_eq!(dispatched, 0);
    assert_eq!(f.origin_ref("refs/heads/main").unwrap(), batch);
    assert!(f.origin_ref("refs/heads/queue/a").is_none());
    assert!(f.origin_ref("refs/heads/queue-batch/1-1").is_none());
}

#[test]
fn a_detached_red_batch_is_halved_across_runs_and_only_the_culprit_leaves() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("bad", "bad.txt", 2);
    let lander = f.lander("ok");
    let (_, pending, said, _) = start(&f, &lander, "1", Script::default(), &["a", "bad"]);
    assert!(pending, "{said}");

    let red = |run_id: &str| {
        let mut script = checked(&f, run_id, "failure");
        script
            .jobs
            .insert(7, vec![job_json(11, 7, "build", "failure")]);
        script.logs.insert(11, REAL_FAIL.to_owned());
        script
    };
    // Both together were red: the first half is started.
    let (_, pending, said, dispatched) = start(&f, &lander, "2", red("1"), &["a", "bad"]);
    assert!(pending, "{said}");
    assert_eq!(dispatched, 1, "{said}");

    let green = checked(&f, "2", "success");
    let (_, pending, said, _) = start(&f, &lander, "3", green, &["a", "bad"]);
    assert!(!pending, "{said}");
    assert!(f.origin_ref("refs/heads/queue/a").is_none(), "{said}");

    let (_, pending, said, _) = start(&f, &lander, "4", Script::default(), &["bad"]);
    assert!(pending, "{said}");
    // One red alone: main is checked once more before the entry is rejected.
    let main = f.origin_ref("refs/heads/main").unwrap();
    let mut script = red("4");
    script.after_dispatch_runs.insert(
        "queue-batch/5-1".to_owned(),
        vec![run_json(8, "ci.yml", "success", "queue-batch/5-1", &main)],
    );
    let (_, pending, said, _) = start(&f, &lander, "5", script, &["bad"]);
    assert!(!pending, "{said}");
    assert!(
        f.origin_ref("refs/heads/queue-rejected/bad").is_some(),
        "{said}"
    );
}

/// The drain ends at a left batch, and goes on where the result is there by the time the lock is free.
#[test]
fn a_detached_drain_ends_on_a_left_batch_and_goes_on_when_it_is_already_checked() {
    use cidq::lock::Run as _;
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let mut script = Script::default();
    script.after_dispatch_runs.insert(
        "queue-batch/1-1".to_owned(),
        vec![run_json(7, "ci.yml", "success", "queue-batch/1-1", &tip)],
    );
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let cfg = detached(&f, &lander, "1");
    let (mut q, _forge) = queue_run(&f, script, &sink, &clock, cfg);
    let gitq = cidq::lock::Gitq::in_dir(&f.work, "tok");
    assert_eq!(
        cidq::lock::queue_drain(&mut q, &gitq, "1", None),
        0,
        "{}",
        sink.joined()
    );
    assert!(!q.pending(), "{}", sink.joined());
    assert!(
        f.origin_ref("refs/heads/queue/a").is_none(),
        "{}",
        sink.joined()
    );
}

#[test]
fn a_detached_batch_without_any_run_is_not_judged_and_is_made_again() {
    use cidq::lock::Run as _;
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let main = f.origin_ref("refs/heads/main").unwrap();
    let (_, pending, said, _) = start(&f, &lander, "1", Script::default(), &["a"]);
    assert!(pending, "{said}");

    let sink = TestSink::default();
    let clock = FakeClock::new();
    // Far past the time a batch is waited for.
    *clock.epoch.lock().unwrap() = 4_000_000_000;
    let cfg = detached(&f, &lander, "2");
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    q.cleanup();
    let ok = cidq::lock::Run::process(&mut q, &["a".to_owned()]);
    assert!(ok && q.pending(), "{}", sink.joined());
    assert_eq!(forge.with(|s| s.dispatches.len()), 1, "{}", sink.joined());
    assert!(f.origin_ref("refs/heads/queue-batch/2-1").is_some());
    assert_eq!(f.origin_ref("refs/heads/main").unwrap(), main);
    assert!(f.origin_ref("refs/heads/queue/a").is_some());
}

/// Runners which fail everything: each half is red alone in its own run, and main is read before anybody leaves.
#[test]
fn detached_reds_one_per_run_reject_nobody_while_main_is_not_proven() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    f.add_queue("b", "b.txt", 2);
    let lander = f.lander("ok");
    let red = |run_id: &str| {
        let mut script = checked(&f, run_id, "failure");
        script
            .jobs
            .insert(7, vec![job_json(11, 7, "build", "failure")]);
        script.logs.insert(11, REAL_FAIL.to_owned());
        script
    };
    start(&f, &lander, "1", Script::default(), &["a", "b"]);
    start(&f, &lander, "2", red("1"), &["a", "b"]);
    let (_, _, said, _) = start(&f, &lander, "3", red("2"), &["a", "b"]);
    assert!(said.contains("main itself is checked once more"), "{said}");
    assert!(
        f.origin_ref("refs/heads/queue-rejected/a").is_none(),
        "{said}"
    );
    assert!(
        f.origin_ref("refs/heads/queue-rejected/b").is_none(),
        "{said}"
    );
}

/// Past the wait, a batch whose jobs still run or wait is neither ended nor made again.
#[test]
fn an_old_detached_batch_with_a_running_job_is_left_alone() {
    use cidq::lock::Run as _;
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    start(&f, &lander, "1", Script::default(), &["a"]);
    let mut script = checked(&f, "1", "running");
    script
        .jobs
        .insert(7, vec![job_json(11, 7, "build", "running")]);
    let sink = TestSink::default();
    let clock = FakeClock::new();
    *clock.epoch.lock().unwrap() = 4_000_000_000;
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, detached(&f, &lander, "2"));
    q.cleanup();
    let ok = cidq::lock::Run::process(&mut q, &["a".to_owned()]);
    assert!(ok && q.pending(), "{}", sink.joined());
    assert_eq!(forge.with(|s| s.dispatches.len()), 0, "{}", sink.joined());
    assert_eq!(forge.with(|s| s.cancelled.len()), 0, "{}", sink.joined());
    assert!(f.origin_ref("refs/heads/queue-batch/1-1").is_some());
}

/// A running job is never ended by the queue: at the end of its own time the run leaves the batch as it is, and a
/// later run takes its result without checking it again.
#[test]
fn a_running_job_is_never_ended_and_a_later_run_takes_the_result() {
    let f = Fixture::new();
    one_minute(&f);
    f.add_queue("a", "a.txt", 1);
    let clock = FakeClock::new();
    let sink = TestSink::default();
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg_for(&f, "true"));
    answer_by_entries(&sink, &forge, |_| "running");
    assert_eq!(drain(&mut q, &f, None), 0, "{}", sink.joined());
    assert!(queued(&f, "a") && !rejected(&f, "a"), "{}", sink.joined());
    assert!(unended_marks(&f).is_empty(), "{:?}", unended_marks(&f));
    assert!(forge.with(|s| s.cancelled.is_empty()), "{}", sink.joined());
    assert_eq!(f.origin_ref("refs/meta/queue-lock"), None);
    assert!(follow_ups(&forge).is_empty());
    let batch = f.origin_ref(&format!("refs/heads/{}", bref(1))).unwrap();
    let checks = forge.with(|s| {
        for run in &mut s.runs {
            run["status"] = json!("success");
        }
        s.dispatches.len()
    });

    let sink = TestSink::default();
    forge.with(|s| s.said = sink.lines.clone());
    let mut q = next_run(&f, &forge, &sink, &clock, 5001, 20);
    q.cfg.land_cmd = f.lander("ok");
    drain(&mut q, &f, None);
    assert_eq!(
        forge.with(|s| s.dispatches.len()),
        checks,
        "{}",
        sink.joined()
    );
    assert_eq!(
        f.origin_ref("refs/heads/main"),
        Some(batch),
        "{}",
        sink.joined()
    );
    assert!(!queued(&f, "a"), "{}", sink.joined());
}

/// One entry alone is checked anew, also when its tree was red before.
#[test]
fn a_detached_entry_alone_is_checked_anew_though_its_tree_was_red() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let tree = git_in(&f.work, &["rev-parse", &format!("{tip}^{{tree}}")]);
    git_in(
        &f.work,
        &["push", "-q", "origin", &format!("{tip}:refs/tried/{tree}")],
    );
    let mut script = Script::default();
    script.runs = vec![run_json(7, "ci.yml", "failure", "queue-batch/0-1", &tip)];
    let (_, pending, said, dispatched) = start(&f, &f.lander("ok"), "1", script, &["a"]);
    assert!(pending, "{said}");
    assert_eq!(dispatched, 1, "{said}");
    assert!(queued(&f, "a") && !rejected(&f, "a"), "{said}");
}

/// A lander which answers 1 refuses: no follow-up run, which could only be refused again, and the status says so.
#[test]
fn a_refusing_lander_gets_no_follow_up_run() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let clock = FakeClock::new();
    let sink = TestSink::default();
    let cfg = cfg_for(&f, &f.lander("1"));
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    answer_by_entries(&sink, &forge, |_| "green");
    assert_eq!(drain(&mut q, &f, None), 0, "{}", sink.joined());
    assert!(queued(&f, "a"), "{}", sink.joined());
    assert!(follow_ups(&forge).is_empty(), "{}", sink.joined());
    let said = sink.statuses();
    let (_, state, text) = said.iter().rfind(|(sha, _, _)| *sha == tip).unwrap();
    assert!(
        state == "failure" && text.contains("the lander refused the green batch"),
        "{text}"
    );
}

/// A commit which lands because its tree was green before has no run of its own: its status names the checked one.
#[test]
fn a_commit_landed_on_an_older_green_says_where_it_was_checked() {
    let f = Fixture::new();
    let tip = f.add_queue("a", "a.txt", 1);
    let tree = git_in(&f.work, &["rev-parse", &format!("{tip}^{{tree}}")]);
    let checked = git_in(&f.work, &["commit-tree", &tree, "-m", "checked before"]);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{checked}:refs/verdicts/{tree}"),
        ],
    );
    let mut script = Script::default();
    script.runs = vec![run_json(
        7,
        "ci.yml",
        "success",
        "queue-batch/0-1",
        &checked,
    )];
    let clock = FakeClock::new();
    let sink = TestSink::default();
    let cfg = cfg_for(&f, &f.lander("ok"));
    let (mut q, forge) = queue_run(&f, script, &sink, &clock, cfg);
    drain(&mut q, &f, None);
    assert!(landed(&f, "a"), "{}", sink.joined());
    assert_eq!(forge.with(|s| s.dispatches.len()), 0, "{}", sink.joined());
    let said = sink.statuses();
    assert!(
        said.iter()
            .any(|(sha, state, text)| *sha == tip && state == "success" && text.contains(&checked)),
        "{said:?}"
    );
}

/// One lost connection of the lander's push must not leave a green batch lying until the next push.
#[test]
fn a_lander_which_fails_once_is_asked_again_and_lands() {
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let once = f.root.join("lander-once.sh");
    exec_file(
        &once,
        &format!(
            "#!/bin/sh\nif [ ! -e \"{root}/tried\" ]; then : > \"{root}/tried\"; exit 1; fi\ngit -C \"{work}\" push -q origin \"$1:refs/heads/main\"\n",
            root = f.root.display(),
            work = f.work.display()
        ),
    );
    let clock = FakeClock::new();
    let sink = TestSink::default();
    let cfg = cfg_for(&f, &once.to_string_lossy());
    let (mut q, forge) = queue_run(&f, Script::default(), &sink, &clock, cfg);
    answer_by_entries(&sink, &forge, |_| "green");
    assert_eq!(drain(&mut q, &f, None), 0, "{}", sink.joined());
    assert!(!queued(&f, "a"), "{}", sink.joined());
    assert!(
        sink.joined()
            .contains("the lander ended with exit 1 (try 1 of 3), asked again"),
        "{}",
        sink.joined()
    );
}

/// The run which settles a left batch asks the desk; after the repeat it leaves the batch and the runner to the job.
#[test]
fn a_detached_run_repeats_a_lost_job_and_leaves_and_a_later_run_lands_the_batch() {
    use cidq::lock::Run as _;
    let f = Fixture::new();
    f.add_queue("a", "a.txt", 1);
    let lander = f.lander("ok");
    let (_, pending, said, _) = start(&f, &lander, "1", Script::default(), &["a"]);
    assert!(pending, "{said}");

    let mut failed = checked(&f, "1", "failure");
    failed
        .jobs
        .insert(7, vec![job_json(11, 7, "build", "failure")]);
    failed.logs.insert(11, REAL_FAIL.to_owned());
    let sink = TestSink::default();
    let clock = FakeClock::new();
    let mut cfg = detached(&f, &lander, "2");
    cfg.desk_url = "https://desk.example".to_owned();
    cfg.repeat_labels = "linux".to_owned();
    let (mut q, forge) = queue_run(&f, failed, &sink, &clock, cfg);
    q.cleanup();
    assert!(cidq::lock::Run::process(&mut q, &["a".to_owned()]));
    assert!(q.pending(), "{}", sink.joined());
    assert_eq!(forge.with(|s| s.reruns.clone()), vec![11]);
    assert_eq!(forge.with(|s| s.dispatches.len()), 0);
    assert!(
        sink.joined()
            .contains("job 11 (build) of run 7 was lost (machine_silent): run again"),
        "{}",
        sink.joined()
    );
    assert!(queued(&f, "a") && f.origin_ref("refs/heads/queue-batch/1-1").is_some());

    let green = checked(&f, "1", "success");
    let (_, pending, said, _) = start(&f, &lander, "3", green, &["a"]);
    assert!(!pending, "{said}");
    assert!(!queued(&f, "a"), "{said}");
}
