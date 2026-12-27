//! CI run inspection and polling: the port of `queue-run.sh`'s `runs_of`, `verdict`, `stalled_red`,
//! `did_not_run_log`, `failed_job`, `cancel_runs`, `cancel_orphans`, `wait_ci`, `red_jobs`, `fault_jobs`,
//! `settle_faults`, `red_transient` and `own_red`, over [`cidf::Api`] with an injectable [`Clock`].
//!
//! The shell decisions are kept rule for rule, including their deliberate asymmetries:
//!
//! * [`verdict`] (the poll's) looks at EVERY run of each wanted workflow; [`land`]'s `crate::verdict::green` is a
//!   different decision and is not touched.
//! * A job is alive only in `running` or `waiting`.
//! * An unreadable job log counts as RAN in [`failed_job`] (never misclassified as did-not-run) and as a verdict
//!   in [`fault_jobs`]. In [`red_transient`] it says nothing about the commit ([`RedLogs::Unreadable`]): a job
//!   whose runner was lost leaves no log, so such a red gets the one repeat of its tree.
//! * A red that names a failing check is never repeated: see [`transient_log`].
//! * [`stalled_red`] needs two consecutive polls in [`wait_ci`] before it declares failure.
//! * A job that did not run is re-run once ([`FAULT_RERUNS`]) by [`settle_faults`]; a second did-not-run or a
//!   refused re-run leaves the refs queued as a runner fault, never bisected, never rejected.
//! * [`cancel_orphans`] strictly skips `main`, the queue's own refs, `queue.yml`, tags and pull requests.
//!
//! Every line said is a [`cidn::Notice`] rendered by `cidn`, so the words stay the shell queue's words.

use crate::desk::{Answer, Desk};
use cidf::http::Http;
use cidf::{Api, Job, PageRequest, RepoId, Run, RunFilter, RunStatus};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How many times a job that did not run is re-run before the batch is left queued as a runner fault.
pub const FAULT_RERUNS: u32 = 1;

/// The verdict of one poll of the wanted workflows' runs on a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiVerdict {
    Success,
    Failure,
    None,
    Running,
}

/// The outcome of [`wait_ci`]: 0 green, 1 red, 2 timeout, as the shell's exit codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    Green,
    Red,
    Timeout,
}

impl WaitOutcome {
    /// The shell's exit code for this outcome.
    pub fn code(self) -> i32 {
        match self {
            WaitOutcome::Green => 0,
            WaitOutcome::Red => 1,
            WaitOutcome::Timeout => 2,
        }
    }
}

/// The clock [`wait_ci`] polls by: `now` reads the current time and `sleep` waits. A test injects a clock that
/// advances without waiting, so no test ever sleeps.
pub trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, dur: Duration);
    /// Seconds since the epoch, for the age and budget questions: the
    /// system time by default. A test hands in its own, so no test sets
    /// a process-wide clock.
    fn epoch_secs(&self) -> i64 {
        crate::lock::system_now()
    }
}

/// The real clock: the system monotonic clock, slept on.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, dur: Duration) {
        std::thread::sleep(dur);
    }

    fn epoch_secs(&self) -> i64 {
        crate::lock::env_now(&|name| std::env::var(name).ok())
    }
}

/// Reads a fresh snapshot of the batch being waited on from the forge,
/// with the record commit and sha this run published for it.
pub type SnapshotRead = (
    std::sync::Arc<dyn Fn() -> BatchSnapshot + Send + Sync>,
    String,
    String,
);

/// The one line for a batch whose record is not the one this run
/// published: nothing is cancelled, nothing is deleted.
pub fn not_published_line(batch_ref: &str) -> String {
    format!(
        "queue: the batch ref {batch_ref} stays: its record is not the one this run published, so nothing is cancelled or deleted"
    )
}

/// The conditions [`wait_ci`] and its helpers need beyond the forge: the wanted workflows, the budget and the poll
/// interval. `ci_wait` and `poll` are the shell's `QUEUE_CI_WAIT` (3600) and `QUEUE_POLL` (15).
#[derive(Clone)]
pub struct CiConfig {
    /// Set while the batch holds ONE ref: its red is final (no bisect follows) and the rejection must name every
    /// reason, so [`wait_ci`] cancels no run and answers red only when every gating run has ended.
    pub wait_all: bool,
    pub workflows: Vec<String>,
    /// `QUEUE_RUNNER_LABELS`: the labels the fleet's runners serve. Empty: not known, and no job is given up for its
    /// labels.
    pub runner_labels: Vec<String>,
    pub poll: Duration,
    /// No wait goes on past this time, in seconds since the epoch.
    pub deadline: Option<i64>,
    /// The credential a hand-built [`rerun_job`] step carries; `None` sends no header.
    pub token: Option<cidf::Token>,
    /// Reads a fresh snapshot of the batch being waited on from the forge
    /// (its record and head as they stand now), for the cancel after a
    /// gating job failed, together with the record commit and sha this
    /// run published for it. `None` (the default) cancels nothing:
    /// ownership is never guessed, and no snapshot is built by hand.
    pub snapshot: Option<SnapshotRead>,
    /// `QUEUE_DESK_URL`: who says whether a failed job was lost with its machine. `None`: a failed job is red.
    pub desk: Option<Desk>,
    /// Set for a run which does not wait (`QUEUE_DETACH`): after a lost job was run again the wait ends without a
    /// verdict and sets this, so that the run leaves the batch and the runner to the job.
    pub left_for_repeat: Option<Arc<AtomicBool>>,
}

impl std::fmt::Debug for CiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CiConfig")
            .field("wait_all", &self.wait_all)
            .field("workflows", &self.workflows)
            .field("runner_labels", &self.runner_labels)
            .field("desk", &self.desk.as_ref().map(|d| &d.url))
            .field("poll", &self.poll)
            .field("token", &self.token)
            .field("snapshot", &self.snapshot.is_some())
            .finish()
    }
}

impl CiConfig {
    /// The shell defaults for `workflows` given as a setting: `ci.yml`, a wait of 3600 s, a poll of 15 s.
    pub fn new(workflows: &[String]) -> Self {
        Self {
            workflows: workflows.to_vec(),
            token: None,
            snapshot: None,
            desk: None,
            left_for_repeat: None,
            wait_all: false,
            deadline: None,
            runner_labels: Vec::new(),
            poll: Duration::from_secs(15),
        }
    }
}

/// A job that failed without running one step: `<workflow> <run id> <job id> <job name>`, as the shell prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultJob {
    pub workflow: String,
    pub run_id: u64,
    pub job_id: u64,
    pub job_name: String,
}

impl FaultJob {
    /// The shell's one-line form, words separated by single spaces.
    pub fn line(&self) -> String {
        format!(
            "{} {} {} {}",
            self.workflow, self.run_id, self.job_id, self.job_name
        )
    }

    /// The name [`red_jobs`] and the runner-fault notices use: `<workflow without .yml>:<job>`.
    pub fn red_name(&self) -> String {
        format!("{}:{}", workflow_stem(&self.workflow), self.job_name)
    }
}

/// The workflow name without a trailing `.yml`, as `red_jobs` renders it (`${wf%.yml}`).
fn workflow_stem(workflow: &str) -> &str {
    workflow.strip_suffix(".yml").unwrap_or(workflow)
}

/// Whether `status` is one of the finished states the shell names: success, failure, error, cancelled, skipped.
pub fn is_finished(status: &RunStatus) -> bool {
    matches!(
        status.as_str(),
        "success" | "failure" | "error" | "cancelled" | "skipped"
    )
}

/// Whether `status` is failure, error or cancelled: the words the shell's `verdict` calls failure.
fn is_red_status(status: &RunStatus) -> bool {
    matches!(status.as_str(), "failure" | "error" | "cancelled")
}

/// Whether `status` is "not finished" in the shell's sense: anything but success, failure, error and cancelled
/// (so skipped, blocked, waiting, running and every other word count as still going).
fn is_unfinished(status: &RunStatus) -> bool {
    !matches!(
        status.as_str(),
        "success" | "failure" | "error" | "cancelled"
    )
}

/// Whether a job counts as alive: running or waiting (blocked is exactly where a dead job's dependants stick).
fn is_alive(status: &RunStatus) -> bool {
    matches!(status.as_str(), "running" | "waiting")
}

/// Whether a failed job is a verdict: failure or error, and not the aggregating `ci-verdict` job.
fn is_verdict_job(job: &Job) -> bool {
    matches!(job.status.as_str(), "failure" | "error") && job.name != "ci-verdict"
}

/// The runs of `batch_ref` among `runs`: a run belongs when its `git_ref` (`prettyref`, else `head_branch`, as
/// [`cidf`] reads it into `Run::git_ref`) equals `batch_ref` and its workflow matches `workflows`. An empty
/// `batch_ref` names no ref, so every ref counts (the shell's `select($ref == "" or ...)`), and an empty
/// `workflows` list lets every workflow count.
pub fn runs_of<'a>(runs: &'a [Run], batch_ref: &str, workflows: &[String]) -> Vec<&'a Run> {
    runs.iter()
        .filter(|r| batch_ref.is_empty() || r.git_ref == batch_ref)
        .filter(|r| workflows.is_empty() || workflows.contains(&r.workflow))
        .collect()
}

/// The verdict of `runs` for `workflows`, by the exact `jq` rules of the shell: per wanted workflow its runs'
/// `status` words; any failure/error/cancelled anywhere makes `Failure`; else a wanted workflow with no run makes
/// `None` when there are no runs at all and `Running` otherwise; else all success is `Success`, else `Running`.
/// With nothing wanted the shell's `all` over an empty list is true, so the verdict is `Success`.
pub fn verdict(runs: &[Run], workflows: &[String]) -> CiVerdict {
    let per: Vec<Vec<&RunStatus>> = workflows
        .iter()
        .map(|w| {
            runs.iter()
                .filter(|r| r.workflow == *w)
                .map(|r| &r.status)
                .collect()
        })
        .collect();
    if per.iter().any(|s| s.iter().any(|st| is_red_status(st))) {
        return CiVerdict::Failure;
    }
    if per.iter().any(|s| s.is_empty()) {
        return if runs.is_empty() {
            CiVerdict::None
        } else {
            CiVerdict::Running
        };
    }
    if per
        .iter()
        .all(|s| s.iter().all(|st| st.as_str() == "success"))
    {
        CiVerdict::Success
    } else {
        CiVerdict::Running
    }
}

fn transient_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"RPC failed; curl (18|56)|early EOF|unexpected disconnect while reading sideband|Recv failure: Connection reset by peer|the commit could not be fetched",
        )
        .expect("the transient pattern is a literal")
    })
}

