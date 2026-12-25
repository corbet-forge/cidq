//! `cidq run`: the top-level orchestration of the push queue (the body of `queue.yml`).
//!
//! Port of `tools/queue/queue-run.sh` lines 1-30 and 359-534, wiring [`crate::lock`], [`crate::ci`] and
//! [`crate::batch`] behind one `cidq run`. The holder loop, batch building, CI polling and every notice line
//! are the already-built modules'; this module owns only what the shell kept in globals (`RETRIED`, `LAST_RED`,
//! `CI_RC`, `seq`, `KEPT`) as fields of [`RunState`], the `process`/`isolate_and_process` bisection, the verdict
//! reuse through `refs/verdicts/<tree>`, the stale-batch prune, and the give-up/handover dispatches.
//!
//! Exit codes are the shell's: 0 normally (including a give-up and a hand-over), 1 when the first lock acquire
//! fails because another run holds the lock ([`crate::lock::queue_drain`]), 1 on a missing required variable.
//! The lander is `$QUEUE_LAND_CMD`, invoked as `sh -c '<cmd> "$1"' -- <sha>` so an arbitrary command string with
//! arguments works exactly as the shell's `$QUEUE_LAND_CMD "$sha"`.
use crate::batch::{Batch, BatchConfig, BATCHES_REFS};
use crate::ci::{self, CiVerdict, Clock, SettleOutcome, SystemClock, WaitOutcome};
use crate::gitproc::Git;
use crate::lock::{Gitq, Run as LockRun};
use crate::verdict;
use cidf::http::{Client, Redirects, Settings};
use cidf::{connect, Api, Forge, Kind, NewDispatch, RepoId, RunStatus, Token};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

/// How often a workflow dispatch is tried when the forge drops it, and the pause between tries.
const DISPATCH_TRIES: u32 = 3;
const DISPATCH_PAUSE: Duration = Duration::from_secs(5);
/// Where it is marked that the red of a tree was run again: `<RETRIED_REFS>/<tree>`, pointing at the red batch.
const RETRIED_REFS: &str = "refs/queue-retried";
/// `<TIMEOUT_REFS>/<tip>/<n>`: the checks of a batch of `n` entries with this tip ran into their time limit and
/// nothing has judged it since. `n` is the smallest such batch: how far the halving has come, kept in the forge.
const TIMEOUT_REFS: &str = "refs/queue-timeouts";
/// The workflow whose runs are queue runs.
const QUEUE_WORKFLOW: &str = "queue.yml";

/// Proof that the batch named by a [`ci::BatchSnapshot`] is dead and may be
/// deleted: the queue's own record still names the commit its head names,
/// and EVERY run on the batch ref in the snapshot is finished — no
/// exception for verified or cancelled ones. Only
/// [`ProvenDead::from_snapshot`] can make one; the one deletion function
/// takes this and nothing else.
#[derive(Debug, Clone)]
pub struct ProvenDead {
    batch_ref: String,
    commit: String,
    record_commit: String,
}

impl ProvenDead {
    /// Make the proof from one snapshot, or say why it refuses: an empty
    /// batch ref, anything missing or unreadable, not ours, moved, or any
    /// run on the ref still going refuses the deletion. A pass that
    /// cancels a going run therefore deletes nothing; the next pass (or
    /// prune) finds the runs finished and deletes.
    pub fn from_snapshot(snap: &ci::BatchSnapshot) -> Result<Self, &'static str> {
        if snap.batch_ref.is_empty() {
            return Err("the batch ref is empty");
        }
        let Some(recorded) = snap.recorded() else {
            return Err("no record that the queue built it");
        };
        if recorded.is_empty() {
            return Err("the record names no commit");
        }
        let Some(head) = snap.head() else {
            return Err("the batch head is not listed");
        };
        if head != recorded {
            return Err("the batch head moved off the recorded commit");
        }
        let Some(runs) = snap.runs() else {
            return Err("the runs of the batch cannot be read");
        };
        if runs
            .iter()
            .filter(|r| r.git_ref == snap.batch_ref)
            .any(|r| !ci::is_finished(&r.status))
        {
            return Err("a run on the batch ref is still going");
        }
        Ok(Self {
            batch_ref: snap.batch_ref.clone(),
            commit: recorded.to_owned(),
            record_commit: snap.record_commit().unwrap_or_default().to_owned(),
        })
    }
}

/// The queue run which made the batch ref `queue-batch/<run id>-<seq>`; `None` for a ref of another
/// shape. The digits are the whole name either side of the dash: a numeric branch name alone, a seq
/// with a dot, or a name with a second dash is no batch ref a queue run made.
fn batch_owner(batch_ref: &str) -> Option<u64> {
    let rest = batch_ref.strip_prefix("queue-batch/")?;
    let (run, seq) = rest.split_once('-')?;
    if seq.contains('-') {
        return None;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(run) && digits(seq))
        .then(|| run.parse().ok())
        .flatten()
}

/// Whether the forge gave no answer to hold against the request: the connection broke, or the
/// forge failed on its side.
fn dropped(err: &cidf::Error) -> bool {
    match err {
        cidf::Error::Transport { .. } => true,
        cidf::Error::Status { status, .. } => *status >= 500,
        _ => false,
    }
}

/// The name this program says its own refusals with (the shell `${...:?}` messages name the script; the queue log
/// prefix of the notices is `queue: ` for every line a notice renders).
pub const RUN_PREFIX: &str = "queue-run";

fn num(get: &dyn Fn(&str) -> Option<String>, name: &str, default: i64) -> i64 {
    get(name)
        .and_then(|v| {
            let t = v.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<i64>().ok()
            }
        })
        .unwrap_or(default)
}

/// The two variables of the identity the queue commits as, as one name for the line about a missing one. There
/// is no default: the program has no person built in.
pub const IDENTITY: &str = "QUEUE_GIT_NAME and QUEUE_GIT_EMAIL";

fn nonempty(get: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    get(name).filter(|v| !v.is_empty())
}

/// The environment of `cidq run` (`queue-run.sh:1-30`), read through `get`.
#[derive(Debug, Clone)]
pub struct Config {
    pub forge: String,
    pub repo: String,
    pub token: String,
    pub land_cmd: String,
    pub ci_workflows: String,
    pub shadow_workflows: String,
    pub signed_paths: String,
    pub generated_cmd: String,
    pub generator_lane: String,
    pub max_batch: usize,
    pub ci_wait: u64,
    pub poll: u64,
    pub run_id: String,
    pub attempt: u32,
    pub hold_max: Option<i64>,
    pub batch_max_age: i64,
    pub git_name: String,
    pub git_email: String,
    pub automation_trailer: String,
    /// `QUEUE_LAND_SIGNATURE_RULES` and `QUEUE_LAND_UNSIGNED_PATHS`, the lander's two settings: an entry holding a
    /// commit it would refuse is set aside before it is checked.
    pub rules: Option<crate::landcheck::Rules>,
}

