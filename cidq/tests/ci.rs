#![allow(clippy::field_reassign_with_default)]
//! The scripted forge below is built field by field in each case, as the shell reassigns its canned
//! tables between sections; that is the point of the fixture, so the lint is off for this file.
//! Port of `tools/queue/queue-stalled.test.sh` cases 1-13 (case 14 `reject`, case 15 `build`/
//! `nothing_to_land` are outside this slice's lines `166-357, 398-407` and are not ported here) as Rust tests.
//! Case names keep the shell's numbers. Everything runs against [`cidf`]'s fake Forgejo in memory through a real
//! [`cidf::Api`], with an injected clock that never sleeps: the suite finishes in well under a second.
//!
//! Mapping of the shell's canned `api()` onto the fake: `RUNS`/`JOBS`/`LOG` become declared runs, jobs and logs;
//! a scripted sequence (`RUNNING` then `WAITING`, the post-rerun answers) that the fake cannot change by itself is
//! driven by a wrapper [`Http`] below (`Scripted`), which holds the same tables and answers the same paths the
//! canned `api()` did: runs by `head_sha`, jobs by run, logs by job, cancel and rerun as recorded writes. The
//! wrapper's state is set between polls from the test, exactly as the shell reassigns `RUNS`/`JOBS`/`LOGS`.

use cidf::connect;
use cidf::http::{Method, Request, Response};
use cidf::testing::FakeForgejo;
use cidf::{Api, Forge, Kind, RepoId, Token};
use cidq::ci::{
    cancel_orphans, cancel_snapshot_runs, did_not_run_log, failed_job, fault_jobs,
    not_published_line, own_red, own_red_api, red_jobs, red_transient, runs_on_branch,
    settle_faults, stalled_red, transient_log, verdict, wait_ci, BatchRecord, BatchSnapshot,
    CiConfig, Clock, RedLogs, SettleOutcome, SystemClock, WaitOutcome,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REPO: &str = "example-org/example-repo";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SHA_C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const SHA_B2: &str = "1111111111111111111111111111111111111111";
const SHA_BAD: &str = "2222222222222222222222222222222222222222";
const SHA_OTHER: &str = "3333333333333333333333333333333333333333";
const SHA_GONE: &str = "4444444444444444444444444444444444444444";

const FAULT_FLEET: &str = "2026-12-19T15:21:44.8906189Z Runner 5c85b33f-bdd6-4151-8634-f6eaf1a37730 (version:v13.1.0) received task 11037460 of job fleet, triggered by event: workflow_dispatch\n2026-12-19T15:21:44.8929483Z workflow prepared\n2026-12-19T15:21:44.8931212Z context canceled\n";
const FAULT_HISTORY: &str = "2026-12-19T15:21:38.9446915Z Runner 322c2021-49c9-43e8-be6d-3e35947bc5ce (version:v13.1.0) received task 11037440 of job history, triggered by event: workflow_dispatch\n2026-12-19T15:21:38.9491984Z workflow prepared\n2026-12-19T15:21:38.9495526Z context canceled\n";
const REAL_FAIL: &str = "2026-12-19T14:24:08.4637421Z Runner 9186eb29-6efa-4e0e-8422-f92e9dea0731 (version:v13.1.0) received task 11035580 of job fleet, triggered by event: workflow_dispatch\n2026-12-19T14:24:08.4691692Z workflow prepared\n2026-12-19T14:24:08.4735631Z \u{2b50} Run Main Run fleet\n2026-12-19T14:24:24.4403978Z ccid: bash failed: exit status: 1\n2026-12-19T14:24:24.4631765Z \u{1f3c1}  Job failed\n2026-12-19T14:24:24.4646742Z Job 'fleet' failed\n";

/// A clock that advances only when slept: `now` moves by exactly the durations slept, never by real time.
struct FakeClock {
    t: Mutex<Instant>,
    slept: Mutex<Duration>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            t: Mutex::new(Instant::now()),
            slept: Mutex::new(Duration::ZERO),
        }
    }

    fn total_slept(&self) -> Duration {
        *self.slept.lock().unwrap()
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.t.lock().unwrap()
    }

    fn sleep(&self, dur: Duration) {
        *self.t.lock().unwrap() += dur;
        *self.slept.lock().unwrap() += dur;
    }

    fn epoch_secs(&self) -> i64 {
        1_000_000 + self.total_slept().as_secs() as i64
    }
}

/// The shell's `say` output, collected: each notice rendered by `cidn` (lines only; statuses set none here).
struct Said {
    lines: Arc<Mutex<Vec<String>>>,
}

impl Said {
    fn new() -> Self {
        Self {
            lines: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn take(&self) -> Vec<String> {
        self.lines.lock().unwrap().drain(..).collect()
    }

    fn sink(&self) -> impl FnMut(cidn::Notice) + '_ {
        let lines = self.lines.clone();
        move |notice: cidn::Notice| {
            if let Some(line) = notice.line() {
                lines.lock().unwrap().push(line);
            }
        }
    }

    fn line_sink(&self) -> impl FnMut(&str) + '_ {
        let lines = self.lines.clone();
        move |line: &str| lines.lock().unwrap().push(line.to_owned())
    }
}

fn new_said() -> Said {
    Said::new()
}

/// The shell's `run STATUS`: one ci.yml run (id 7) on `SHA`, no ref stated.
fn run_json(status: &str) -> Value {
    json!({"id": 7, "workflow_id": "ci.yml", "status": status, "commit_sha": SHA})
}

fn job_json(id: u64, name: &str, status: &str) -> Value {
    json!({"id": id, "name": name, "status": status, "run_id": 7})
}

/// A `cidf::Api` over the in-memory fake forge, with the fake kept for assertions.
fn api_for(fake: Arc<FakeForgejo>) -> Box<dyn Api> {
    connect(
        Forge::new(Kind::Forgejo, FakeForgejo::BASE).unwrap(),
        fake,
        Some(Token::new("tok")),
    )
}

fn repo() -> RepoId {
    RepoId::parse(REPO).unwrap()
}

fn config(workflows: &[&str], poll_secs: u64) -> CiConfig {
    CiConfig {
        token: None,
        snapshot: None,
        desk: None,
        left_for_repeat: None,
        workflows: workflows.iter().map(|s| s.to_string()).collect(),
        runner_labels: vec!["linux".to_owned()],
        poll: Duration::from_secs(poll_secs),
        wait_all: false,
        deadline: None,
    }
}

// -----------------------------------------------------------------------------------------------
// The scripted forge: the shell's canned `api()` as an `Http`, for the cases a fixed fake table cannot
// sequence (cancel_orphans listing running then waiting, settle_faults changing the answers after a rerun).
// -----------------------------------------------------------------------------------------------

#[derive(Default, Clone)]
struct Script {
    /// Runs answered for `actions/runs?head_sha=...` (any sha), as the forge writes them.
    runs: Vec<Value>,
    /// Runs answered for `actions/runs?status=running&limit=50&page=1`.
    running: Vec<Value>,
    /// Runs answered for `actions/runs?status=waiting&limit=50&page=1`.
    waiting: Vec<Value>,
    /// Job id to log text; a job absent here has no readable log (404), like the shell's `LOGRC!=0`.
    logs: BTreeMap<u64, String>,
    /// Run id to its jobs; a run absent here has no jobs.
    jobs: BTreeMap<u64, Vec<Value>>,
    /// Every run id whose cancel was asked, in order. A refused cancel (in `cancel_refused`) answers 400.
    cancelled: Vec<u64>,
    cancel_refused: Vec<u64>,
    /// Every job id whose rerun was asked, in order.
    reruns: Vec<u64>,
    /// The desk's answers by job id, one an ask, the last one kept; a job without any is answered 500.
    desk: BTreeMap<u64, Vec<&'static str>>,
    /// Every address the desk was asked at.
    desk_asked: Vec<String>,
    rerun_refused: bool,
    /// After a successful rerun, the answers change to these (the shell's `RERUN_RUNS`/`RERUN_JOBS`).
    after_rerun_runs: Option<Vec<Value>>,
    after_rerun_jobs: Option<BTreeMap<u64, Vec<Value>>>,
    /// `actions/runs?status=running...` unreadable (the shell's empty `$RUNNING` with curl failing).
    running_unreadable: bool,
    /// `actions/runs?head_sha=...` unreadable: the listing answers 500.
    runs_unreadable: bool,
    /// Run ids whose jobs listing answers 500.
    jobs_unreadable: Vec<u64>,
    /// Branch heads a `branch_head` read answers with (keyed by branch name); a branch absent here has no head.
    branch_heads: BTreeMap<String, String>,
    /// Commit statuses of the batch commit: (context, description) pairs the `statuses` read answers with.
    statuses: Vec<(String, String)>,
    /// The statuses listing answers 500.
    statuses_unreadable: bool,
    /// The next branch listing answered changes this run's status (the run moves between two calls).
    move_run: Option<(u64, String, String)>,
    /// The move that the next listing finds done.
    moved: Option<(u64, String)>,
    /// Every branch status asked for, in order.
    branch_statuses: Vec<String>,
}

fn set_run_status(runs: &mut [Value], id: u64, status: &str) {
    for r in runs.iter_mut() {
        if r["id"].as_u64() == Some(id) {
            r["status"] = json!(status);
        }
    }
}

struct Scripted {
    inner: Arc<Mutex<Script>>,
}

impl Scripted {
    fn new(script: Script) -> Self {
        Self {
            inner: Arc::new(Mutex::new(script)),
        }
    }