/// Whether a line in which a fetching program itself (curl, git, `ccid`) says that the other side failed is the last word
/// on it: no later line shows that the fetch came through after all, or that a check ran. The same words in another line
/// are a test's.
fn fetch_failed(log: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?m)^(\d{4}-\d{2}-\d{2}T[0-9:.]+Z )?(curl: |fatal: unable to access |error: RPC failed; HTTP 5|ccid: cannot fetch ).*(The requested URL returned error: 5\d\d|Could not resolve host|Failed to connect to \S+ port \d+|Connection timed out after \d+|Empty reply from server).*$",
        )
        .expect("the fetch pattern is a literal")
    });
    // What does not answer on the job's own machine is a server of the tests.
    let own = |line: &str| {
        ["127.0.0.1", "localhost", "[::1]"]
            .iter()
            .any(|h| line.contains(h))
    };
    let last = re.find_iter(log).filter(|l| !own(l.as_str())).last();
    last.is_some_and(|line| !went_on_regex().is_match(&log[line.end()..]))
}

/// The lines git writes for a fetch or a checkout which came through, and those `ccid` and `cargo` write for a check.
fn went_on_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?m)^(\d{4}-\d{2}-\d{2}T[0-9:.]+Z )?(HEAD is now at |[ *+].* -> (FETCH_HEAD|origin/\S+)\r?$|ccid: check |running \d+ tests?\r?$|test result: | +(Compiling|Checking|Finished|Running) )",
        )
        .expect("the pattern of what went on is a literal")
    })
}

/// The line `ccid` itself says for a red check, after the forge's timestamp.
fn red_check_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?m)^(\d{4}-\d{2}-\d{2}T[0-9:.]+Z )?(ccid: check [^ \n]+ failed: |ccid job-run: the job's command passed; the [a-z-]+ check failed )",
        )
        .expect("the red check pattern is a literal")
    })
}

/// Whether one job log shows a dropped forge connection, or a fetch which failed on the other side (a `5xx`, no
/// connection, no name; a `4xx` may be the change's own fault), and no red check. A check `ccid` names as red is a verdict, whatever else the log says: a red `fmt` is followed
/// by `clippy`, where a connection may still drop. The line does not say why the check was red, so a connection
/// that drops inside a check is a verdict too. An unreadable log is handled by [`red_transient`] itself, not here.
pub fn transient_log(log: &str) -> bool {
    (transient_regex().is_match(log) || fetch_failed(log)) && !red_check_regex().is_match(log)
}

/// Whether the srv gate got no answer: it says so itself (`not answered, try again`), its dry run gave none, or `ccid`
/// ended the job as stuck while it waited for it. The check is then named as red, but nothing was judged, and an answer
/// which did not come is never a refusal (2026-12-27: a good commit was refused for a dry run ended on a loaded host).
pub fn unanswered_log(log: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?m)^(\d{4}-\d{2}-\d{2}T[0-9:.]+Z )?(::error::)?srv[- ]gate:.*(not answered, try again|gave no dry run of the switch)",
        )
        .expect("the unanswered pattern is a literal")
    });
    let stuck = log.contains("Check ended as stuck") && log.contains("srv-gate: [");
    re.is_match(log) || stuck
}

/// `ccid`'s words for a command its time limit ended: a check's, or the fetch before the checks.
fn time_limit_line(line: &str) -> bool {
    line.contains("time limit") && line.contains("did not end")
}

/// `ccid`'s words for a command it did not start: the run was interrupted or its time was up, it does not say which.
fn unstarted_line(line: &str) -> bool {
    line.contains("Check interrupted or total deadline exceeded")
}

/// Whether a failed job's log says that something of the commit was judged: a check named as red, or the end line of
/// a command with its exit code. A log which breaks off (a runner which went away) says neither. Each red
/// check line is judged on its own: one which was never started (interrupted, or its time was up before it
/// began) says nothing, whatever another check, or its own command's end line, says.
pub fn judged_log(log: &str) -> bool {
    static END: OnceLock<Regex> = OnceLock::new();
    let end = END.get_or_init(|| {
        Regex::new(r"exitcode '\d+': failure|(?m)^(\d{4}-\d{2}-\d{2}T[0-9:.]+Z )?ccid[^\n]*: exit status: \d+")
            .expect("the end line pattern is a literal")
    });
    let red: Vec<&str> = log
        .lines()
        .filter(|l| red_check_regex().is_match(l))
        .collect();
    if !red.is_empty() {
        return red
            .iter()
            .any(|l| !unstarted_line(l) && !time_limit_line(l));
    }
    end.is_match(log)
}

/// Whether one job log shows a command its time limit ended and no check which failed otherwise: no verdict
/// about what was checked. A check which never started beside the timed-out one is judged on its own: its
/// words (interrupted, or the total deadline) end the job without judging the commit either, so the log is
/// still no verdict; a check which failed for a reason of its own is a verdict.
pub fn time_limit_log(log: &str) -> bool {
    log.lines().any(time_limit_line)
        && log
            .lines()
            .filter(|l| red_check_regex().is_match(l))
            .all(|l| time_limit_line(l) || unstarted_line(l))
}

/// Whether one job log shows a command stopped from outside and no check which failed otherwise: the run was
/// interrupted, or the command was killed with signal 9. Each red check line is judged on its own: one
/// stopped from outside, one which never started, or one ended by its time limit says nothing about the
/// commit; a check which failed for a reason of its own is a verdict.
pub fn stopped_log(log: &str) -> bool {
    let stopped = |line: &str| {
        line.contains("process group/job was terminated (interrupted")
            || (red_check_regex().is_match(line) && line.contains("failed: signal: 9"))
    };
    log.lines().any(stopped)
        && log
            .lines()
            .filter(|l| red_check_regex().is_match(l))
            .all(|l| stopped(l) || time_limit_line(l) || unstarted_line(l))
}

/// A red which judged nothing about what was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unjudged {
    /// Every failed job ran into its time limit; the longest of them ran `minutes`, when its log tells.
    TimeLimit { minutes: Option<u64> },
    /// Stopped from outside: a cancelled run, an interrupted or killed command.
    Stopped,
}

/// The seconds of the day a log line's time stamp names.
fn second_of_day(line: &str) -> Option<u64> {
    let time = line.split_once('T')?.1.get(..8)?;
    let mut parts = time.split(':').map(|p| p.parse::<u64>().ok());
    Some(parts.next()?? * 3600 + parts.next()?? * 60 + parts.next()??)
}

/// The minutes between the first and the last stamped line of a job log (less than a day).
fn log_minutes(log: &str) -> Option<u64> {
    let first = log.lines().find_map(second_of_day)?;
    let last = log.lines().rev().find_map(second_of_day)?;
    Some((last + 86400 - first) % 86400 / 60)
}

/// Whether the red of the gating runs on `sha` judged nothing: every failed job other than `ci-verdict` has a
/// readable log for which [`time_limit_log`] or [`stopped_log`] holds, or no job failed and a run was cancelled.
/// Anything else, and a listing or a log which cannot be read, is `None`: the other readings of a red decide.
pub fn unjudged_red_api(
    api: &dyn Api,
    repo: &RepoId,
    sha: &str,
    batch_ref: &str,
    workflows: &[String],
) -> Option<Unjudged> {
    let runs = runs_on(api, repo, sha)?;
    let (mut limited, mut stopped, mut cancelled, mut failed) = (0usize, false, false, false);
    let mut minutes = None;
    for run in runs_of(&runs, batch_ref, workflows) {
        if matches!(run.status.as_str(), "success" | "skipped") {
            continue;
        }
        cancelled |= run.status.as_str() == "cancelled";
        failed |= matches!(run.status.as_str(), "failure" | "error");
        let jobs = api.run_jobs(repo, run.id).ok().flatten()?;
        for job in jobs.iter().filter(|j| is_verdict_job(j)) {
            let log = || api.job_log(repo, job.id).ok().flatten();
            let bytes = log().or_else(log)?;
            let text = String::from_utf8_lossy(&bytes);
            if time_limit_log(&text) {
                limited += 1;
                minutes = minutes.max(log_minutes(&text));
            } else if stopped_log(&text) {
                stopped = true;
            } else {
                return None;
            }
        }
    }
    if stopped || (limited == 0 && cancelled && !failed) {
        Some(Unjudged::Stopped)
    } else if limited > 0 {
        Some(Unjudged::TimeLimit { minutes })
    } else {
        None
    }
}

/// Whether a job log is the whole story of a job that never ran a step: after stripping each line's leading
/// timestamp, the non-empty lines are exactly (1) `Runner ... received task ... of job ..., triggered by event: ...`,
/// (2) `workflow prepared`, (3...) one or more `context canceled`, with at least three lines in all. A trailing
/// carriage return is dropped per line, as the shell's `${line%$'\r'}`.
pub fn did_not_run_log(log: &str) -> bool {
    let mut n = 0usize;
    for raw in log.lines() {
        let mut line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = strip_timestamp(line) {
            line = rest;
        }
        if line.is_empty() {
            continue;
        }
        n += 1;
        let ok = match n {
            1 => {
                line.starts_with("Runner ")
                    && line.contains(" received task ")
                    && line.contains(" of job ")
                    && line.contains(", triggered by event: ")
            }
            2 => line == "workflow prepared",
            _ => line == "context canceled",
        };
        if !ok {
            return false;
        }
    }
    n >= 3
}

/// The text after a leading `YYYY-MM-DDTHH:MM:SS(.fraction)?Z ` timestamp, as the shell's regex strips it.
fn strip_timestamp(line: &str) -> Option<&str> {
    let b = line.as_bytes();
    // 10 date chars, 'T', 8 time chars, optional ".fraction", then 'Z', then one space.
    if b.len() < 21 {
        return None;
    }
    let digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    let dashes = b.get(4) == Some(&b'-') && b.get(7) == Some(&b'-');
    let tee = b.get(10) == Some(&b'T');
    let colons = b.get(13) == Some(&b':') && b.get(16) == Some(&b':');
    let date_ok = (0..4).all(digit) && (5..7).all(digit) && (8..10).all(digit);
    let time_ok = (11..13).all(digit) && (14..16).all(digit) && (17..19).all(digit);
    if !(dashes && tee && colons && date_ok && time_ok) {
        return None;
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return None;
        }
    }
    if b.get(i) != Some(&b'Z') || b.get(i + 1) != Some(&b' ') {
        return None;
    }
    Some(&line[i + 2..])
}

/// Whether a run on `sha` may still be judged by its jobs: its workflow is wanted and it is not finished by the
/// shell's words (not success, failure, error or cancelled). Used by [`stalled_red`] and [`failed_job`].
fn judged_runs<'a>(runs: &'a [Run], batch_ref: &str, workflows: &[String]) -> Vec<&'a Run> {
    runs_of(runs, batch_ref, workflows)
        .into_iter()
        .filter(|r| is_unfinished(&r.status) && r.status.as_str() != "skipped")
        .collect()
}

/// Whether any still-going gating run on this commit is stalled: it has a failed job (failure, error or cancelled)
/// and no job that runs or waits. A run whose jobs cannot be read is not stalled.
pub fn stalled_red(
    runs: &[Run],
    jobs_of: &dyn Fn(u64) -> Option<Vec<Job>>,
    batch_ref: &str,
    workflows: &[String],
) -> bool {
    judged_runs(runs, batch_ref, workflows)
        .iter()
        .any(|run| match jobs_of(run.id) {
            Some(jobs) => {
                let failed = jobs.iter().any(|j| is_red_status(&j.status));
                let alive = jobs.iter().any(|j| is_alive(&j.status));
                failed && !alive
            }
            None => false,
        })
}