impl Config {
    /// Read the environment through `get`. The first required variable that is unset or empty is the error (its
    /// name), as the shell's `: "${QUEUE_FORGE:?}" ...` does. Optional variables take the shell's exact defaults;
    /// an unparseable numeric falls back to the default, as the shell's arithmetic would fail the run there is no
    /// test for and the queue must not guess a budget from garbage.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, &'static str> {
        let need = |name: &'static str| nonempty(get, name).ok_or(name);
        let forge = need("QUEUE_FORGE")?;
        let repo = need("QUEUE_REPO")?;
        let token = need("QUEUE_TOKEN")?;
        let land_cmd = need("QUEUE_LAND_CMD")?;
        let ci_workflows =
            nonempty(get, "QUEUE_CI_WORKFLOWS").unwrap_or_else(|| "ci.yml".to_owned());
        let shadow_workflows = nonempty(get, "QUEUE_SHADOW_WORKFLOWS").unwrap_or_default();
        let signed_paths = nonempty(get, "QUEUE_SIGNED_PATHS").unwrap_or_default();
        let generated_cmd = nonempty(get, "QUEUE_GENERATED_CMD").unwrap_or_default();
        let generator_lane = nonempty(get, "QUEUE_GENERATOR_LANE").unwrap_or_default();
        let max_batch = num(get, "QUEUE_MAX_BATCH", 20).max(0) as usize;
        let ci_wait = num(get, "QUEUE_CI_WAIT", 3600).max(0) as u64;
        let poll = num(get, "QUEUE_POLL", 15).max(0) as u64;
        // The forge's run id, handed in by the workflow that runs the queue
        // (`QUEUE_RUN_ID`, or the forge's own `GITHUB_RUN_ID`): it cannot repeat,
        // so a second run never presents itself under the first's id. Without one
        // (a local run) the id names this process and when it started: a bare pid
        // alone can be reused by another run, so it is never the whole id.
        let run_id = nonempty(get, "QUEUE_RUN_ID")
            .or_else(|| nonempty(get, "GITHUB_RUN_ID"))
            .unwrap_or_else(|| {
                let started = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                format!("{}-{started}", std::process::id())
            });
        let attempt = num(get, "QUEUE_ATTEMPT", 1).max(0) as u32;
        let hold_max = crate::lock::hold_max(get);
        let batch_max_age = num(get, "QUEUE_BATCH_MAX_AGE", 21600);
        let identity = |name| {
            nonempty(get, name)
                .filter(|v| !v.trim().is_empty())
                .ok_or(IDENTITY)
        };
        let git_name = identity("QUEUE_GIT_NAME")?;
        let git_email = identity("QUEUE_GIT_EMAIL")?;
        let automation_trailer = nonempty(get, "QUEUE_AUTOMATION_TRAILER")
            .unwrap_or_else(|| crate::batch::DEFAULT_AUTOMATION_TRAILER.to_owned());
        let rules = match (
            nonempty(get, "QUEUE_LAND_SIGNATURE_RULES"),
            nonempty(get, "QUEUE_LAND_UNSIGNED_PATHS"),
            nonempty(get, "QUEUE_LAND_SIGNER_KEYS_URL"),
        ) {
            (Some(signatures), Some(unsigned_paths), Some(signer_keys_url)) => {
                Some(crate::landcheck::Rules {
                    signatures,
                    unsigned_paths,
                    signer_keys_url,
                    program: "verifysig".to_owned(),
                })
            }
            (None, None, None) => None,
            _ => return Err("QUEUE_LAND_SIGNATURE_RULES, QUEUE_LAND_UNSIGNED_PATHS and QUEUE_LAND_SIGNER_KEYS_URL"),
        };
        Ok(Self {
            rules,
            forge,
            repo,
            token,
            land_cmd,
            ci_workflows,
            shadow_workflows,
            signed_paths,
            generated_cmd,
            generator_lane,
            max_batch,
            ci_wait,
            poll,
            run_id,
            attempt,
            hold_max,
            batch_max_age,
            git_name,
            git_email,
            automation_trailer,
        })
    }

    pub fn ci_list(&self) -> Vec<String> {
        verdict::workflows(&self.ci_workflows)
    }

    pub fn shadow_list(&self) -> Vec<String> {
        verdict::workflows(&self.shadow_workflows)
    }

    pub fn batch_config(&self) -> BatchConfig {
        BatchConfig {
            signed_paths: self.signed_paths.clone(),
            generated_cmd: self.generated_cmd.clone(),
            generator_lane: self.generator_lane.clone(),
            max_batch: self.max_batch,
            automation_trailer: self.automation_trailer.clone(),
        }
    }

    pub fn ci_config(&self) -> ci::CiConfig {
        ci::CiConfig {
            workflows: self.ci_list(),
            ci_wait: Duration::from_secs(self.ci_wait),
            poll: Duration::from_secs(self.poll),
            token: Some(Token::new(self.token.clone())),
            snapshot: None,
            wait_all: false,
        }
    }
}

/// The result of building and settling one batch, as one `#[must_use]` type:
/// the entries kept, the entries set aside, and the refusals (entries whose
/// rejection or set-aside the forge refused, so they stay queued). No early
/// return can drop the refusals: every path out of `process_inner` builds
/// one of these, and the program's exit code for the round is computed in
/// one place ([`RoundOutcome::ok`]) from it.
#[must_use]
#[derive(Debug, Default)]
pub struct RoundOutcome {
    /// Entries the round took (landed, dropped, rejected, or knowingly left
    /// queued by a verdict the drain must not retry on the same picture).
    pub kept: Vec<String>,
    /// Entries set aside out of the queue in this round.
    pub aside: Vec<String>,
    /// Entries whose rejection the forge refused; they stay queued.
    pub refusals: Vec<String>,
    /// The round faulted (a look that could not be made, an unreadable
    /// batch head, a dispatch the forge refused, the lander refused, a
    /// timeout): the drain must not read it as success.
    pub fault: bool,
}

impl RoundOutcome {
    /// The round stands unless a fault or a refusal says otherwise — the
    /// one place the round's success is decided.
    pub fn ok(&self) -> bool {
        !self.fault && self.refusals.is_empty()
    }

    /// Fold another round's outcome into this one, keeping every refusal.
    pub fn fold(&mut self, other: RoundOutcome) {
        self.kept.extend(other.kept);
        self.aside.extend(other.aside);
        self.refusals.extend(other.refusals);
        self.fault = self.fault || other.fault;
    }
}

/// The state the shell kept in globals, one field per global.
#[derive(Debug, Default)]
pub struct RunState {
    /// Trees already retried once for a transient red (`RETRIED`).
    pub retried: HashSet<String>,
    /// Tips whose batch ran into its time limit and was not judged since (`refs/queue-timeouts/*`).
    pub timed_out: std::collections::HashMap<String, usize>,
    /// A batch without a verdict is being halved.
    pub halving: bool,
    /// This round left entries queued for a red batch on a red main: nothing to run again by itself.
    pub main_red: bool,
    /// This round left entries queued for a transport or machine fault, or anything else than a red main.
    pub fault: bool,
    /// The red jobs of the last red batch (`LAST_RED`); empty until a batch is red (the shell's `:-unknown`
    /// applies at the give-up line, including after a red batch whose jobs named nothing).
    pub last_red: String,
    /// The last `wait_ci` answer, set by `settle_faults` (`CI_RC`).
    pub ci_rc: i32,
    /// The batch sequence within this run (`seq`); the batch ref is `queue-batch/<run>-<seq>`.
    pub seq: u32,
    /// The refs kept by the last `build` (`KEPT`), in batch order.
    pub kept: Vec<String>,
}

impl RunState {
    pub fn new() -> Self {
        Self {
            ci_rc: 1,
            ..Self::default()
        }
    }
}

/// One whole queue run: the batch builder, the forge client, the transport the rerun write rides on, the sink
/// notices go to and the clock CI polls by. Built by [`QueueRun::new`]; [`crate::lock::queue_drain`] drives it
/// through the [`LockRun`] implementation.
pub struct QueueRun<'a> {
    pub cfg: Config,
    pub state: RunState,
    pub batch: Batch<'a>,
    pub api: Box<dyn Api>,
    pub http: Arc<dyn cidf::http::Http>,
    pub repo: RepoId,
    pub sink: &'a dyn cidn::Sink,
    pub clock: &'a dyn Clock,
    git: Git,
    gitq: Gitq,
}