    fn http(&self) -> Arc<dyn cidf::http::Http> {
        Arc::new(ScriptedHttp {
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

struct ScriptedHttp {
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
        json!({"message": format!("{what}: resource does not exist"), "url": "https://forge.example/api/swagger"}),
    )
}

impl cidf::http::Http for ScriptedHttp {
    fn send(&self, request: &Request) -> cidf::Result<Response> {
        if let Some(asked) = request.url.strip_prefix(DESK) {
            let mut state = self.inner.lock().unwrap();
            assert!(request.headers.is_empty(), "no secret goes to the desk");
            state.desk_asked.push(asked.to_owned());
            let job: u64 = asked
                .split("job=")
                .nth(1)
                .and_then(|r| r.split('&').next())
                .and_then(|r| r.parse().ok())
                .unwrap();
            let Some(answers) = state.desk.get_mut(&job) else {
                return Ok(answer(request, 500, json!({})));
            };
            let result = if answers.len() > 1 {
                answers.remove(0)
            } else {
                answers[0]
            };
            return Ok(answer(
                request,
                200,
                json!({"result": result, "why": "given_up"}),
            ));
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
        let mut state = self.inner.lock().unwrap();
        let _ = &state;
        // repos/{owner}/{name}/actions/...
        let owned_branch = if seg.len() >= 5 && seg[0] == "repos" && seg[3] == "branches" {
            seg[4..].join("/")
        } else {
            String::new()
        };
        let rest: &[&str] = if seg.len() >= 5 && seg[0] == "repos" && seg[3] == "actions" {
            &seg[4..]
        } else if seg.len() >= 6 && seg[0] == "repos" && seg[3] == "commits" && seg[5] == "statuses"
        {
            &["statuses", seg[4]]
        } else if !owned_branch.is_empty() {
            &["branch", owned_branch.as_str()]
        } else {
            &[]
        };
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
            (false, ["statuses", _sha]) => {
                if state.statuses_unreadable {
                    return Ok(answer(
                        request,
                        500,
                        json!({"message": "unreadable on purpose"}),
                    ));
                }
                let items: Vec<Value> = state
                    .statuses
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
                if !q.contains_key("head_sha") {
                    if let Some(st) = q.get("status").cloned() {
                        state.branch_statuses.push(st);
                    } else {
                        state.branch_statuses.push(String::new());
                    }
                    // The run moves after the answer to `from` went out: the next question finds it moved.
                    if let Some((id, to)) = state.moved.take() {
                        set_run_status(&mut state.runs, id, &to);
                        set_run_status(&mut state.running, id, &to);
                        set_run_status(&mut state.waiting, id, &to);
                    }
                    let asked = q.get("status").cloned().unwrap_or_default();
                    if let Some((id, _, to)) = state.move_run.take_if(|(_, from, _)| *from == asked)
                    {
                        state.moved = Some((id, to));
                    }
                }
                let (list, total) = if let Some(status) = q.get("status") {
                    if status == "running" && state.running_unreadable {
                        return Ok(answer(
                            request,
                            500,
                            json!({"message": "unreadable on purpose"}),
                        ));
                    }
                    // The orphan tables answer their own status; a
                    // snapshot asks by an unfinished status and is
                    // answered from the runs table, narrowed by that
                    // status word, as a forge narrows it.
                    let mut source: Vec<Value> = Vec::new();
                    if status == "running" {
                        source.extend(state.running.iter().cloned());
                    } else if status == "waiting" {
                        source.extend(state.waiting.iter().cloned());
                    }
                    let seen: Vec<Value> = source.iter().map(|s| s["id"].clone()).collect();
                    source.extend(
                        state
                            .runs
                            .iter()
                            .filter(|r| {
                                r["status"].as_str() == Some(status.as_str())
                                    && !seen.iter().any(|id| *id == r["id"])
                            })
                            .cloned(),
                    );
                    let page: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                    let limit: usize = q.get("limit").and_then(|p| p.parse().ok()).unwrap_or(30);
                    let start = (page.saturating_sub(1)) * limit;
                    let shown: Vec<Value> =
                        source.iter().skip(start).take(limit).cloned().collect();
                    let total = source.len();
                    (shown, total)
                } else if let Some(sha) = q.get("head_sha") {
                    if state.runs_unreadable {
                        return Ok(answer(
                            request,
                            500,
                            json!({"message": "unreadable on purpose"}),
                        ));
                    }
                    let all: Vec<Value> = state
                        .runs
                        .iter()
                        .filter(|r| r["commit_sha"].as_str() == Some(sha.as_str()))
                        .cloned()
                        .map(|mut r| {
                            // the queue starts what it judges, and the forge says that in the second field
                            if r["event"].is_null() {
                                r["event"] = json!("");
                                r["trigger_event"] = json!("workflow_dispatch");
                            }
                            r
                        })
                        .collect();
                    let total = all.len();
                    let page: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                    let limit: usize = q.get("limit").and_then(|p| p.parse().ok()).unwrap_or(30);
                    let start = (page.saturating_sub(1)) * limit;
                    (all.into_iter().skip(start).take(limit).collect(), total)
                } else {
                    (state.runs.clone(), state.runs.len())
                };
                Ok(answer(
                    request,
                    200,
                    json!({"workflow_runs": list, "total_count": total}),
                ))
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
                        headers: vec![("content-type".into(), "text/plain; charset=utf-8".into())],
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
                    // Fill in each run's missing commit so the head_sha filter finds it, as the canned forge did.
                    state.runs = runs
                        .into_iter()
                        .map(|mut r| {
                            if r["commit_sha"].is_null() {
                                r["commit_sha"] = json!(SHA);
                            }
                            r
                        })
                        .collect();
                }
                if let Some(jobs) = state.after_rerun_jobs.clone() {
                    state.jobs = jobs;
                }
                Ok(Response {
                    status: 204,
                    headers: Vec::new(),
                    body: Vec::new(),
                    url: request.url.clone(),
                })
            }
            _ => Err(cidf::Error::Transport {
                kind: cidf::TransportKind::Other,
                detail: format!("the scripted forge has no route for {below}"),
            }),
        }
    }
}

fn hr(id: u64, workflow: &str, status: &str, prettyref: &str) -> Value {
    json!({"id": id, "workflow_id": workflow, "status": status, "prettyref": prettyref, "commit_sha": SHA})
}

/// One run as the queue's own dispatch leaves it: dispatched event, the full batch ref in the payload.
fn dispatched(id: u64, workflow: &str, prettyref: &str) -> Value {
    json!({
        "id": id, "workflow_id": workflow, "status": "running", "prettyref": prettyref,
        "commit_sha": SHA, "event": "", "trigger_event": "workflow_dispatch",
        "event_payload": json!({"ref": format!("refs/heads/{prettyref}")}).to_string(),
    })
}

fn o(
    id: u64,
    workflow: &str,
    prettyref: &str,
    commit: &str,
    event: &str,
    payload_ref: &str,
) -> Value {
    json!({
        "id": id, "workflow_id": workflow, "prettyref": prettyref, "commit_sha": commit,
        "status": "running", "event": event,
        "event_payload": json!({"ref": payload_ref}).to_string(),
    })
}

// -----------------------------------------------------------------------------------------------

#[test]
fn case_1_the_stuck_run_of_2026_11_27_is_red_after_two_polls() {
    // dns-vm failed (and, its connection gone, left no log), ci-verdict and publish blocked, the run blocked.
    // The shell's canned forge answers no log here, so `failed_job` fails fast on the first poll (an unreadable
    // log counts as ran) and `wait_ci` is red without waiting; the stalled run itself is also seen at once.
    // The two-consecutive-polls stall path is pinned in `stalled_needs_two_consecutive_polls` below and, with a
    // readable did-not-run log, in case 13's `wait_ci` through `settle_faults`.
    let mut script = Script::default();
    script.runs =
        vec![json!({"id": 7, "workflow_id": "ci.yml", "status": "blocked", "commit_sha": SHA})];
    script.jobs.insert(
        7,
        vec![
            job_json(1, "nix-eval", "success"),
            job_json(2, "dns-vm", "failure"),
            job_json(3, "ci-verdict", "blocked"),
            job_json(4, "publish", "blocked"),
        ],
    );
    let forge = Scripted::new(script);
    let api = forge.api();
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    assert!(stalled_red(&runs, &jobs_of, "", &["ci.yml".to_owned()]));

    let clock = FakeClock::new();
    let said = new_said();
    let outcome = wait_ci(
        &*api,
        &repo(),
        SHA,
        "",
        &config(&["ci.yml"], 1),
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    assert_eq!(outcome, WaitOutcome::Red);
    assert_eq!(outcome.code(), 1);
    // Red on the first poll, never the whole wait.
    assert_eq!(clock.total_slept(), Duration::ZERO);
    assert_eq!(
        said.take(),
        vec![format!(
            "queue: a gating job on {SHA} failed: red without waiting for the rest of the run"
        )]
    );
}

/// The two-consecutive-polls stall rule, with a failed job whose readable log shows it did not run (so
/// `failed_job` stays quiet and only the stall counter can declare the run red).
#[test]
fn stalled_needs_two_consecutive_polls() {
    let mut script = Script::default();
    script.runs =
        vec![json!({"id": 7, "workflow_id": "ci.yml", "status": "blocked", "commit_sha": SHA})];
    script.jobs.insert(
        7,
        vec![
            job_json(2, "dns-vm", "failure"),
            job_json(3, "ci-verdict", "blocked"),
        ],
    );
    script.logs.insert(2, FAULT_FLEET.to_owned());
    let forge = Scripted::new(script);
    let api = forge.api();
    let clock = FakeClock::new();
    let said = new_said();
    let outcome = wait_ci(
        &*api,
        &repo(),
        SHA,
        "",
        &config(&["ci.yml"], 1),
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    assert_eq!(outcome, WaitOutcome::Red);
    // Seen on the second poll: exactly one poll interval slept, never the whole wait.
    assert_eq!(clock.total_slept(), Duration::from_secs(1));
    assert_eq!(
        said.take(),
        vec![
            "queue: ci of ".to_owned()
                + SHA
                + " is stalled: a job failed and nothing runs or waits (red)"
        ]
    );
}

#[test]
fn case_2_a_failed_job_is_red_at_once_and_cancels_only_the_batch_run() {
    let mut script = Script::default();
    script.runs = vec![
        dispatched(7, "ci.yml", "queue-batch/9-1"),
        hr(8, "ci.yml", "running", "hold/demo/x"),
    ];
    script.jobs.insert(
        7,
        vec![
            job_json(2, "dns-vm", "failure"),
            job_json(5, "srv-gate", "running"),
            job_json(3, "ci-verdict", "blocked"),
        ],
    );
    script.jobs.insert(
        8,
        vec![
            job_json(2, "dns-vm", "failure"),
            job_json(5, "srv-gate", "running"),
            job_json(3, "ci-verdict", "blocked"),
        ],
    );
    script.logs.insert(2, REAL_FAIL.to_owned());
    script.logs.insert(5, REAL_FAIL.to_owned());
    let forge = Scripted::new(script);
    let api = forge.api();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    let log_of = |job_id: u64| {
        api.job_log(&repo(), job_id)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let scoped: Vec<_> = cidq::ci::runs_of(&runs, "queue-batch/9-1", &["ci.yml".to_owned()])
        .into_iter()
        .cloned()
        .collect();
    assert!(!stalled_red(
        &scoped,
        &jobs_of,
        "queue-batch/9-1",
        &["ci.yml".to_owned()]
    ));
    assert!(failed_job(
        &scoped,
        &jobs_of,
        &log_of,
        "queue-batch/9-1",
        &["ci.yml".to_owned()]
    ));

    let clock = FakeClock::new();
    let said = new_said();
    let mut cfg9 = config(&["ci.yml"], 1);
    cfg9.snapshot = Some({
        // The fresh reading the wait cancels from: this test's own forge,
        // made through the one reading function over the forge interface,
        // never by hand from parts. It carries the record commit and sha
        // this run published, for the one guard.
        let api2 = forge.api();
        let repo2 = repo();
        (
            Arc::new(move || {
                BatchSnapshot::read(
                    &*api2,
                    &repo2,
                    "queue-batch/9-1".to_owned(),
                    Some(BatchRecord {
                        commit: "r".repeat(40),
                        sha: SHA.to_owned(),
                        branch: "queue-batch/9-1".to_owned(),
                        entries: Vec::new(),
                    }),
                    Some(SHA.to_owned()),
                )
            }),
            "r".repeat(40),
            SHA.to_owned(),
        )
    });
    let outcome = wait_ci(
        &*api,
        &repo(),
        SHA,
        "queue-batch/9-1",
        &cfg9,
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    assert_eq!(outcome, WaitOutcome::Red);
    assert_eq!(outcome.code(), 1);
    assert_eq!(clock.total_slept(), Duration::ZERO);
    assert_eq!(forge.with(|s| s.cancelled.clone()), vec![7]);
    assert_eq!(
        said.take(),
        vec![
            format!(
                "queue: a gating job on {SHA} failed: red without waiting for the rest of the run"
            ),
            "queue: cancelled run 7 of queue-batch/9-1 (its verdict is red already)".to_owned(),
        ]
    );

    // A refused cancel is only said: still red.
    forge.with(|s| {
        s.cancelled.clear();
        s.cancel_refused.push(7);
    });
    let said2 = new_said();
    let outcome = wait_ci(
        &*api,
        &repo(),
        SHA,
        "queue-batch/9-1",
        &cfg9,
        &clock,
        &mut said2.sink(),
        &mut said2.line_sink(),
    );
    assert_eq!(outcome.code(), 1);
    assert_eq!(
        said2.take(),
        vec![
            format!(
                "queue: a gating job on {SHA} failed: red without waiting for the rest of the run"
            ),
            "queue: could not cancel run 7 of queue-batch/9-1 (it ends by itself)".to_owned(),
        ]
    );

    // Without a batch ref nothing is cancelled.
    forge.with(|s| {
        s.cancelled.clear();
        s.cancel_refused.clear();
    });
    let said3 = new_said();
    let outcome = wait_ci(
        &*api,
        &repo(),
        SHA,
        "",
        &config(&["ci.yml"], 1),
        &clock,
        &mut said3.sink(),
        &mut said3.line_sink(),
    );
    assert_eq!(outcome.code(), 1);
    assert!(forge.with(|s| s.cancelled.clone()).is_empty());
}

/// Only the queue's own dispatch on the full batch ref is verified as the batch's run and
/// cancelled, decided from the one snapshot: a tag of the same short name, an
/// unrelated push, a payload naming another ref, a batch head that moved, and
/// a missing record (the queue-batches ref is the one source of whose batch
/// it is, not the commit status) all keep their runs.
#[test]
fn only_a_verified_dispatched_batch_run_is_cancelled() {
    let batch = "queue-batch/9-1";
    let mut push = dispatched(7, "ci.yml", batch);
    push["event"] = json!("push");
    let mut tag_run = dispatched(8, "ci.yml", batch);
    tag_run["event_payload"] = json!(json!({"ref": "refs/tags/queue-batch/9-1"}).to_string());
    let mut short_payload = dispatched(9, "ci.yml", batch);
    short_payload["event_payload"] = json!(json!({"ref": batch}).to_string());
    let mut other_ref = dispatched(10, "ci.yml", batch);
    other_ref["event_payload"] = json!(json!({"ref": "refs/heads/other"}).to_string());
    let mut missing_payload = dispatched(11, "ci.yml", batch);
    missing_payload["event_payload"] = json!(json!({}).to_string());
    let mut script = Script::default();
    script.runs = vec![
        dispatched(1, "ci.yml", batch),
        push,
        tag_run,
        short_payload,
        other_ref,
        missing_payload,
    ];
    let forge = Scripted::new(script);
    let api = forge.api();
    let snap = |recorded: Option<&str>, head: Option<&str>| {
        BatchSnapshot::read(
            &*api,
            &repo(),
            batch.to_owned(),
            recorded.map(|sha| BatchRecord {
                commit: "r".repeat(40),
                sha: sha.to_owned(),
                branch: batch.to_owned(),
                entries: Vec::new(),
            }),
            head.map(str::to_owned),
        )
    };
    let wf = vec!["ci.yml".to_owned()];
    assert!(cancel_snapshot_runs(&*api, &repo(), &snap(Some(SHA), Some(SHA)), &wf).len() == 1);
    assert_eq!(forge.with(|s| s.cancelled.clone()), vec![1]);

    // The batch ref is not ours: no record names this commit. The commit
    // status which used to be read for this is not consulted any more.
    forge.with(|s| s.cancelled.clear());
    assert!(cancel_snapshot_runs(&*api, &repo(), &snap(None, Some(SHA)), &wf).is_empty());
    assert!(forge.with(|s| s.cancelled.clone()).is_empty());

    // Only the branch head: the record the queue wrote is missing.
    assert!(cancel_snapshot_runs(&*api, &repo(), &snap(None, Some(SHA)), &wf).is_empty());

    // Only the record: the branch head moved to another commit.
    assert!(
        cancel_snapshot_runs(&*api, &repo(), &snap(Some(SHA), Some(SHA_OTHER)), &wf).is_empty()
    );
    assert!(forge.with(|s| s.cancelled.clone()).is_empty());

    // The record cannot be read (no snapshot of it): nothing verifies.
    assert!(cancel_snapshot_runs(&*api, &repo(), &snap(None, Some(SHA)), &wf).is_empty());
    assert!(forge.with(|s| s.cancelled.clone()).is_empty());
}

#[test]
fn case_2b_a_failed_ci_verdict_alone_never_fails_fast_and_a_running_job_times_out() {
    let mut script = Script::default();
    script.runs =
        vec![json!({"id": 7, "workflow_id": "ci.yml", "status": "running", "commit_sha": SHA})];
    script.jobs.insert(
        7,
        vec![
            job_json(5, "srv-gate", "running"),
            job_json(3, "ci-verdict", "failure"),
        ],
    );
    script.logs.insert(5, REAL_FAIL.to_owned());
    script.logs.insert(3, REAL_FAIL.to_owned());
    let forge = Scripted::new(script);
    let api = forge.api();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    let log_of = |job_id: u64| {
        api.job_log(&repo(), job_id)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    assert!(!failed_job(
        &runs,
        &jobs_of,
        &log_of,
        "",
        &["ci.yml".to_owned()]
    ));

    forge.with(|s| {
        s.jobs.insert(
            7,
            vec![
                job_json(5, "srv-gate", "running"),
                job_json(3, "ci-verdict", "blocked"),
            ],
        );
    });
    let clock = FakeClock::new();
    let said = new_said();
    let outcome = wait_ci(
        &*api,
        &repo(),
        SHA,
        "queue-batch/9-1",
        &config(&["ci.yml"], 1),
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    assert_eq!(outcome, WaitOutcome::Timeout);
    assert_eq!(outcome.code(), 2);
}

#[test]
fn case_3_ci_verdict_waiting_for_a_runner_is_not_stalled() {
    let jobs = vec![cidq::ci::FaultJob {
        workflow: "ci.yml".into(),
        run_id: 7,
        job_id: 2,
        job_name: "dns-vm".into(),
    }];
    let _ = jobs;
    let mut script = Script::default();
    script.runs =
        vec![json!({"id": 7, "workflow_id": "ci.yml", "status": "blocked", "commit_sha": SHA})];
    script.jobs.insert(
        7,
        vec![
            job_json(2, "dns-vm", "failure"),
            job_json(3, "ci-verdict", "waiting"),
        ],
    );
    let forge = Scripted::new(script);
    let api = forge.api();
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    assert!(!stalled_red(&runs, &jobs_of, "", &["ci.yml".to_owned()]));
}

#[test]
fn case_4_nothing_failed_jobs_blocked_behind_running_ones_is_not_stalled() {
    let mut script = Script::default();
    script.runs =
        vec![json!({"id": 7, "workflow_id": "ci.yml", "status": "blocked", "commit_sha": SHA})];
    script.jobs.insert(
        7,
        vec![
            job_json(1, "nix-eval", "running"),
            job_json(3, "ci-verdict", "blocked"),
        ],
    );
    let forge = Scripted::new(script);
    let api = forge.api();
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    assert!(!stalled_red(&runs, &jobs_of, "", &["ci.yml".to_owned()]));
}

#[test]
fn case_5_a_finished_run_is_never_asked_for_its_jobs() {
    let mut script = Script::default();
    script.runs = vec![run_json("failure")];
    let forge = Scripted::new(script.clone());
    let api = forge.api();
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    assert!(!stalled_red(
        &runs,
        &|_: u64| panic!("a finished run's jobs were read"),
        "",
        &["ci.yml".to_owned()]
    ));
    let clock = FakeClock::new();
    let said = new_said();
    assert_eq!(
        wait_ci(
            &*api,
            &repo(),
            SHA,
            "",
            &config(&["ci.yml"], 1),
            &clock,
            &mut said.sink(),
            &mut said.line_sink()
        ),
        WaitOutcome::Red
    );
    forge.with(|s| s.runs = vec![run_json("success")]);
    let said2 = new_said();
    assert_eq!(
        wait_ci(
            &*api,
            &repo(),
            SHA,
            "",
            &config(&["ci.yml"], 1),
            &clock,
            &mut said2.sink(),
            &mut said2.line_sink()
        ),
        WaitOutcome::Green
    );
    let _ = script;
}

#[test]
fn case_6_red_transient_unreadable_real_and_curl18_logs() {
    let mut script = Script::default();
    script.runs = vec![run_json("failure")];
    script.jobs.insert(
        7,
        vec![
            job_json(2, "dns-vm", "failure"),
            job_json(3, "ci-verdict", "failure"),
        ],
    );
    // Job 2 has no log: nothing says the forge or the runner failed, so the red stands.
    let forge = Scripted::new(script);
    let api = forge.api();
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    let log_of = |job_id: u64| {
        api.job_log(&repo(), job_id)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    assert_eq!(
        red_transient(&runs, &jobs_of, &log_of, "", &["ci.yml".to_owned()]),
        RedLogs::Unreadable
    );

    // A log which breaks off names no failing check and has no end line: nothing says it was judged.
    forge.with(|s| s.logs.insert(2, "error: attribute missing".to_owned()));
    assert_eq!(
        red_transient(&runs, &jobs_of, &log_of, "", &["ci.yml".to_owned()]),
        RedLogs::Unreadable
    );

    forge.with(|s| {
        s.logs.insert(
            2,
            "error: attribute missing\nexitcode '1': failure".to_owned(),
        )
    });
    assert_eq!(
        red_transient(&runs, &jobs_of, &log_of, "", &["ci.yml".to_owned()]),
        RedLogs::Judged
    );

    forge.with(|s| {
        s.logs.insert(
            2,
            "error: RPC failed; curl 18 transfer closed with outstanding read data remaining"
                .to_owned(),
        )
    });
    assert_eq!(
        red_transient(&runs, &jobs_of, &log_of, "", &["ci.yml".to_owned()]),
        RedLogs::Dropped
    );

    forge.with(|s| {
        s.jobs.insert(7, vec![job_json(3, "ci-verdict", "failure")]);
    });
    // No failed job besides the aggregator was read, so nothing shows the commit was judged.
    assert_eq!(
        red_transient(&runs, &jobs_of, &log_of, "", &["ci.yml".to_owned()]),
        RedLogs::Unreadable
    );

    // A run whose jobs listing comes back EMPTY says nothing: missing evidence behind a
    // successful answer is unreadable, never a verdict that nothing was judged. So is an
    // empty run listing, and a non-success/skipped run with no failed job at all.
    forge.with(|s| {
        s.jobs.remove(&7);
        s.logs.clear();
    });
    assert_eq!(
        red_transient(&runs, &jobs_of, &log_of, "", &["ci.yml".to_owned()]),
        RedLogs::Unreadable
    );
    forge.with(|s| {
        s.runs.clear();
    });
    // A FRESH empty listing — never the earlier answer held in `runs`: clearing the
    // script's table must not decide over data read before.
    let empty_runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    assert!(empty_runs.is_empty());
    assert_eq!(
        red_transient(&empty_runs, &jobs_of, &log_of, "", &["ci.yml".to_owned()]),
        RedLogs::Unreadable
    );
    forge.with(|s| {
        s.runs = vec![run_json("failure")];
        s.jobs.insert(7, vec![job_json(3, "ci-verdict", "failure")]);
    });
    assert_eq!(
        red_transient(&runs, &jobs_of, &log_of, "", &["ci.yml".to_owned()]),
        RedLogs::Unreadable
    );
}

/// A check `ccid` names as red beats a dropped connection in the same log, in either order; the words quoted inside
/// a line are no verdict.
#[test]
fn a_named_red_check_beats_a_dropped_connection_in_the_same_log() {
    const DROP: &str =
        "2026-12-23T01:02:03.4Z error: RPC failed; curl 56 Recv failure: Connection reset by peer";
    for verdict in [
        "ccid: check rust failed: cargo fmt: the command cargo failed: exit status: 1; then cargo clippy: the command cargo failed: exit status: 101",
        "ccid job-run: the job's command passed; the portable-paths check failed in enforce mode",
    ] {
        let line = format!("2026-12-23T01:02:04.0Z {verdict}");
        assert!(!transient_log(&format!("{line}\n{DROP}\n")), "{verdict}");
        assert!(!transient_log(&format!("{DROP}\r\n{line}\r\n")), "{verdict}");
        assert!(!transient_log(&format!("{DROP}\n{verdict}")), "{verdict}");
    }
    assert!(transient_log(&format!(
        "{DROP}\n2026-12-23T01:02:05.0Z test output: \"ccid: check rust failed: \" was expected\n"
    )));
    assert!(transient_log(&format!(
        "{DROP}\nccid: check\nfailed: nothing is named\n"
    )));
}

#[test]
fn case_7_the_stalled_run_without_a_log_is_red_and_red_jobs_names_the_job() {
    let mut script = Script::default();
    script.runs =
        vec![json!({"id": 7, "workflow_id": "ci.yml", "status": "blocked", "commit_sha": SHA})];
    script.jobs.insert(
        7,
        vec![
            job_json(2, "dns-vm", "failure"),
            job_json(3, "ci-verdict", "blocked"),
        ],
    );
    let forge = Scripted::new(script);
    let api = forge.api();
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    let log_of = |job_id: u64| {
        api.job_log(&repo(), job_id)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    assert_eq!(
        red_transient(&runs, &jobs_of, &log_of, "", &["ci.yml".to_owned()]),
        RedLogs::Unreadable
    );
    assert_eq!(
        red_jobs(&runs, &jobs_of, "", &["ci.yml".to_owned()]),
        "ci:dns-vm"
    );
}

#[test]
fn case_8_red_jobs_after_a_fail_fast_cancel_and_of_a_cancelled_run() {
    let mut script = Script::default();
    script.runs =
        vec![json!({"id": 7, "workflow_id": "ci.yml", "status": "blocked", "commit_sha": SHA})];
    script.jobs.insert(
        7,
        vec![
            job_json(2, "static-checks", "failure"),
            job_json(5, "nix-eval", "cancelled"),
            job_json(3, "ci-verdict", "cancelled"),
        ],
    );
    let forge = Scripted::new(script);
    let api = forge.api();
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    assert_eq!(
        red_jobs(&runs, &jobs_of, "", &["ci.yml".to_owned()]),
        "ci:static-checks"
    );
    forge.with(|s| s.jobs.insert(7, vec![job_json(5, "nix-eval", "cancelled")]));
    assert_eq!(
        red_jobs(&runs, &jobs_of, "", &["ci.yml".to_owned()]),
        "ci:nix-eval"
    );
}

#[test]
fn case_12_only_the_batch_ref_counts_beside_the_hold_runs() {
    let hold = [
        hr(31, "ci.yml", "cancelled", "hold/demo/x"),
        hr(32, "ci.yml", "failure", "hold/demo/x"),
        hr(33, "ci.yml", "running", "hold/demo/x"),
    ];
    let mut script = Script::default();
    script.runs = hold.to_vec();
    script.jobs.insert(
        33,
        vec![
            job_json(2, "static-checks", "failure"),
            job_json(3, "ci-verdict", "blocked"),
        ],
    );
    script.logs.insert(2, REAL_FAIL.to_owned());
    let forge = Scripted::new(script);
    let api = forge.api();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    let log_of = |job_id: u64| {
        api.job_log(&repo(), job_id)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let scoped: Vec<_> = cidq::ci::runs_of(&runs, "queue-batch/12-1", &["ci.yml".to_owned()])
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(
        verdict(&scoped, &["ci.yml".to_owned()]),
        cidq::ci::CiVerdict::None
    );
    assert!(!failed_job(
        &scoped,
        &jobs_of,
        &log_of,
        "queue-batch/12-1",
        &["ci.yml".to_owned()]
    ));
    assert!(!stalled_red(
        &scoped,
        &jobs_of,
        "queue-batch/12-1",
        &["ci.yml".to_owned()]
    ));
    assert_eq!(
        verdict(&runs, &["ci.yml".to_owned()]),
        cidq::ci::CiVerdict::Failure
    );

    // The batch's own run, running.
    forge.with(|s| {
        s.runs.push(hr(34, "ci.yml", "running", "queue-batch/12-1"));
        s.jobs.insert(34, vec![job_json(5, "nix-eval", "running")]);
    });
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let scoped: Vec<_> = cidq::ci::runs_of(&runs, "queue-batch/12-1", &["ci.yml".to_owned()])
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(
        verdict(&scoped, &["ci.yml".to_owned()]),
        cidq::ci::CiVerdict::Running
    );

    // The batch's own run, green beside a cancelled and a red hold run.
    forge.with(|s| {
        s.runs = hold
            .iter()
            .cloned()
            .chain([hr(34, "ci.yml", "success", "queue-batch/12-1")])
            .collect();
    });
    let clock = FakeClock::new();
    let said = new_said();
    assert_eq!(
        wait_ci(
            &*api,
            &repo(),
            SHA,
            "queue-batch/12-1",
            &config(&["ci.yml"], 1),
            &clock,
            &mut said.sink(),
            &mut said.line_sink()
        ),
        WaitOutcome::Green
    );

    // The batch's own run, red.
    forge.with(|s| {
        s.runs = hold
            .iter()
            .cloned()
            .chain([hr(34, "ci.yml", "failure", "queue-batch/12-1")])
            .collect();
        s.jobs.insert(34, vec![job_json(2, "nix-eval", "failure")]);
    });
    let said2 = new_said();
    assert_eq!(
        wait_ci(
            &*api,
            &repo(),
            SHA,
            "queue-batch/12-1",
            &config(&["ci.yml"], 1),
            &clock,
            &mut said2.sink(),
            &mut said2.line_sink()
        ),
        WaitOutcome::Red
    );
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let scoped: Vec<_> = cidq::ci::runs_of(&runs, "queue-batch/12-1", &["ci.yml".to_owned()])
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(
        red_jobs(
            &scoped,
            &jobs_of,
            "queue-batch/12-1",
            &["ci.yml".to_owned()]
        ),
        "ci:nix-eval"
    );
}

/// Case 9, `own_red`: the newest run of a gating workflow on the ref's exact tip, outside the queue's batches,
/// failed. The shell keys runs by the tip sha (`RUNSOF`); here each sha is its own commit on the fake forge and
/// `own_red_api` reads it by `head_sha` filter, which the fake (and the scripted forge) honour.
#[test]
fn case_9_own_red_the_newest_gating_run_outside_batches() {
    let gating = ["ci.yml", "render-fresh.yml"];
    // a1: a green own run.
    // b2: red ci, green render-fresh.
    let mut script = Script::default();
    script.runs = vec![
        json!({"id": 10, "workflow_id": "ci.yml", "status": "success", "prettyref": "hold/demo/good", "commit_sha": SHA_B2}),
        json!({"id": 11, "workflow_id": "ci.yml", "status": "failure", "prettyref": "hold/demo/bad", "commit_sha": SHA_BAD}),
        json!({"id": 12, "workflow_id": "render-fresh.yml", "status": "success", "prettyref": "hold/demo/bad", "commit_sha": SHA_BAD}),
    ];
    let forge = Scripted::new(script);
    let api = forge.api();
    let wfs: Vec<String> = gating.iter().map(|s| s.to_string()).collect();
    assert_eq!(own_red_api(&*api, &repo(), SHA_B2, &wfs), Some(false));
    assert_eq!(own_red_api(&*api, &repo(), SHA_BAD, &wfs), Some(true));
    assert_eq!(own_red_api(&*api, &repo(), SHA_OTHER, &wfs), Some(false));
    assert_eq!(own_red_api(&*api, &repo(), SHA_GONE, &wfs), Some(false));

    // An older red counts for nothing after a newer green.
    forge.with(|s| {
        s.runs = vec![
            json!({"id": 11, "workflow_id": "ci.yml", "status": "failure", "prettyref": "hold/demo/bad", "commit_sha": SHA_BAD}),
            json!({"id": 13, "workflow_id": "ci.yml", "status": "success", "prettyref": "hold/demo/bad", "commit_sha": SHA_BAD}),
        ]
    });
    assert_eq!(own_red_api(&*api, &repo(), SHA_BAD, &wfs), Some(false));

    // A cancelled newest run (the worker pushed again) is no verdict.
    forge.with(|s| {
        s.runs = vec![
            json!({"id": 11, "workflow_id": "ci.yml", "status": "failure", "prettyref": "hold/demo/bad", "commit_sha": SHA_BAD}),
            json!({"id": 14, "workflow_id": "ci.yml", "status": "cancelled", "prettyref": "hold/demo/bad", "commit_sha": SHA_BAD}),
        ]
    });
    assert_eq!(own_red_api(&*api, &repo(), SHA_BAD, &wfs), Some(false));

    // A red run of a queue batch is the bisect's business.
    forge.with(|s| {
        s.runs = vec![json!({"id": 15, "workflow_id": "ci.yml", "status": "failure", "prettyref": "queue-batch/9-1", "commit_sha": SHA_BAD})]
    });
    assert_eq!(own_red_api(&*api, &repo(), SHA_BAD, &wfs), Some(false));

    // A red non-gating workflow is no reason.
    forge.with(|s| {
        s.runs = vec![json!({"id": 16, "workflow_id": "verify.yml", "status": "failure", "prettyref": "hold/demo/bad", "commit_sha": SHA_BAD})]
    });
    assert_eq!(own_red_api(&*api, &repo(), SHA_BAD, &wfs), Some(false));

    // A red render-fresh run is seen.
    forge.with(|s| {
        s.runs = vec![
            json!({"id": 17, "workflow_id": "ci.yml", "status": "success", "prettyref": "hold/demo/bad", "commit_sha": SHA_BAD}),
            json!({"id": 18, "workflow_id": "render-fresh.yml", "status": "failure", "prettyref": "hold/demo/bad", "commit_sha": SHA_BAD}),
        ]
    });
    assert_eq!(own_red_api(&*api, &repo(), SHA_BAD, &wfs), Some(true));

    // The pure decision, over the same runs read by hand.
    let pure = api.run_jobs(&repo(), 999);
    assert!(pure.is_ok());
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA_BAD).unwrap();
    assert!(own_red(&runs, &wfs));
}

/// Case 10, `isolate_and_process`: not ported as behaviour of `cidq::ci` (the brief's function list ends at
/// `own_red`; isolating refs is the run's `process`, which stays with the future run module). The pure half —
/// which refs are red on their own — is `own_red` above; partitioning by it is plain iterator filtering, pinned
/// here over the pure decision so the ordering case is still covered.
#[test]
fn case_10_isolate_partition_keeps_order_and_never_asks_a_single_ref() {
    let wfs = ["ci.yml".to_owned(), "render-fresh.yml".to_owned()];
    let runs_a1 = vec![cidf::Run {
        id: 10,
        workflow: "ci.yml".into(),
        status: cidf::RunStatus::Success,
        git_ref: "hold/demo/good".into(),
        commit: SHA_B2.into(),
        event: "push".into(),
        trigger_event: "push".into(),
        number: 0,
        title: String::new(),
        web_url: String::new(),
        created: String::new(),
        updated: String::new(),
        event_payload: String::new(),
    }];
    let runs_b2 = vec![cidf::Run {
        id: 11,
        workflow: "ci.yml".into(),
        status: cidf::RunStatus::Failure,
        git_ref: "hold/demo/bad".into(),
        commit: SHA_BAD.into(),
        event: "push".into(),
        trigger_event: "push".into(),
        number: 0,
        title: String::new(),
        web_url: String::new(),
        created: String::new(),
        updated: String::new(),
        event_payload: String::new(),
    }];
    let partition = |refs: &[(&str, &[cidf::Run])]| -> (Vec<String>, Vec<String>) {
        let mut batch = Vec::new();
        let mut alone = Vec::new();
        // A single ref is not asked, as in the shell.
        if refs.len() > 1 {
            for (name, runs) in refs {
                if own_red(runs, &wfs) {
                    alone.push(name.to_string());
                } else {
                    batch.push(name.to_string());
                }
            }
        } else {
            batch.extend(refs.iter().map(|(n, _)| n.to_string()));
        }
        (batch, alone)
    };
    let good = ("demo/good", runs_a1.as_slice());
    let bad = ("demo/bad", runs_b2.as_slice());
    let other = ("demo/other", &[][..]);
    assert_eq!(
        partition(&[good, bad, other]),
        (
            vec!["demo/good".to_owned(), "demo/other".to_owned()],
            vec!["demo/bad".to_owned()]
        )
    );
    assert_eq!(
        partition(&[good, other]),
        (
            vec!["demo/good".to_owned(), "demo/other".to_owned()],
            vec![]
        )
    );
    assert_eq!(partition(&[bad]), (vec!["demo/bad".to_owned()], vec![]));
    // Every ref red: the batch is empty (the shell calls `process` with no batch refs first).
    assert_eq!(
        partition(&[bad, bad]),
        (vec![], vec!["demo/bad".to_owned(), "demo/bad".to_owned()])
    );
}

/// The forge names the event of a run the queue started in `trigger_event` alone and leaves `event` empty. It is the
/// batch's own run all the same, and is cancelled with it.
#[test]
fn the_run_the_queue_started_is_known_by_its_second_event_field() {
    let batch = "queue-batch/9-1";
    let own = dispatched(1, "ci.yml", batch);
    assert_eq!(own["event"], "");
    assert_eq!(own["trigger_event"], "workflow_dispatch");
    let mut unnamed = dispatched(2, "ci.yml", batch);
    unnamed["trigger_event"] = json!("");
    let mut script = Script::default();
    script.runs = vec![own, unnamed];
    let forge = Scripted::new(script);
    let api = forge.api();
    let record = BatchRecord {
        commit: "r".repeat(40),
        sha: SHA.to_owned(),
        branch: batch.to_owned(),
        entries: Vec::new(),
    };
    let head = Some(SHA.to_owned());
    let snap = BatchSnapshot::read(&*api, &repo(), batch.to_owned(), Some(record), head);
    cancel_snapshot_runs(&*api, &repo(), &snap, &["ci.yml".to_owned()]);
    assert_eq!(forge.with(|s| s.cancelled.clone()), [1]);
}

/// A run of a pull request is no orphan, in whichever of the two fields the forge says what it is.
#[test]
fn a_pull_request_run_is_no_orphan_whichever_field_names_it() {
    let run = |id, event: &str, trigger: &str| {
        let mut run = o(id, "ci.yml", "topic", SHA_A, event, "refs/heads/topic");
        run["trigger_event"] = json!(trigger);
        run
    };
    let mut script = Script::default();
    script.running = vec![
        run(1, "", "pull_request"),
        run(2, "push", "pull_request_target"),
        run(3, "pull_request", ""),
        run(4, "push", "push"),
    ];
    let forge = Scripted::new(script);
    cancel_orphans(&*forge.api(), &repo(), &|| Some(BTreeMap::new()));
    assert_eq!(forge.with(|s| s.cancelled.clone()), [4]);
}

/// What counts as the later word after a green: the newest run of a batch or of main, by its number, also of a workflow
/// the green has no run of. A run of any other branch says nothing.
#[test]
fn a_later_check_which_is_not_green_is_one_of_a_batch_or_of_main() {
    let run = |id: u64, workflow: &str, status: &str, git_ref: &str| {
        json!({"id": id, "workflow_id": workflow, "status": status, "commit_sha": SHA,
            "prettyref": git_ref, "event": "push", "trigger_event": "push"})
    };
    let forge = |runs| {
        Scripted::new(Script {
            runs,
            ..Script::default()
        })
    };
    let lists = ["ci.yml".to_owned(), "other.yml".to_owned()];
    let green = forge(vec![run(5, "ci.yml", "success", "queue-batch/1-1")]);
    let green = cidq::ci::runs_on(&*green.api(), &repo(), SHA).unwrap();
    for (later, counts) in [
        (run(6, "ci.yml", "failure", "queue-batch/2-1"), true),
        (run(6, "ci.yml", "failure", "main"), true),
        (run(6, "ci.yml", "failure", "hold/demo/x"), false),
        (run(4, "ci.yml", "failure", "queue-batch/2-1"), false),
        (run(4, "other.yml", "failure", "queue-batch/2-1"), true),
        (
            run(6, "nobody-asked.yml", "failure", "queue-batch/2-1"),
            false,
        ),
    ] {
        let api = forge(vec![later.clone()]).api();
        let said = cidq::ci::not_green_since(&*api, &repo(), SHA, &green, &lists);
        assert_eq!(said, Some(counts), "{later}");
    }
}

#[test]
fn case_11_cancel_orphans_cancels_deleted_and_moved_refs_only() {
    let mut script = Script::default();
    script.running = vec![
        o(
            21,
            "ci.yml",
            "hold/demo/gone",
            SHA_A,
            "push",
            "refs/heads/hold/demo/gone",
        ),
        o(
            22,
            "ci.yml",
            "hold/demo/moved",
            SHA_A,
            "workflow_dispatch",
            "refs/heads/hold/demo/moved",
        ),
        o(
            23,
            "candidate-render.yml",
            "hold/demo/tip",
            SHA_B,
            "push",
            "refs/heads/hold/demo/tip",
        ),
        o(24, "ci.yml", "main", SHA_A, "push", "refs/heads/main"),
        o(
            25,
            "queue.yml",
            "queue/demo/x",
            SHA_A,
            "push",
            "refs/heads/queue/demo/x",
        ),
        o(
            26,
            "ci.yml",
            "queue-batch/9-1",
            SHA_A,
            "push",
            "refs/heads/queue-batch/9-1",
        ),
        o(27, "ci.yml", "v1", SHA_A, "push", "refs/tags/v1"),
        o(
            28,
            "history.yml",
            "hold/demo/gone",
            SHA_A,
            "pull_request",
            "refs/heads/hold/demo/gone",
        ),
    ];
    script.waiting = vec![o(
        29,
        "render-fresh.yml",
        "hold/demo/moved",
        SHA_A,
        "push",
        "refs/heads/hold/demo/moved",
    )];
    let forge = Scripted::new(script);
    let api = forge.api();
    let mut heads: BTreeMap<String, String> = BTreeMap::new();
    heads.insert("hold/demo/moved".to_owned(), SHA_B.to_owned());
    heads.insert("hold/demo/tip".to_owned(), SHA_B.to_owned());
    heads.insert("main".to_owned(), SHA_C.to_owned());

    let notices = cancel_orphans(&*api, &repo(), &|| Some(heads.clone()));
    let said_lines: Vec<String> = notices.iter().filter_map(cidn::Notice::line).collect();
    assert_eq!(forge.with(|s| s.cancelled.clone()), vec![21, 22, 29]);
    assert!(said_lines.contains(&"queue: cancelled run 21 of hold/demo/gone (deleted)".to_owned()));
    assert!(said_lines.contains(&format!(
        "queue: cancelled run 22 of hold/demo/moved (moved to {SHA_B})"
    )));
    assert!(said_lines.contains(&format!(
        "queue: cancelled run 29 of hold/demo/moved (moved to {SHA_B})"
    )));

    // An unreadable ls-remote cancels nothing.
    forge.with(|s| s.cancelled.clear());
    let notices = cancel_orphans(&*api, &repo(), &|| None);
    assert!(notices.is_empty());
    assert!(forge.with(|s| s.cancelled.clone()).is_empty());

    // An unreadable listing cancels nothing.
    forge.with(|s| s.running_unreadable = true);
    let notices = cancel_orphans(&*api, &repo(), &|| Some(heads.clone()));
    assert!(notices.is_empty());
    assert!(forge.with(|s| s.cancelled.clone()).is_empty());
    forge.with(|s| s.running_unreadable = false);

    // A refused cancel is only said.
    forge.with(|s| {
        s.cancelled.clear();
        s.cancel_refused.push(21);
    });
    let notices = cancel_orphans(&*api, &repo(), &|| Some(heads.clone()));
    let said_lines: Vec<String> = notices.iter().filter_map(cidn::Notice::line).collect();
    assert!(said_lines.contains(
        &"queue: could not cancel run 21 of hold/demo/gone (it ends by itself)".to_owned()
    ));
}

#[test]
fn case_13_did_not_run_log_by_content_not_by_size() {
    assert!(did_not_run_log(FAULT_FLEET));
    assert!(did_not_run_log(FAULT_HISTORY));
    assert!(!did_not_run_log(REAL_FAIL));
    let two = format!("{FAULT_FLEET}2026-12-19T15:21:44.9Z context canceled");
    assert!(did_not_run_log(&two));
    let crlf = FAULT_FLEET.replace('\n', "\r\n");
    assert!(did_not_run_log(&crlf));
    assert!(!did_not_run_log(""));
    assert!(!did_not_run_log(
        "2026-12-19T15:21:44.8Z Runner a (version:v13) received task 1 of job fleet, triggered by event: workflow_dispatch\n2026-12-19T15:21:44.8Z workflow prepared\n"
    ));
    assert!(!did_not_run_log(
        "2026-12-19T15:21:44.8Z Runner a (version:v13) received task 1 of job fleet, triggered by event: workflow_dispatch\n2026-12-19T15:21:44.8Z workflow prepared\n2026-12-19T15:21:44.8Z Run Main Run fleet\n2026-12-19T15:21:44.9Z context canceled\n"
    ));
    assert!(!did_not_run_log(
        "2026-12-19T15:21:44.8Z workflow prepared\n2026-12-19T15:21:44.9Z context canceled\n2026-12-19T15:21:44.9Z context canceled\n"
    ));
    let extra = format!("{FAULT_FLEET}2026-12-19T15:21:45Z error: attribute missing");
    assert!(!did_not_run_log(&extra));
}

fn fault_script() -> Script {
    let mut script = Script::default();
    script.runs = vec![hr(7, "ci.yml", "running", "queue-batch/13-1")];
    script.jobs.insert(
        7,
        vec![
            job_json(2, "fleet", "failure"),
            job_json(5, "srv-gate", "running"),
            job_json(3, "ci-verdict", "blocked"),
        ],
    );
    script.logs.insert(2, FAULT_FLEET.to_owned());
    script
}

#[test]
fn case_13b_failed_job_did_not_run_is_no_fail_fast_unreadable_counts_as_ran() {
    let forge = Scripted::new(fault_script());
    let api = forge.api();
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let scoped: Vec<_> = cidq::ci::runs_of(&runs, "queue-batch/13-1", &["ci.yml".to_owned()])
        .into_iter()
        .cloned()
        .collect();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    let log_of = |job_id: u64| {
        api.job_log(&repo(), job_id)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    assert!(!failed_job(
        &scoped,
        &jobs_of,
        &log_of,
        "queue-batch/13-1",
        &["ci.yml".to_owned()]
    ));

    forge.with(|s| s.logs.insert(2, REAL_FAIL.to_owned()));
    assert!(failed_job(
        &scoped,
        &jobs_of,
        &log_of,
        "queue-batch/13-1",
        &["ci.yml".to_owned()]
    ));

    forge.with(|s| {
        s.logs.remove(&2);
    });
    assert!(failed_job(
        &scoped,
        &jobs_of,
        &log_of,
        "queue-batch/13-1",
        &["ci.yml".to_owned()]
    ));
}

#[test]
fn case_13c_fault_jobs_lists_only_finished_faults() {
    let mut script = Script::default();
    script.runs = vec![
        hr(41, "fleet.yml", "failure", "queue-batch/13-1"),
        hr(42, "history.yml", "running", "queue-batch/13-1"),
        hr(43, "verify.yml", "success", "queue-batch/13-1"),
    ];
    let mut j41 = job_json(2, "fleet", "failure");
    j41["run_id"] = json!(41);
    let mut j41v = job_json(3, "ci-verdict", "failure");
    j41v["run_id"] = json!(41);
    script.jobs.insert(41, vec![j41, j41v]);
    script.logs.insert(2, FAULT_FLEET.to_owned());
    let forge = Scripted::new(script);
    let api = forge.api();
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let scoped: Vec<_> = cidq::ci::runs_of(
        &runs,
        "queue-batch/13-1",
        &[
            "ci.yml".to_owned(),
            "fleet.yml".to_owned(),
            "history.yml".to_owned(),
            "verify.yml".to_owned(),
        ],
    )
    .into_iter()
    .cloned()
    .collect();
    let jobs_of = |run_id: u64| api.run_jobs(&repo(), run_id).ok().flatten();
    let log_of = |job_id: u64| {
        api.job_log(&repo(), job_id)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    let wfs = &["ci.yml".to_owned()];
    // The shell asks with the batch's gating workflows; here fleet.yml is the gating one.
    let faults = fault_jobs(
        &scoped,
        &jobs_of,
        &log_of,
        "queue-batch/13-1",
        &["fleet.yml".to_owned()],
    );
    assert_eq!(
        faults.map(|f| f.iter().map(|x| x.line()).collect::<Vec<_>>().join("\n")),
        Some("fleet.yml 41 2 fleet".to_owned())
    );
    let _ = wfs;

    forge.with(|s| s.logs.insert(2, REAL_FAIL.to_owned()));
    assert_eq!(
        fault_jobs(
            &scoped,
            &jobs_of,
            &log_of,
            "queue-batch/13-1",
            &["fleet.yml".to_owned()]
        ),
        None
    );

    forge.with(|s| {
        s.logs.remove(&2);
    });
    assert_eq!(
        fault_jobs(
            &scoped,
            &jobs_of,
            &log_of,
            "queue-batch/13-1",
            &["fleet.yml".to_owned()]
        ),
        None
    );

    forge.with(|s| {
        s.logs.insert(2, FAULT_FLEET.to_owned());
        let mut verdict = job_json(3, "ci-verdict", "failure");
        verdict["run_id"] = json!(41);
        s.jobs.insert(41, vec![verdict]);
    });
    assert_eq!(
        fault_jobs(
            &scoped,
            &jobs_of,
            &log_of,
            "queue-batch/13-1",
            &["fleet.yml".to_owned()]
        ),
        None
    );

    forge.with(|s| {
        s.runs = vec![hr(43, "verify.yml", "success", "queue-batch/13-1")];
    });
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let scoped: Vec<_> = cidq::ci::runs_of(&runs, "queue-batch/13-1", &["fleet.yml".to_owned()])
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(
        fault_jobs(
            &scoped,
            &jobs_of,
            &log_of,
            "queue-batch/13-1",
            &["fleet.yml".to_owned()]
        ),
        None
    );
}

fn settle_script() -> Script {
    let mut script = Script::default();
    script.runs = vec![
        hr(51, "fleet.yml", "failure", "queue-batch/13-2"),
        hr(52, "history.yml", "failure", "queue-batch/13-2"),
    ];
    let mut f2 = job_json(2, "fleet", "failure");
    f2["run_id"] = json!(51);
    let mut f3 = job_json(3, "ci-verdict", "failure");
    f3["run_id"] = json!(51);
    let mut h6 = job_json(6, "history", "failure");
    h6["run_id"] = json!(52);
    let mut h7 = job_json(7, "ci-verdict", "failure");
    h7["run_id"] = json!(52);
    script.jobs.insert(51, vec![f2, f3]);
    script.jobs.insert(52, vec![h6, h7]);
    script.logs.insert(2, FAULT_FLEET.to_owned());
    script.logs.insert(6, FAULT_HISTORY.to_owned());
    script
}

fn settle_cfg() -> CiConfig {
    config(&["fleet.yml", "history.yml"], 1)
}

#[test]
fn case_13d_settle_faults_reruns_once_and_the_batch_goes_green() {
    let mut script = settle_script();
    script.after_rerun_runs = Some(vec![
        hr(51, "fleet.yml", "success", "queue-batch/13-2"),
        hr(52, "history.yml", "success", "queue-batch/13-2"),
    ]);
    let forge = Scripted::new(script);
    let api = forge.api();
    let clock = FakeClock::new();
    let said = new_said();
    let outcome = settle_faults(
        &*api,
        &*forge.http(),
        &repo(),
        SHA,
        "queue-batch/13-2",
        &settle_cfg(),
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    assert_eq!(
        outcome,
        SettleOutcome::Verdict {
            rc: WaitOutcome::Green
        }
    );
    assert!(!outcome.settled());
    assert_eq!(forge.with(|s| s.reruns.clone()), vec![2, 6]);
    assert_eq!(
        said.take(),
        vec![
            "queue: runner fault, not a verdict: re-running fleet.yml 51".to_owned(),
            "queue: runner fault, not a verdict: re-running history.yml 52".to_owned(),
        ]
    );
}

#[test]
fn case_13e_the_fault_coming_again_is_left_queued_after_one_rerun() {
    let mut script = settle_script();
    script.after_rerun_runs = Some(vec![
        hr(51, "fleet.yml", "failure", "queue-batch/13-2"),
        hr(52, "history.yml", "failure", "queue-batch/13-2"),
    ]);
    script.after_rerun_jobs = Some(script.jobs.clone());
    let forge = Scripted::new(script);
    let api = forge.api();
    let clock = FakeClock::new();
    let said = new_said();
    let outcome = settle_faults(
        &*api,
        &*forge.http(),
        &repo(),
        SHA,
        "queue-batch/13-2",
        &settle_cfg(),
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    assert_eq!(
        outcome,
        SettleOutcome::RunnerFault {
            last_red: "did not run 2 times: runner fault (fleet:fleet history:history)".to_owned()
        }
    );
    assert!(outcome.settled());
    assert_eq!(forge.with(|s| s.reruns.clone()), vec![2, 6]);
    assert_eq!(
        said.take(),
        vec![
            "queue: runner fault, not a verdict: re-running fleet.yml 51".to_owned(),
            "queue: runner fault, not a verdict: re-running history.yml 52".to_owned(),
            "queue: did not run 2 times: runner fault (fleet:fleet history:history); the refs stay queued".to_owned(),
        ]
    );
}

#[test]
fn case_13f_a_refused_rerun_leaves_the_refs_queued_never_judged() {
    let mut script = settle_script();
    script.rerun_refused = true;
    let forge = Scripted::new(script);
    let api = forge.api();
    let clock = FakeClock::new();
    let said = new_said();
    let outcome = settle_faults(
        &*api,
        &*forge.http(),
        &repo(),
        SHA,
        "queue-batch/13-2",
        &settle_cfg(),
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    match &outcome {
        SettleOutcome::RunnerFault { last_red } => {
            assert_eq!(
                last_red,
                "did not run: runner fault (fleet:fleet history:history), the forge refused the re-run"
            );
            assert!(!last_red.contains("red"));
        }
        other => panic!("wanted a runner fault left queued, got {other:?}"),
    }
    assert!(outcome.settled());
    let lines = said.take();
    assert!(lines.contains(
        &"queue: could not re-run fleet.yml 51 (the forge refused); the refs stay queued"
            .to_owned()
    ));
}

#[test]
fn case_13g_a_job_that_ran_is_a_verdict_beside_or_instead_of_a_fault() {
    // A real failure beside a fault: nothing is re-run, red.
    let mut script = settle_script();
    script.logs.insert(2, REAL_FAIL.to_owned());
    let forge = Scripted::new(script);
    let api = forge.api();
    let clock = FakeClock::new();
    let said = new_said();
    let outcome = settle_faults(
        &*api,
        &*forge.http(),
        &repo(),
        SHA,
        "queue-batch/13-2",
        &settle_cfg(),
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    assert_eq!(
        outcome,
        SettleOutcome::Verdict {
            rc: WaitOutcome::Red
        }
    );
    assert!(forge.with(|s| s.reruns.clone()).is_empty());

    // A fault beside a real failure: still a verdict.
    let mut script2 = settle_script();
    script2.logs.insert(6, REAL_FAIL.to_owned());
    let forge2 = Scripted::new(script2);
    let api2 = forge2.api();
    let said2 = new_said();
    let outcome2 = settle_faults(
        &*api2,
        &*forge2.http(),
        &repo(),
        SHA,
        "queue-batch/13-2",
        &settle_cfg(),
        &clock,
        &mut said2.sink(),
        &mut said2.line_sink(),
    );
    assert_eq!(
        outcome2,
        SettleOutcome::Verdict {
            rc: WaitOutcome::Red
        }
    );
    assert!(forge2.with(|s| s.reruns.clone()).is_empty());

    // A green batch has nothing to settle.
    let mut script3 = settle_script();
    script3.runs = vec![
        hr(51, "fleet.yml", "success", "queue-batch/13-2"),
        hr(52, "history.yml", "success", "queue-batch/13-2"),
    ];
    let forge3 = Scripted::new(script3);
    let api3 = forge3.api();
    let said3 = new_said();
    let outcome3 = settle_faults(
        &*api3,
        &*forge3.http(),
        &repo(),
        SHA,
        "queue-batch/13-2",
        &settle_cfg(),
        &clock,
        &mut said3.sink(),
        &mut said3.line_sink(),
    );
    assert_eq!(
        outcome3,
        SettleOutcome::Verdict {
            rc: WaitOutcome::Red
        }
    );
    assert!(forge3.with(|s| s.reruns.clone()).is_empty());
}

#[test]
fn case_1_through_fake_forgejo_drives_the_real_api() {
    // The same stuck run through `cidf`'s own fake (no wrapper): the pure decisions over the API the fake serves.
    // The failed dns-vm has no log on the fake (404), so it counts as ran and fails fast on the first poll.
    let fake = Arc::new(FakeForgejo::new());
    fake.run(
        REPO,
        json!({"id": 7, "workflow_id": "ci.yml", "status": "blocked", "commit_sha": SHA, "event": "push"}),
    );
    fake.job(
        REPO,
        json!({"id": 1, "name": "nix-eval", "status": "success", "run_id": 7}),
    );
    fake.job(
        REPO,
        json!({"id": 2, "name": "dns-vm", "status": "failure", "run_id": 7}),
    );
    fake.job(
        REPO,
        json!({"id": 3, "name": "ci-verdict", "status": "blocked", "run_id": 7}),
    );
    fake.job(
        REPO,
        json!({"id": 4, "name": "publish", "status": "blocked", "run_id": 7}),
    );
    let api = api_for(fake.clone());
    let clock = FakeClock::new();
    let said = new_said();
    let outcome = wait_ci(
        &*api,
        &repo(),
        SHA,
        "",
        &config(&["ci.yml"], 1),
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    assert_eq!(outcome, WaitOutcome::Red);
    assert_eq!(clock.total_slept(), Duration::ZERO);
    assert_eq!(
        said.take(),
        vec![format!(
            "queue: a gating job on {SHA} failed: red without waiting for the rest of the run"
        )]
    );
    // The system clock exists and does not lie about ordering (no sleeping on it here).
    let system = SystemClock;
    assert!(system.now() <= Instant::now());
    let _ = cancel_snapshot_runs(
        &*api,
        &repo(),
        &BatchSnapshot::read(&*api, &repo(), String::new(), None, None),
        &[],
    );
}

#[test]
fn verdict_failure_error_and_cancelled_words_are_failure() {
    for word in ["failure", "error", "cancelled"] {
        let mut script = Script::default();
        script.runs = vec![run_json(word)];
        let forge = Scripted::new(script);
        let api = forge.api();
        let clock = FakeClock::new();
        let said = new_said();
        assert_eq!(
            wait_ci(
                &*api,
                &repo(),
                SHA,
                "",
                &config(&["ci.yml"], 1),
                &clock,
                &mut said.sink(),
                &mut said.line_sink()
            ),
            WaitOutcome::Red,
            "{word}"
        );
    }
}

// -----------------------------------------------------------------------------------------------
// A batch of one ref waits for every run, and a rejection names every reason
// -----------------------------------------------------------------------------------------------

/// A switch gate's refusal as its job log says it, after the forge's timestamps.
const REFUSED_LOG: &str =
    "2026-12-22T05:05:00.1Z srv-gate: REFUSED: this switch would stop units nobody declared\n\
2026-12-22T05:05:00.2Z   STOP-START  app-one.service: changed\n\
2026-12-22T05:05:00.3Z   RESTART  app-two.service: changed\n\
2026-12-22T05:05:00.4Z done\n\
2026-12-22T05:05:00.5Z   RESTART  not-listed.service: the refusal is over\n";

fn two_runs(second: &str) -> Vec<Value> {
    vec![
        json!({"id": 61, "workflow_id": "fleet.yml", "status": "failure", "commit_sha": SHA}),
        json!({"id": 62, "workflow_id": "gate.yml", "status": second, "commit_sha": SHA}),
    ]
}

fn wait_one(script: Script) -> (WaitOutcome, Vec<u64>) {
    let forge = Scripted::new(script);
    let api = forge.api();
    let mut cfg = config(&["fleet.yml", "gate.yml"], 1);
    cfg.wait_all = true;
    let clock = FakeClock::new();
    cfg.deadline = Some(clock.epoch_secs() + 100);
    let said = new_said();
    let outcome = wait_ci(
        &*api,
        &repo(),
        SHA,
        "",
        &cfg,
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    (outcome, forge.with(|s| s.cancelled.clone()))
}

#[test]
fn a_batch_of_one_is_red_only_when_no_run_goes_and_cancels_none() {
    // A run which still goes when the wait is over: red all the same, and nothing cancelled here.
    let mut script = Script::default();
    script.runs = two_runs("running");
    script
        .jobs
        .insert(62, vec![job_json(621, "gate", "running")]);
    assert_eq!(wait_one(script), (WaitOutcome::Red, Vec::new()));
    // A run stuck behind a failed job has ended.
    let mut script = Script::default();
    script.runs = two_runs("blocked");
    script.jobs.insert(
        62,
        vec![
            job_json(621, "gate", "failure"),
            job_json(622, "ci-verdict", "blocked"),
        ],
    );
    assert_eq!(wait_one(script).0, WaitOutcome::Red);
    // Nothing red and a run still going stays a timeout.
    let mut script = Script::default();
    script.runs = vec![two_runs("running").remove(1)];
    script
        .jobs
        .insert(62, vec![job_json(621, "gate", "running")]);
    assert_eq!(wait_one(script).0, WaitOutcome::Timeout);
}

#[test]
fn reasons_name_the_refused_units_first_and_an_unreadable_log_loses_none() {
    let mut script = Script::default();
    script.runs = two_runs("failure");
    script
        .jobs
        .insert(61, vec![job_json(611, "fleet", "failure")]);
    script.jobs.insert(
        62,
        vec![
            job_json(621, "srv-gate", "failure"),
            job_json(622, "lost", "failure"),
        ],
    );
    let api = Scripted::new(script).api();
    let runs = cidq::ci::runs_on(&*api, &repo(), SHA).unwrap();
    let jobs_of = |run: u64| api.run_jobs(&repo(), run).ok().flatten();
    let log_of = |job: u64| (job == 621).then(|| REFUSED_LOG.replace('\n', "\r\n"));
    let workflows = ["fleet.yml".to_owned(), "gate.yml".to_owned()];
    assert_eq!(
        cidq::ci::reasons(&runs, &jobs_of, &log_of, "", &workflows),
        "switch gate refuses app-one.service app-two.service; red jobs: fleet:fleet gate:srv-gate gate:lost"
    );
    assert_eq!(
        cidq::ci::reasons(&[], &jobs_of, &log_of, "", &workflows),
        "no job named"
    );
}

/// A time-out beside a check which never started is still no verdict: each failure is classified
/// on its own, so the unstarted one does not turn the timed-out log into a red verdict.
#[test]
fn a_time_limit_beside_an_unstarted_check_is_no_verdict() {
    let limit = "2026-12-24T17:00:00Z Run Main verify\n2026-12-24T17:45:00Z ccid: check verify failed: Check interrupted or timed out; its owned process group/job was terminated (time limit: it did not end within CI_TIMEOUT, which is no failed assertion; last line: building)\n";
    let unstarted = "2026-12-24T17:45:01Z ccid: check rust failed: Check interrupted or total deadline exceeded\n";
    for log in [format!("{limit}{unstarted}"), format!("{unstarted}{limit}")] {
        assert!(cidq::ci::time_limit_log(&log), "{log}");
        assert!(!cidq::ci::judged_log(&log), "{log}");
    }
    // But a check which failed for a reason of its own beside either is a verdict.
    let failed = "2026-12-24T17:46:00Z ccid: check fmt failed: exit status: 1\n";
    let log = format!("{limit}{unstarted}{failed}");
    assert!(!cidq::ci::time_limit_log(&log), "{log}");
    assert!(cidq::ci::judged_log(&log), "{log}");
}

/// A listing which cannot be read is no evidence: unreadable runs or jobs ask again, never judged.
#[test]
fn a_missing_listing_is_unreadable_not_judged() {
    let mut script = Script::default();
    script.runs = vec![run_json("failure")];
    script.jobs.insert(
        7,
        vec![
            job_json(2, "dns-vm", "failure"),
            job_json(3, "ci-verdict", "failure"),
        ],
    );
    script.logs.insert(2, REAL_FAIL.to_owned());
    script.jobs_unreadable = vec![7];
    let forge = Scripted::new(script);
    let api = forge.api();
    assert_eq!(
        cidq::ci::red_transient_api(&*api, &repo(), SHA, "", &["ci.yml".to_owned()]),
        RedLogs::Unreadable,
        "jobs cannot be read"
    );
    forge.with(|s| {
        s.jobs_unreadable.clear();
        s.runs_unreadable = true;
    });
    assert_eq!(
        cidq::ci::red_transient_api(&*api, &repo(), SHA, "", &["ci.yml".to_owned()]),
        RedLogs::Unreadable,
        "runs cannot be read"
    );
}

/// A check which was never started is no verdict, also when its command's end line follows.
#[test]
fn a_check_which_was_not_started_is_not_judged_by_an_end_line() {
    let not_run = "ccid: check rust failed: Check interrupted or total deadline exceeded\n";
    for end in [
        "exitcode '1': failure\n",
        "ccid: bash failed: exit status: 1\n",
    ] {
        assert!(!cidq::ci::judged_log(&format!("{not_run}{end}")), "{end}");
        let failed = "ccid: check fmt failed: exit status: 1\n";
        assert!(cidq::ci::judged_log(&format!("{failed}{not_run}{end}")));
    }
}

/// The wait's guarded cancel refuses a replaced record with the one
/// line, and cancels nothing.
#[test]
fn a_replaced_record_is_refused_in_the_wait_with_the_one_line() {
    let mut script = Script::default();
    script.runs = vec![
        dispatched(7, "ci.yml", "queue-batch/9-1"),
        hr(8, "ci.yml", "running", "queue-batch/9-1"),
    ];
    script.jobs.insert(
        7,
        vec![
            job_json(2, "dns-vm", "failure"),
            job_json(5, "srv-gate", "running"),
            job_json(3, "ci-verdict", "blocked"),
        ],
    );
    script.logs.insert(2, REAL_FAIL.to_owned());
    let forge = Scripted::new(script);
    let api = forge.api();
    let api2 = forge.api();
    let repo2 = repo();
    let mut cfg9 = config(&["ci.yml"], 1);
    cfg9.snapshot = Some((
        Arc::new(move || {
            BatchSnapshot::read(
                &*api2,
                &repo2,
                "queue-batch/9-1".to_owned(),
                Some(BatchRecord {
                    commit: "x".repeat(40),
                    sha: SHA_OTHER.to_owned(),
                    branch: "queue-batch/9-1".to_owned(),
                    entries: Vec::new(),
                }),
                Some(SHA_OTHER.to_owned()),
            )
        }),
        "r".repeat(40),
        SHA.to_owned(),
    ));
    let clock = FakeClock::new();
    let said = new_said();
    let outcome = wait_ci(
        &*api,
        &repo(),
        SHA,
        "queue-batch/9-1",
        &cfg9,
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    assert_eq!(outcome, WaitOutcome::Red);
    assert!(
        forge.with(|s| s.cancelled.is_empty()),
        "nothing is cancelled"
    );
    assert_eq!(
        said.take(),
        vec![
            format!(
                "queue: a gating job on {SHA} failed: red without waiting for the rest of the run"
            ),
            not_published_line("queue-batch/9-1"),
        ]
    );
}

/// Every unfinished state is asked for by itself, in the order a run moves through them, and never the whole list. A
/// run that moves between two questions is in both answers and counts once.
#[test]
fn the_unfinished_runs_of_a_branch_are_asked_for_state_by_state() {
    let mut script = Script::default();
    script.runs = vec![
        hr(7, "ci.yml", "blocked", "queue-batch/9-1"),
        hr(8, "ci.yml", "unknown", "queue-batch/9-1"),
        hr(9, "ci.yml", "running", "hold/demo/x"),
        hr(10, "ci.yml", "success", "queue-batch/9-1"),
    ];
    script.move_run = Some((7, "blocked".to_owned(), "waiting".to_owned()));
    let forge = Scripted::new(script);
    let api = forge.api();
    let runs = runs_on_branch(&*api, &repo(), "queue-batch/9-1", SHA).expect("the listing reads");
    assert_eq!(
        forge.with(|s| s.branch_statuses.clone()),
        ["unknown", "blocked", "waiting", "running"]
    );
    let ids: Vec<u64> = runs.iter().map(|r| r.id).collect();
    assert_eq!(ids, [8, 7]);
}

/// The listings by state are long and a run can slip past a page of them, or be in a state nobody asked for; the short
/// list of the recorded commit still shows it. A finished run there is no reason to stay.
#[test]
fn a_run_no_state_listing_showed_is_found_by_the_recorded_commit() {
    // Whatever started it: it needs the branch all the same.
    let mut planned = hr(8, "ci.yml", "some-new-state", "queue-batch/9-1");
    planned["event"] = json!("schedule");
    let script = Script {
        runs: vec![
            hr(7, "ci.yml", "some-new-state", "queue-batch/9-1"),
            planned,
            hr(10, "ci.yml", "success", "queue-batch/9-1"),
        ],
        ..Script::default()
    };
    let forge = Scripted::new(script);
    let api = forge.api();
    let runs = runs_on_branch(&*api, &repo(), "queue-batch/9-1", SHA).expect("the listing reads");
    let ids: Vec<u64> = runs.iter().map(|r| r.id).collect();
    assert_eq!(ids, [7, 8]);
}

/// An unfinished run that names no branch may be this batch's: that is no answer, not an empty one.
#[test]
fn an_unfinished_run_without_a_branch_makes_the_listing_unreadable() {
    let read = |status: &str| {
        let script = Script {
            runs: vec![hr(7, "ci.yml", status, "")],
            ..Script::default()
        };
        let forge = Scripted::new(script);
        let api = forge.api();
        runs_on_branch(&*api, &repo(), "queue-batch/9-1", SHA).map(|runs| runs.len())
    };
    assert_eq!(read("waiting"), None);
    assert_eq!(read("success"), Some(0));
}

/// A state that fills a page can hide a run behind it: no answer. One fewer is one page, and complete.
#[test]
fn a_state_that_fills_a_page_makes_the_listing_unreadable() {
    let read = |count: u64| {
        let script = Script {
            runs: (1..=count)
                .map(|id| hr(id, "ci.yml", "waiting", "hold/demo/x"))
                .collect(),
            ..Script::default()
        };
        let forge = Scripted::new(script);
        let api = forge.api();
        runs_on_branch(&*api, &repo(), "queue-batch/9-1", SHA).map(|runs| runs.len())
    };
    assert_eq!(read(49), Some(0));
    assert_eq!(read(50), None);
}

/// A branch pushed while the runs are being listed is in the heads read afterwards, so its check goes on.
#[test]
fn the_heads_are_read_after_the_runs_an_orphan_is_judged_by() {
    let run = o(
        31,
        "ci.yml",
        "hold/demo/new",
        SHA_A,
        "push",
        "refs/heads/hold/demo/new",
    );
    let script = Script {
        running: vec![run],
        ..Script::default()
    };
    let forge = Scripted::new(script);
    let api = forge.api();
    let heads = || {
        let listed = forge.with(|s| s.branch_statuses.len());
        assert_eq!(listed, 2, "both listings come before the heads");
        Some(BTreeMap::from([(
            "hold/demo/new".to_owned(),
            SHA_A.to_owned(),
        )]))
    };
    assert!(cancel_orphans(&*api, &repo(), &heads).is_empty());
    assert!(forge.with(|s| s.cancelled.is_empty()));
}

/// No age ends anything: what runs, waits for a served label or cannot be read is waited for until the queue's own
/// deadline. Given up at once: a job which waits for a label no runner serves, and a run which has ended.
#[test]
fn the_wait_gives_up_only_what_is_known_not_to_go_on() {
    for (status, label, served, runs_unreadable, jobs_unreadable, long) in [
        ("running", "linux", "linux", false, false, true),
        // A started job is never touched, whatever the list says.
        ("running", "nobody", "linux", false, false, true),
        ("running", "linux", "linux", true, false, true),
        ("waiting", "nobody", "linux", false, true, true),
        ("waiting", "linux", "linux", false, false, true),
        // No list, or no label said: nothing is known.
        ("waiting", "nobody", "", false, false, true),
        ("waiting", "", "linux", false, false, true),
        ("waiting", "nobody", "linux", false, false, false),
        ("success", "linux", "linux", false, false, false),
    ] {
        let mut script = Script::default();
        script.runs = vec![two_runs("running").remove(1)];
        let mut job = job_json(621, "gate", status);
        if !label.is_empty() {
            job["runs_on"] = json!([label]);
        }
        script.jobs.insert(62, vec![job]);
        script.runs_unreadable = runs_unreadable;
        script.jobs_unreadable = if jobs_unreadable {
            vec![62]
        } else {
            Vec::new()
        };
        let forge = Scripted::new(script);
        let api = forge.api();
        let mut cfg = config(&["gate.yml"], 1);
        cfg.runner_labels = served.split_whitespace().map(str::to_owned).collect();
        let clock = FakeClock::new();
        cfg.deadline = Some(clock.epoch_secs() + 100);
        let said = new_said();
        let outcome = wait_ci(
            &*api,
            &repo(),
            SHA,
            "",
            &cfg,
            &clock,
            &mut said.sink(),
            &mut said.line_sink(),
        );
        let case = format!("{status} {label} [{served}] {runs_unreadable} {jobs_unreadable}");
        assert_eq!(outcome, WaitOutcome::Timeout, "{case}");
        assert_eq!(
            clock.total_slept() > Duration::from_secs(50),
            long,
            "{case}"
        );
    }
}

/// Counts the requests made of the forge, and ends a test which loops without end.
struct Counted {
    inner: Arc<dyn cidf::http::Http>,
    requests: Arc<std::sync::atomic::AtomicUsize>,
}

impl cidf::http::Http for Counted {
    fn send(&self, request: &Request) -> cidf::Result<Response> {
        let n = self
            .requests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(n < 1000, "a wait which does not pause between two looks");
        self.inner.send(request)
    }
}

/// Every look at the forge is followed by a pause, also where it answers nothing usable and `QUEUE_POLL` is 0.
#[test]
fn a_forge_which_never_answers_properly_is_asked_once_a_pause() {
    for (runs_unreadable, jobs_unreadable, wait_all) in [
        (true, false, false),
        (true, false, true),
        (false, true, false),
        (false, true, true),
    ] {
        let mut script = Script::default();
        script.runs = vec![two_runs("running").remove(1)];
        script.runs_unreadable = runs_unreadable;
        script.jobs_unreadable = if jobs_unreadable {
            vec![62]
        } else {
            Vec::new()
        };
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let api = connect(
            Forge::new(Kind::Forgejo, FakeForgejo::BASE).unwrap(),
            Arc::new(Counted {
                inner: Scripted::new(script).http(),
                requests: requests.clone(),
            }),
            Some(Token::new("tok")),
        );
        let mut cfg = config(&["gate.yml"], 0);
        cfg.wait_all = wait_all;
        let clock = FakeClock::new();
        cfg.deadline = Some(clock.epoch_secs() + 60);
        let said = new_said();
        wait_ci(
            &*api,
            &repo(),
            SHA,
            "",
            &cfg,
            &clock,
            &mut said.sink(),
            &mut said.line_sink(),
        );
        // A minute, one look a second, and a few requests in each look.
        let asked = requests.load(std::sync::atomic::Ordering::SeqCst);
        assert!((30..=300).contains(&asked), "{asked}");
    }
}

const DESK: &str = "https://desk.example";

fn desk_job(id: u64, status: &str, label: &str) -> Value {
    json!({"id": id, "name": format!("job{id}"), "status": status, "run_id": 7,
        "runs_on": [label], "handle": format!("h-{id}")})
}

/// A batch run which failed with these jobs, turning green when a job of it is run again.
fn lost_script(jobs: Vec<Value>, desk: &[(u64, &[&'static str])]) -> Script {
    let mut run = dispatched(7, "ci.yml", "queue-batch/9-1");
    run["status"] = json!("failure");
    let mut script = Script::default();
    script.runs = vec![run.clone()];
    run["status"] = json!("success");
    script.after_rerun_runs = Some(vec![run]);
    script.jobs.insert(7, jobs);
    script.desk = desk.iter().map(|(job, a)| (*job, a.to_vec())).collect();
    script
}

/// The wait on `script` with the desk set: its answer, the jobs run again, the lines, the time slept, the desk's asks.
fn wait_with_desk(script: Script) -> (WaitOutcome, Vec<u64>, Vec<String>, Duration, Vec<String>) {
    let forge = Scripted::new(script);
    let api = forge.api();
    let clock = FakeClock::new();
    let said = new_said();
    let mut cfg = config(&["ci.yml"], 15);
    cfg.deadline = Some(1_000_000 + 3600);
    cfg.desk = Some(cidq::desk::Desk {
        url: format!("{DESK}/"),
        repeat_labels: vec!["linux".to_owned()],
        http: forge.http(),
    });
    let outcome = wait_ci(
        &*api,
        &repo(),
        SHA,
        "queue-batch/9-1",
        &cfg,
        &clock,
        &mut said.sink(),
        &mut said.line_sink(),
    );
    let (reruns, asked) = forge.with(|s| (s.reruns.clone(), s.desk_asked.clone()));
    (outcome, reruns, said.take(), clock.total_slept(), asked)
}

#[test]
fn a_job_the_desk_calls_lost_is_run_again_and_the_batch_is_not_red() {
    let (outcome, reruns, said, _, asked) = wait_with_desk(lost_script(
        vec![desk_job(2, "failure", "linux")],
        &[(2, &["lost"])],
    ));
    assert_eq!(outcome, WaitOutcome::Green, "{said:?}");
    assert_eq!(reruns, vec![2]);
    assert_eq!(asked, [format!("/lost?repository={REPO}&job=2&handle=h-2")]);
    assert_eq!(
        said,
        ["queue: job 2 (job2) of run 7 was lost (given_up): run again"]
    );
}

#[test]
fn a_run_with_a_blocked_job_has_not_ended_so_nothing_is_repeated_and_nothing_is_red() {
    let mut blocked = desk_job(3, "blocked", "linux");
    blocked["name"] = json!("publish");
    let mut script = lost_script(
        vec![desk_job(2, "failure", "linux"), blocked],
        &[(2, &["lost"])],
    );
    script.runs[0]["status"] = json!("blocked");
    let (outcome, reruns, said, _, _) = wait_with_desk(script);
    assert_eq!(outcome, WaitOutcome::Timeout, "{said:?}");
    assert!(reruns.is_empty());
}

#[test]
fn a_repeat_the_forge_refuses_is_asked_three_times_and_then_the_job_is_red() {
    let mut script = lost_script(vec![desk_job(2, "failure", "linux")], &[(2, &["lost"])]);
    script.rerun_refused = true;
    let (outcome, reruns, said, _, _) = wait_with_desk(script);
    assert_eq!(outcome, WaitOutcome::Red, "{said:?}");
    assert_eq!(reruns, vec![2, 2, 2]);
}

#[test]
fn a_job_the_desk_does_not_call_lost_is_red_as_before() {
    let (outcome, reruns, _, slept, _) = wait_with_desk(lost_script(
        vec![
            desk_job(2, "failure", "linux"),
            desk_job(3, "failure", "linux"),
        ],
        &[(2, &["lost"]), (3, &["not_lost"])],
    ));
    assert_eq!(outcome, WaitOutcome::Red);
    assert!(
        reruns.is_empty(),
        "a real red beside a lost job: nothing is run"
    );
    assert_eq!(slept, Duration::ZERO);
}

#[test]
fn a_desk_which_cannot_be_asked_leaves_the_job_red_and_says_so() {
    let (outcome, reruns, said, _, _) =
        wait_with_desk(lost_script(vec![desk_job(2, "failure", "linux")], &[]));
    assert_eq!(outcome, WaitOutcome::Red);
    assert!(reruns.is_empty());
    assert!(
        said.contains(
            &"queue: could not ask the desk about job 2 of run 7: taken as red".to_owned()
        ),
        "{said:?}"
    );
}

#[test]
fn unknown_is_asked_again_with_a_pause_until_the_desk_knows_or_two_minutes_are_over() {
    let (outcome, reruns, _, _, asked) = wait_with_desk(lost_script(
        vec![desk_job(2, "failure", "linux")],
        &[(2, &["unknown", "unknown", "lost"])],
    ));
    assert_eq!(outcome, WaitOutcome::Green);
    assert_eq!((reruns, asked.len()), (vec![2], 3));

    let (outcome, reruns, said, slept, asked) = wait_with_desk(lost_script(
        vec![desk_job(2, "failure", "linux")],
        &[(2, &["unknown"])],
    ));
    assert_eq!(outcome, WaitOutcome::Red);
    assert!(reruns.is_empty());
    assert_eq!(slept, Duration::from_secs(120), "{said:?}");
    assert_eq!(asked.len(), 9);
}

#[test]
fn no_job_of_a_run_is_repeated_when_one_of_them_asks_for_a_label_outside_the_list() {
    let (outcome, reruns, said, _, asked) = wait_with_desk(lost_script(
        vec![
            desk_job(2, "failure", "linux"),
            desk_job(3, "skipped", "signing"),
        ],
        &[(2, &["lost"])],
    ));
    assert_eq!(outcome, WaitOutcome::Red);
    assert!(reruns.is_empty() && asked.is_empty());
    assert!(said[0].contains("asking for signing"), "{said:?}");
}

#[test]
fn a_lost_job_in_a_run_which_still_works_waits_for_its_end_and_cancels_nothing() {
    let mut script = lost_script(
        vec![
            desk_job(2, "failure", "linux"),
            desk_job(3, "running", "linux"),
        ],
        &[(2, &["lost"])],
    );
    script.runs[0]["status"] = json!("running");
    let forge_jobs = script.jobs.clone();
    script.after_rerun_jobs = Some(forge_jobs);
    let (outcome, reruns, _, slept, _) = wait_with_desk(script);
    assert!(
        reruns.is_empty(),
        "the forge takes a repeat only of an ended run"
    );
    assert_eq!(outcome, WaitOutcome::Timeout);
    assert_eq!(slept, Duration::from_secs(3600));
}