/// The first label a waiting job asks for which no runner serves; `None` where it does not wait, or `served` or the
/// job's own labels are not known.
fn unserved_label<'a>(job: &'a Job, served: &[String]) -> Option<&'a String> {
    if job.status.as_str() != "waiting" || served.is_empty() {
        return None;
    }
    job.runs_on.iter().find(|label| !served.contains(label))
}

/// Whether the queue may end none of these checks, whatever their age: an unfinished gating run has a running job, a
/// waiting job some runner can take, or jobs which cannot be read or are not listed yet. What is not known is not
/// ended.
pub fn still_going(
    runs: &[Run],
    jobs_of: &dyn Fn(u64) -> Option<Vec<Job>>,
    batch_ref: &str,
    workflows: &[String],
    served: &[String],
) -> bool {
    judged_runs(runs, batch_ref, workflows)
        .iter()
        .any(|run| match jobs_of(run.id) {
            Some(jobs) if jobs.is_empty() => true,
            Some(jobs) => jobs
                .iter()
                .any(|j| is_alive(&j.status) && unserved_label(j, served).is_none()),
            None => true,
        })
}

/// Why nobody can take a waiting job of these checks, in the words the entry is sent back with; `None` where every
/// waiting job can be taken, as far as is known.
pub fn unserved(
    runs: &[Run],
    jobs_of: &dyn Fn(u64) -> Option<Vec<Job>>,
    batch_ref: &str,
    workflows: &[String],
    served: &[String],
) -> Option<String> {
    judged_runs(runs, batch_ref, workflows)
        .iter()
        .filter_map(|run| jobs_of(run.id))
        .flatten()
        .find_map(|job| {
            unserved_label(&job, served).map(|label| {
                format!(
                    "job {}: label {label} is not in QUEUE_RUNNER_LABELS of queue.yml ({}): a typing error in ci.yml, or a new label the list does not know yet",
                    job.name,
                    served.join(" ")
                )
            })
        })
}

/// Whether a still-going gating run has a failed job that RAN: a failure or error job other than `ci-verdict`
/// whose log is not a did-not-run log. An unreadable log counts as RAN.
pub fn failed_job(
    runs: &[Run],
    jobs_of: &dyn Fn(u64) -> Option<Vec<Job>>,
    log_of: &dyn Fn(u64) -> Option<String>,
    batch_ref: &str,
    workflows: &[String],
) -> bool {
    judged_runs(runs, batch_ref, workflows)
        .iter()
        .any(|run| match jobs_of(run.id) {
            Some(jobs) => {
                jobs.iter()
                    .filter(|j| is_verdict_job(j))
                    .any(|job| match log_of(job.id) {
                        Some(log) => !did_not_run_log(&log),
                        None => true,
                    })
            }
            None => false,
        })
}

/// The jobs that failed without running, of the finished runs on this commit: failure, error, cancelled or blocked
/// runs only (a run still going is not looked at; blocked counts as finished). Returns `None` — the shell's
/// exit 1 — when there is no such job, or when any finished run is red for another reason: a failed job that ran
/// or whose log cannot be read, or a finished run with no failed job besides `ci-verdict` (cancelled by hand).
pub fn fault_jobs(
    runs: &[Run],
    jobs_of: &dyn Fn(u64) -> Option<Vec<Job>>,
    log_of: &dyn Fn(u64) -> Option<String>,
    batch_ref: &str,
    workflows: &[String],
) -> Option<Vec<FaultJob>> {
    let finished: Vec<&Run> = runs_of(runs, batch_ref, workflows)
        .into_iter()
        .filter(|r| {
            matches!(
                r.status.as_str(),
                "failure" | "error" | "cancelled" | "blocked"
            )
        })
        .collect();
    if finished.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for run in &finished {
        let jobs = jobs_of(run.id)?;
        let mut per_run = 0usize;
        for job in jobs.iter().filter(|j| is_verdict_job(j)) {
            let log = log_of(job.id)?;
            if !did_not_run_log(&log) {
                return None;
            }
            out.push(FaultJob {
                workflow: run.workflow.clone(),
                run_id: run.id,
                job_id: job.id,
                job_name: job.name.clone(),
            });
            per_run += 1;
        }
        if per_run == 0 {
            return None;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// The red jobs of the gating runs on this commit, `<workflow>:<job>` space separated: failed or error jobs, or —
/// when a run has none — its cancelled jobs. Runs that are success or skipped are not looked at.
pub fn red_jobs(
    runs: &[Run],
    jobs_of: &dyn Fn(u64) -> Option<Vec<Job>>,
    batch_ref: &str,
    workflows: &[String],
) -> String {
    let mut out: Vec<String> = Vec::new();
    for run in runs_of(runs, batch_ref, workflows) {
        if matches!(run.status.as_str(), "success" | "skipped") {
            continue;
        }
        let Some(jobs) = jobs_of(run.id) else {
            continue;
        };
        let failed: Vec<&Job> = jobs
            .iter()
            .filter(|j| matches!(j.status.as_str(), "failure" | "error"))
            .collect();
        let named: Vec<&Job> = if failed.is_empty() {
            jobs.iter()
                .filter(|j| j.status.as_str() == "cancelled")
                .collect()
        } else {
            failed
        };
        for job in named {
            out.push(format!("{}:{}", workflow_stem(&run.workflow), job.name));
        }
    }
    out.join(" ")
}

/// Whether every workflow of `workflows` has a run among `runs` and none of them can still change: it ended, or
/// it is stuck (a failed or cancelled job, and no job runs or waits). Jobs that cannot be read are not ended.
pub fn all_ended(
    runs: &[Run],
    jobs_of: &dyn Fn(u64) -> Option<Vec<Job>>,
    workflows: &[String],
) -> bool {
    workflows
        .iter()
        .all(|w| runs.iter().any(|r| r.workflow == *w))
        && runs
            .iter()
            .filter(|r| workflows.contains(&r.workflow) && !is_finished(&r.status))
            .all(|r| {
                jobs_of(r.id).is_some_and(|jobs| {
                    jobs.iter().any(|j| is_red_status(&j.status))
                        && !jobs.iter().any(|j| is_alive(&j.status))
                })
            })
}

/// The units the switch gate refused, read from the logs of the failed jobs: the lines `  <CLASS>  <unit>: <why>`
/// under `<gate>: REFUSED: this switch ...`, each unit once, in the order found. A log that cannot be read gives
/// none and loses no unit found in another.
pub fn refused_units(
    runs: &[Run],
    jobs_of: &dyn Fn(u64) -> Option<Vec<Job>>,
    log_of: &dyn Fn(u64) -> Option<String>,
    batch_ref: &str,
    workflows: &[String],
) -> Vec<String> {
    let mut units: Vec<String> = Vec::new();
    for run in runs_of(runs, batch_ref, workflows) {
        if matches!(run.status.as_str(), "success" | "skipped") {
            continue;
        }
        let Some(jobs) = jobs_of(run.id) else {
            continue;
        };
        for job in jobs.iter().filter(|j| is_verdict_job(j)) {
            let Some(log) = log_of(job.id) else {
                continue;
            };
            for unit in units_of_log(&log) {
                if !units.contains(&unit) {
                    units.push(unit);
                }
            }
        }
    }
    units
}

fn units_of_log(log: &str) -> Vec<String> {
    static UNIT: OnceLock<Regex> = OnceLock::new();
    let unit = UNIT.get_or_init(|| {
        Regex::new(r"^  [A-Z][A-Z-]* +([^ ]+): ").expect("the unit pattern is a literal")
    });
    let mut units = Vec::new();
    let mut refused = false;
    for line in log.lines() {
        let line = strip_timestamp(line).unwrap_or(line);
        if line.contains(": REFUSED: this switch ") {
            refused = true;
            continue;
        }
        refused = refused && line.starts_with("  ");
        if let Some(found) = unit.captures(line).filter(|_| refused) {
            units.push(found[1].to_owned());
        }
    }
    units
}

/// Why the batch is red, what a commit must change first: the refused units, then every failed job; 400
/// characters at most.
pub fn reasons(
    runs: &[Run],
    jobs_of: &dyn Fn(u64) -> Option<Vec<Job>>,
    log_of: &dyn Fn(u64) -> Option<String>,
    batch_ref: &str,
    workflows: &[String],
) -> String {
    let units = refused_units(runs, jobs_of, log_of, batch_ref, workflows);
    let jobs = red_jobs(runs, jobs_of, batch_ref, workflows);
    let jobs = if jobs.is_empty() {
        "no job named"
    } else {
        &jobs
    };
    let out = if units.is_empty() {
        jobs.to_owned()
    } else {
        format!("switch gate refuses {}; red jobs: {jobs}", units.join(" "))
    };
    out.chars().take(400).collect()
}

/// What the logs of a red batch's failed jobs say about the red.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedLogs {
    /// Every failed job died on a dropped forge connection, or got no answer ([`unanswered_log`]): nothing of the
    /// commit was judged.
    Dropped,
    /// A failed job's log could not be read, twice, and no other log shows a failure of its own: nothing read
    /// says that the commit was judged.
    Unreadable,
    /// A verdict: a log shows a failure that is no dropped connection.
    Judged,
}

/// Reads the log of every failed job of the gating runs on this commit: each failure or error job other than
/// `ci-verdict`. [`RedLogs::Dropped`] needs at least one such job and a log matching [`transient_log`] for each.
/// A log that cannot be read is read once more. Runs that are success or skipped are not looked at. Runs
/// which vanish behind a successful empty listing, and jobs which vanish so, are unreadable: missing
/// evidence is never a verdict.
pub fn red_transient(
    runs: &[Run],
    jobs_of: &dyn Fn(u64) -> Option<Vec<Job>>,
    log_of: &dyn Fn(u64) -> Option<String>,
    batch_ref: &str,
    workflows: &[String],
) -> RedLogs {
    let checked = runs_of(runs, batch_ref, workflows);
    if checked.is_empty() {
        return RedLogs::Unreadable;
    }
    let mut n = 0usize;
    let mut unreadable = false;
    for run in checked {
        if matches!(run.status.as_str(), "success" | "skipped") {
            continue;
        }
        // A run whose jobs cannot be read — or which comes back empty behind a successful
        // answer — says nothing: missing evidence is unreadable, never a verdict.
        let Some(jobs) = jobs_of(run.id) else {
            unreadable = true;
            continue;
        };
        if jobs.is_empty() {
            unreadable = true;
            continue;
        }
        let mut per_run = 0usize;
        for job in jobs.iter().filter(|j| is_verdict_job(j)) {
            per_run += 1;
            n += 1;
            match log_of(job.id).or_else(|| log_of(job.id)) {
                None => unreadable = true,
                Some(log) if transient_log(&log) || unanswered_log(&log) => {}
                Some(log) if judged_log(&log) => return RedLogs::Judged,
                Some(_) => unreadable = true,
            }
        }
        if per_run == 0 {
            unreadable = true;
        }
    }
    if unreadable {
        RedLogs::Unreadable
    } else if n > 0 {
        RedLogs::Dropped
    } else {
        RedLogs::Unreadable
    }
}

/// Whether a queued ref's own commit is already known red: among the runs on that commit, per gating workflow the
/// NEWEST run (greatest id) outside the queue's batches (`queue-batch/*` excluded) failed or errored. A cancelled
/// newest run is no verdict. `sha` is the ref's exact tip.
pub fn own_red(runs: &[Run], workflows: &[String]) -> bool {
    newest_red(runs, workflows, |run| !of_a_batch(run))
}

/// [`own_red`] for the runs of the queue's batches and of main: whether the last one of a gating workflow on that commit
/// failed. A later green one on main, also one somebody started by hand, takes back what a batch found. One which was
/// cancelled, or of a batch and never ended, gave no answer: the queue stops what still goes, its clean-up too, and the
/// forge then calls also a run `cancelled` which had a failed job. That is never taken for a green.
pub fn batch_red(runs: &[Run], workflows: &[String]) -> bool {
    let unanswered = |r: &Run| of_a_batch(r) && !is_finished(&r.status);
    newest(runs, workflows, of_a_batch_or_main)
        .values()
        .any(|r| is_red_status(&r.status) || unanswered(r))
}

/// Whether a run of a gating workflow on main itself failed. A cancelled one says nothing.
pub fn main_failed(runs: &[Run], workflows: &[String]) -> bool {
    runs_of(runs, "main", workflows)
        .iter()
        .any(|r| matches!(r.status.as_str(), "failure" | "error"))
}

/// Whether the queue's checks of `sha` say something else than a green, later than those of a commit with the runs
/// `green`: a workflow whose newest run is no success, and newer than its run there. The forge calls a run with a failed
/// job `cancelled` once another job of it was stopped, so only a success says that nothing was red. The number of a run
/// is its age, also of one which was started again. `None`: the forge does not say.
pub fn not_green_since(
    api: &dyn Api,
    repo: &RepoId,
    sha: &str,
    green: &[Run],
    workflows: &[String],
) -> Option<bool> {
    let runs = runs_on(api, repo, sha)?;
    let before = newest(green, workflows, of_a_batch_or_main);
    let later = |r: &Run| before.get(&r.workflow).is_none_or(|b| r.id > b.id);
    let newer = newest(&runs, workflows, |r| of_a_batch_or_main(r) && later(r));
    Some(newer.values().any(|r| r.status != RunStatus::Success))
}

/// The other side of [`batch_red`]: the last such run of every gating workflow is a success.
pub fn batch_green(runs: &[Run], workflows: &[String]) -> bool {
    let newest = newest(runs, workflows, of_a_batch_or_main);
    let green = |w: &String| {
        newest
            .get(w)
            .is_some_and(|r| r.status == RunStatus::Success)
    };
    workflows.iter().all(green)
}

fn of_a_batch_or_main(run: &Run) -> bool {
    of_a_batch(run) || run.git_ref == "main"
}

fn of_a_batch(run: &Run) -> bool {
    run.git_ref.starts_with("queue-batch/")
}

fn newest_red(runs: &[Run], workflows: &[String], counts: impl Fn(&Run) -> bool) -> bool {
    newest(runs, workflows, counts)
        .values()
        .any(|r| matches!(r.status.as_str(), "failure" | "error"))
}

/// The newest run (greatest id) of each of the `workflows`, of those which `counts` takes.
fn newest<'a>(
    runs: &'a [Run],
    workflows: &[String],
    counts: impl Fn(&Run) -> bool,
) -> BTreeMap<String, &'a Run> {
    let mut newest: BTreeMap<String, &Run> = BTreeMap::new();
    for run in runs {
        if !workflows.contains(&run.workflow) || !counts(run) {
            continue;
        }
        let keep = match newest.get(&run.workflow) {
            Some(prev) => run.id > prev.id,
            None => true,
        };
        if keep {
            newest.insert(run.workflow.clone(), run);
        }
    }
    newest
}