impl<'a> QueueRun<'a> {
    /// A run in `dir` (the working checkout) with `sink` for notices and `clock` for CI polling. `api`, `http`
    /// and `repo` are the forge client; in production [`run`] builds them from the environment.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dir: &Path,
        cfg: Config,
        api: Box<dyn Api>,
        http: Arc<dyn cidf::http::Http>,
        repo: RepoId,
        sink: &'a dyn cidn::Sink,
        clock: &'a dyn Clock,
    ) -> Self {
        let batch_cfg = cfg.batch_config();
        let batch = Batch::in_dir(dir, &cfg.token, sink, batch_cfg);
        Self {
            git: Git::in_dir(dir),
            gitq: Gitq::in_dir(dir, &cfg.token),
            cfg,
            state: RunState::new(),
            batch,
            api,
            http,
            repo,
            sink,
            clock,
        }
    }

    fn say_notice(&self, notice: &cidn::Notice) {
        let _ = cidn::announce(self.sink, notice, None);
    }

    fn say_status(&self, sha: &str, notice: &cidn::Notice) {
        let _ = cidn::announce(self.sink, notice, Some(sha));
    }

    fn gitq_run(&self, args: &[&str]) -> i32 {
        // Gitq's own run is private; the shell's gitq is `git -c http.extraHeader=...` with the same env Batch
        // uses. Rebuild that here on the plain Git so a push carries the credential exactly once.
        let mut g = self.git.clone();
        if !self.cfg.token.is_empty() {
            g = g
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    &format!("Authorization: token {}", self.cfg.token),
                );
        } else {
            g = g
                .env("GIT_CONFIG_COUNT", "0")
                .env("GIT_CONFIG_SYSTEM", "/dev/null");
        }
        let _ = &self.gitq;
        g.run(args)
    }

    fn gitq_capture(&self, args: &[&str]) -> (i32, String) {
        let mut g = self.git.clone();
        if !self.cfg.token.is_empty() {
            g = g
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    &format!("Authorization: token {}", self.cfg.token),
                );
        } else {
            g = g
                .env("GIT_CONFIG_COUNT", "0")
                .env("GIT_CONFIG_SYSTEM", "/dev/null");
        }
        let _ = &self.gitq;
        g.capture(args)
    }

    fn gitq_quiet(&self, args: &[&str]) -> i32 {
        let mut g = self.git.clone();
        if !self.cfg.token.is_empty() {
            g = g
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    &format!("Authorization: token {}", self.cfg.token),
                );
        } else {
            g = g
                .env("GIT_CONFIG_COUNT", "0")
                .env("GIT_CONFIG_SYSTEM", "/dev/null");
        }
        let _ = &self.gitq;
        g.run_quiet(args)
    }

    /// Start a workflow. A forge that does not answer (a broken connection, a `5xx`) is asked
    /// again; when `sha` is given, not before looking whether that commit's run is there all the
    /// same, so that a lost answer never starts a workflow twice.
    fn dispatch(
        &self,
        workflow: &str,
        git_ref: &str,
        inputs: Vec<(String, String)>,
        sha: Option<&str>,
    ) -> bool {
        let request = NewDispatch {
            workflow: workflow.to_owned(),
            git_ref: git_ref.to_owned(),
            inputs,
        };
        let started = || {
            sha.is_some_and(|sha| {
                let runs = ci::runs_on(&*self.api, &self.repo, sha).unwrap_or_default();
                !ci::runs_of(&runs, git_ref, std::slice::from_ref(&request.workflow)).is_empty()
            })
        };
        for attempt in 1..=DISPATCH_TRIES {
            match self.api.dispatch_workflow(&self.repo, &request) {
                Ok(()) => return true,
                Err(err) if !dropped(&err) => return false,
                Err(_) => {}
            }
            if attempt < DISPATCH_TRIES {
                self.clock.sleep(DISPATCH_PAUSE);
            }
            if started() {
                return true;
            }
        }
        false
    }

    /// `run_active`: the Actions run of this id is still going — that is, no status that
    /// proves its end (`success`, `failure`, `cancelled`, `skipped`) was read. Gone (404),
    /// an unreadable or malformed answer, and every other status keep the lock: only a
    /// proven end frees it.
    pub fn run_active(&self, run_id: &str) -> bool {
        match run_id.parse::<u64>() {
            Ok(id) => match self.api.run(&self.repo, id) {
                Ok(Some(run)) => !matches!(
                    run.status,
                    RunStatus::Success
                        | RunStatus::Failure
                        | RunStatus::Cancelled
                        | RunStatus::Skipped
                ),
                Ok(None) => true,
                Err(_) => true,
            },
            Err(_) => true,
        }
    }

    /// The verdict of `sha` on `batch_ref` (`""`: every ref), as the shell's `verdict` words it:
    /// `success`/`failure`/`running`/`none`. An unreadable listing is `none`.
    fn verdict_of(&self, sha: &str, batch_ref: &str) -> CiVerdict {
        let runs = ci::runs_on(&*self.api, &self.repo, sha).unwrap_or_default();
        let scoped = ci::runs_of(&runs, batch_ref, &self.cfg.ci_list());
        let owned: Vec<cidf::Run> = scoped.into_iter().cloned().collect();
        ci::verdict(&owned, &self.cfg.ci_list())
    }

    /// Delete the reason refs ([`crate::batch::REASONS`]) of entries which are gone: a reason
    /// lives while its tip is that of a waiting or a rejected entry.
    pub fn prune_stale_reasons(&self) {
        let reasons = format!("{}/*", crate::batch::REASONS);
        let (code, out) = self.gitq_capture(&[
            "ls-remote",
            "origin",
            &reasons,
            &format!("{TIMEOUT_REFS}/*"),
            "refs/heads/queue/*",
            "refs/heads/queue-rejected/*",
        ]);
        if code != 0 {
            return;
        }
        let refs: Vec<(&str, &str)> = out.lines().filter_map(|l| l.split_once('\t')).collect();
        let entries: std::collections::HashSet<&str> = refs
            .iter()
            .filter(|(_, name)| name.starts_with("refs/heads/"))
            .map(|(sha, _)| *sha)
            .collect();
        let prefix = format!("{}/", crate::batch::REASONS);
        let gone: Vec<String> = refs
            .iter()
            .filter(|(_, name)| {
                name.strip_prefix(prefix.as_str())
                    .and_then(|rest| rest.split('/').next())
                    .or_else(|| {
                        name.strip_prefix(TIMEOUT_REFS)
                            .and_then(|rest| rest.strip_prefix('/'))
                            .and_then(|rest| rest.split('/').next())
                    })
                    .is_some_and(|tip| !entries.contains(tip))
            })
            .map(|(_, name)| format!(":{name}"))
            .collect();
        if gone.is_empty() {
            return;
        }
        let mut push = vec!["push", "-q", "origin"];
        push.extend(gone.iter().map(String::as_str));
        if self.gitq_quiet(&push) != 0 {
            eprintln!("{RUN_PREFIX}: cannot delete the reasons of entries which are gone");
        }
    }

    /// Read the one snapshot of `batch_ref` from the forge: its own
    /// record, its head as the forge lists it, and every run on the
    /// recorded commit. The only place a snapshot is made; its fields are
    /// private outside the reading function, so no other code can build
    /// one by hand.
    fn batch_snapshot(&self, batch_ref: &str) -> ci::BatchSnapshot {
        let record_name = format!("{BATCHES_REFS}/{batch_ref}");
        let record_commit = self.ls_remote_one(&record_name);
        let recorded = record_commit
            .as_deref()
            .and_then(|c| recorded_of(&self.git, c));
        let head = self
            .heads()
            .and_then(|h| h.get(batch_ref).cloned())
            .or_else(|| self.ls_remote_one(&format!("refs/heads/{batch_ref}")));
        let runs = recorded
            .as_deref()
            .and_then(|sha| ci::runs_on(&*self.api, &self.repo, sha));
        ci::BatchSnapshot::read(batch_ref.to_owned(), recorded, record_commit, head, runs)
    }

    /// The one tip `ls-remote origin <refname>` now names (`None`:
    /// unreadable or absent — never proof of ownership).
    fn ls_remote_one(&self, refname: &str) -> Option<String> {
        let (code, out) = self.gitq_capture(&["ls-remote", "origin", refname]);
        if code != 0 {
            return None;
        }
        out.lines().find_map(|l| {
            let mut f = l.split_whitespace();
            match (f.next(), f.next()) {
                (Some(sha), Some(r)) if r == refname && !sha.is_empty() => Some(sha.to_owned()),
                _ => None,
            }
        })
    }

    /// The record commit for a batch: a commit-tree on the merged batch
    /// commit's tree whose message is the merged commit and, on a second
    /// line, `entries: <entry> <tip> ...` for the entries it was built
    /// from, each with the tip it was built from (`-` where none was
    /// read). `None` when it cannot be made.
    fn record_commit(
        &self,
        batch_ref: &str,
        sha: &str,
        kept: &[String],
        built: &[Option<String>],
    ) -> Option<String> {
        let (code, tree_out) = self.git.capture(&["rev-parse", &format!("{sha}^{{tree}}")]);
        if code != 0 {
            return None;
        }
        let tree = tree_out.trim();
        let mut entries = String::new();
        for (i, entry) in kept.iter().enumerate() {
            let tip = built.get(i).and_then(Option::as_deref).unwrap_or("-");
            entries.push_str(&format!(" {entry} {tip}"));
        }
        let _ = batch_ref;
        let message = format!("{sha}\nentries:{entries}");
        let (code, out) = self.git.capture(&[
            "-c",
            "user.name=queue-record",
            "-c",
            "user.email=queue-record@invalid",
            "commit-tree",
            tree,
            "-m",
            &message,
        ]);
        if code != 0 {
            return None;
        }
        let commit = out.trim().to_owned();
        if commit.is_empty() {
            None
        } else {
            Some(commit)
        }
    }

    /// Say why a batch that stays behind is kept, and — when the queue
    /// run is gone so the batch carries no going run of its own — the
    /// exact leased delete command for an operator who has checked it
    /// himself.
    fn say_batch_stays(&self, snap: &ci::BatchSnapshot, why: &str) {
        let batch_ref = &snap.batch_ref;
        println!("queue: the batch ref {batch_ref} stays: {why}");
        if snap.recorded().is_some() && snap.head().is_some() && snap.head() == snap.recorded() {
            if let Some(commit) = snap.recorded() {
                println!(
                    "queue: if you have proven yourself that no run of {batch_ref} matters any more, delete it by its lease: \
                     git push origin --force-with-lease=refs/heads/{batch_ref}:{commit} :refs/heads/{batch_ref}"
                );
            }
        }
    }

    /// Delete the batch this very run just built and checked, again only
    /// through [`ProvenDead`]: the snapshot is read now, over the record
    /// and head read from the forge, so with everything finished it
    /// deletes; after a time-out or a refused cancellation a run is
    /// still going and the ref stays for the next pass.
    fn delete_own_batch(&self, batch_ref: &str) {
        let snap = self.batch_snapshot(batch_ref);
        match ProvenDead::from_snapshot(&snap) {
            Ok(dead) => {
                self.delete_batch_ref(&dead);
            }
            Err(why) => {
                println!(
                    "queue: the batch ref {batch_ref} stays: {why}; the next pass deletes it once every run on it has finished"
                );
            }
        }
    }

    /// The only place in the program that deletes a batch ref: the head
    /// `queue-batch/<...>` and its record `refs/queue-batches/<...>`. It
    /// takes a [`ProvenDead`] — proof made once, from one snapshot, by its
    /// only constructor — and deletes leased on exactly those commits, the
    /// record only after the head is gone. Returns whether both went.
    fn delete_batch_ref(&self, dead: &ProvenDead) -> bool {
        if !dead.commit.is_empty() {
            let head = format!(":refs/heads/{}", dead.batch_ref);
            let lease = format!(
                "--force-with-lease=refs/heads/{}:{}",
                dead.batch_ref, dead.commit
            );
            if self.gitq_quiet(&["push", "-q", &lease, "origin", &head]) != 0 {
                return false;
            }
        }
        let record = format!(":{BATCHES_REFS}/{}", dead.batch_ref);
        let record_lease = format!(
            "--force-with-lease={BATCHES_REFS}/{}:{}",
            dead.batch_ref, dead.record_commit
        );
        if self.gitq_quiet(&["push", "-q", &record_lease, "origin", &record]) != 0 {
            println!(
                "queue: the head of {0} is gone but its record stays: the leased delete of {BATCHES_REFS}/{0} failed, the next pass removes it",
                dead.batch_ref
            );
            return false;
        }
        true
    }

    /// `prune_stale_batches`: delete `refs/heads/queue-batch/*` whose commit is older than
    /// `QUEUE_BATCH_MAX_AGE` and which [`ProvenDead`] proves dead (a record
    /// that still names its head, and every run on the ref finished);
    /// a batch with a going run is never touched, however old. A record
    /// whose head is gone is removed here too, leased on the commit it
    /// stands at.
    pub fn prune_stale_batches(&self) {
        let now = crate::lock::env_now(&|n| std::env::var(n).ok());
        let cutoff = now - self.cfg.batch_max_age;
        let (code, out) = self.git.capture(&[
            "for-each-ref",
            "--format=%(refname:short) %(objectname) %(committerdate:unix)",
            "refs/remotes/origin/queue-batch/",
        ]);
        if code != 0 {
            return;
        }
        for line in out.lines() {
            let mut parts = line.split_whitespace();
            let (Some(short), Some(_sha), Some(ts)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Ok(ts) = ts.parse::<i64>() else { continue };
            if ts >= cutoff {
                continue;
            }
            // `%(refname:short)` of a remote-tracking ref is `origin/queue-batch/...`; the batch ref drops it.
            let batch_ref = short.strip_prefix("origin/").unwrap_or(short).to_owned();
            let snap = self.batch_snapshot(&batch_ref);
            let dead = match ProvenDead::from_snapshot(&snap) {
                Ok(d) => d,
                Err(why) => {
                    self.say_batch_stays(&snap, why);
                    continue;
                }
            };
            if self.delete_batch_ref(&dead) {
                self.say_notice(&cidn::Notice::PrunedStaleBatch {
                    batch_ref,
                    committed: iso_of(ts),
                });
            } else {
                self.say_notice(&cidn::Notice::PruneFailed { batch_ref });
            }
        }
        self.prune_orphan_records();
    }

    /// A record whose head is gone (the head was deleted, the leased
    /// record delete failed, or the batch was never started past its
    /// record) is removed here, leased on the commit it stands at: a
    /// record that moved since the listing is not taken.
    fn prune_orphan_records(&self) {
        let (code, out) = self.gitq_capture(&["ls-remote", "origin", &format!("{BATCHES_REFS}/*")]);
        if code != 0 {
            println!("queue: the batch records cannot be listed, so none of them is pruned");
            return;
        }
        let heads = self.heads();
        for line in out.lines() {
            let mut parts = line.split_whitespace();
            let (Some(commit), Some(name)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Some(batch_ref) = name.strip_prefix(&format!("{BATCHES_REFS}/")) else {
                continue;
            };
            if heads.as_ref().is_some_and(|h| h.contains_key(batch_ref)) {
                continue;
            }
            let dead = ProvenDead {
                batch_ref: batch_ref.to_owned(),
                commit: String::new(),
                record_commit: commit.to_owned(),
            };
            if self.delete_batch_ref(&dead) {
                println!(
                    "queue: pruned the record {BATCHES_REFS}/{batch_ref} whose batch head is gone"
                );
            }
        }
    }

    /// `cancel_orphans` for this run: read the heads after the listing, as the shell does.
    fn cancel_orphans_now(&self) {
        let heads = self.heads();
        for notice in ci::cancel_orphans(&*self.api, &self.repo, heads.as_ref()) {
            self.say_notice(&notice);
        }
    }

    /// Cancel the checks of batches whose queue run is gone: a run cancelled or killed while its batch was
    /// checked leaves them going beside the next batch. Only what a queue run made itself: the ref is
    /// `queue-batch/<run id>-<seq>`, the forge knows run `<run id>` as a finished run of `queue.yml`, and only
    /// the runs of that ref are cancelled and the ref is deleted. A run the forge does not show leaves its batch alone.
    fn cancel_dead_batches(&self) {
        let Some(heads) = self.heads() else {
            return;
        };
        for (batch_ref, sha) in &heads {
            let Some(owner) = batch_owner(batch_ref) else {
                continue;
            };
            if owner.to_string() == self.cfg.run_id {
                continue;
            }
            let gone = matches!(
                self.api.run(&self.repo, owner),
                Ok(Some(run)) if run.workflow == QUEUE_WORKFLOW && ci::is_finished(&run.status)
            );
            if !gone {
                continue;
            }
            // ONE snapshot decides the cancels and the deletion alike: the
            // record ref, the head's present commit and every run on the
            // recorded commit, read once. A pass that cancels something
            // deletes nothing — a going run is still going in this
            // snapshot — so the ref stays and the next pass (or prune)
            // finds the runs finished and deletes. Whatever refuses the
            // deletion is printed with its reason.
            let _ = sha;
            let snap = self.batch_snapshot(batch_ref);
            let said = ci::cancel_snapshot_runs(&*self.api, &self.repo, &snap, &self.cfg.ci_list());
            if !said.is_empty() {
                println!(
                    "queue: queue run {owner} is gone and left the checks of {batch_ref} going; the ref stays for the next pass once they have finished"
                );
            }
            for notice in said {
                self.say_notice(&notice);
            }
            match ProvenDead::from_snapshot(&snap) {
                Ok(dead) => {
                    self.delete_batch_ref(&dead);
                }
                Err(why) => {
                    self.say_batch_stays(&snap, why);
                    continue;
                }
            }
        }
    }

    fn heads(&self) -> Option<BTreeMap<String, String>> {
        let (code, out) = self.gitq_capture(&["ls-remote", "--heads", "origin"]);
        if code != 0 {
            return None;
        }
        let mut map = BTreeMap::new();
        for line in out.lines() {
            let mut p = line.split_whitespace();
            if let (Some(sha), Some(r)) = (p.next(), p.next()) {
                if let Some(name) = r.strip_prefix("refs/heads/") {
                    map.insert(name.to_owned(), sha.to_owned());
                }
            }
        }
        Some(map)
    }

    /// `own_red` for one entry: its exact tip's newest gating run outside the batches failed. An unreadable
    /// listing is no verdict (`false`), as the shell's `jq -e` over nothing is.
    fn own_red_entry(&mut self, entry: &str) -> bool {
        let Some(sha) = self.batch.queue_sha(entry) else {
            return false;
        };
        ci::own_red_api(&*self.api, &self.repo, &sha, &self.cfg.ci_list()).unwrap_or(false)
    }

    /// `queue_gave_up REF...`.
    pub fn queue_gave_up(&mut self, refs: &[String]) {
        // The shell's `${LAST_RED:-unknown}`: an unset or empty LAST_RED reads as `unknown`.
        let red = if self.state.last_red.is_empty() {
            "unknown".to_owned()
        } else {
            self.state.last_red.clone()
        };
        if self.state.main_red && !self.state.fault {
            self.say_notice(&cidn::Notice::MainRedNoFollowUp { red: red.clone() });
            let run_num: u64 = self.cfg.run_id.parse().unwrap_or(0);
            for entry in refs {
                if let Some(sha) = self.batch.queue_sha(entry) {
                    self.say_status(
                        &sha,
                        &cidn::Notice::GaveUpMainRed {
                            red: red.clone(),
                            run: run_num,
                        },
                    );
                }
            }
        } else if self.cfg.attempt < 2 {
            let next = self.cfg.attempt + 1;
            self.say_notice(&cidn::Notice::FollowUpRun {
                red: red.clone(),
                attempt: next,
            });
            if !self.dispatch(
                "queue.yml",
                "main",
                vec![("attempt".to_owned(), next.to_string())],
                None,
            ) {
                // `dispatch_workflow` takes text inputs; the shell's payload is attempt as a string too.
                self.say_notice(&cidn::Notice::FollowUpDispatchFailed);
            }
        } else {
            self.say_notice(&cidn::Notice::FailedTwice { red: red.clone() });
            let run_num: u64 = self.cfg.run_id.parse().unwrap_or(0);
            for entry in refs {
                if let Some(sha) = self.batch.queue_sha(entry) {
                    self.say_status(
                        &sha,
                        &cidn::Notice::GaveUp {
                            red: red.clone(),
                            run: run_num,
                        },
                    );
                }
            }
        }
    }

    /// `queue_handover REF...`.
    pub fn queue_handover(&mut self, refs: &[String]) {
        if self.dispatch(
            "queue.yml",
            "main",
            vec![("attempt".to_owned(), "1".to_owned())],
            None,
        ) {
            self.say_notice(&cidn::Notice::FreshRunDispatched {
                entries: refs.to_vec(),
            });
            return;
        }
        self.say_notice(&cidn::Notice::FreshRunDispatchFailed);
        let run_num: u64 = self.cfg.run_id.parse().unwrap_or(0);
        for entry in refs {
            if let Some(sha) = self.batch.queue_sha(entry) {
                self.say_status(&sha, &cidn::Notice::HandoverFailed { run: run_num });
            }
        }
    }

    /// `isolate_and_process REF...`: refs known red on their own tip go each alone after the batch.
    pub fn isolate_and_process(&mut self, refs: &[String]) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        // Entries under suspicion of not finishing are batched apart, by how far the halving of each came, after the
        // others: a new entry neither waits for them nor starts their search again.
        let marks = self.time_marks();
        let mut suspects: std::collections::BTreeMap<usize, Vec<String>> = Default::default();
        let mut others = Vec::new();
        for r in refs {
            match self.batch.queue_sha(r).and_then(|t| marks.get(&t).copied()) {
                Some(n) => suspects.entry(n).or_default().push(r.clone()),
                None => others.push(r.clone()),
            }
        }
        if !others.is_empty() {
            out.fold(self.isolate_and_process_clean(&others));
        }
        for (n, group) in suspects {
            if n == 1 {
                for r in &group {
                    out.fold(self.process(std::slice::from_ref(r)));
                }
            } else {
                out.fold(self.process(&group));
            }
        }
        out
    }

    fn isolate_and_process_clean(&mut self, refs: &[String]) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        let (batch_refs, alone) = if refs.len() > 1 {
            let mut batch_refs = Vec::new();
            let mut alone = Vec::new();
            for r in refs {
                if self.own_red_entry(r) {
                    alone.push(r.clone());
                } else {
                    batch_refs.push(r.clone());
                }
            }
            (batch_refs, alone)
        } else {
            (refs.to_vec(), Vec::new())
        };
        if !alone.is_empty() {
            self.say_notice(&cidn::Notice::OwnCiRed {
                entries: alone.clone(),
            });
        }
        if !batch_refs.is_empty() {
            out.fold(self.process(&batch_refs));
        }
        for r in &alone {
            out.fold(self.process(std::slice::from_ref(r)));
        }
        out
    }

    /// `process REF...`: land these refs, bisecting on red. The result is
    /// one [`RoundOutcome`]: kept entries, set-aside entries and refusals
    /// ride together out of every path, so no early return drops a refusal.
    pub fn process(&mut self, refs_in: &[String]) -> RoundOutcome {
        self.process_inner(refs_in)
    }

    /// The round's success, computed in one place from its outcome: the
    /// drain reads this and nothing else.
    pub fn process_outcome(&mut self, refs_in: &[String]) -> bool {
        self.process(refs_in).ok()
    }

    fn process_inner(&mut self, refs_in: &[String]) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        if refs_in.is_empty() {
            return out;
        }
        let _ = self.batch.fetch();
        let refs: Vec<String> = refs_in
            .iter()
            .filter(|r| self.batch.queue_sha(r).is_some())
            .cloned()
            .collect();
        if refs.is_empty() {
            return out;
        }
        self.cancel_orphans_now();
        self.cancel_dead_batches();
        let (refs, aside_now, refusals_now, cant_look) = self.set_aside_refused(refs);
        out.aside.extend(aside_now);
        out.refusals.extend(refusals_now);
        if cant_look {
            self.state.fault = true;
            out.fault = true;
            return out;
        }
        if refs.is_empty() {
            return out;
        }
        let kept = self.batch.build(&refs);
        self.state.kept = kept.clone();
        // One refused rejection (the forge refused its rename, so it stays queued)
        // must not abort the kept entries: they are checked and landed, and the
        // refusal rides along separately — the round ends as failed for that entry
        // alone, not for the others. With nothing kept it is failure, not an empty
        // batch read as success.
        out.refusals
            .extend(self.batch.build_refused().iter().cloned());
        if !out.refusals.is_empty() {
            self.state.fault = true;
        }
        if kept.is_empty() {
            return out;
        }
        // The tips this batch is made of, read now: every cleanup below compares and leases
        // against these, so a ref pushed again keeps its new tip however the batch ends.
        let built: Vec<Option<String>> = kept.iter().map(|e| self.batch.queue_sha(e)).collect();
        let (code, head_out) = self.git.capture(&["rev-parse", "HEAD"]);
        let sha = head_out.trim().to_owned();
        if code != 0 || sha.is_empty() {
            self.state.fault = true;
            out.fault = true;
            return out;
        }
        let (_, main_out) = self.git.capture(&["rev-parse", "origin/main"]);
        if sha == main_out.trim() {
            self.batch.landed_cleanup_at(&kept, &built);
            out.kept.extend(kept.iter().cloned());
            return out;
        }
        if self.batch.drop_if_main_holds_at(&sha, &kept, &built) {
            out.kept.extend(kept.iter().cloned());
            return out;
        }
        self.state.seq += 1;
        let batch_ref = format!("queue-batch/{}-{}", self.cfg.run_id, self.state.seq);
        self.say_notice(&cidn::Notice::BatchMade {
            batch_ref: batch_ref.clone(),
            entries: kept.clone(),
            sha: sha.clone(),
        });
        for entry in &kept {
            if let Some(tip) = self.batch.queue_sha(entry) {
                self.say_status(
                    &tip,
                    &cidn::Notice::InBatch {
                        batch_ref: batch_ref.clone(),
                    },
                );
            }
        }
        // The batch's own ownership record, written BEFORE the head is
        // pushed and before anything is dispatched: a small commit whose
        // message is the merged batch commit and, on a second line, the
        // entries with their built tips. A later run proves a batch is
        // ours (for cancelling and deleting it) only from this ref; a
        // batch built before it existed carries none. When the push
        // fails the batch is not started: a fault in the outcome.
        let record_commit = self.record_commit(&batch_ref, &sha, &kept, &built);
        let record_ok = record_commit.is_some_and(|rc| {
            let spec = format!("{rc}:{BATCHES_REFS}/{batch_ref}");
            self.gitq_run(&["push", "-q", "origin", &spec]) == 0
        });
        if !record_ok {
            println!(
                "queue: the record of {batch_ref} could not be written, so the batch is not started; its entries stay queued"
            );
            self.state.fault = true;
            out.fault = true;
            return out;
        }
        let (_, tree_out) = self.git.capture(&["rev-parse", &format!("{sha}^{{tree}}")]);
        let tree = tree_out.trim().to_owned();
        let vref = self.verdict_ref(&tree);
        let push_spec = format!("{sha}:refs/heads/{batch_ref}");
        if self.gitq_run(&["push", "-q", "origin", &push_spec]) != 0 {
            println!(
                "queue: the head of {batch_ref} could not be pushed, so the batch is not started; its record stays for the next pass"
            );
            self.state.fault = true;
            out.fault = true;
            return out;
        }

        let mut outcome = WaitOutcome::Red;
        let mut runner_fault = false;
        if let Some(v) = &vref {
            if self.verdict_of(v, "") == CiVerdict::Success {
                self.say_notice(&cidn::Notice::TreeAlreadyGreen {
                    tree: tree.clone(),
                    verdict_ref: v.clone(),
                });
                outcome = WaitOutcome::Green;
            }
        }
        if outcome != WaitOutcome::Green {
            // Dispatch the gating workflows on the batch ref; a refusal deletes the batch ref and fails.
            for w in self.cfg.ci_list() {
                let ok = self.dispatch(&w, &batch_ref, Vec::new(), Some(&sha));
                if !ok {
                    self.say_notice(&cidn::Notice::DispatchFailed {
                        workflow: w.clone(),
                        batch_ref: batch_ref.clone(),
                    });
                    let snap = self.batch_snapshot(&batch_ref);
                    if let Ok(dead) = ProvenDead::from_snapshot(&snap) {
                        self.delete_batch_ref(&dead);
                    } else if let Err(why) = ProvenDead::from_snapshot(&snap) {
                        self.say_batch_stays(&snap, why);
                    }
                    self.state.fault = true;
                    out.fault = true;
                    return out;
                }
            }
            let mut ci_cfg = self.cfg.ci_config();
            ci_cfg.wait_all = kept.len() == 1;
            ci_cfg.snapshot = Some({
                // A fresh reading, through a client of one's own over the
                // same forge and transport: the closure owns it, so it can
                // be called whenever the wait cancels.
                let batch_ref = batch_ref.clone();
                let git = self.git.clone();
                let repo = self.repo.clone();
                let api = connect(
                    self.api.forge().clone(),
                    self.http.clone(),
                    Some(Token::new(self.cfg.token.clone())),
                );
                let token = self.cfg.token.clone();
                Arc::new(move || {
                    let record_name = format!("{BATCHES_REFS}/{batch_ref}");
                    let head_name = format!("refs/heads/{batch_ref}");
                    let mut g = git.clone();
                    if token.is_empty() {
                        g = g
                            .env("GIT_CONFIG_COUNT", "0")
                            .env("GIT_CONFIG_SYSTEM", "/dev/null");
                    } else {
                        g = g
                            .env("GIT_CONFIG_COUNT", "1")
                            .env("GIT_CONFIG_SYSTEM", "/dev/null")
                            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                            .env(
                                "GIT_CONFIG_VALUE_0",
                                &format!("Authorization: token {token}"),
                            );
                    }
                    let one = |refname: &str| -> Option<String> {
                        let (code, out) = g.capture(&["ls-remote", "origin", refname]);
                        if code != 0 {
                            return None;
                        }
                        out.lines().find_map(|l| {
                            let mut f = l.split_whitespace();
                            match (f.next(), f.next()) {
                                (Some(sha), Some(r)) if r == refname && !sha.is_empty() => {
                                    Some(sha.to_owned())
                                }
                                _ => None,
                            }
                        })
                    };
                    let record_commit = one(&record_name);
                    let recorded = record_commit.as_deref().and_then(|c| recorded_of(&git, c));
                    let head = one(&head_name);
                    let runs = recorded
                        .as_deref()
                        .and_then(|s| ci::runs_on(&*api, &repo, s));
                    ci::BatchSnapshot::read(batch_ref.clone(), recorded, record_commit, head, runs)
                })
            });
            let sink: &dyn cidn::Sink = self.sink;
            let mut say = |n: cidn::Notice| {
                let _ = cidn::announce(sink, &n, None);
            };
            outcome = ci::wait_ci(
                &*self.api, &self.repo, &sha, &batch_ref, &ci_cfg, self.clock, &mut say,
            );
            self.state.ci_rc = outcome.code();
            if outcome == WaitOutcome::Red {
                match ci::settle_faults(
                    &*self.api,
                    &*self.http,
                    &self.repo,
                    &sha,
                    &batch_ref,
                    &ci_cfg,
                    self.clock,
                    &mut say,
                ) {
                    SettleOutcome::RunnerFault { last_red } => {
                        runner_fault = true;
                        self.state.last_red = last_red;
                    }
                    SettleOutcome::Verdict { rc } => {
                        outcome = rc;
                        self.state.ci_rc = rc.code();
                    }
                }
            }
            if outcome != WaitOutcome::Green && !runner_fault {
                self.state.last_red = ci::reasons_api(
                    &*self.api,
                    &self.repo,
                    &sha,
                    &batch_ref,
                    &self.cfg.ci_list(),
                );
            }
            // Red and judged, after the reasons were read: a run that outlasted the wait is cancelled, nobody
            // else does it. Never earlier: `settle_faults` reads a cancelled run without a failed job as a
            // verdict, and the text would name the jobs the queue cancelled itself.
            if outcome == WaitOutcome::Red && !runner_fault {
                let snap = self.batch_snapshot(&batch_ref);
                for notice in
                    ci::cancel_snapshot_runs(&*self.api, &self.repo, &snap, &self.cfg.ci_list())
                {
                    self.say_notice(&notice);
                }
            }
            if outcome == WaitOutcome::Green {
                let spec = format!("{sha}:refs/verdicts/{tree}");
                let _ = self.gitq_quiet(&["push", "-q", "origin", &spec]);
            }
        }

        if outcome != WaitOutcome::Green && !runner_fault {
            for w in self.cfg.shadow_list() {
                if !self.dispatch(&w, &batch_ref, Vec::new(), Some(&sha)) {
                    self.say_notice(&cidn::Notice::ShadowDispatchFailed {
                        workflow: w.clone(),
                        batch_ref: batch_ref.clone(),
                    });
                }
            }
        }

        if outcome == WaitOutcome::Green {
            self.clear_time_marks(&kept);
            let lrc = land(&self.cfg.land_cmd, &sha);
            self.delete_own_batch(&batch_ref);
            if lrc == 0 {
                self.say_notice(&cidn::Notice::BatchLanded {
                    sha: sha.clone(),
                    entries: kept.clone(),
                });
                self.batch.landed_cleanup_at(&kept, &built);
                out.kept.extend(kept.iter().cloned());
                return out;
            }
            if lrc == 3 {
                self.say_notice(&cidn::Notice::MainMoved);
                out.fold(self.process(&kept));
                return out;
            }
            self.say_notice(&cidn::Notice::LanderRefused { exit: lrc });
            self.state.fault = true;
            out.fault = true;
            return out;
        }

        self.delete_own_batch(&batch_ref);
        if runner_fault {
            // The re-run bound is spent: judged nothing, so the entry is set aside and the
            // line goes on rather than holding up what waits behind it.
            out.fold(self.no_verdict(&kept));
            return out;
        }
        if outcome == WaitOutcome::Timeout {
            self.say_notice(&cidn::Notice::CiTimedOut {
                sha: sha.clone(),
                seconds: self.cfg.ci_wait,
            });
            self.state.fault = true;
            out.fault = true;
            return out;
        }
        // Red: main may have taken the same content meanwhile.
        let _ = self.batch.fetch();
        if self.batch.drop_if_main_holds_at(&sha, &kept, &built) {
            out.kept.extend(kept.iter().cloned());
            return out;
        }
        // A ref alone that was pushed again while it was checked: what the checks say is about the old tip.
        if let ([entry], [Some(built)]) = (kept.as_slice(), built.as_slice()) {
            if self.batch.queue_sha(entry).is_some_and(|now| now != *built) {
                println!("queue: {entry} was pushed again while it was checked; it stays queued and its new tip is checked");
                return out;
            }
        }

        // Before every other reading of the red: what a time limit or a stop from outside ended judged nothing.
        match ci::unjudged_red_api(
            &*self.api,
            &self.repo,
            &sha,
            &batch_ref,
            &self.cfg.ci_list(),
        ) {
            Some(ci::Unjudged::TimeLimit { minutes }) => {
                out.fold(self.time_limited(&kept, minutes));
                return out;
            }
            Some(ci::Unjudged::Stopped) => {
                // Stopped from outside judges nothing, and gets the one retry the tree
                // repeat already promises: run it once more, marked the same way, so a
                // restart does not try three times. Only the second stop sets it aside
                // (halving a batch first), so a runner which keeps being killed never
                // holds up the line.
                println!(
                    "queue: the checks of {} were stopped from outside, which is no verdict",
                    kept.join(" ")
                );
                if !self.state.halving && !self.retried_before(&tree) {
                    self.mark_retried(&tree, &sha);
                    out.fold(self.process(&kept));
                    return out;
                }
                out.fold(self.no_verdict(&kept));
                return out;
            }
            None => {}
        }
        let logs = ci::red_transient_api(
            &*self.api,
            &self.repo,
            &sha,
            &batch_ref,
            &self.cfg.ci_list(),
        );
        // Once per tree, also over a restart of the queue: never a red a log calls a verdict.
        let halving = self.state.halving && kept.len() > 1;
        if logs != ci::RedLogs::Judged && !halving && !self.retried_before(&tree) {
            self.mark_retried(&tree, &sha);
            self.say_notice(&cidn::Notice::TransientRed { sha: sha.clone() });
            out.fold(self.process(&kept));
            return out;
        }
        if logs == ci::RedLogs::Judged {
            self.clear_time_marks(&kept);
        }
        let (_, main_tip) = self.git.capture(&["rev-parse", "origin/main"]);
        let main_tip = main_tip.trim().to_owned();
        if self.verdict_of(&main_tip, "main") == CiVerdict::Failure {
            let short: String = main_tip.chars().take(7).collect();
            self.say_notice(&cidn::Notice::MainRed {
                short,
                entries: kept.clone(),
            });
            self.state.main_red = true;
            // A log which was dropped or cannot be read says nothing about the sources: set
            // aside (halving a batch first) and go on, as after the repeat below.
            if logs != ci::RedLogs::Judged {
                out.fold(self.no_verdict(&kept));
                return out;
            }
            out.fault = true;
            return out;
        }
        if logs == ci::RedLogs::Unreadable {
            out.fold(self.no_verdict(&kept));
            return out;
        }
        if kept.len() == 1 {
            let workflows = self.state.last_red.clone();
            if !self
                .batch
                .reject(&kept[0], &cidn::Reason::Red { workflows })
            {
                self.state.fault = true;
                out.fault = true;
                out.refusals.push(kept[0].clone());
                return out;
            }
            out.aside.push(kept[0].clone());
            return out;
        }
        self.say_notice(&cidn::Notice::Bisecting { count: kept.len() });
        let half = kept.len() / 2;
        let first = kept[..half].to_vec();
        let second = kept[half..].to_vec();
        out.fold(self.process(&first));
        out.fold(self.process(&second));
        out
    }

    /// Nothing can be read about the failed checks of these entries, also at the second try. Several are halved;
    /// one alone is set aside as without a verdict, which is no judgement on it, and the line goes on: what has no
    /// verdict never holds up what is behind it. The status text says how often it was tried: a batch which was
    /// halved and then found unreadable alone was tried fewer times than one stopped twice.
    fn no_verdict(&mut self, kept: &[String]) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        if kept.len() > 1 {
            println!("queue: no verdict for {}: they are halved", kept.join(" "));
            let before = std::mem::replace(&mut self.state.halving, true);
            let half = kept.len() / 2;
            let first = kept[..half].to_vec();
            let second = kept[half..].to_vec();
            out.fold(self.process(&first));
            out.fold(self.process(&second));
            self.state.halving = before;
            return out;
        }
        let why = if self.state.halving {
            "no verdict, the change was not judged: nothing can be read about its failed checks, once, alone after halving; push it again"
        } else {
            "no verdict, the change was not judged: nothing can be read about its failed checks, twice, alone; push it again"
        };
        if !self.batch.set_aside(
            &kept[0],
            crate::batch::REASON_NO_VERDICT,
            cidf::StatusState::Error,
            why,
        ) {
            self.state.fault = true;
            out.fault = true;
            out.refusals.push(kept[0].clone());
            return out;
        }
        out.aside.push(kept[0].clone());
        out
    }

    /// The entries the lander would not land are taken out of the queue before anything is checked, so that one of
    /// them never holds up the others. Returns the entries left to check and
    /// those set aside; a refused set-aside is a refusal carried in the
    /// outcome, never a dropped batch: the other entries are still looked
    /// at. When the look itself cannot be made (`cant_look`), the round
    /// faults — and on `Cannot` the refusals and set-aside entries
    /// collected so far are kept and returned together with the fault,
    /// never dropped.
    fn set_aside_refused(
        &mut self,
        refs: Vec<String>,
    ) -> (Vec<String>, Vec<String>, Vec<String>, bool) {
        let Some(rules) = self.cfg.rules.clone() else {
            return (refs, Vec::new(), Vec::new(), false);
        };
        // read anew for every batch: a key added during a long run counts before a ref is set aside
        let Some(dir) = tempfile::tempdir().ok() else {
            return (Vec::new(), Vec::new(), Vec::new(), true);
        };
        let keys = match crate::landcheck::signers(&*self.http, &rules.signer_keys_url, dir.path())
        {
            Ok(file) => file,
            Err(why) => {
                println!("queue: the signatures cannot be looked at: {why}; nothing lands, the refs stay queued");
                return (Vec::new(), Vec::new(), Vec::new(), true);
            }
        };
        let Some(work) = tempfile::tempdir().ok() else {
            return (Vec::new(), Vec::new(), Vec::new(), true);
        };
        let git = self.git.clone();
        let repo = self.git.capture(&["rev-parse", "--absolute-git-dir"]).1;
        let repo = std::path::PathBuf::from(repo.trim());
        let mut left = Vec::new();
        let mut aside = Vec::new();
        let mut out_refusals: Vec<String> = Vec::new();
        for entry in refs {
            let Some(tip) = self.batch.queue_sha(&entry) else {
                continue;
            };
            match crate::landcheck::check(
                &git,
                &repo,
                work.path(),
                "origin/main",
                &tip,
                &rules,
                &keys,
            ) {
                Ok(_) => left.push(entry),
                Err(crate::landcheck::Refused::Commits(reasons)) => {
                    let why = format!(
                        "holds a commit which may not land: {}; push it again without",
                        reasons.last().map(String::as_str).unwrap_or_default()
                    );
                    if !self.batch.set_aside(
                        &entry,
                        crate::batch::REASON_SIGNATURE,
                        cidf::StatusState::Failure,
                        &why,
                    ) {
                        // The rename was refused: the entry stays queued. It
                        // rides as a refusal in the outcome and the round
                        // faults; the rest are still looked at.
                        self.state.fault = true;
                        out_refusals.push(entry.clone());
                        continue;
                    }
                    aside.push(entry);
                }
                Err(crate::landcheck::Refused::Cannot(why)) => {
                    println!(
                        "queue: the signatures cannot be looked at: {why}; the refs stay queued"
                    );
                    return (left, aside, out_refusals, true);
                }
            }
        }
        (left, aside, out_refusals, false)
    }

    /// The marks of [`TIMEOUT_REFS`], by this run or an earlier one: tip to the size of the smallest batch with it
    /// that ran into its time limit.
    fn time_marks(&self) -> std::collections::HashMap<String, usize> {
        let spec = format!("{TIMEOUT_REFS}/*");
        let (code, out) = self.gitq_capture(&["ls-remote", "origin", &spec]);
        let mut marks = std::collections::HashMap::new();
        if code == 0 {
            for line in out.lines() {
                let Some((tip, n)) = line
                    .split_once('\t')
                    .and_then(|(_, name)| name.strip_prefix(TIMEOUT_REFS))
                    .and_then(|rest| rest.strip_prefix('/'))
                    .and_then(|rest| rest.split_once('/'))
                else {
                    continue;
                };
                if let Ok(n) = n.parse::<usize>() {
                    let at = marks.entry(tip.to_owned()).or_insert(n);
                    *at = n.min(*at);
                }
            }
        }
        for (tip, n) in &self.state.timed_out {
            let at = marks.entry(tip.clone()).or_insert(*n);
            *at = *n.min(at);
        }
        marks
    }

    /// A check of these entries gave a verdict: a time limit before it is not in a row with one after it.
    fn clear_time_marks(&mut self, entries: &[String]) {
        let marks = self.time_marks();
        for entry in entries {
            if let Some(tip) = self.batch.queue_sha(entry) {
                if let Some(n) = marks.get(&tip) {
                    self.drop_time_mark(&tip, *n);
                }
            }
        }
    }

    fn drop_time_mark(&mut self, tip: &str, n: usize) {
        self.state.timed_out.remove(tip);
        let spec = format!(":{TIMEOUT_REFS}/{tip}/{n}");
        let _ = self.gitq_quiet(&["push", "-q", "origin", &spec]);
    }

    fn set_time_mark(&mut self, tip: &str, n: usize, before: Option<usize>) {
        if let Some(before) = before {
            if before != n {
                self.drop_time_mark(tip, before);
            }
        }
        self.state.timed_out.insert(tip.to_owned(), n);
        let spec = format!("+{tip}:{TIMEOUT_REFS}/{tip}/{n}");
        if self.gitq_quiet(&["push", "-q", "origin", &spec]) != 0 {
            eprintln!("{RUN_PREFIX}: cannot mark {tip} as ended by a time limit");
        }
    }

    /// The red of the batch is only time limits, so it judges nothing. Several entries stay queued for one more
    /// batch; a second time limit in a row halves them, and a half which runs into it is halved at once. An entry
    /// alone gets one more batch of its own and leaves the queue when that does not finish either.
    fn time_limited(&mut self, kept: &[String], minutes: Option<u64>) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        let marks = self.time_marks();
        let tips: Vec<(String, String)> = kept
            .iter()
            .filter_map(|e| self.batch.queue_sha(e).map(|t| (e.clone(), t)))
            .collect();
        let limit = minutes.map_or_else(|| "its time limit".to_owned(), |m| format!("{m} minutes"));
        if let ([entry], [(_, tip)]) = (kept, tips.as_slice()) {
            let before = marks.get(tip).copied();
            if before == Some(1) {
                let why = format!(
                    "did not finish in {limit} twice, alone; it judged nothing and is out of the queue"
                );
                if !self.batch.set_aside(
                    entry,
                    crate::batch::REASON_TIME_LIMIT,
                    cidf::StatusState::Error,
                    &why,
                ) {
                    // The rename was refused: keep the retry mark and report failure.
                    self.state.fault = true;
                    out.fault = true;
                    out.refusals.push(entry.clone());
                    return out;
                }
                self.drop_time_mark(tip, 1);
                out.aside.push(entry.clone());
                return out;
            }
            println!("queue: time limit: {entry} alone did not finish in {limit}; it stays queued and is tried once more");
            self.set_time_mark(tip, 1, before);
            return out;
        }
        let again = tips.iter().any(|(_, t)| marks.contains_key(t));
        for (_, tip) in &tips {
            self.set_time_mark(tip, kept.len(), marks.get(tip).copied());
        }
        let names = kept.join(" ");
        if !again {
            println!("queue: time limit: the checks of {names} did not finish in {limit}, which is no verdict; they stay queued and are tried once more");
            return out;
        }
        println!("queue: time limit again: {names} are halved to find the entry whose checks do not finish");
        let half = kept.len() / 2;
        let first = kept[..half].to_vec();
        let second = kept[half..].to_vec();
        out.fold(self.process(&first));
        out.fold(self.process(&second));
        out
    }

    /// Whether the red of this tree was run again before, by this run or an earlier one. A forge that does not
    /// answer leaves this run's own memory.
    fn retried_before(&self, tree: &str) -> bool {
        if self.state.retried.contains(tree) {
            return true;
        }
        let spec = format!("{RETRIED_REFS}/{tree}");
        let (code, out) = self.gitq_capture(&["ls-remote", "origin", &spec]);
        code == 0 && !out.trim().is_empty()
    }

    /// Written before the batch runs again, so that a queue stopped in between does not repeat it twice.
    fn mark_retried(&mut self, tree: &str, sha: &str) {
        self.state.retried.insert(tree.to_owned());
        let spec = format!("+{sha}:{RETRIED_REFS}/{tree}");
        if self.gitq_quiet(&["push", "-q", "origin", &spec]) != 0 {
            eprintln!("{RUN_PREFIX}: cannot mark the tree {tree} as run again");
        }
    }

    fn verdict_ref(&self, tree: &str) -> Option<String> {
        if tree.is_empty() {
            return None;
        }
        let spec = format!("refs/verdicts/{tree}");
        let (code, out) = self.gitq_capture(&["ls-remote", "origin", &spec]);
        if code != 0 {
            return None;
        }
        let sha = out
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().next())
            .unwrap_or("")
            .to_owned();
        if sha.is_empty() {
            None
        } else {
            Some(sha)
        }
    }
}

impl LockRun for QueueRun<'_> {
    fn waiting(&mut self) -> Vec<String> {
        if self.batch.fetch() != 0 {
            // The shell's process substitution ends on a failing fetch: an empty read.
            return Vec::new();
        }
        self.batch.waiting()
    }

    fn process(&mut self, refs: &[String]) -> bool {
        self.state.main_red = false;
        self.state.fault = false;
        self.isolate_and_process(refs).ok()
    }

    fn signature(&mut self) -> String {
        let (_, out) = self.git.capture(&["rev-parse", "origin/main"]);
        out.trim().to_owned()
    }

    fn gave_up(&mut self, refs: &[String]) {
        self.queue_gave_up(refs);
    }

    fn handover(&mut self, refs: &[String]) {
        self.queue_handover(refs);
    }

    fn active(&mut self, run_id: &str) -> bool {
        self.run_active(run_id)
    }

    fn say_unreadable_holder(&mut self, unreadable: &crate::lock::UnreadableLock) {
        let commit = &unreadable.commit;
        if commit.is_empty() {
            // A per-id lock: no commit was read for it, so the message
            // names the run whose lock it is, from the reason.
            println!(
                "queue: {why} (its end is not proven), so it stays; \
                 if you have proven yourself that its run stopped, delete it by its lease: \
                 git push origin --force-with-lease=refs/meta/queue-lock:<its-commit> :refs/meta/queue-lock",
                why = unreadable.why
            );
        } else {
            // The message always holds the full commit, for the shared lock
            // and for a held one alike.
            println!(
                "queue: the lock (commit {commit}) cannot be read ({why}; its end is not proven), so it stays; \
                 if you have proven yourself that its holder stopped, delete it by its lease: \
                 git push origin --force-with-lease=refs/meta/queue-lock:{commit} :refs/meta/queue-lock",
                why = unreadable.why
            );
        }
    }

    fn now(&mut self) -> i64 {
        crate::lock::env_now(&|n| std::env::var(n).ok())
    }

    fn say(&mut self, text: &str) {
        // The drain's own lines carry no `queue: ` yet (see lock.rs); say them as the shell's `say` does.
        println!("queue: {text}");
    }
}