/// Whether an active run is an orphan the queue may cancel: its workflow is not `queue.yml`, its event is not a
/// pull request, its payload ref is not a tag, its ref is not empty, `main` or one of the queue's own refs, and
/// its commit is a full 40-hex sha. The caller then compares the sha with the ref's tip.
pub fn is_orphan(run: &Run) -> bool {
    if run.workflow == "queue.yml" {
        return false;
    }
    if crate::verdict::events(run).any(|name| name.starts_with("pull_request")) {
        return false;
    }
    if run
        .payload_ref()
        .is_some_and(|r| r.starts_with("refs/tags/"))
    {
        return false;
    }
    let git_ref = &run.git_ref;
    if git_ref.is_empty()
        || git_ref == "main"
        || git_ref.starts_with("queue/")
        || git_ref.starts_with("queue-batch/")
        || git_ref.starts_with("queue-rejected/")
    {
        return false;
    }
    is_full_sha(&run.commit)
}

/// Whether `sha` is 40 lowercase hex digits, as the shell's `^[0-9a-f]{40}$` reads it.
fn is_full_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The runs of the repository on `sha` which may say something about it ([`crate::verdict::counts`]), newest first as
/// the forge lists them.
pub fn runs_on(api: &dyn Api, repo: &RepoId, sha: &str) -> Option<Vec<Run>> {
    let mut runs = every_run_on(api, repo, sha)?;
    runs.retain(crate::verdict::counts);
    Some(runs)
}

/// Every run on `sha`, whatever started it.
fn every_run_on(api: &dyn Api, repo: &RepoId, sha: &str) -> Option<Vec<Run>> {
    let filter = RunFilter {
        commit: Some(sha.to_owned()),
        ..RunFilter::default()
    };
    api.all_runs(repo, &filter).ok()
}

/// How many runs the forge client asks for at once.
const RUNS_PER_PAGE: usize = 50;

/// The unfinished runs on `batch_ref`, whatever commit they are on: the one question a clean-up asks. `RunFilter` has
/// no branch field and a repository has far more finished runs than `all_runs` reads, so each unfinished state is
/// asked for by itself, in the order a run moves through them: one that moves on between two questions is seen by
/// the later one. These four are all the unfinished states the forge has. Every run on `sha`, the recorded commit, is
/// asked for last and whatever its state. `None`, and the batch then stays, when a listing cannot be read, when an
/// unfinished run names no branch (it may be this one's), or when a state fills a page: a run that ends between two
/// pages moves the next one onto the page already read, unseen.
pub fn runs_on_branch(
    api: &dyn Api,
    repo: &RepoId,
    batch_ref: &str,
    sha: &str,
) -> Option<Vec<Run>> {
    let mut found = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    for status in [
        RunStatus::Other("unknown".to_owned()),
        RunStatus::Blocked,
        RunStatus::Waiting,
        RunStatus::Running,
    ] {
        let filter = RunFilter {
            status: Some(status),
            ..RunFilter::default()
        };
        let listed = api.all_runs(repo, &filter).ok()?;
        if listed.len() >= RUNS_PER_PAGE {
            return None;
        }
        found.extend(listed);
    }
    found.extend(every_run_on(api, repo, sha)?);
    let unfinished = found.into_iter().filter(|r| !is_finished(&r.status));
    let mut runs = Vec::new();
    for run in unfinished {
        if run.git_ref.is_empty() {
            return None;
        }
        if run.git_ref == batch_ref && seen.insert(run.id) {
            runs.push(run);
        }
    }
    Some(runs)
}

/// The runs of `batch_ref` on `sha`: [`runs_on`] narrowed by [`runs_of`]. `None` when the listing cannot be read.
pub fn runs_of_api(
    api: &dyn Api,
    repo: &RepoId,
    sha: &str,
    batch_ref: &str,
    workflows: &[String],
) -> Option<Vec<Run>> {
    runs_on(api, repo, sha).map(|runs| {
        runs_of(&runs, batch_ref, workflows)
            .into_iter()
            .cloned()
            .collect()
    })
}

/// The queue's own record of a batch, read out of the record commit
/// (`refs/queue-batches/<batch_ref>`): the commit that record ref stands
/// at (`commit`, the lease a delete of the record is made on), the merged
/// batch commit it names (`sha`), the batch branch it names, and the
/// entries the batch was built from. A record written before the branch
/// line existed has `branch` empty (`legacy`): it names no branch, so
/// it proves ownership only under the legacy rule in `run`. A missing
/// or unreadable record is no `BatchRecord` at all (`None` in a
/// snapshot), never an empty field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRecord {
    pub commit: String,
    pub sha: String,
    pub branch: String,
    pub entries: Vec<String>,
}

impl BatchRecord {
    /// Whether this record was written before it named its branch.
    pub fn legacy(&self) -> bool {
        self.branch.is_empty()
    }
}

/// The one snapshot of a batch on the forge: its own record
/// ([`BatchRecord`], written where the batch is built), the present
/// commit of its head ref, and the unfinished runs on the batch branch,
/// whatever commit they are on. One reading decides cancelling and deleting alike;
/// no part is asked twice over two readings, and a missing, unreadable
/// or moved part is no proof — each is `None` here and a refusal where
/// the snapshot is acted on.
#[derive(Debug, Clone)]
pub struct BatchSnapshot {
    pub batch_ref: String,
    record: Option<BatchRecord>,
    head: Option<String>,
    runs: Option<Vec<Run>>,
}

impl BatchSnapshot {
    /// The one assembly of a snapshot from its parts, kept private: the
    /// record is kept only when it names `batch_ref`, or names no
    /// branch at all (a record written before the branch line existed:
    /// it is the legacy record of its ref, kept whole for the legacy
    /// rule in `run` to judge, and for nothing that trusts a branch
    /// name). A record of another branch is no record of this batch,
    /// so no run is read for it and nothing cancelling or deleting can
    /// act on it. The unfinished runs on the batch branch are read here
    /// from `api`, narrowed to the branch: a run of another sha keeps
    /// the batch all the same. The one reader that reads record and head
    /// from the forge is in `run`.
    pub(crate) fn assembled(
        api: &dyn Api,
        repo: &RepoId,
        batch_ref: String,
        record: Option<BatchRecord>,
        head: Option<String>,
    ) -> Self {
        Self::assembled_guarded(api, repo, batch_ref, record, head, None)
    }

    /// [`Self::assembled`] under this run's own-batch guard: when
    /// `guard` is given and the record is not exactly the published
    /// `(commit, sha)`, the snapshot carries no record and no runs —
    /// the reader has already refused it before listing any run.
    pub(crate) fn assembled_guarded(
        api: &dyn Api,
        repo: &RepoId,
        batch_ref: String,
        record: Option<BatchRecord>,
        head: Option<String>,
        guard: Option<(&str, &str)>,
    ) -> Self {
        let record = record.filter(|r| r.branch == batch_ref || r.branch.is_empty());
        let refused = match guard {
            Some((commit, sha)) => !record
                .as_ref()
                .is_some_and(|r| r.commit == commit && r.sha == sha),
            None => false,
        };
        if refused {
            return Self {
                batch_ref,
                record: None,
                head,
                runs: None,
            };
        }
        let runs = record
            .as_ref()
            .and_then(|r| runs_on_branch(api, repo, &batch_ref, &r.sha));
        Self {
            batch_ref,
            record,
            head,
            runs,
        }
    }