/// `$QUEUE_LAND_CMD <sha>` through `sh -c '<cmd> "$1"' -- <sha>`, exit code as the shell reports it.
pub fn land(land_cmd: &str, sha: &str) -> i32 {
    match Command::new("sh")
        .args(["-c", &format!("{land_cmd} \"$1\""), "--", sha])
        .status()
    {
        Ok(s) => crate::gitproc::code_of(s),
        Err(_) => 127,
    }
}

/// `date -d "@<ts>" -Is` for the prune line: the commit time in ISO 8601 seconds in the local zone. Without a
/// zone database this falls back to UTC (`+00:00`), which the shell would also print there.
fn iso_of(ts: i64) -> String {
    // Epoch seconds to a civil date (days-from-civil), UTC.
    let days = ts.div_euclid(86400);
    let secs = ts.rem_euclid(86400);
    let (h, mi, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100 + yoe / 10000);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
}

/// `cidq run`: read the environment, configure the checkout, prune stale batches, then drain. Returns the
/// shell's exit code: the drain's (1 when another run holds the lock, 0 otherwise), so a busy lock says so on
/// stdout ([`cidn::Notice::AnotherRunWorking`]) exactly as the shell's last line does. A run whose forge did
/// not take the reason of a rejection exits 1 after its work, naming the entries.
pub fn run(get: &dyn Fn(&str) -> Option<String>) -> i32 {
    let cfg = match Config::from_env(get) {
        Ok(c) => c,
        Err(name) => {
            eprintln!("{}", crate::notice::missing_variable(RUN_PREFIX, name));
            return if name == IDENTITY { 2 } else { 1 };
        }
    };
    if let Some(line) = crate::notice::generator_without_lane(RUN_PREFIX, get) {
        eprintln!("{line}");
    }
    run_with(cfg, Path::new("."), &SystemClock)
}

/// [`run`] with an explicit checkout and clock, for the tests. The forge client is built from `cfg` over the
/// real HTTP client, as `land` builds it.
pub fn run_with(cfg: Config, dir: &Path, clock: &dyn Clock) -> i32 {
    let (api, http, repo) = match client_of(&cfg) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("{RUN_PREFIX}: {e}");
            return 1;
        }
    };
    let sink = cidn::ForgeStatusSink::new(clone_api(&*api, &cfg), repo.clone());
    let mut queue = QueueRun::new(dir, cfg.clone(), api, http, repo, &sink, clock);
    configure_checkout(&queue, dir);
    queue.prune_stale_batches();
    queue.prune_stale_reasons();
    let gitq = Gitq::in_dir(dir, &cfg.token);
    let code = crate::lock::queue_drain(&mut queue, &gitq, &cfg.run_id, cfg.hold_max);
    if code == 1 {
        queue.say_notice(&cidn::Notice::AnotherRunWorking);
    }
    let unwritten = queue.batch.unwritten_reasons();
    if !unwritten.is_empty() {
        eprintln!(
            "{RUN_PREFIX}: REJECTED WITHOUT A WRITTEN REASON: {}; the forge refused {}, so qbatch counts these against nobody",
            unwritten.join(" "),
            crate::batch::REASONS
        );
        return 1;
    }
    code
}