    /// For the tests in `tests/ci.rs` only: assemble a snapshot from
    /// parts the test itself supplies, in place of the forge reading.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn read(
        api: &dyn Api,
        repo: &RepoId,
        batch_ref: String,
        record: Option<BatchRecord>,
        head: Option<String>,
    ) -> Self {
        Self::assembled(api, repo, batch_ref, record, head)
    }

    /// The recorded commit the snapshot was taken over: the batch commit the
    /// queue built. `None` when the record is missing or unreadable.
    pub fn recorded(&self) -> Option<&str> {
        self.record.as_ref().map(|r| r.sha.as_str())
    }

    /// The record the snapshot was taken over, with the commit it stands
    /// at. `None` when the record is missing or unreadable.
    pub fn record(&self) -> Option<&BatchRecord> {
        self.record.as_ref()
    }

    /// The commit the batch head ref names now. `None`: not listed there.
    pub fn head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    /// The unfinished runs on the batch branch, whatever commit they
    /// are on. `None`: could not be read.
    pub fn runs(&self) -> Option<&[Run]> {
        self.runs.as_deref()
    }

    /// The one guard for this run's own batch: the record read is the
    /// one this run published — the same record commit and the same
    /// sha — else nothing is cancelled and nothing is deleted. The
    /// clean-up, the post-red cancel and the wait's cancel all ask
    /// this one question.
    pub fn published(&self, commit: &str, sha: &str) -> bool {
        self.record
            .as_ref()
            .is_some_and(|r| r.commit == commit && r.sha == sha)
    }

    /// Whether the record of this snapshot is a legacy one: it names
    /// no branch, so a caller that needs a branch in the record must
    /// not act on it (see [`BatchRecord::legacy`]).
    pub fn legacy(&self) -> bool {
        self.record.as_ref().is_some_and(|r| r.legacy())
    }
}

/// Whether `run` is verified as a run the queue dispatched for `batch_ref` on `sha`:
/// a dispatch event (`workflow_dispatch`, nothing an unrelated push starts), the full batch
/// ref in the payload (`refs/heads/<batch_ref>`; a tag of the same name or a short name is
/// not the batch branch), the short name the forge prints for that branch, and the commit.
fn verified_dispatched(run: &Run, sha: &str, batch_ref: &str) -> bool {
    crate::verdict::events(run).next().is_some()
        && crate::verdict::events(run).all(|name| name == "workflow_dispatch")
        && run.commit == sha
        && run.git_ref == batch_ref
        && run.payload_ref().as_deref() == Some(full_ref(batch_ref).as_str())
}

fn full_ref(batch_ref: &str) -> String {
    format!("refs/heads/{batch_ref}")
}

/// Cancel the still-going verified batch checks of one [`BatchSnapshot`]:
/// every run of its batch ref that still goes (not success, failure, error,
/// cancelled or skipped) and is verified as that batch's run, narrowed to
/// `workflows` (empty: every workflow but `queue.yml`; the queue's own
/// workflow is never cancelled, listed or not). Ownership comes from the
/// snapshot alone — the record ref and the head it names — so a cancelled
/// or refused cancellation and the deletion decided from the same snapshot
/// never disagree. A refused cancel is only said, as its [`cidn::Notice`].
pub fn cancel_snapshot_runs(
    api: &dyn Api,
    repo: &RepoId,
    snap: &BatchSnapshot,
    workflows: &[String],
) -> Vec<cidn::Notice> {
    let mut said = Vec::new();
    let (Some(sha), Some(runs)) = (snap.recorded(), snap.runs()) else {
        return said;
    };
    // A legacy record names no branch, so it verifies no run here;
    // `run` deletes its refs once it is a day old and nothing runs.
    if snap.legacy() {
        return said;
    }
    // A head that moved off the recorded commit is not ours to cancel
    // for; a head that is gone cancels verified runs of the record all
    // the same (the runs match the record, not the absent head).
    if snap.batch_ref.is_empty() || snap.head().is_some_and(|h| h != sha) {
        return said;
    }
    let sha = sha.to_owned();
    for run in runs_of(runs, &snap.batch_ref, workflows) {
        if is_finished(&run.status) {
            continue;
        }
        if run.workflow == "queue.yml" || !verified_dispatched(run, &sha, &snap.batch_ref) {
            continue;
        }
        match api.cancel_run(repo, run.id) {
            Ok(true) => said.push(cidn::Notice::CancelledRun {
                run_id: run.id,
                batch_ref: snap.batch_ref.clone(),
            }),
            _ => said.push(cidn::Notice::CancelRunFailed {
                run_id: run.id,
                batch_ref: snap.batch_ref.clone(),
            }),
        }
    }
    said
}

/// The one guarded cancel for this run's own batch: `snap` must still be
/// the batch this run published (`published_commit`/`published_sha`) and
/// for `expected` (when given); else nothing is cancelled and the
/// one-line notice is said through `say_line`. On success the cancel
/// notices go through `say`.
#[allow(clippy::too_many_arguments)]
pub fn cancel_published(
    api: &dyn Api,
    repo: &RepoId,
    snap: &BatchSnapshot,
    expected: Option<&str>,
    published_commit: &str,
    published_sha: &str,
    workflows: &[String],
    say: &mut dyn FnMut(cidn::Notice),
    say_line: &mut dyn FnMut(&str),
) {
    if expected.is_some_and(|b| snap.batch_ref != b)
        || !snap.published(published_commit, published_sha)
    {
        say_line(&not_published_line(expected.unwrap_or(&snap.batch_ref)));
        return;
    }
    for notice in cancel_snapshot_runs(api, repo, snap, workflows) {
        say(notice);
    }
}

/// Cancel orphan runs: the still-going runs (`running`, then `waiting`, page 1, limit 50 each) whose ref was
/// deleted or moved past the run's commit, by [`is_orphan`] and the tip `heads` names. `heads` maps a ref name
/// to its tip sha, as `ls-remote --heads` reads it; an unreadable listing cancels nothing (the caller passes
/// `None`). A refused cancel is only said.
pub fn cancel_orphans(
    api: &dyn Api,
    repo: &RepoId,
    heads: &dyn Fn() -> Option<BTreeMap<String, String>>,
) -> Vec<cidn::Notice> {
    let mut said = Vec::new();
    let mut candidates = Vec::new();
    for status in [RunStatus::Running, RunStatus::Waiting] {
        let filter = RunFilter {
            status: Some(status),
            ..RunFilter::default()
        };
        let page = api.runs(repo, &filter, PageRequest::first(50));
        let Ok(page) = page else {
            return said;
        };
        candidates.extend(page.items.into_iter().filter(is_orphan));
    }
    if candidates.is_empty() {
        return said;
    }
    // Only now: a branch pushed since then has its run in no listing above.
    let Some(heads) = heads() else {
        return said;
    };
    for run in candidates {
        let tip = heads.get(&run.git_ref).cloned();
        if tip.as_deref() == Some(run.commit.as_str()) {
            continue;
        }
        said.push(match api.cancel_run(repo, run.id) {
            Ok(true) => cidn::Notice::CancelledOrphan {
                run_id: run.id,
                branch: run.git_ref,
                tip,
            },
            _ => cidn::Notice::CancelOrphanFailed {
                run_id: run.id,
                branch: run.git_ref,
            },
        });
    }
    said
}

/// Poll the runs on `sha` until `cfg.deadline`, or until nothing of them runs or can be taken: green, red (a finished failure, a failed job that ran, or
/// a stall seen on two consecutive polls), or timeout. A failed job cancels the batch's remaining runs at once.
/// `say` receives the [`cidn::Notice`]s, in order. An unreadable listing reads as `none`, as the shell's `verdict`
/// falls back to `none` on a failed listing.
#[allow(clippy::too_many_arguments)]
pub fn wait_ci(
    api: &dyn Api,
    repo: &RepoId,
    sha: &str,
    batch_ref: &str,
    cfg: &CiConfig,
    clock: &dyn Clock,
    say: &mut dyn FnMut(cidn::Notice),
    say_line: &mut dyn FnMut(&str),
) -> WaitOutcome {
    let mut stalled = 0u32;
    // Both for `wait_all` only: a red was seen, and on how many polls in a row every run had ended.
    let mut red = false;
    let mut ended = 0u32;
    // The polls in a row on which nothing of the checks could go on, and whether an unreadable listing was said.
    let mut quiet = 0u32;
    let mut unread = false;
    let mut lost = LostJobs::default();
    // Every look at the forge is followed by a pause, whatever it answered.
    let pause = cfg.poll.max(Duration::from_secs(1));
    // time spent waiting for the forge is not time the checks had
    let in_time = || {
        cfg.deadline
            .is_none_or(|end| clock.epoch_secs() < end + crate::reach::waited())
    };
    while in_time() {
        let listed = runs_on(api, repo, sha);
        let readable = listed.is_some();
        let runs = listed.unwrap_or_default();
        if !readable && !unread {
            unread = true;
            say_line(&format!(
                "queue: the runs of {sha} cannot be read; nothing is ended"
            ));
        }
        let scoped: Vec<Run> = runs_of(&runs, batch_ref, &cfg.workflows)
            .into_iter()
            .cloned()
            .collect();
        let st = verdict(&scoped, &cfg.workflows);
        // Before anything is taken for red or cancelled: a job which a machine gave up is run again.
        if st != CiVerdict::Success {
            let held = lost.hold(api, repo, &scoped, cfg, clock, say_line);
            if let (Hold::Repeat, Some(left)) = (&held, &cfg.left_for_repeat) {
                left.store(true, Ordering::Relaxed);
                return WaitOutcome::Timeout;
            }
            if held != Hold::No {
                (stalled, red, ended, quiet) = (0, false, 0, 0);
                clock.sleep(pause);
                continue;
            }
        }
        match st {
            CiVerdict::Success => return WaitOutcome::Green,
            CiVerdict::Failure if !cfg.wait_all => return WaitOutcome::Red,
            CiVerdict::Failure => red = true,
            CiVerdict::None | CiVerdict::Running => {}
        }
        let jobs_of = |run_id: u64| api.run_jobs(repo, run_id).ok().flatten();
        let log_of = |job_id: u64| {
            api.job_log(repo, job_id)
                .ok()
                .flatten()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        };
        if cfg.wait_all {
            red = red || failed_job(&scoped, &jobs_of, &log_of, batch_ref, &cfg.workflows);
            if all_ended(&scoped, &jobs_of, &cfg.workflows) {
                ended += 1;
            } else {
                ended = 0;
            }
            // A run that ended without a verdict (`skipped`) is no red; a stuck run is one, also when its failed
            // job never ran ([`settle_faults`] then re-runs it).
            if ended >= 2 && (red || stalled_red(&scoped, &jobs_of, batch_ref, &cfg.workflows)) {
                return WaitOutcome::Red;
            }
            let held = !readable
                || still_going(
                    &scoped,
                    &jobs_of,
                    batch_ref,
                    &cfg.workflows,
                    &cfg.runner_labels,
                );
            if given_up(&mut quiet, held) {
                break;
            }
            clock.sleep(pause);
            continue;
        }
        if st == CiVerdict::Running
            && failed_job(&scoped, &jobs_of, &log_of, batch_ref, &cfg.workflows)
        {
            say(cidn::Notice::GatingJobFailed {
                sha: sha.to_owned(),
            });
            // Cancelling rides on a fresh snapshot read from the forge
            // (record and head as they stand now); with none supplied
            // nothing is cancelled, and no snapshot is built by hand here.
            if let Some((read, commit, published_sha)) = &cfg.snapshot {
                let snap = read();
                cancel_published(
                    api,
                    repo,
                    &snap,
                    Some(batch_ref),
                    commit,
                    published_sha,
                    &cfg.workflows,
                    say,
                    say_line,
                );
            }
            return WaitOutcome::Red;
        }
        if st == CiVerdict::Running && stalled_red(&scoped, &jobs_of, batch_ref, &cfg.workflows) {
            stalled += 1;
            if stalled >= 2 {
                say(cidn::Notice::CiStalled {
                    sha: sha.to_owned(),
                });
                return WaitOutcome::Red;
            }
        } else {
            stalled = 0;
        }
        let held = !readable
            || still_going(
                &scoped,
                &jobs_of,
                batch_ref,
                &cfg.workflows,
                &cfg.runner_labels,
            );
        if given_up(&mut quiet, held) {
            break;
        }
        clock.sleep(pause);
    }
    if red {
        WaitOutcome::Red
    } else {
        WaitOutcome::Timeout
    }
}