/// A second client over the same forge for the status sink. `cidf::Api` is not cloneable; a fresh `connect`
/// over a fresh HTTP client is the same client.
fn clone_api(_api: &dyn Api, cfg: &Config) -> Box<dyn Api> {
    match client_of(cfg) {
        Ok((api, _, _)) => api,
        Err(_) => connect(
            Forge::new(Kind::Forgejo, "http://127.0.0.1:1").expect("a forge"),
            Arc::new(Client::with(Settings::default())),
            None,
        ),
    }
}

/// The merged batch commit a record commit names, read from that commit's
/// message in this checkout: the first line is the commit, an optional
/// second line (`entries: <entry> <tip> ...`) follows it — nothing else,
/// or the record names nothing.
fn recorded_of(git: &Git, record_commit: &str) -> Option<String> {
    let (code, msg) = git.capture(&["log", "-1", "--format=%B", record_commit]);
    if code != 0 {
        return None;
    }
    let mut lines = msg.lines().filter(|l| !l.trim().is_empty());
    let sha = lines.next()?.trim();
    let is_full_sha = sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !is_full_sha {
        return None;
    }
    if let Some(extra) = lines.next() {
        if !extra.starts_with("entries:") {
            return None;
        }
    }
    if lines.next().is_some() {
        return None;
    }
    Some(sha.to_owned())
}

type ForgeClient = (Box<dyn Api>, Arc<dyn cidf::http::Http>, RepoId);

fn client_of(cfg: &Config) -> Result<ForgeClient, String> {
    let forge = Forge::new(Kind::Forgejo, &cfg.forge).map_err(|e| e.to_string())?;
    let repo = RepoId::parse(&cfg.repo).map_err(|e| e.to_string())?;
    let http: Arc<dyn cidf::http::Http> = Arc::new(Client::with(Settings {
        user_agent: concat!("cidq/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout: Duration::from_secs(60),
        redirects: Redirects::None,
        ..Settings::default()
    }));
    let api = connect(forge, http.clone(), Some(Token::new(cfg.token.clone())));
    Ok((api, http, repo))
}

fn configure_checkout(q: &QueueRun, _dir: &Path) {
    let g = &q.git;
    let _ = g.run(&["config", "user.name", &q.cfg.git_name]);
    let _ = g.run(&["config", "user.email", &q.cfg.git_email]);
    let _ = g.run(&["config", "commit.gpgsign", "false"]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| m.get(name).cloned()
    }

    #[test]
    fn missing_required_names_the_first_variable() {
        assert_eq!(Config::from_env(&env(&[])).unwrap_err(), "QUEUE_FORGE");
        assert_eq!(
            Config::from_env(&env(&[("QUEUE_FORGE", "f")])).unwrap_err(),
            "QUEUE_REPO"
        );
        assert_eq!(
            Config::from_env(&env(&[
                ("QUEUE_FORGE", "f"),
                ("QUEUE_REPO", "o/r"),
                ("QUEUE_TOKEN", ""),
            ]))
            .unwrap_err(),
            "QUEUE_TOKEN"
        );
    }

    #[test]
    fn defaults_are_the_shells() {
        let c = Config::from_env(&env(&[
            ("QUEUE_FORGE", "f"),
            ("QUEUE_REPO", "o/r"),
            ("QUEUE_TOKEN", "t"),
            ("QUEUE_LAND_CMD", "land"),
            ("QUEUE_GIT_NAME", "t"),
            ("QUEUE_GIT_EMAIL", "t@invalid"),
        ]))
        .unwrap();
        assert_eq!(c.ci_workflows, "ci.yml");
        assert_eq!(c.max_batch, 20);
        assert_eq!(c.ci_wait, 3600);
        assert_eq!(c.poll, 15);
        assert_eq!(c.attempt, 1);
        assert_eq!(c.hold_max, None);
        assert_eq!(c.batch_max_age, 21600);
        assert_eq!(
            c.automation_trailer,
            crate::batch::DEFAULT_AUTOMATION_TRAILER
        );
    }

    #[test]
    fn iso_of_spells_epoch_zero_in_utc() {
        assert_eq!(iso_of(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(iso_of(1704067200), "2024-01-01T00:00:00+00:00");
    }
}