/// Why a batch with a failed job is not judged yet.
#[derive(Debug, PartialEq, Eq)]
enum Hold {
    No,
    /// The desk does not know a job yet.
    Ask,
    /// A lost job was run again, or will be when its run has ended.
    Repeat,
}

/// A run's lost jobs, each with the desk's word for why, and whether the run still works.
type LostInRun = (u64, Vec<(Job, String)>, bool);

/// A repeat the forge refuses is asked again on later polls, this often in all, before the job counts as red.
const REPEAT_TRIES: u32 = 3;

/// What one wait knows of the failed jobs it asked the desk about.
#[derive(Default)]
struct LostJobs {
    /// The attempts (job and handle) which were run again.
    repeated: BTreeSet<(u64, String)>,
    /// Since when the desk answers "unknown" for a job.
    unknown: BTreeMap<u64, i64>,
    /// How often the forge has refused to run a job again.
    refused: BTreeMap<u64, u32>,
    /// The lines said once.
    said: BTreeSet<String>,
}

impl LostJobs {
    /// Whether the batch is not to be judged yet: a lost job was just run again, or will be when its run has ended,
    /// or the desk does not know a job yet (and then says which). A failed job which the desk does not call lost makes the batch red as it
    /// is, so then nothing is repeated.
    fn hold(
        &mut self,
        api: &dyn Api,
        repo: &RepoId,
        runs: &[Run],
        cfg: &CiConfig,
        clock: &dyn Clock,
        say_line: &mut dyn FnMut(&str),
    ) -> Hold {
        let Some(desk) = &cfg.desk else {
            return Hold::No;
        };
        let (mut unknown, mut repeat) = (false, false);
        let mut lost: Vec<LostInRun> = Vec::new();
        for run in runs {
            if matches!(run.status.as_str(), "success" | "skipped") {
                continue;
            }
            let Some(jobs) = api.run_jobs(repo, run.id).ok().flatten() else {
                continue;
            };
            let failed: Vec<&Job> = jobs
                .iter()
                .filter(|job| is_red_status(&job.status) && job.name != "ci-verdict")
                .collect();
            if failed.is_empty() {
                continue;
            }
            let failure = failed.iter().any(|job| job.status.as_str() != "cancelled");
            if let Some(label) = desk.forbidding_label(&jobs) {
                self.say_once(
                    say_line,
                    format!(
                        "queue: run {} holds a job asking for {label}, which QUEUE_REPEAT_LABELS does not list: none of its jobs is repeated",
                        run.id
                    ),
                );
                if failure {
                    return Hold::No;
                }
                continue;
            }
            // `blocked` is a job still to come, and so is any status not known here
            let working = jobs.iter().any(|job| {
                !matches!(
                    job.status.as_str(),
                    "success" | "failure" | "cancelled" | "skipped"
                )
            });
            let mut of_run = Vec::new();
            for job in failed {
                if self.repeated.contains(&(job.id, job.handle.clone())) {
                    // the forge does not show the new attempt yet
                    repeat = true;
                    continue;
                }
                let decides = job.status.as_str() != "cancelled";
                match desk.ask(repo, job) {
                    Answer::Lost(why) => of_run.push((job.clone(), why)),
                    Answer::NotLost if decides => return Hold::No,
                    Answer::CouldNotAsk if decides => {
                        self.say_once(
                            say_line,
                            format!(
                                "queue: could not ask the desk about job {} of run {}: taken as red",
                                job.id, run.id
                            ),
                        );
                        return Hold::No;
                    }
                    Answer::Unknown if decides => {
                        let now = clock.epoch_secs();
                        if now - *self.unknown.entry(job.id).or_insert(now)
                            >= crate::desk::UNKNOWN_SECONDS
                        {
                            self.say_once(
                                say_line,
                                format!(
                                    "queue: the desk does not know job {} of run {}: taken as red",
                                    job.id, run.id
                                ),
                            );
                            return Hold::No;
                        }
                        unknown = true;
                    }
                    Answer::NotLost | Answer::CouldNotAsk | Answer::Unknown => {}
                }
            }
            if !of_run.is_empty() {
                lost.push((run.id, of_run, working));
            }
        }
        for (run_id, jobs, working) in lost {
            // the forge takes a repeat only for a run which has ended
            if working {
                repeat = true;
                continue;
            }
            // one repeat a run: it runs the jobs which need this one too, and the others are asked about again
            let (job, why) = &jobs[0];
            if rerun_job(api, &*desk.http, repo, job.id, cfg.token.as_ref()) {
                self.repeated.insert((job.id, job.handle.clone()));
                say_line(&format!(
                    "queue: job {} ({}) of run {run_id} was lost ({why}): run again",
                    job.id, job.name
                ));
                repeat = true;
            } else {
                let refused = self.refused.entry(job.id).or_insert(0);
                *refused += 1;
                if *refused < REPEAT_TRIES {
                    unknown = true;
                    continue;
                }
                self.say_once(
                    say_line,
                    format!(
                        "queue: job {} of run {run_id} was lost ({why}), but the forge refused to run it again: taken as red",
                        job.id
                    ),
                );
                return Hold::No;
            }
        }
        // a job the desk does not know yet is waited for by this run: its repeat is not started
        match (unknown, repeat) {
            (true, _) => Hold::Ask,
            (false, true) => Hold::Repeat,
            (false, false) => Hold::No,
        }
    }

    fn say_once(&mut self, say_line: &mut dyn FnMut(&str), line: String) {
        if self.said.insert(line.clone()) {
            say_line(&line);
        }
    }
}

/// Whether the wait ends without a verdict: on two polls in a row nothing of the checks was `held` ([`still_going`],
/// or a listing which cannot be read).
fn given_up(quiet: &mut u32, held: bool) -> bool {
    if held {
        *quiet = 0;
        return false;
    }
    *quiet += 1;
    *quiet >= 2
}

/// What [`settle_faults`] leaves behind: the refs stay queued (a runner fault), or the verdict to go on with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettleOutcome {
    /// A runner fault: re-run [`FAULT_RERUNS`] times and it happened again, or the forge refused the re-run.
    /// `last_red` names it without the word "red".
    RunnerFault { last_red: String },
    /// Nothing of the kind is left: `rc` is the last [`wait_ci`] answer (green, red or timeout).
    Verdict { rc: WaitOutcome },
}

impl SettleOutcome {
    /// The shell's `settle_faults` exit: 0 for a runner fault left queued, 1 for a verdict to go on with.
    pub fn settled(&self) -> bool {
        matches!(self, SettleOutcome::RunnerFault { .. })
    }
}

/// Re-run one job: `POST actions/jobs/<id>/rerun`, answered `true` when the forge accepted it (any 2xx), `false`
/// when there is no such job (404), an error when the forge refuses it otherwise. This is the write
/// `settle_faults` needs; it is sent as a [`cidf::Step`] over the forge `api` speaks to, exactly as `cidf`'s own
/// cancel step is built, so a client built by `connect` over any [`Http`] carries it through its transport.
pub fn rerun_job(
    api: &dyn Api,
    http: &dyn Http,
    repo: &RepoId,
    job_id: u64,
    token: Option<&cidf::Token>,
) -> bool {
    let forge = api.forge();
    if !matches!(forge.kind, cidf::Kind::Forgejo | cidf::Kind::Gitea) {
        return false;
    }
    let request = cidf::http::Request {
        method: cidf::http::Method::Post,
        url: format!(
            "{}/repos/{}/{}/actions/jobs/{job_id}/rerun",
            forge.api_base(),
            repo.owner,
            repo.name,
            job_id = job_id
        ),
        headers: match token {
            Some(token) => vec![(
                "authorization".to_owned(),
                format!("token {}", token.expose()),
            )],
            None => Vec::new(),
        },
        body: None,
    };
    let step = cidf::Step::send(request, |answer| {
        Ok(if (200..300).contains(&answer.status) {
            cidf::Step::done(true)
        } else if answer.status == 404 {
            cidf::Step::done(false)
        } else {
            cidf::Step::fail(cidf::Error::Status {
                status: answer.status,
                body: String::from_utf8_lossy(&answer.body).into_owned(),
            })
        })
    });
    cidf::drive(http, step).unwrap_or(false)
}

/// After `wait_ci` answered red: re-run the jobs that did not run and wait again, while the only red left is such
/// jobs, at most [`FAULT_RERUNS`] times. A job that ran and failed, or a finished red run with no such job, is a
/// verdict: nothing is re-run. A refused (or missing) re-run leaves the refs queued as a runner fault.
#[allow(clippy::too_many_arguments)]
pub fn settle_faults(
    api: &dyn Api,
    http: &dyn Http,
    repo: &RepoId,
    sha: &str,
    batch_ref: &str,
    cfg: &CiConfig,
    clock: &dyn Clock,
    say: &mut dyn FnMut(cidn::Notice),
    say_line: &mut dyn FnMut(&str),
) -> SettleOutcome {
    let mut rc = WaitOutcome::Red;
    let mut reruns = 0u32;
    loop {
        let runs = runs_on(api, repo, sha).unwrap_or_default();
        let scoped: Vec<Run> = runs_of(&runs, batch_ref, &cfg.workflows)
            .into_iter()
            .cloned()
            .collect();
        let jobs_of = |run_id: u64| api.run_jobs(repo, run_id).ok().flatten();
        let log_of = |job_id: u64| {
            api.job_log(repo, job_id)
                .ok()
                .flatten()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        };
        let Some(faults) = fault_jobs(&scoped, &jobs_of, &log_of, batch_ref, &cfg.workflows) else {
            return SettleOutcome::Verdict { rc };
        };
        let names: Vec<String> = faults.iter().map(FaultJob::red_name).collect();
        if reruns >= FAULT_RERUNS {
            let last_red = format!(
                "did not run {} times: runner fault ({})",
                reruns + 1,
                names.join(" ")
            );
            say(cidn::Notice::RunnerFaultExhausted {
                times: reruns + 1,
                names: names.clone(),
            });
            return SettleOutcome::RunnerFault { last_red };
        }
        for fault in &faults {
            say(cidn::Notice::RunnerFaultRerun {
                workflow: fault.workflow.clone(),
                run_id: fault.run_id,
            });
            match rerun_job(api, http, repo, fault.job_id, cfg.token.as_ref()) {
                true => {}
                _ => {
                    let last_red = format!(
                        "did not run: runner fault ({}), the forge refused the re-run",
                        names.join(" ")
                    );
                    say(cidn::Notice::RunnerFaultRerunRefused {
                        workflow: fault.workflow.clone(),
                        run_id: fault.run_id,
                    });
                    return SettleOutcome::RunnerFault { last_red };
                }
            }
        }
        reruns += 1;
        rc = wait_ci(api, repo, sha, batch_ref, cfg, clock, say, say_line);
        if rc != WaitOutcome::Red {
            return SettleOutcome::Verdict { rc };
        }
    }
}

/// Whether the queued ref named by `sha` (its exact tip) is already known red, read from the forge now: the API
/// form of [`own_red`]. `None` when the listing cannot be read (no verdict is taken on a guess).
pub fn own_red_api(api: &dyn Api, repo: &RepoId, sha: &str, workflows: &[String]) -> Option<bool> {
    let runs = runs_on(api, repo, sha)?;
    Some(own_red(&runs, workflows))
}

/// Every failed job of the gating runs on `sha`, by [`red_transient`]'s rules, read from the forge now.
pub fn red_transient_api(
    api: &dyn Api,
    repo: &RepoId,
    sha: &str,
    batch_ref: &str,
    workflows: &[String],
) -> RedLogs {
    let Some(runs) = runs_on(api, repo, sha) else {
        return RedLogs::Unreadable;
    };
    let scoped: Vec<Run> = runs_of(&runs, batch_ref, workflows)
        .into_iter()
        .cloned()
        .collect();
    let jobs_of = |run_id: u64| api.run_jobs(repo, run_id).ok().flatten();
    let log_of = |job_id: u64| {
        api.job_log(repo, job_id)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    red_transient(&scoped, &jobs_of, &log_of, batch_ref, workflows)
}

/// [`reasons`] for the gating runs on `sha`, read from the forge now.
pub fn reasons_api(
    api: &dyn Api,
    repo: &RepoId,
    sha: &str,
    batch_ref: &str,
    workflows: &[String],
) -> String {
    let runs = runs_on(api, repo, sha).unwrap_or_default();
    let scoped: Vec<Run> = runs_of(&runs, batch_ref, workflows)
        .into_iter()
        .cloned()
        .collect();
    let jobs_of = |run_id: u64| api.run_jobs(repo, run_id).ok().flatten();
    let log_of = |job_id: u64| {
        api.job_log(repo, job_id)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    reasons(&scoped, &jobs_of, &log_of, batch_ref, workflows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: u64, workflow: &str, status: &str, git_ref: &str) -> Run {
        Run {
            id,
            workflow: workflow.to_owned(),
            status: RunStatus::from_word(status),
            git_ref: git_ref.to_owned(),
            commit: "0".repeat(40),
            event: "push".to_owned(),
            trigger_event: String::new(),
            number: 0,
            title: String::new(),
            web_url: String::new(),
            created: String::new(),
            updated: String::new(),
            event_payload: String::new(),
        }
    }

    fn job(id: u64, name: &str, status: &str) -> Job {
        Job {
            id,
            run: 7,
            name: name.to_owned(),
            status: RunStatus::from_word(status),
            attempt: None,
            runs_on: Vec::new(),
            handle: String::new(),
        }
    }

    fn wfs(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    const FAULT_FLEET: &str = "2026-12-19T15:21:44.8906189Z Runner 5c85b33f-bdd6-4151-8634-f6eaf1a37730 (version:v13.1.0) received task 11037460 of job fleet, triggered by event: workflow_dispatch\n2026-12-19T15:21:44.8929483Z workflow prepared\n2026-12-19T15:21:44.8931212Z context canceled\n";
    const FAULT_HISTORY: &str = "2026-12-19T15:21:38.9446915Z Runner 322c2021-49c9-43e8-be6d-3e35947bc5ce (version:v13.1.0) received task 11037440 of job history, triggered by event: workflow_dispatch\n2026-12-19T15:21:38.9491984Z workflow prepared\n2026-12-19T15:21:38.9495526Z context canceled\n";
    const REAL_FAIL: &str = "2026-12-19T14:24:08.4637421Z Runner 9186eb29-6efa-4e0e-8422-f92e9dea0731 (version:v13.1.0) received task 11035580 of job fleet, triggered by event: workflow_dispatch\n2026-12-19T14:24:08.4691692Z workflow prepared\n2026-12-19T14:24:08.4735631Z \u{2b50} Run Main Run fleet\n2026-12-19T14:24:24.4403978Z ccid: bash failed: exit status: 1\n2026-12-19T14:24:24.4631765Z \u{1f3c1}  Job failed\n2026-12-19T14:24:24.4646742Z Job 'fleet' failed\n";

    #[test]
    fn runs_of_keeps_only_the_batch_ref_and_the_listed_workflows() {
        let batch = run(1, "ci.yml", "running", "queue-batch/9-1");
        let hold = run(2, "ci.yml", "running", "hold/demo/x");
        let other = run(3, "render.yml", "running", "queue-batch/9-1");
        let runs = vec![batch, hold, other];
        let got: Vec<u64> = runs_of(&runs, "queue-batch/9-1", &wfs(&["ci.yml"]))
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(got, [1]);
        // No workflow list: every workflow of the ref counts.
        let got: Vec<u64> = runs_of(&runs, "queue-batch/9-1", &[])
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(got, [1, 3]);
        // No ref named: every ref counts (the shell's filter with no batch ref).
        let got: Vec<u64> = runs_of(&runs, "", &wfs(&["ci.yml"]))
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(got, [1, 2]);
    }

    #[test]
    fn verdict_follows_the_shell_jq_rules_run_by_run() {
        let ok = run(1, "ci.yml", "success", "b");
        assert_eq!(
            verdict(std::slice::from_ref(&ok), &wfs(&["ci.yml"])),
            CiVerdict::Success
        );
        assert_eq!(verdict(&[], &wfs(&["ci.yml"])), CiVerdict::None);
        // A wanted workflow with no run, but other runs present: running, not none.
        let other = run(2, "render.yml", "success", "b");
        assert_eq!(verdict(&[other], &wfs(&["ci.yml"])), CiVerdict::Running);
        // Every run of a wanted workflow counts, not only the latest.
        let bad = run(3, "ci.yml", "failure", "b");
        assert_eq!(
            verdict(&[ok.clone(), bad], &wfs(&["ci.yml"])),
            CiVerdict::Failure
        );
        let cancelled = run(4, "ci.yml", "cancelled", "b");
        assert_eq!(verdict(&[cancelled], &wfs(&["ci.yml"])), CiVerdict::Failure);
        let running = run(5, "ci.yml", "running", "b");
        assert_eq!(verdict(&[running], &wfs(&["ci.yml"])), CiVerdict::Running);
        // Skipped is neither success nor failure: still running, as in the shell.
        let skipped = run(6, "ci.yml", "skipped", "b");
        assert_eq!(
            verdict(&[ok.clone(), skipped], &wfs(&["ci.yml"])),
            CiVerdict::Running
        );
        // Nothing wanted is success.
        assert_eq!(verdict(&[], &[]), CiVerdict::Success);
        let _ = ok;
    }

    #[test]
    fn did_not_run_log_sees_the_real_logs_and_only_their_shape() {
        assert!(did_not_run_log(FAULT_FLEET));
        assert!(did_not_run_log(FAULT_HISTORY));
        assert!(!did_not_run_log(REAL_FAIL));
        // By content, not by size: more context-canceled lines are the same fault.
        let two = format!("{FAULT_FLEET}2026-12-19T15:21:44.9Z context canceled");
        assert!(did_not_run_log(&two));
        // CRLF line ends are the same fault.
        let crlf = FAULT_FLEET.replace('\n', "\r\n");
        assert!(did_not_run_log(&crlf));
        // Without the timestamp prefix the lines still match by content.
        let bare = "Runner a (version:v13) received task 1 of job fleet, triggered by event: workflow_dispatch\nworkflow prepared\ncontext canceled\n";
        assert!(did_not_run_log(bare));
        // Blank lines do not count.
        let blank = format!("\n{FAULT_FLEET}\n");
        assert!(did_not_run_log(&blank));
    }

    #[test]
    fn did_not_run_log_rejects_an_empty_cut_or_stepped_log() {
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

    #[test]
    fn transient_log_matches_each_dropped_connection_wording() {
        for log in [
            "error: RPC failed; curl 18 transfer closed with outstanding read data remaining",
            "RPC failed; curl 56 Recv failure: Connection reset by peer",
            "early EOF",
            "unexpected disconnect while reading sideband packet",
            "Recv failure: Connection reset by peer",
            "the commit could not be fetched",
        ] {
            assert!(transient_log(log), "{log}");
        }
        assert!(!transient_log("error: attribute missing"));
        assert!(!transient_log("RPC failed; curl 22 everything is fine"));
    }

    #[test]
    fn a_srv_gate_without_an_answer_judged_nothing() {
        let red = "2026-12-27T01:00:01.0Z ccid: check srv-gate failed: the command bash failed: exit status: 1";
        for said in [
            "::error::srv gate: UNKNOWN, the dry run of srv's switch could not run: the dry run gave no answer (status 124): not answered, try again",
            "2026-12-27T01:00:00.0Z ::error::srv gate: UNKNOWN, srv-switch-gate@ is on srv but gave no dry run of the switch",
            "2026-12-27T01:00:00.0Z srv-gate: [75s] dry run of srv's switch\n2026-12-27T01:15:00.0Z ccid: check srv-gate failed: Check ended as stuck: nothing moved for 900 s",
        ] {
            assert!(unanswered_log(&format!("{said}\n{red}")), "{said}");
        }
        for judged in [
            "srv gate: REFUSED: this switch would fail or disrupt srv",
            "ccid: check rust failed: Check ended as stuck: nothing moved for 900 s",
            "test output: \"srv gate: not answered, try again\" was expected",
        ] {
            assert!(!unanswered_log(&format!("{judged}\n{red}")), "{judged}");
        }
    }

    #[test]
    fn a_fetch_the_forge_failed_is_transient_unless_a_check_is_named_as_failed() {
        for line in [
            "curl: (22) The requested URL returned error: 503",
            "error: RPC failed; HTTP 502 curl 22 The requested URL returned error: 502",
            "fatal: unable to access 'https://forge.invalid/o/r/': Could not resolve host: forge.invalid",
            "curl: (7) Failed to connect to forge.invalid port 443 after 3 ms: Could not connect to server",
            "curl: (28) Connection timed out after 30001 milliseconds",
            "curl: (52) Empty reply from server",
            "ccid: cannot fetch 0123: The requested URL returned error: 503",
        ] {
            let line = format!("2026-12-24T17:00:00Z {line}\n");
            assert!(transient_log(&line), "{line}");
            let named = format!("{line}2026-12-24T17:00:01Z ccid: check test failed: exit status: 1\n");
            assert!(!transient_log(&named) && judged_log(&named), "{named}");
            // The program tried again and came through, or a check ran: the red is about something else.
            for later in [
                "HEAD is now at 0123456 change",
                " * branch            main       -> FETCH_HEAD",
                "   0123456..89abcde  main       -> origin/main",
                "ccid: check fmt passed",
                "   Compiling demo v0.1.0",
                "running 3 tests",
                "test result: ok. 3 passed; 0 failed",
            ] {
                let went_on = format!("{line}2026-12-24T17:00:01Z {later}\n");
                assert!(!transient_log(&went_on), "{went_on}");
                assert!(transient_log(&format!("{went_on}{line}")), "{went_on}");
            }
        }
        for line in [
            "curl: (22) The requested URL returned error: 404",
            "fatal: remote error: upload-pack: not our ref 0123\nccid: cannot fetch 0123",
        ] {
            assert!(!transient_log(line), "{line}");
        }
    }

    #[test]
    fn a_commit_is_green_by_the_newest_run_of_every_gating_workflow() {
        let both = wfs(&["ci.yml", "render.yml"]);
        let mut runs = vec![
            run(1, "ci.yml", "failure", "queue-batch/1-1"),
            run(2, "ci.yml", "success", "queue-batch/1-2"),
        ];
        assert!(batch_green(&runs, &both[..1]));
        assert!(!batch_green(&runs, &both), "render.yml has no run");
        runs.push(run(3, "render.yml", "success", "hold/worker"));
        assert!(!batch_green(&runs, &both), "nor one of a batch or main");
        runs.push(run(4, "render.yml", "success", "main"));
        assert!(batch_green(&runs, &both));
        runs.push(run(5, "ci.yml", "failure", "main"));
        assert!(!batch_green(&runs, &both), "the last one is red");
    }

    #[test]
    fn own_red_looks_at_the_newest_run_of_each_gating_workflow_outside_batches() {
        let good = vec![
            run(10, "ci.yml", "success", "hold/demo/good"),
            run(18, "render-fresh.yml", "failure", "hold/demo/bad"),
        ];
        assert!(!own_red(&good[..1], &wfs(&["ci.yml", "render-fresh.yml"])));
        assert!(own_red(&good, &wfs(&["ci.yml", "render-fresh.yml"])));
        // An older red counts for nothing after a newer green.
        let newer_green = vec![
            run(11, "ci.yml", "failure", "hold/demo/bad"),
            run(13, "ci.yml", "success", "hold/demo/bad"),
        ];
        assert!(!own_red(
            &newer_green,
            &wfs(&["ci.yml", "render-fresh.yml"])
        ));
        // A cancelled newest run is no verdict.
        let cancelled = vec![
            run(11, "ci.yml", "failure", "hold/demo/bad"),
            run(14, "ci.yml", "cancelled", "hold/demo/bad"),
        ];
        assert!(!own_red(&cancelled, &wfs(&["ci.yml", "render-fresh.yml"])));
        // A red run of a queue batch is the bisect's business, not the ref's own red.
        let batch = vec![run(15, "ci.yml", "failure", "queue-batch/9-1")];
        assert!(!own_red(&batch, &wfs(&["ci.yml", "render-fresh.yml"])));
        // For the queue's own verdict it is the other way round, and a later green on main ends it.
        assert!(batch_red(&batch, &wfs(&["ci.yml"])));
        assert!(!batch_red(&good, &wfs(&["ci.yml", "render-fresh.yml"])));
        let healed = [batch[0].clone(), run(16, "ci.yml", "success", "main")];
        assert!(!batch_red(&healed, &wfs(&["ci.yml"])));
        // A red non-gating workflow is no reason.
        let other = vec![run(16, "verify.yml", "failure", "hold/demo/bad")];
        assert!(!own_red(&other, &wfs(&["ci.yml", "render-fresh.yml"])));
        assert!(!own_red(&[], &wfs(&["ci.yml"])));
    }

    #[test]
    fn an_orphan_is_skipped_on_main_queue_own_queue_yml_tags_and_pull_requests() {
        let sha = "a".repeat(40);
        let orphan = |git_ref: &str| {
            let mut r = run(21, "ci.yml", "running", git_ref);
            r.commit = sha.clone();
            r
        };
        assert!(is_orphan(&orphan("hold/demo/gone")));
        assert!(!is_orphan(&orphan("main")));
        assert!(!is_orphan(&orphan("queue/demo/x")));
        assert!(!is_orphan(&orphan("queue-batch/9-1")));
        assert!(!is_orphan(&orphan("queue-rejected/demo/x")));
        assert!(!is_orphan(&orphan("")));
        let mut queue_yml = orphan("hold/demo/gone");
        queue_yml.workflow = "queue.yml".to_owned();
        assert!(!is_orphan(&queue_yml));
        let mut pull = orphan("hold/demo/gone");
        for (event, trigger) in [("pull_request", ""), ("push", "pull_request_target")] {
            pull.event = event.to_owned();
            pull.trigger_event = trigger.to_owned();
            assert!(!is_orphan(&pull), "{event} {trigger}");
        }
        let mut tag = orphan("v1");
        tag.event_payload = "{\"ref\":\"refs/tags/v1\"}".to_owned();
        assert!(!is_orphan(&tag));
        let mut short_sha = orphan("hold/demo/gone");
        short_sha.commit = "abc".to_owned();
        assert!(!is_orphan(&short_sha));
        // A moved ref with a full sha is still an orphan candidate (the caller compares tips).
        let mut planned = orphan("hold/demo/moved");
        planned.event = "workflow_dispatch".to_owned();
        assert!(is_orphan(&planned));
    }

    #[test]
    fn stalled_and_failed_jobs_follow_the_alive_and_ran_rules() {
        let runs = vec![run(7, "ci.yml", "blocked", "")];
        let jobs = vec![
            job(1, "nix-eval", "success"),
            job(2, "dns-vm", "failure"),
            job(3, "ci-verdict", "blocked"),
            job(4, "publish", "blocked"),
        ];
        let jobs_of = |_: u64| Some(jobs.clone());
        assert!(stalled_red(&runs, &jobs_of, "", &wfs(&["ci.yml"])));
        // A job that still runs or waits: never stalled.
        let running = vec![job(2, "dns-vm", "failure"), job(5, "srv-gate", "running")];
        assert!(!stalled_red(
            &runs,
            &|_: u64| Some(running.clone()),
            "",
            &wfs(&["ci.yml"])
        ));
        let waiting = vec![job(2, "dns-vm", "failure"), job(3, "ci-verdict", "waiting")];
        assert!(!stalled_red(
            &runs,
            &|_: u64| Some(waiting.clone()),
            "",
            &wfs(&["ci.yml"])
        ));
        // Nothing failed: never stalled.
        let healthy = vec![
            job(1, "nix-eval", "running"),
            job(3, "ci-verdict", "blocked"),
        ];
        assert!(!stalled_red(
            &runs,
            &|_: u64| Some(healthy.clone()),
            "",
            &wfs(&["ci.yml"])
        ));
        // A finished run is never asked for its jobs.
        let finished = vec![run(7, "ci.yml", "failure", "")];
        assert!(!stalled_red(
            &finished,
            &|_: u64| panic!("a finished run's jobs were read"),
            "",
            &wfs(&["ci.yml"])
        ));
        // A failed job that ran fails fast; a failed ci-verdict alone does not; an unreadable log counts as ran.
        let failed = vec![job(2, "dns-vm", "failure"), job(3, "ci-verdict", "failure")];
        assert!(failed_job(
            &runs,
            &|_: u64| Some(failed.clone()),
            &|_: u64| Some(REAL_FAIL.to_owned()),
            "",
            &wfs(&["ci.yml"])
        ));
        assert!(!failed_job(
            &runs,
            &|_: u64| Some(failed.clone()),
            &|_: u64| Some(FAULT_FLEET.to_owned()),
            "",
            &wfs(&["ci.yml"])
        ));
        assert!(failed_job(
            &runs,
            &|_: u64| Some(failed.clone()),
            &|_: u64| None,
            "",
            &wfs(&["ci.yml"])
        ));
        let verdict_only = vec![
            job(5, "srv-gate", "running"),
            job(3, "ci-verdict", "failure"),
        ];
        assert!(!failed_job(
            &runs,
            &|_: u64| Some(verdict_only.clone()),
            &|_: u64| Some(REAL_FAIL.to_owned()),
            "",
            &wfs(&["ci.yml"])
        ));
    }

    #[test]
    fn red_and_fault_jobs_name_only_what_the_shell_names() {
        let runs = vec![run(7, "ci.yml", "blocked", "")];
        let cancelled_run = vec![
            job(2, "static-checks", "failure"),
            job(5, "nix-eval", "cancelled"),
            job(3, "ci-verdict", "cancelled"),
        ];
        assert_eq!(
            red_jobs(
                &runs,
                &|_: u64| Some(cancelled_run.clone()),
                "",
                &wfs(&["ci.yml"])
            ),
            "ci:static-checks"
        );
        let only_cancelled = vec![job(5, "nix-eval", "cancelled")];
        assert_eq!(
            red_jobs(
                &runs,
                &|_: u64| Some(only_cancelled.clone()),
                "",
                &wfs(&["ci.yml"])
            ),
            "ci:nix-eval"
        );
        // A failed job against the finished `failure` run: the fault list names it.
        let finished = vec![run(41, "fleet.yml", "failure", "queue-batch/13-1")];
        let fleet_jobs = vec![job(2, "fleet", "failure"), job(3, "ci-verdict", "failure")];
        let faults = fault_jobs(
            &finished,
            &|_: u64| Some(fleet_jobs.clone()),
            &|_: u64| Some(FAULT_FLEET.to_owned()),
            "queue-batch/13-1",
            &wfs(&["fleet.yml"]),
        );
        assert_eq!(
            faults.map(|f| f.iter().map(FaultJob::line).collect::<Vec<_>>().join("\n")),
            Some("fleet.yml 41 2 fleet".to_owned())
        );
        // A job that ran is a verdict, not a fault.
        assert_eq!(
            fault_jobs(
                &finished,
                &|_: u64| Some(fleet_jobs.clone()),
                &|_: u64| Some(REAL_FAIL.to_owned()),
                "queue-batch/13-1",
                &wfs(&["fleet.yml"]),
            ),
            None
        );
        // An unreadable log is a verdict, not a fault.
        assert_eq!(
            fault_jobs(
                &finished,
                &|_: u64| Some(fleet_jobs.clone()),
                &|_: u64| None,
                "queue-batch/13-1",
                &wfs(&["fleet.yml"])
            ),
            None
        );
        let _ = cancelled_run;
    }
}
