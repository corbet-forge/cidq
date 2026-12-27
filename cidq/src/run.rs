//! `cidq run`: the top-level orchestration of the push queue (the body of `queue.yml`).
//!
//! Port of `tools/queue/queue-run.sh` lines 1-30 and 359-534, wiring [`crate::lock`], [`crate::ci`] and
//! [`crate::batch`] behind one `cidq run`. The holder loop, batch building, CI polling and every notice line
//! are the already-built modules'; this module owns only what the shell kept in globals (`RETRIED`, `LAST_RED`,
//! `CI_RC`, `seq`, `KEPT`) as fields of [`RunState`], the `process`/`isolate_and_process` bisection, the verdict
//! reuse through `refs/verdicts/<tree>`, the batch clean-up, and the give-up/handover dispatches.
//!
//! Exit codes: 0 normally (including a give-up, a hand-over and finding another working run on the lock), 2 when
//! nothing says that anybody takes care of the queue ([`crate::lock::STRANDED`]), 1 on a missing required variable
//! or a rejection whose reason the forge did not take.
//! The lander is `$QUEUE_LAND_CMD`, invoked as `sh -c '<cmd> "$1"' -- <sha>` so an arbitrary command string with
//! arguments works exactly as the shell's `$QUEUE_LAND_CMD "$sha"`.
use crate::batch::{Batch, BatchConfig, BATCHES_REFS, TRIED, TRIED_HERE, UNENDED, UNENDED_HERE};
use crate::ci::{self, CiVerdict, Clock, SettleOutcome, SystemClock, WaitOutcome};
use crate::gitproc::Git;
use crate::lock::{Gitq, Holder, Run as LockRun};
use crate::verdict;
use cidf::connect;
use cidf::http::{Client, Settings};
use cidf::{Api, Forge, Kind, NewDispatch, RepoId, RunStatus, Token};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

/// How often a workflow dispatch is tried when the forge drops it, or the queue is read when that fails, and the
/// pause between tries.
const DISPATCH_TRIES: u32 = 3;
const DISPATCH_PAUSE: Duration = Duration::from_secs(5);
/// The pause between the tries of a read; none in the unit tests, which use the real client.
const READ_PAUSE: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    DISPATCH_PAUSE
};
/// Where it is marked that the red of a tree was run again: `<RETRIED_REFS>/<tree>`, pointing at the red batch.
const RETRIED_REFS: &str = "refs/queue-retried";
/// `<TIMEOUT_REFS>/<tip>/<n>`: the checks of a batch of `n` entries with this tip ran into their time limit and
/// nothing has judged it since. `n` is the smallest such batch: how far the halving has come, kept in the forge.
const TIMEOUT_REFS: &str = "refs/queue-timeouts";
/// The workflow whose runs are queue runs.
const QUEUE_WORKFLOW: &str = "queue.yml";
/// Where a fetch puts the branches of the batches.
const BATCHES_HERE: &str = "refs/remotes/origin/queue-batch/";
/// And main.
const MAIN_HERE: &str = "refs/remotes/origin/main";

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

/// What a refusal of the lander is called, in the reason and in the statuses.
const LANDER_REFUSED: &str = "the lander refused the green batch";

/// The environment of `cidq run` (`queue-run.sh:1-30`), read through `get`.
#[derive(Debug, Clone)]
pub struct Config {
    /// `QUEUE_DETACH`: a batch is started and left; a later run takes its result.
    pub detach: bool,
    /// `QUEUE_AFTER_RUN`: the run which started this one; it is waited for before the queue is read.
    pub after_run: Option<u64>,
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
    pub runner_labels: String,
    /// `QUEUE_DESK_URL`: the runner desk which says whether a failed job was lost with its machine; empty: no desk.
    pub desk_url: String,
    /// `QUEUE_REPEAT_LABELS`: the labels whose jobs may be run again on the desk's word.
    pub repeat_labels: String,
    pub poll: u64,
    pub run_id: String,
    pub attempt: u32,
    pub hold_max: Option<i64>,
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
        if nonempty(get, "QUEUE_CI_WAIT").is_some() {
            println!("queue: QUEUE_CI_WAIT is no longer used: the queue ends nothing for its age");
        }
        let runner_labels = nonempty(get, "QUEUE_RUNNER_LABELS").unwrap_or_default();
        let desk_url = nonempty(get, "QUEUE_DESK_URL").unwrap_or_default();
        let repeat_labels = nonempty(get, "QUEUE_REPEAT_LABELS").unwrap_or_default();
        let poll = num(get, "QUEUE_POLL", 15).max(1) as u64;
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
        // `QUEUE_BATCH_MAX_AGE` is read and ignored: batch clean-up no
        // longer looks at a commit's age, so the setting names nothing.
        if nonempty(get, "QUEUE_BATCH_MAX_AGE").is_some_and(|v| !v.trim().is_empty()) {
            eprintln!(
                "{RUN_PREFIX}: QUEUE_BATCH_MAX_AGE is ignored: a batch is cleaned up once its queue run is known finished and every run on it has ended"
            );
        }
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
        let detach = nonempty(get, "QUEUE_DETACH").is_some_and(|v| v.trim() != "0");
        let after_run = nonempty(get, "QUEUE_AFTER_RUN").and_then(|v| v.trim().parse().ok());
        Ok(Self {
            detach,
            after_run,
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
            runner_labels,
            desk_url,
            repeat_labels,
            poll,
            run_id,
            attempt,
            hold_max,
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
            network_pause: BatchConfig::default().network_pause,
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
            runner_labels: self
                .runner_labels
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            poll: Duration::from_secs(self.poll),
            token: Some(Token::new(self.token.clone())),
            snapshot: None,
            desk: None,
            left_for_repeat: None,
            wait_all: false,
            deadline: None,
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

/// A batch another run started and left: its record stands on the main of now, and every entry it names still waits
/// at the tip it was built from.
#[derive(Debug)]
struct OpenBatch {
    batch_ref: String,
    sha: String,
    record_commit: String,
    entries: Vec<String>,
    /// Its checks are still going, or cannot be read.
    going: bool,
    /// Every run of it has ended: it has a result to take.
    ended: bool,
}

/// An entry whose checks were red alone, at the tip they ran on.
#[derive(Debug)]
pub struct Red {
    entry: String,
    tip: String,
    workflows: String,
}

/// The state the shell kept in globals, one field per global.
#[derive(Debug, Default)]
pub struct RunState {
    /// A batch was started and left: this run makes no further one (`QUEUE_DETACH`).
    pub pending: bool,
    /// Set around the second run of a red which judged nothing: that one is waited for, as without `QUEUE_DETACH`.
    pub no_detach: bool,
    /// The last wait ran a lost job again and left (`QUEUE_DETACH`).
    pub left_for_repeat: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Trees already retried once for a transient red (`RETRIED`).
    pub retried: HashSet<String>,
    /// Tips whose batch ran into its time limit and was not judged since (`refs/queue-timeouts/*`).
    pub timed_out: std::collections::HashMap<String, usize>,
    /// What this run changed of the marks of [`UNENDED`]: the number, 0 where the mark is gone.
    pub unended: std::collections::HashMap<String, usize>,
    /// The batches this run waited for and has its answer about, also where the forge did not let them go.
    pub done_with: std::collections::HashSet<String>,
    /// A batch without a verdict is being halved.
    pub halving: bool,
    /// Main is red in this round: nobody is rejected, and there is nothing to run again by itself.
    pub main_red: bool,
    /// How many batches may still be made on the red main, while it is tried; what was tried on it in this round.
    pub red_main_tries: Option<u32>,
    pub tried: Vec<String>,
    /// The entries which were red alone in this round, rejected at its end.
    pub reds: Vec<Red>,
    /// The checks of a batch of this round were green.
    pub checks_work: bool,
    /// The commit of main this run checked itself last ([`QueueRun::check_main_again`]).
    pub main_checked: String,
    /// The last read of the queue failed, also at the last try.
    pub blind: bool,
    /// The tips which got no verdict in this drain for a reason outside them, and none since: the other
    /// entries go first. Emptied when main moves.
    pub lost: std::collections::HashSet<String>,
    /// The main tip `lost` belongs to.
    pub lost_main: String,
    /// The tips which change a workflow file and were in a batch no job of which started, each with whether it was
    /// tried alone since. They go behind the others and into no batch with them.
    pub unstarted: std::collections::HashMap<String, bool>,
    /// A job of a batch started in this drain, so there are runners.
    pub runners: bool,
    /// How many entries in a row were tried alone while nothing said that there are runners, and did not start.
    pub in_a_row: u32,
    /// The runners are taken for dead: this drain makes no more batches.
    pub runners_dead: bool,
    /// The tips which waited at any read of this run, and whether one of them has left the queue since.
    pub seen: std::collections::HashSet<String>,
    pub moved: bool,
    /// The one batch beyond the hold budget was made.
    pub over_budget: bool,
    /// A batch was not made for want of time: the run ends.
    pub out_of_time: bool,
    /// When the last wait for checks has to be over, once it is read.
    pub deadline: Option<i64>,
    /// How often this round rebuilt a batch because main had moved.
    pub rebuilds: u32,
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

/// The one private snapshot reader: reads a batch's record and head from
/// the forge (one `ls-remote`, the record commit fetched by its own
/// commit, the record read out of it) and assembles the snapshot in `ci`.
/// Owned by [`QueueRun`] and cloned into the `wait_ci` closure, so the
/// clean-up, the post-red cancel and that closure all read through it.
#[derive(Clone)]
struct SnapshotReader {
    git: Git,
    qgit: Git,
    api: Arc<dyn Api>,
    repo: RepoId,
}

/// How the clean-up lists batch heads and records: one `ls-remote` in
/// production, a supplied answer in the tests, so a failed listing is
/// injected at this seam and nowhere else.
#[derive(Clone)]
enum Listing {
    /// `git ls-remote` of the heads and records patterns.
    Real,
    /// The answer a test supplies: the lines a clean listing prints
    /// (valid refs first) and whether the listing then failed.
    Broken(String),
}

impl Listing {
    fn read(&self, git: &Git) -> (i32, String) {
        match self {
            Listing::Real => git.capture(&[
                "ls-remote",
                "origin",
                "refs/heads/queue-batch/*",
                &format!("{BATCHES_REFS}/*"),
            ]),
            Listing::Broken(out) => (1, out.clone()),
        }
    }
}

impl SnapshotReader {
    fn new(
        dir: &Path,
        api: &dyn Api,
        http: Arc<dyn cidf::http::Http>,
        repo: &RepoId,
        token: &str,
    ) -> Self {
        let mut qgit = Git::in_dir(dir);
        if token.is_empty() {
            qgit = qgit
                .env("GIT_CONFIG_COUNT", "0")
                .env("GIT_CONFIG_SYSTEM", "/dev/null");
        } else {
            qgit = qgit
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    &format!("Authorization: token {token}"),
                );
        }
        Self {
            git: Git::in_dir(dir),
            qgit,
            api: Arc::from(connect(
                api.forge().clone(),
                http,
                Some(Token::new(token.to_owned())),
            )),
            repo: repo.clone(),
        }
    }

    /// Read the snapshot of `batch_ref`: head and record from `listed`
    /// when a clean-up pass already listed them, else one `ls-remote` of
    /// both now. A record naming another branch is dropped by the
    /// assembly in `ci`: no record of this batch, no runs read.
    ///
    /// With `guard` (this run's own published record commit and sha) the
    /// guard is asked first, from the one `ls-remote` alone: a record
    /// ref standing elsewhere, or unreadable, gives a snapshot with no
    /// record and no runs — no foreign record commit is fetched and no
    /// runs are listed.
    fn read(
        &self,
        batch_ref: &str,
        listed: Option<(Option<String>, Option<String>)>,
    ) -> ci::BatchSnapshot {
        self.read_guarded(batch_ref, listed, None)
    }

    fn read_guarded(
        &self,
        batch_ref: &str,
        listed: Option<(Option<String>, Option<String>)>,
        guard: Option<(&str, &str)>,
    ) -> ci::BatchSnapshot {
        let (head, record_commit) = match listed {
            Some(pair) => pair,
            None => {
                let (code, out) = self.qgit.capture(&[
                    "ls-remote",
                    "origin",
                    &format!("refs/heads/{batch_ref}"),
                    &format!("{BATCHES_REFS}/{batch_ref}"),
                ]);
                let mut pair: (Option<String>, Option<String>) = (None, None);
                if code == 0 {
                    for line in out.lines() {
                        let mut parts = line.split_whitespace();
                        let (Some(sha), Some(name)) = (parts.next(), parts.next()) else {
                            continue;
                        };
                        if name == format!("refs/heads/{batch_ref}") {
                            pair.0 = Some(sha.to_owned());
                        } else if name == format!("{BATCHES_REFS}/{batch_ref}") {
                            pair.1 = Some(sha.to_owned());
                        }
                    }
                }
                pair
            }
        };
        // The guard first, from what is already held: a record ref that
        // does not stand at the published commit is not this run's
        // batch — no foreign commit is fetched and no runs are listed.
        let refused = match guard {
            Some((published, _)) => record_commit.as_deref() != Some(published),
            None => false,
        };
        if refused {
            return ci::BatchSnapshot::assembled_guarded(
                &*self.api,
                &self.repo,
                batch_ref.to_owned(),
                None,
                head,
                guard,
            );
        }
        let record = record_commit.and_then(|c| {
            let _ = self.qgit.run_quiet(&["fetch", "-q", "origin", &c]);
            recorded_of(&self.git, &c)
        });
        ci::BatchSnapshot::assembled_guarded(
            &*self.api,
            &self.repo,
            batch_ref.to_owned(),
            record,
            head,
            guard,
        )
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
    listing: Listing,
    /// The one snapshot reader, owned so the `wait_ci` closure can call
    /// it after `self` is borrowed mutably elsewhere in the round.
    reader: SnapshotReader,
    /// When this run began, in seconds since the epoch.
    began: i64,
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
            listing: Listing::Real,
            reader: SnapshotReader::new(dir, &*api, http.clone(), &repo, &cfg.token),
            cfg,
            state: RunState::new(),
            batch,
            api,
            http,
            repo,
            sink,
            clock,
            began: clock.epoch_secs(),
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
        self.gitq_git().capture(args)
    }

    /// The git `gitq_run`/`gitq_capture`/`gitq_quiet` ride on: the
    /// queue credential as one config env, no machine configuration.
    fn gitq_git(&self) -> Git {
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
        g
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

    /// `run_active`: the Actions run of this id may still be going — that is, neither a status that proves its
    /// end (`success`, `failure`, `cancelled`, `skipped`) was read. A 404 proves none.
    /// An unreadable or malformed answer and every other status keep the lock.
    pub fn run_active(&self, run_id: &str) -> bool {
        self.run_holder(run_id) != Holder::Ended
    }

    /// [`Self::run_active`] in full: whether the forge says the run works, has ended, or says nothing to rely on.
    /// The forge answers 404 also for a run this login cannot see. That says something only where the same login is
    /// shown this very run, which is one of the same repository.
    pub fn run_holder(&self, run_id: &str) -> Holder {
        let Ok(id) = run_id.parse::<u64>() else {
            return Holder::Unknown;
        };
        match self.api.run(&self.repo, id) {
            Ok(Some(run)) => match run.status {
                RunStatus::Success
                | RunStatus::Failure
                | RunStatus::Cancelled
                | RunStatus::Skipped => Holder::Ended,
                RunStatus::Running | RunStatus::Waiting => Holder::Active,
                _ => Holder::Unknown,
            },
            Ok(None) if self.sees_its_own_run() => Holder::Gone,
            Ok(None) | Err(_) => Holder::Unknown,
        }
    }

    fn sees_its_own_run(&self) -> bool {
        let id = self.cfg.run_id.parse::<u64>().ok();
        id.is_some_and(|id| matches!(self.api.run(&self.repo, id), Ok(Some(run)) if run.id == id))
    }

    /// The verdict of `sha` on `batch_ref` (`""`: every ref), as the shell's `verdict` words it:
    /// `success`/`failure`/`running`/`none`. An unreadable listing is `none`.
    fn verdict_of(&self, sha: &str, batch_ref: &str) -> CiVerdict {
        let runs = ci::runs_on(&*self.api, &self.repo, sha).unwrap_or_default();
        let scoped = ci::runs_of(&runs, batch_ref, &self.cfg.ci_list());
        let owned: Vec<cidf::Run> = scoped.into_iter().cloned().collect();
        ci::verdict(&owned, &self.cfg.ci_list())
    }

    /// Whether main's own checks on `base` are red. `None`: they cannot be read, one of them still goes, or one
    /// which main's push starts is not there yet, so nothing says whose fault a red batch on `base` is.
    fn main_is_red(&self, base: &str) -> Option<bool> {
        let list = self.cfg.ci_list();
        let all = ci::runs_on(&*self.api, &self.repo, base)?;
        let runs: Vec<cidf::Run> = ci::runs_of(&all, "main", &list)
            .into_iter()
            .cloned()
            .collect();
        // Or the queue found main red itself, see [`Self::check_main_again`], or its last check gave no answer.
        if ci::main_failed(&all, &list) || ci::batch_red(&all, &list) {
            return Some(true);
        }
        // A push made with a workflow's own token starts nothing, whatever a file declares: what the queue landed
        // itself was checked before, as this tree.
        let landed_green = || {
            self.verdict_ref(&self.tree_of(base))
                .and_then(|sha| ci::runs_on(&*self.api, &self.repo, &sha))
                .is_some_and(|runs| ci::batch_green(&runs, &list))
        };
        let ended = |workflow: &String| {
            let mut of = runs.iter().filter(|r| r.workflow == *workflow).peekable();
            match of.peek() {
                Some(_) => of.all(|r| ci::is_finished(&r.status)),
                // What main's push does not start, main never shows: it is not waited for.
                None => !crate::workflow::main_starts(&self.git, base, workflow) || landed_green(),
            }
        };
        list.iter().all(ended).then_some(false)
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
            &format!("{UNENDED}/*"),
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
                            .or_else(|| name.strip_prefix(UNENDED))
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

    /// The snapshot of `batch_ref` from the one reader: `listed` is the
    /// pair a clean-up pass already listed, `None` lists head and record
    /// now. The clean-up, the post-red cancel and the `wait_ci` closure
    /// all read through [`SnapshotReader`].
    fn snapshot(
        &self,
        batch_ref: &str,
        listed: Option<(Option<String>, Option<String>)>,
    ) -> ci::BatchSnapshot {
        self.reader.read(batch_ref, listed)
    }

    /// [`Self::snapshot`] under this run's own-batch guard.
    fn snapshot_guarded(
        &self,
        batch_ref: &str,
        published_commit: &str,
        published_sha: &str,
    ) -> ci::BatchSnapshot {
        if published_commit.is_empty() {
            return ci::BatchSnapshot::assembled_guarded(
                &*self.api,
                &self.repo,
                batch_ref.to_owned(),
                None,
                None,
                Some((published_commit, published_sha)),
            );
        }
        self.reader
            .read_guarded(batch_ref, None, Some((published_commit, published_sha)))
    }

    /// The record for a batch this run just built, message first line the
    /// merged batch commit, second the batch branch it belongs to, third
    /// `entries: <entry> <tip> ...` for the entries it was built from,
    /// each with the tip it was built from (`-` where none was read). Its
    /// parent is `base`, the main commit the batch was built on: the
    /// lander lands on no other. `None` when it cannot be made.
    fn record_commit(
        &self,
        base: &str,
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
        let message = format!("{sha}\nbranch: {batch_ref}\nentries:{entries}");
        let (code, out) = self.git.capture(&[
            "-c",
            "user.name=queue-record",
            "-c",
            "user.email=queue-record@invalid",
            "commit-tree",
            tree,
            "-p",
            base,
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

    /// `cancel_orphans` for this run: read the heads after the listing, as the shell does.
    fn cancel_orphans_now(&self) {
        for notice in ci::cancel_orphans(&*self.api, &self.repo, &|| self.heads()) {
            self.say_notice(&notice);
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

    fn say_line(&self, line: &str) {
        self.sink.say(line);
    }

    fn say_batch_stays(&self, batch_ref: &str, why: &str, head: Option<&str>) {
        self.say_line(&format!("queue: the batch ref {batch_ref} stays: {why}"));
        let Some(commit) = head else {
            return;
        };
        let proven =
            format!("if you have proven yourself that no run of {batch_ref} matters any more");
        let branch = format!("--force-with-lease=refs/heads/{batch_ref}:{commit}");
        let tree = self.tree_of_batch(commit);
        // The branch may be all that tells of a red: it goes together with an older green, never before it.
        self.say_line(&match tree.map(|tree| (self.green_of(&tree), tree)) {
            Some((Some(None), _)) => format!(
                "queue: {proven}, delete it by its lease: git push origin {branch} :refs/heads/{batch_ref}"
            ),
            Some((Some(Some(green)), tree)) => format!(
                "queue: refs/verdicts/{tree} still calls its content green, and without the branch nothing may tell of a red: \
                 {proven}, delete that green first and the branch with it, both or neither: git push --atomic origin \
                 --force-with-lease=refs/verdicts/{tree}:{green} {branch} :refs/verdicts/{tree} :refs/heads/{batch_ref}"
            ),
            Some((None, _)) | None => format!(
                "queue: do not delete {batch_ref} now: whether a refs/verdicts/<tree> still calls its content green cannot be read; the next run looks again"
            ),
        });
    }

    /// The tree of a commit on the branch of a batch, fetched where it is not here. `None`: it cannot be read.
    fn tree_of_batch(&self, sha: &str) -> Option<String> {
        let here = self.git.succeeds_quietly(&format!("{sha}^{{tree}}"));
        if !here && self.gitq_quiet(&["fetch", "-q", "--no-tags", "origin", sha]) != 0 {
            return None;
        }
        Some(self.tree_of(sha)).filter(|tree| !tree.is_empty())
    }

    /// The one line for this run's own batch when the record read is
    /// not the one this run published: nothing is cancelled, nothing
    /// is deleted.
    fn say_not_published(&self, batch_ref: &str) {
        self.say_line(&ci::not_published_line(batch_ref));
    }

    /// The owner question of a clean-up pass: the queue run that made
    /// this batch is known to the forge as finished, and it is not this
    /// run. `None`: a reason the batch stays, printed by the caller.
    /// This run's own batch is judged in `cleanup_batch` by the record
    /// and sha this run published, never by this question.
    fn owner_finished(&self, batch_ref: &str) -> Option<&'static str> {
        let Some(owner) = batch_owner(batch_ref) else {
            return Some("no queue run made its name, so it is not ours to clean");
        };
        if owner.to_string() == self.cfg.run_id {
            return Some("this run owns it and has not finished with it here");
        }
        match self.api.run(&self.repo, owner) {
            Ok(Some(run)) if run.workflow == QUEUE_WORKFLOW && ci::is_finished(&run.status) => None,
            // A finished run of another workflow proves nothing about the
            // queue run that made this batch: it is not known finished.
            _ => Some("its queue run is not known to the forge as finished, so it stays"),
        }
    }

    /// A branch of a finished queue run which left no record: it goes when no run on it goes and it is not all that
    /// tells of a red. What cannot be read keeps it.
    fn delete_recordless(&self, batch_ref: &str, head: Option<&str>) {
        let Some(head) = head else {
            return;
        };
        let idle = ci::runs_on(&*self.api, &self.repo, head).is_some_and(|runs| {
            !runs
                .iter()
                .any(|r| r.git_ref == batch_ref && !ci::is_finished(&r.status))
        });
        if !idle || !self.no_green_behind(head) {
            self.say_batch_stays(
                batch_ref,
                "the queue has no record of it, and a run on it goes or what it tells cannot be read",
                Some(head),
            );
            return;
        }
        self.say_line(&format!("queue: cleaning up the batch refs of {batch_ref}"));
        if !self.delete_refs(&[(format!("refs/heads/{batch_ref}"), head)]) {
            self.say_line(&format!(
                "queue: the leased delete of {batch_ref} failed, so the batch stays"
            ));
        }
    }

    /// A rejected entry's ref goes once its work is kept somewhere else, or once a later commit of its topic which
    /// changes at least the same files is on main; else it stays, however old.
    fn cleanup_rejected(&self) {
        if self.batch.fetch() != 0 {
            return;
        }
        let landed = self.landed_by_merge();
        for (name, sha) in self.rejected() {
            if self.kept_elsewhere(&name, &sha) {
                self.delete_rejected(&name, &sha, "its work is on main or on another branch");
            } else if let Some((_, _, tip)) = landed
                .iter()
                .find(|(topic, base, tip)| *topic == name && self.replaces(base, tip, &sha))
            {
                let why = format!("{tip} of the same topic is on main");
                self.delete_rejected(&name, &sha, &why);
            }
        }
    }

    /// The rejected entries here: name and commit.
    fn rejected(&self) -> Vec<(String, String)> {
        let (code, out) = self.git.capture(&[
            "for-each-ref",
            "--format=%(objectname) %(refname:strip=4)",
            "refs/remotes/origin/queue-rejected/",
        ]);
        if code != 0 {
            return Vec::new();
        }
        out.lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(sha, name)| (name.to_owned(), sha.to_owned()))
            .collect()
    }

    /// The entries main took by a merge of the queue: topic, the main commit merged into and the commit handed in.
    fn landed_by_merge(&self) -> Vec<(String, String, String)> {
        let (code, out) = self
            .git
            .capture(&["log", "--merges", "--format=%P%x09%s", MAIN_HERE]);
        if code != 0 {
            return Vec::new();
        }
        out.lines()
            .filter_map(|line| line.split_once('\t'))
            .filter_map(|(parents, subject)| {
                let topic = subject.strip_prefix("queue: ")?;
                let (base, tip) = parents.split_once(' ')?;
                Some((topic.to_owned(), base.to_owned(), tip.to_owned()))
            })
            .collect()
    }

    /// Whether `tip`, on main now and brought there onto `base`, was written after the rejected `sha`, is no part of
    /// it, and changes every file `sha` changes. A name used again for other work, or only a part handed in again,
    /// replaces nothing.
    fn replaces(&self, base: &str, tip: &str, sha: &str) -> bool {
        let written = |commit: &str| {
            let (code, out) = self.git.capture(&["log", "-1", "--format=%ct", commit]);
            (code == 0)
                .then(|| out.trim().parse::<i64>().ok())
                .flatten()
        };
        !self
            .git
            .succeeds(&["merge-base", "--is-ancestor", tip, sha])
            && matches!((written(tip), written(sha)), (Some(new), Some(old)) if new > old)
            && matches!(
                (self.files_changed(MAIN_HERE, sha), self.files_changed(base, tip)),
                (Some(old), Some(new)) if !old.is_empty() && old.is_subset(&new)
            )
    }

    /// The files `tip` changed since it parted from `base`; `None` where git cannot say.
    fn files_changed(&self, base: &str, tip: &str) -> Option<std::collections::BTreeSet<String>> {
        let range = format!("{base}...{tip}");
        let (code, out) =
            self.git
                .capture(&["diff", "--name-only", "--no-renames", "-z", &range, "--"]);
        (code == 0).then(|| {
            out.split('\0')
                .map(str::trim_end)
                .filter(|file| !file.is_empty())
                .map(str::to_owned)
                .collect()
        })
    }

    /// The entries of a batch which landed replace what was rejected under their names before.
    fn drop_replaced(&self, base: &str, entries: &[String], built: &[Option<String>]) {
        for (name, sha) in self.rejected() {
            let tip = entries
                .iter()
                .zip(built)
                .find(|(entry, _)| **entry == name)
                .and_then(|(_, tip)| tip.as_deref());
            if let Some(tip) = tip.filter(|tip| self.replaces(base, tip, &sha)) {
                let why = format!("{tip} of the same topic is on main");
                self.delete_rejected(&name, &sha, &why);
            }
        }
    }

    fn delete_rejected(&self, name: &str, sha: &str, why: &str) {
        let refname = format!("refs/heads/queue-rejected/{name}");
        if self.delete_refs(&[(refname, sha)]) {
            self.say_line(&format!(
                "queue: queue-rejected/{name} ({sha}) is removed: {why}"
            ));
        }
    }

    /// Whether another branch holds `sha` (not one which goes by itself), or merging it into main, or into the entry
    /// handed in again, would change nothing there, byte for byte.
    fn kept_elsewhere(&self, name: &str, sha: &str) -> bool {
        let (code, holders) = self.git.capture(&[
            "for-each-ref",
            "--contains",
            sha,
            "--format=%(refname:strip=3)",
            "refs/remotes/origin/",
        ]);
        if code != 0 {
            return false;
        }
        let holds = |branch: &str| {
            branch != "HEAD"
                && !branch.starts_with("queue-rejected/")
                && !branch.starts_with("queue-batch/")
        };
        if holders.lines().any(holds) {
            return true;
        }
        let again = format!("refs/remotes/origin/queue/{name}");
        [MAIN_HERE, again.as_str()].iter().any(|upstream| {
            let tree = format!("{upstream}^{{tree}}");
            let (there, has) = self.git.capture(&["rev-parse", "--verify", "-q", &tree]);
            if there != 0 {
                return false;
            }
            let (code, merged) = self
                .git
                .capture(&["merge-tree", "--write-tree", upstream, sha]);
            code == 0 && merged.lines().next() == Some(has.trim())
        })
    }

    /// Clean up the batches left behind, for every batch name found in
    /// heads or records. Only while this run holds the queue lock: the
    /// caller is the holder loop. One `ls-remote` reads heads and records
    /// together; when it fails, say so and do nothing at all, however
    /// valid what it printed already looks.
    pub(crate) fn cleanup_batches(&self) {
        let gitq = self.gitq_git();
        let (code, out) = self.listing.read(&gitq);
        if code != 0 {
            self.say_line("queue: the batch refs cannot be listed, so no batch is cleaned up");
            return;
        }
        let mut listed: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
        for line in out.lines() {
            let mut parts = line.split_whitespace();
            let (Some(sha), Some(name)) = (parts.next(), parts.next()) else {
                continue;
            };
            if let Some(batch_ref) = name.strip_prefix("refs/heads/") {
                listed.entry(batch_ref.to_owned()).or_default().0 = Some(sha.to_owned());
            } else if let Some(batch_ref) = name.strip_prefix(&format!("{BATCHES_REFS}/")) {
                listed.entry(batch_ref.to_owned()).or_default().1 = Some(sha.to_owned());
            }
        }
        for (batch_ref, (head, record_commit)) in listed {
            self.cleanup_batch(&batch_ref, head, record_commit, None);
        }
    }

    /// The four questions for one batch, in order; the first "no" keeps
    /// everything and is printed with its reason. Going runs are
    /// cancelled (only runs matching the record) and the batch stays
    /// for the next pass. A head without a record stays, with the
    /// operator's leased delete whenever the head is known. `own` is
    /// the snapshot of this run's own batch, which `delete_own_batch`
    /// has proved to be the one this run published.
    fn cleanup_batch(
        &self,
        batch_ref: &str,
        head: Option<String>,
        record_commit: Option<String>,
        own: Option<&ci::BatchSnapshot>,
    ) {
        // (a) The queue run that owns it is known finished; not this run.
        // This run's own batch needs no owner question: this run has
        // finished waiting on it, and its caller has proved the record.
        if own.is_none() {
            if let Some(why) = self.owner_finished(batch_ref) {
                self.say_batch_stays(batch_ref, why, head.as_deref());
                return;
            }
        }
        // A batch which was started and left waits for its result: it is no leftover.
        if own.is_none() {
            if let (Some(head), Some(record)) = (&head, &record_commit) {
                let main = self
                    .git
                    .capture(&["rev-parse", "--verify", "-q", MAIN_HERE])
                    .1;
                if self.open_at(batch_ref, head, record, main.trim()).is_some() {
                    self.say_batch_stays(batch_ref, "it waits for its result", Some(head));
                    return;
                }
            }
        }
        // (b) The record can be read, and it names this batch. The one
        // reader drops a record naming another branch (a legacy record,
        // naming no branch, is kept whole for the rule below), so none
        // of the three readers of a snapshot (clean-up, post-red
        // cancel, the wait's closure) can act on another branch's.
        let Some(record_commit) = record_commit else {
            self.delete_recordless(batch_ref, head.as_deref());
            return;
        };
        let supplied;
        let snap = match own {
            Some(snap) => snap,
            None => {
                supplied = self.snapshot(batch_ref, Some((head.clone(), Some(record_commit))));
                &supplied
            }
        };
        let Some(record) = snap.record() else {
            self.say_batch_stays(
                batch_ref,
                "its record cannot be read, so it stays",
                head.as_deref(),
            );
            return;
        };
        if record.sha.is_empty() {
            self.say_batch_stays(
                batch_ref,
                "its record names no commit, so it stays",
                head.as_deref(),
            );
            return;
        }
        // (c) The head is the recorded commit, or the head is absent.
        if head.as_deref().is_some_and(|h| h != record.sha) {
            self.say_batch_stays(
                batch_ref,
                "the batch head moved off the recorded commit",
                head.as_deref(),
            );
            return;
        }
        // (d) Every run on the batch's ref is finished, whatever sha it
        // is on. A legacy record proves nothing here either: it is
        // cleaned only when no run on the branch is unfinished and the
        // record is older than a day (below); otherwise it stays with
        // the operator's line, and nothing is cancelled for it.
        let Some(runs) = snap.runs() else {
            self.say_batch_stays(
                batch_ref,
                "the runs of the batch cannot be read, so it stays",
                head.as_deref(),
            );
            return;
        };
        let going: Vec<&cidf::Run> = runs
            .iter()
            .filter(|r| r.git_ref == batch_ref && !ci::is_finished(&r.status))
            .collect();
        if snap.legacy() {
            if going.is_empty() && self.record_older_than_a_day(&record.commit) {
                // Older than a day, head and record named alike, and
                // no run on the branch unfinished: clean it like the
                // others, leased on the commits read.
            } else {
                self.say_batch_stays(
                    batch_ref,
                    "its record was written before it named its branch, so it stays",
                    head.as_deref(),
                );
                return;
            }
        } else if !going.is_empty() {
            let said = ci::cancel_snapshot_runs(&*self.api, &self.repo, snap, &self.cfg.ci_list());
            for notice in &said {
                self.say_notice(notice);
            }
            if said.is_empty() {
                let names: Vec<String> = going.iter().map(|r| r.id.to_string()).collect();
                self.say_line(&format!(
                    "queue: the batch ref {batch_ref} stays: run {} on it is still going and matches no dispatch of the record",
                    names.join(" ")
                ));
            } else {
                self.say_line(&format!(
                    "queue: the batch ref {batch_ref} stays: a cancel was asked for its going runs, see above; the next pass deletes it once they have finished"
                ));
            }
            return;
        }
        if own.is_none() && !self.no_green_behind(&record.sha) {
            self.say_batch_stays(
                batch_ref,
                "it was not green, or cannot be read, and an older green of its tree is not deleted",
                head.as_deref(),
            );
            return;
        }
        // Head and record go together or not at all, each leased on the
        // commit just read: one moved since then keeps both.
        self.say_line(&format!("queue: cleaning up the batch refs of {batch_ref}"));
        let mut refs = vec![(
            format!("{BATCHES_REFS}/{batch_ref}"),
            record.commit.as_str(),
        )];
        if let Some(head) = &head {
            refs.push((format!("refs/heads/{batch_ref}"), head));
        }
        if !self.delete_refs(&refs) {
            self.say_line(&format!(
                "queue: the leased delete of {batch_ref} failed, so the batch stays"
            ));
        }
    }

    /// Whether the record commit is older than 24 hours by the committer
    /// date the forge holds for it. An unreadable date is not old.
    fn record_older_than_a_day(&self, record_commit: &str) -> bool {
        let (code, out) = self
            .git
            .capture(&["log", "-1", "--format=%ct", record_commit]);
        if code != 0 {
            return false;
        }
        let Ok(at) = out.trim().parse::<i64>() else {
            return false;
        };
        self.clock.epoch_secs() - at > 24 * 60 * 60
    }

    /// For the tests only: make the clean-up's listing of batch heads
    /// and records fail after printing `out` (valid refs first), so a
    /// failed listing is chosen here and nowhere else.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn break_listing(&mut self, out: String) {
        self.listing = Listing::Broken(out);
    }

    /// Delete every one of `refs` (name, the commit it must stand at) in one push, or none.
    fn delete_refs(&self, refs: &[(String, &str)]) -> bool {
        let mut args = vec!["push".to_owned(), "-q".to_owned(), "--atomic".to_owned()];
        args.extend(
            refs.iter()
                .map(|(name, commit)| format!("--force-with-lease={name}:{commit}")),
        );
        args.push("origin".to_owned());
        args.extend(refs.iter().map(|(name, _)| format!(":{name}")));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.gitq_quiet(&args) == 0
    }

    /// Delete the batch this very run just built and checked, through
    /// the same clean-up for its own name: the record commit and the
    /// sha this run published prove ownership, so a record rewritten
    /// since (another commit, another sha) cancels and deletes
    /// nothing. The guard comes first, from what this run already holds
    /// or from one `ls-remote`: a record that is missing or not the
    /// published one gives the one line, with no foreign record fetched
    /// and no runs listed, and nothing else happens. A batch that still
    /// passes is cleaned from the snapshot just read.
    fn delete_own_batch(&self, batch_ref: &str, published_commit: &str, published_sha: &str) {
        let snap = self.snapshot_guarded(batch_ref, published_commit, published_sha);
        if !snap.published(published_commit, published_sha) {
            self.say_not_published(batch_ref);
            return;
        }
        self.cleanup_batch(
            batch_ref,
            snap.head().map(str::to_owned),
            snap.record().map(|r| r.commit.clone()),
            Some(&snap),
        );
    }

    /// `own_red` for one entry: its exact tip's newest gating run outside the batches failed. An unreadable
    /// listing is no verdict (`false`), as the shell's `jq -e` over nothing is.
    fn own_red_entry(&mut self, entry: &str) -> bool {
        let Some(sha) = self.batch.queue_sha(entry) else {
            return false;
        };
        ci::own_red_api(&*self.api, &self.repo, &sha, &self.cfg.ci_list()).unwrap_or(false)
    }

    /// Whether this tip got no verdict in this drain for a reason outside it.
    fn unjudged(&self, tip: &str) -> bool {
        self.state.lost.contains(tip) || self.state.unstarted.contains_key(tip)
    }

    /// The tips a final status goes on: `refs`, and every other entry which waits, also where the batch was too small
    /// to hold it: nobody comes back to any of them by itself.
    fn all_waiting(&mut self, refs: &[String]) -> Vec<String> {
        let (_, waiting) = self.git.capture(&[
            "for-each-ref",
            "--format=%(refname:strip=4)",
            "refs/remotes/origin/queue/",
        ]);
        let mut entries = refs.to_vec();
        entries.extend(
            waiting
                .lines()
                .map(str::to_owned)
                .filter(|e| !refs.contains(e)),
        );
        // What main holds and only its ref could not be deleted has its status already.
        entries.retain(|e| !self.batch.main_holds_ref(e));
        entries
            .iter()
            .filter_map(|e| self.batch.queue_sha(e))
            .collect()
    }

    /// `queue_gave_up REF...`. `false`: a follow-up run was due and did not start.
    pub fn queue_gave_up(&mut self, refs: &[String]) -> bool {
        // The shell's `${LAST_RED:-unknown}`: an unset or empty LAST_RED reads as `unknown`.
        let red = if self.state.last_red.is_empty() {
            "unknown".to_owned()
        } else {
            self.state.last_red.clone()
        };
        let tips = self.all_waiting(refs);
        // Reads which the forge refused or could not serve are no fault of the entries: the run is red, nothing is
        // said about them, and one follow-up run looks again.
        if crate::reach::waits() && crate::reach::failed() > 0 {
            self.say_line(&format!(
                "queue: the forge did not serve what the queue asked ({red}): the entries stay queued"
            ));
            // not "in batch": no batch holds them now
            let status = cidn::Status {
                state: cidf::StatusState::Pending,
                description: format!(
                    "still queued: the forge did not serve what the queue asked (run {})",
                    self.cfg.run_id
                ),
                target_url: None,
            };
            for sha in &tips {
                if self.sink.set_status(sha, &status).is_err() {
                    self.say_line(&format!("queue: could not set the status of {sha}"));
                }
            }
            if self.cfg.attempt < 2 {
                let attempt = (self.cfg.attempt + 1).to_string();
                if !self.dispatch(
                    "queue.yml",
                    "main",
                    vec![("attempt".to_owned(), attempt)],
                    None,
                ) {
                    self.say_notice(&cidn::Notice::FollowUpDispatchFailed);
                }
            }
            return false;
        }
        // An entry which got no verdict is a fault of this run, also where a later round saw nothing but the
        // red main.
        let unjudged = tips.iter().any(|sha| self.unjudged(sha));
        if self.state.main_red && !self.state.fault && !unjudged {
            self.say_notice(&cidn::Notice::MainRedNoFollowUp { red: red.clone() });
            let tried = match self.state.tried.join(", then ") {
                none if none.is_empty() => "nothing which was not red on it before".to_owned(),
                some => some.chars().take(cidn::GAVE_UP_RED_CHARS).collect(),
            };
            self.set_statuses(
                &tips,
                &format!(
                    "main is red; tried on it: {tried}. Not rejected, still queued; the next push tries again (run {})",
                    self.cfg.run_id
                ),
            );
        } else if red == format!("{LANDER_REFUSED} with exit 1") {
            // It refused and did not fail: the same refs on the same main can only be refused again.
            self.say_line(&format!(
                "queue: {red}: no follow-up run; the next push tries again"
            ));
            self.set_statuses(
                &tips,
                &format!("still queued, not landed: {red}; the next push tries again"),
            );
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
                // Nobody comes back to these entries by itself: the status is their final one.
                self.set_statuses(
                    &tips,
                    &format!(
                        "still queued, not landed ({red}), and no follow-up run could be started; the next push starts one"
                    ),
                );
                return false;
            }
        } else {
            self.say_notice(&cidn::Notice::FailedTwice { red: red.clone() });
            let run_num: u64 = self.cfg.run_id.parse().unwrap_or(0);
            for sha in &tips {
                self.say_status(
                    sha,
                    &cidn::Notice::GaveUp {
                        red: red.clone(),
                        run: run_num,
                    },
                );
            }
        }
        true
    }

    /// A final status in the queue's own words.
    fn set_statuses(&self, tips: &[String], description: &str) {
        let status = cidn::Status {
            state: cidf::StatusState::Failure,
            description: description.to_owned(),
            target_url: None,
        };
        for sha in tips {
            if self.sink.set_status(sha, &status).is_err() {
                self.say_line(&format!("queue: could not set the status of {sha}"));
            }
        }
    }

    /// `queue_handover REF...`. `false`: the fresh run did not start.
    pub fn queue_handover(&mut self, refs: &[String]) -> bool {
        if self.dispatch(
            "queue.yml",
            "main",
            vec![("attempt".to_owned(), "1".to_owned())],
            None,
        ) {
            self.say_notice(&cidn::Notice::FreshRunDispatched {
                entries: refs.to_vec(),
            });
            return true;
        }
        self.say_notice(&cidn::Notice::FreshRunDispatchFailed);
        let run_num: u64 = self.cfg.run_id.parse().unwrap_or(0);
        for sha in self.all_waiting(refs) {
            self.say_status(&sha, &cidn::Notice::HandoverFailed { run: run_num });
        }
        false
    }

    /// `isolate_and_process REF...`: refs known red on their own tip go each alone after the batch.
    ///
    /// Entries of batches whose checks did not end in time ([`UNENDED`]) come after all others, those with the fewest
    /// such batches first, and never in a batch as large as that again: each run gets nearer to the one which hangs.
    pub fn isolate_and_process(&mut self, refs: &[String]) -> RoundOutcome {
        let unended = self.unended();
        let mut groups: BTreeMap<usize, Vec<String>> = Default::default();
        for r in refs {
            let tip = self.batch.queue_sha(r);
            let n = tip.and_then(|t| unended.get(&t).copied()).unwrap_or(0);
            groups.entry(n).or_default().push(r.clone());
        }
        let mut out = RoundOutcome::default();
        for (n, group) in groups {
            out.fold(match group.len() {
                _ if n == 0 => self.isolate_and_process_ended(&group),
                1 => self.process(&group),
                _ => self.halve(&group),
            });
        }
        out
    }

    fn isolate_and_process_ended(&mut self, refs: &[String]) -> RoundOutcome {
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
    ///
    /// Entries which may be why no job of a batch started are not batched with others: each goes alone, once.
    pub fn process(&mut self, refs_in: &[String]) -> RoundOutcome {
        let mut together = Vec::new();
        let mut alone = Vec::new();
        for entry in refs_in {
            let tip = self.batch.queue_sha(entry);
            match tip.and_then(|t| self.state.unstarted.get(&t).copied()) {
                None => together.push(entry.clone()),
                Some(tried) => alone.push((entry.clone(), tried)),
            }
        }
        let mut out = self.process_batch(&together);
        if !alone.is_empty() {
            // Not always the same first: those behind two which never start would never be tried.
            let run: usize = self.cfg.run_id.parse().unwrap_or(0);
            let first = run % alone.len();
            alone.rotate_left(first);
        }
        for (entry, tried) in alone {
            out.fold(if tried {
                self.stays_behind(&[entry])
            } else {
                self.process_batch(&[entry])
            });
        }
        out
    }

    /// Why this run makes no batch of these refs any more; `None` when it does.
    ///
    /// The first batch is always made. Any other has to end before the time limit of the queue's workflow: past it the
    /// forge kills the run, and the lock stays behind. A spent hold budget ends the batches too, but for one more
    /// where no entry has left the queue yet: the next run would begin with the same entry, and what waits behind it
    /// would never be tried. A batch which is made again is still that batch.
    fn no_more(&mut self, refs: &[String]) -> Option<&'static str> {
        if self.state.runners_dead {
            return Some("no runner starts a job");
        }
        if self.state.seq == 0 {
            return None;
        }
        let now = self.clock.epoch_secs();
        if now >= self.deadline() {
            self.state.out_of_time = true;
            return Some("the time of this run is up");
        }
        let held = now - self.began;
        let spent = self.cfg.hold_max.is_some_and(|b| b > 0 && held >= b);
        if spent && self.state.kept != refs {
            self.note_waiting();
            if self.state.moved || self.state.over_budget {
                self.state.out_of_time = true;
                return Some("its hold budget is spent");
            }
            self.state.over_budget = true;
        }
        None
    }

    /// When the last wait for checks has to be over, in seconds since the epoch: the time limit of the queue's workflow
    /// less a quarter, five minutes at most, for what comes before and after. Which of its jobs runs the queue is not
    /// known, so the least limit counts.
    fn deadline(&mut self) -> i64 {
        if let Some(known) = self.state.deadline {
            return known;
        }
        let text = crate::workflow::read(&self.git, "origin/main", QUEUE_WORKFLOW);
        let limits = workflow_minutes(&text.unwrap_or_default());
        let limit = limits.into_iter().min().unwrap_or(DEFAULT_MINUTES) * 60;
        let deadline = self.began + limit - (limit / 4).min(300);
        self.state.deadline = Some(deadline);
        deadline
    }

    /// One batch, when the run may still make one ([`Self::no_more`]). What is not tried stays queued.
    fn process_batch(&mut self, refs: &[String]) -> RoundOutcome {
        // On a red main only the batches of `on_a_red_main` are made.
        let enough = self.state.main_red && self.state.red_main_tries.unwrap_or(0) == 0;
        if refs.is_empty() || enough || self.state.pending {
            return RoundOutcome::default();
        }
        let Some(why) = self.no_more(refs) else {
            let mut later = Vec::new();
            let mut out = self.process_inner(refs, &mut later);
            // What conflicts with an entry of that batch: whether that one landed is known now.
            if !later.is_empty() {
                self.say_line(&format!(
                    "queue: {} did not fit beside the batch before; tried on main now",
                    later.join(" ")
                ));
                out.fold(self.process(&later));
            }
            return out;
        };
        self.say_line(&format!(
            "queue: {} not tried any more in this run: {why}",
            refs.join(" ")
        ));
        self.state.fault = true;
        RoundOutcome {
            fault: true,
            ..RoundOutcome::default()
        }
    }

    /// Fetch what the forge has now, tried [`DISPATCH_TRIES`] times. `false` leaves [`RunState::blind`] set.
    fn refresh(&mut self) -> bool {
        self.read_fresh(|_| Some(())).is_some()
    }

    /// A fetch and then `read`, both tried [`DISPATCH_TRIES`] times. `None` leaves [`RunState::blind`] set.
    fn read_fresh<T>(&mut self, mut read: impl FnMut(&mut Self) -> Option<T>) -> Option<T> {
        for attempt in 1..=DISPATCH_TRIES {
            if self.batch.fetch() == 0 {
                if let Some(found) = read(self) {
                    self.state.blind = false;
                    return Some(found);
                }
            }
            self.say_line(&format!(
                "queue: the queue cannot be read (try {attempt} of {DISPATCH_TRIES})"
            ));
            if attempt < DISPATCH_TRIES {
                self.clock.sleep(DISPATCH_PAUSE);
            }
        }
        self.state.blind = true;
        None
    }

    /// The tip of `origin/main`; `None` where git cannot say, which leaves [`RunState::blind`] set.
    fn main_tip(&mut self) -> Option<String> {
        let (code, out) = self
            .git
            .capture(&["rev-parse", "--verify", "-q", "origin/main"]);
        let tip = out.trim();
        if code != 0 || tip.is_empty() {
            self.state.blind = true;
            return None;
        }
        Some(tip.to_owned())
    }

    /// Hand the green batch to the lander. A lander cannot always tell a push which was refused from one which did not
    /// get through, so an exit which is neither 0 nor 3 is asked again, [`DISPATCH_TRIES`] times in all, with a pause:
    /// a refusal is only refused again, and a green batch does not lie until the next push for one lost connection.
    fn hand_to_the_lander(&mut self, sha: &str, batch_ref: &str) -> i32 {
        let mut attempt = 1;
        loop {
            let lrc = land(&self.cfg.land_cmd, sha, batch_ref);
            if lrc == 0 || lrc == 3 {
                return lrc;
            }
            // Was the forge there? This read waits for it; after a wait the lander's failure says nothing.
            let waited = crate::reach::waited();
            let _ = self
                .git
                .run_silent(&["ls-remote", "origin", "refs/heads/main"]);
            if crate::reach::waited() > waited {
                attempt = 1;
                continue;
            }
            if attempt >= DISPATCH_TRIES {
                return lrc;
            }
            self.say_line(&format!(
                "queue: the lander ended with exit {lrc} (try {attempt} of {DISPATCH_TRIES}), asked again"
            ));
            self.clock.sleep(DISPATCH_PAUSE);
            attempt += 1;
        }
    }

    /// The lander said that main moved: the batch `sha`, built on main `base`, is built again, at most
    /// [`DISPATCH_TRIES`] times in a round. After that the refs wait for the next round of the holder, which has
    /// its own bounds. Where main did not move at all, the lander's answer is a fault: the same batch would come
    /// back for ever.
    fn rebuild(&mut self, kept: &[String], sha: &str, base: &str) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        if !self.refresh() {
            self.state.fault = true;
            out.fault = true;
            return out;
        }
        let Some(now) = self.main_tip() else {
            self.state.fault = true;
            out.fault = true;
            return out;
        };
        if now == base {
            self.say_line(&format!(
                "queue: the lander says main moved under {sha}, but main is where it was; the round fails"
            ));
            self.state.fault = true;
            out.fault = true;
            return out;
        }
        self.again_on_the_new_main(kept)
    }

    /// Main moved while these refs were checked: build them again on what it is now, within the bound of
    /// [`Self::rebuild`].
    fn again_on_the_new_main(&mut self, kept: &[String]) -> RoundOutcome {
        if self.state.rebuilds >= DISPATCH_TRIES {
            self.say_line(&format!(
                "queue: main moved {} times in one round; {} waits for the next",
                self.state.rebuilds + 1,
                kept.join(" ")
            ));
            return RoundOutcome::default();
        }
        self.state.rebuilds += 1;
        self.process(kept)
    }

    /// The round's success, computed in one place from its outcome: the
    /// drain reads this and nothing else.
    pub fn process_outcome(&mut self, refs_in: &[String]) -> bool {
        self.round(refs_in).ok()
    }

    /// `later` takes the entries which are left out of the batch for another entry in it.
    fn process_inner(&mut self, refs_in: &[String], later: &mut Vec<String>) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        if refs_in.is_empty() {
            return out;
        }
        // Every batch, and every rebuild of one, is made on what the forge says now or not at all.
        if self.state.blind || !self.refresh() {
            self.state.fault = true;
            out.fault = true;
            return out;
        }
        let refs: Vec<String> = refs_in
            .iter()
            .filter(|r| self.batch.queue_sha(r).is_some())
            .cloned()
            .collect();
        if refs.is_empty() {
            return out;
        }
        self.cancel_orphans_now();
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
        *later = self.batch.take_later();
        self.state.kept = kept.clone();
        // One refused rejection (the forge refused its rename, so it stays queued)
        // must not abort the kept entries: they are checked and landed, and the
        // refusal rides along separately — the round ends as failed for that entry
        // alone, not for the others. With nothing kept it is failure, not an empty
        // batch read as success.
        self.fold_refused(&mut out);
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
        let Some(base) = self.main_tip() else {
            self.state.fault = true;
            out.fault = true;
            return out;
        };
        if sha == base {
            self.batch.landed_cleanup_at(&kept, &built);
            self.fold_refused(&mut out);
            out.kept.extend(kept.iter().cloned());
            return out;
        }
        if self.batch.drop_if_main_holds_at(&sha, &kept, &built) {
            self.fold_refused(&mut out);
            out.kept.extend(kept.iter().cloned());
            return out;
        }
        let tree = self.tree_of(&sha);
        let vref = self
            .verdict_ref(&tree)
            .filter(|green| !self.was_not_green_since(&tree, green));
        if let Some(left) = self.state.red_main_tries {
            // What was red on this very main is red on it still.
            if self.tried_ref(&tree).is_some_and(|v| self.batch_red(&v)) {
                // No batch was made, so the one more beyond the hold budget is still open.
                self.state.over_budget = false;
                return out;
            }
            self.state.red_main_tries = Some(left - 1);
            self.state.tried.push(match kept.as_slice() {
                [entry] => format!("{entry} alone"),
                _ => format!("{} together", kept.len()),
            });
        }
        // What an earlier run started for exactly this content is taken over; what it found red is not checked again.
        let mut adopted = None;
        if self.may_leave() {
            match self.open_batch() {
                Some(open)
                    if !open.going
                        && self.tree_of(&open.sha) == tree
                        && (open.ended || !self.marked_unended(&open.entries)) =>
                {
                    adopted = Some(open)
                }
                Some(open) if !open.going => {
                    // The same entries no longer make the same content: the old batch answers nothing.
                    self.delete_own_batch(&open.batch_ref, &open.record_commit, &open.sha);
                }
                _ => {}
            }
            let red_before = self.tried_ref(&tree).is_some_and(|v| self.batch_red(&v));
            // Halved without being checked again; one entry alone is always checked anew, whatever its tree was before.
            if self.cfg.detach
                && adopted.is_none()
                && vref.is_none()
                && red_before
                && kept.len() > 1
            {
                self.state.last_red = "red when it was checked before".to_owned();
                self.judged_red(&mut out, &kept, &built, &base);
                return out;
            }
        }
        let adopting = adopted.is_some();
        let (sha, batch_ref, adopted_record) = match adopted {
            Some(open) => (open.sha, open.batch_ref, Some(open.record_commit)),
            None => {
                self.state.seq += 1;
                let batch_ref = format!("queue-batch/{}-{}", self.cfg.run_id, self.state.seq);
                (sha, batch_ref, None)
            }
        };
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
        let published =
            adopted_record.or_else(|| self.publish(&base, &batch_ref, &sha, &kept, &built));
        let Some(record_commit) = published else {
            self.state.fault = true;
            out.fault = true;
            return out;
        };
        let mut outcome = WaitOutcome::Red;
        let mut runner_fault = false;
        let mut unstarted = false;
        // Why nobody can take a waiting job, and how long the batch was waited for.
        let mut untaken = None;
        let mut waited = 0;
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
            if !adopting {
                if !self.start_checks(&batch_ref, &sha, &record_commit) {
                    self.state.fault = true;
                    out.fault = true;
                    return out;
                }
                if self.detaching() {
                    self.say_line(&format!(
                        "queue: {batch_ref} is being checked; this run ends, and a later one takes its result"
                    ));
                    self.state.pending = true;
                    return out;
                }
            }
            let waited_from = self.clock.epoch_secs();
            (outcome, runner_fault) =
                self.wait_for_checks(&batch_ref, &sha, &record_commit, kept.len() == 1);
            let repeating = self
                .state
                .left_for_repeat
                .load(std::sync::atomic::Ordering::Relaxed);
            if outcome != WaitOutcome::Green
                && !runner_fault
                && (repeating || self.goes_on(&sha, &batch_ref))
            {
                self.leave(&batch_ref);
                return out;
            }
            self.state.done_with.insert(batch_ref.clone());
            if outcome != WaitOutcome::Green && !runner_fault {
                self.state.last_red = ci::reasons_api(
                    &*self.api,
                    &self.repo,
                    &sha,
                    &batch_ref,
                    &self.cfg.ci_list(),
                );
            }
            // Asked before the clean-up cancels what still waits.
            if outcome == WaitOutcome::Timeout {
                waited = (self.clock.epoch_secs() - waited_from).max(0) as u64;
                untaken = self.untaken(&sha, &batch_ref);
            }
            unstarted = outcome == WaitOutcome::Timeout && !self.any_job_started(&sha, &batch_ref);
            if let Some(why) = &untaken {
                self.say_line(&format!("queue: {why}"));
                self.state.last_red.clone_from(why);
            } else if unstarted {
                self.state.last_red = "no job of the checks started".to_owned();
            }
            if !unstarted && !runner_fault {
                self.state.runners = true;
            }
            // Red and judged, after the reasons were read: a run that outlasted the wait is cancelled, nobody
            // else does it. Never earlier: `settle_faults` reads a cancelled run without a failed job as a
            // verdict, and the text would name the jobs the queue cancelled itself.
            if outcome == WaitOutcome::Red && !runner_fault {
                let published = &record_commit;
                let snap = self.snapshot_guarded(&batch_ref, published, &sha);
                ci::cancel_published(
                    &*self.api,
                    &self.repo,
                    &snap,
                    Some(&batch_ref),
                    published,
                    &sha,
                    &self.cfg.ci_list(),
                    &mut |n| self.say_notice(&n),
                    &mut |line| self.say_line(line),
                );
            }
            if outcome == WaitOutcome::Green {
                self.state.checks_work = true;
                self.set_verdict_ref(&tree, &sha);
            }
        }

        let mut shadowed = false;
        if outcome != WaitOutcome::Green && !runner_fault {
            for w in self.cfg.shadow_list() {
                // Also after a failure: the forge may have started it and only the answer got lost.
                shadowed = true;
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
            self.clear_unended(&built);
            let lrc = self.hand_to_the_lander(&sha, &batch_ref);
            if lrc == 0 {
                self.say_where_checked(&tree, &sha);
            }
            self.delete_own_batch(&batch_ref, &record_commit, &sha);
            if lrc == 0 {
                self.say_notice(&cidn::Notice::BatchLanded {
                    sha: sha.clone(),
                    entries: kept.clone(),
                });
                // without a fresh read the queue refs stay: the next run finds them in main
                if self.refresh() {
                    self.batch.landed_cleanup_at(&kept, &built);
                    self.fold_refused(&mut out);
                    self.drop_replaced(&base, &kept, &built);
                }
                out.kept.extend(kept.iter().cloned());
                return out;
            }
            if lrc == 3 {
                self.say_notice(&cidn::Notice::MainMoved);
                out.fold(self.rebuild(&kept, &sha, &base));
                return out;
            }
            self.say_notice(&cidn::Notice::LanderRefused { exit: lrc });
            self.state.last_red = format!("{LANDER_REFUSED} with exit {lrc}");
            self.state.fault = true;
            out.fault = true;
            return out;
        }

        // A shadow check reads the branch it was just started on: the next queue run cleans up behind it. Beside an older
        // green of the tree the branch is what tells of the red, until that green is gone.
        let beside_a_green =
            outcome == WaitOutcome::Red && self.green_of(&tree).is_none_or(|g| g.is_some());
        if !shadowed && !beside_a_green {
            self.delete_own_batch(&batch_ref, &record_commit, &sha);
        }
        if runner_fault {
            // Also after its re-run, or the forge refuses the re-run.
            out.fold(self.dropped(&kept, "a job did not run"));
            return out;
        }
        if outcome == WaitOutcome::Timeout {
            self.say_notice(&cidn::Notice::CiTimedOut {
                sha: sha.clone(),
                seconds: waited,
            });
            if !unstarted || kept.len() == 1 {
                self.mark_unended(&built);
            }
            out.fold(if unstarted {
                self.nothing_started(&kept, &sha)
            } else {
                let why =
                    untaken.unwrap_or_else(|| "the checks ended without a verdict".to_owned());
                self.dropped(&kept, &why)
            });
            return out;
        }
        // Red: main may have taken the same content meanwhile.
        if !self.refresh() {
            self.state.fault = true;
            out.fault = true;
            return out;
        }
        if self.batch.drop_if_main_holds_at(&sha, &kept, &built) {
            self.fold_refused(&mut out);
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
        let failed_before = crate::reach::failed();
        let unjudged = ci::unjudged_red_api(
            &*self.api,
            &self.repo,
            &sha,
            &batch_ref,
            &self.cfg.ci_list(),
        );
        let logs = ci::red_transient_api(
            &*self.api,
            &self.repo,
            &sha,
            &batch_ref,
            &self.cfg.ci_list(),
        );
        // The forge would not say: nothing is concluded from it, and the entries stay.
        if crate::reach::failed() > failed_before {
            self.say_line(&format!(
                "queue: the forge does not say what failed: {} stays queued",
                kept.join(" ")
            ));
            self.state.fault = true;
            out.fault = true;
            return out;
        }
        match unjudged {
            Some(ci::Unjudged::TimeLimit { minutes }) => {
                out.fold(self.time_limited(&kept, minutes));
                return out;
            }
            Some(ci::Unjudged::Stopped) => {
                // Stopped from outside judges nothing, and gets the one retry the tree
                // repeat already promises: run it once more, marked the same way, so a
                // restart does not try three times.
                println!(
                    "queue: the checks of {} were stopped from outside, which is no verdict",
                    kept.join(" ")
                );
                if !self.state.halving && !self.retried_before(&tree) {
                    self.mark_retried(&tree, &sha);
                    out.fold(self.process_waiting(&kept));
                    return out;
                }
                out.fold(self.dropped(&kept, "the checks were stopped from outside"));
                return out;
            }
            None => {}
        }
        // Once per tree, also over a restart of the queue: never a red a log calls a verdict.
        let halving = self.state.halving && kept.len() > 1;
        if logs != ci::RedLogs::Judged && !halving && !self.retried_before(&tree) {
            self.mark_retried(&tree, &sha);
            self.say_notice(&cidn::Notice::TransientRed { sha: sha.clone() });
            out.fold(self.process_waiting(&kept));
            return out;
        }
        // Lost connections twice over judged nothing: nobody is rejected for them.
        if logs == ci::RedLogs::Dropped {
            out.fold(self.dropped(&kept, "no answer came: a lost connection or a silent gate"));
            return out;
        }
        // A log which cannot be read, also at the second try, says nothing about the sources, main red or not.
        if logs == ci::RedLogs::Unreadable {
            out.fold(self.no_verdict(&kept));
            return out;
        }
        self.clear_time_marks(&kept);
        self.clear_unended(&built);
        for entry in &kept {
            if let Some(sha) = self.batch.queue_sha(entry) {
                self.state.lost.remove(&sha);
            }
        }
        if self.mark_red(&tree, &sha) && beside_a_green && !shadowed {
            self.delete_own_batch(&batch_ref, &record_commit, &sha);
        }
        self.judged_red(&mut out, &kept, &built, &base);
        out
    }

    /// What follows a red which says something about the entries: main is looked at, one entry alone is rejected,
    /// several are halved.
    fn judged_red(
        &mut self,
        out: &mut RoundOutcome,
        kept: &[String],
        built: &[Option<String>],
        base: &str,
    ) {
        let Some(now) = self.main_tip() else {
            self.state.fault = true;
            out.fault = true;
            return;
        };
        // The red may be that of the main the batch was built on, which is not main any more.
        if now != base {
            self.say_notice(&cidn::Notice::MainMoved);
            out.fold(self.again_on_the_new_main(kept));
            return;
        }
        let short: String = base.chars().take(7).collect();
        let alone = kept.len() == 1;
        match self.main_is_red(base) {
            Some(true) => {
                self.say_notice(&cidn::Notice::MainRed {
                    short,
                    entries: kept.to_vec(),
                });
                self.state.main_red = true;
                out.fault = true;
                return;
            }
            None if alone => {
                self.say_line(&format!(
                    "queue: whether main itself is red ({short}) cannot be read or is still being checked: {} stays queued",
                    kept.join(" ")
                ));
                self.state.fault = true;
                out.fault = true;
                return;
            }
            _ => {}
        }
        if alone {
            // An entry whose tip is not known is gone.
            self.state.reds.extend(built[0].clone().map(|tip| Red {
                entry: kept[0].clone(),
                tip,
                workflows: self.state.last_red.clone(),
            }));
            return;
        }
        self.say_notice(&cidn::Notice::Bisecting { count: kept.len() });
        let half = kept.len() / 2;
        let first = kept[..half].to_vec();
        let second = kept[half..].to_vec();
        out.fold(self.process(&first));
        out.fold(self.process(&second));
    }

    /// Whether a batch made now is started and left. On a red main, and while a batch without a verdict is halved,
    /// the run waits as ever: what it knows there is not written down.
    fn detaching(&self) -> bool {
        self.cfg.detach && self.may_leave()
    }

    /// Whether what this run knows about a batch made now is written down, so that a later run can take it over.
    fn may_leave(&self) -> bool {
        !self.state.halving && !self.state.no_detach && self.state.red_main_tries.is_none()
    }

    /// Whether the run's own time is up while something of these checks still runs or waits, or cannot be read.
    fn goes_on(&mut self, sha: &str, batch_ref: &str) -> bool {
        let list = self.cfg.ci_list();
        let served = self.cfg.ci_config().runner_labels;
        let jobs_of = |id| self.api.run_jobs(&self.repo, id).ok().flatten();
        let alive = ci::runs_of_api(&*self.api, &self.repo, sha, batch_ref, &list)
            .is_none_or(|runs| ci::still_going(&runs, &jobs_of, batch_ref, &list, &served));
        alive && self.clock.epoch_secs() >= self.deadline()
    }

    /// Why nobody can take a waiting job of the checks of `sha` ([`ci::unserved`]).
    fn untaken(&self, sha: &str, batch_ref: &str) -> Option<String> {
        let list = self.cfg.ci_list();
        let served = self.cfg.ci_config().runner_labels;
        let jobs_of = |id| self.api.run_jobs(&self.repo, id).ok().flatten();
        let runs = ci::runs_of_api(&*self.api, &self.repo, sha, batch_ref, &list)?;
        ci::unserved(&runs, &jobs_of, batch_ref, &list, &served)
    }

    /// The run ends and the batch stays as it is: nothing of its checks is cancelled, and nothing is counted.
    fn leave(&mut self, batch_ref: &str) {
        self.say_line(&format!(
            "queue: {batch_ref} is still being checked at the end of this run; it stays as it is, and a later run takes its result"
        ));
        self.state.pending = true;
    }

    fn process_waiting(&mut self, refs: &[String]) -> RoundOutcome {
        let before = std::mem::replace(&mut self.state.no_detach, true);
        let out = self.process(refs);
        self.state.no_detach = before;
        out
    }

    /// The batch `batch_ref`, when it is one to take over: its record stands on `main`, its head is the recorded
    /// commit, and every recorded entry still waits at the recorded tip.
    fn open_at(
        &self,
        batch_ref: &str,
        head: &str,
        record_commit: &str,
        main: &str,
    ) -> Option<OpenBatch> {
        let _ = self.gitq_quiet(&["fetch", "-q", "origin", record_commit]);
        let record = recorded_of(&self.git, record_commit)?;
        let (code, base) =
            self.git
                .capture(&["rev-parse", "--verify", "-q", &format!("{record_commit}^")]);
        if code != 0 || base.trim() != main || record.sha != head || record.branch != batch_ref {
            return None;
        }
        let mut entries = Vec::new();
        for pair in record.entries.chunks(2) {
            let [name, tip] = pair else { return None };
            let spec = format!("refs/remotes/origin/queue/{name}");
            let (code, now) = self.git.capture(&["rev-parse", "--verify", "-q", &spec]);
            if code != 0 || now.trim() != tip {
                return None;
            }
            entries.push(name.clone());
        }
        let list = self.cfg.ci_list();
        let runs = ci::runs_of_api(&*self.api, &self.repo, head, batch_ref, &list);
        let finished = runs.as_ref().is_some_and(|runs| {
            !runs.is_empty() && runs.iter().all(|run| ci::is_finished(&run.status))
        });
        let served = self.cfg.ci_config().runner_labels;
        let jobs_of = |id| self.api.run_jobs(&self.repo, id).ok().flatten();
        let alive = runs
            .as_ref()
            .is_none_or(|runs| ci::still_going(runs, &jobs_of, batch_ref, &list, &served));
        // No run at all: the checks were never started, or their runs are gone. Nothing was judged, so there is nothing
        // to take over, and the entries are batched anew.
        if runs.as_ref().is_some_and(|runs| runs.is_empty()) {
            return None;
        }
        // A check of main which has ended: its runs are on main itself, where they are read.
        if finished && entries.is_empty() {
            return None;
        }
        Some(OpenBatch {
            batch_ref: batch_ref.to_owned(),
            sha: head.to_owned(),
            record_commit: record_commit.to_owned(),
            entries,
            going: !finished && alive,
            ended: finished,
        })
    }

    /// The batch which waits to be settled, as the forge lists the batches now.
    fn open_batch(&mut self) -> Option<OpenBatch> {
        let main = self.main_tip()?;
        let (code, out) = self.listing.read(&self.gitq_git());
        if code != 0 {
            return None;
        }
        let mut listed: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
        for line in out.lines() {
            let mut parts = line.split_whitespace();
            let (Some(sha), Some(name)) = (parts.next(), parts.next()) else {
                continue;
            };
            if let Some(batch_ref) = name.strip_prefix("refs/heads/") {
                listed.entry(batch_ref.to_owned()).or_default().0 = Some(sha.to_owned());
            } else if let Some(batch_ref) = name.strip_prefix(&format!("{BATCHES_REFS}/")) {
                listed.entry(batch_ref.to_owned()).or_default().1 = Some(sha.to_owned());
            }
        }
        listed.into_iter().find_map(|(batch_ref, pair)| match pair {
            (Some(head), Some(record)) if !self.state.done_with.contains(&batch_ref) => {
                self.open_at(&batch_ref, &head, &record, &main)
            }
            _ => None,
        })
    }

    /// Write the record of a batch and push its head. The record is the
    /// batch's own proof of ownership, written BEFORE the head is
    /// pushed and before anything is dispatched: a small commit whose
    /// message is the merged batch commit and, on a second line, the
    /// entries with their built tips. A later run proves a batch is
    /// ours (for cancelling and deleting it) only from this ref; a
    /// batch built before it existed carries none. When a push
    /// fails the batch is not started: `None`.
    fn publish(
        &self,
        base: &str,
        batch_ref: &str,
        sha: &str,
        kept: &[String],
        built: &[Option<String>],
    ) -> Option<String> {
        let record = self
            .record_commit(base, batch_ref, sha, kept, built)
            .filter(|rc| {
                let spec = format!("{rc}:{BATCHES_REFS}/{batch_ref}");
                self.gitq_run(&["push", "-q", "origin", &spec]) == 0
            });
        if record.is_none() {
            println!(
                "queue: the record of {batch_ref} could not be written, so the batch is not started; its entries stay queued"
            );
            return None;
        }
        let push_spec = format!("{sha}:refs/heads/{batch_ref}");
        if self.gitq_run(&["push", "-q", "origin", &push_spec]) != 0 {
            println!(
                "queue: the head of {batch_ref} could not be pushed, so the batch is not started; its record stays for the next pass"
            );
            return None;
        }
        record
    }

    /// Dispatch the gating workflows on the batch ref. `false`: the forge refused one, and the batch is deleted.
    fn start_checks(&self, batch_ref: &str, sha: &str, record: &str) -> bool {
        for w in self.cfg.ci_list() {
            if !self.dispatch(&w, batch_ref, Vec::new(), Some(sha)) {
                self.say_notice(&cidn::Notice::DispatchFailed {
                    workflow: w.clone(),
                    batch_ref: batch_ref.to_owned(),
                });
                self.delete_own_batch(batch_ref, record, sha);
                return false;
            }
        }
        true
    }

    /// Wait for the checks of a batch. The second answer: a job did not run, also at its second try.
    fn wait_for_checks(
        &mut self,
        batch_ref: &str,
        sha: &str,
        record: &str,
        alone: bool,
    ) -> (WaitOutcome, bool) {
        let mut ci_cfg = self.cfg.ci_config();
        ci_cfg.wait_all = alone;
        ci_cfg.deadline = Some(self.deadline());
        ci_cfg.desk = (!self.cfg.desk_url.is_empty()).then(|| crate::desk::Desk {
            url: self.cfg.desk_url.clone(),
            repeat_labels: self
                .cfg
                .repeat_labels
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            http: self.http.clone(),
        });
        self.state.left_for_repeat = Default::default();
        ci_cfg.left_for_repeat = self.detaching().then(|| self.state.left_for_repeat.clone());
        ci_cfg.snapshot = Some({
            // A fresh reading through the one reader: the closure
            // owns its clone, so it can be called whenever the wait
            // cancels. It carries the record commit and sha this
            // run published, for the one guard.
            let reader = self.reader.clone();
            let (batch_ref, guard) = (batch_ref.to_owned(), (record.to_owned(), sha.to_owned()));
            (
                Arc::new(move || reader.read_guarded(&batch_ref, None, Some((&guard.0, &guard.1)))),
                record.to_owned(),
                sha.to_owned(),
            )
        });
        let sink: &dyn cidn::Sink = self.sink;
        let mut say = |n: cidn::Notice| {
            let _ = cidn::announce(sink, &n, None);
        };
        let mut say_line = |line: &str| sink.say(line);
        let mut outcome = ci::wait_ci(
            &*self.api,
            &self.repo,
            sha,
            batch_ref,
            &ci_cfg,
            self.clock,
            &mut say,
            &mut say_line,
        );
        self.state.ci_rc = outcome.code();
        if outcome == WaitOutcome::Red {
            match ci::settle_faults(
                &*self.api,
                &*self.http,
                &self.repo,
                sha,
                batch_ref,
                &ci_cfg,
                self.clock,
                &mut say,
                &mut say_line,
            ) {
                SettleOutcome::RunnerFault { last_red } => {
                    self.state.last_red = last_red;
                    return (outcome, true);
                }
                SettleOutcome::Verdict { rc } => {
                    outcome = rc;
                    self.state.ci_rc = rc.code();
                }
            }
        }
        (outcome, false)
    }

    /// One round. On a red main nothing is searched and nobody is rejected ([`Self::on_a_red_main`]). Else the refs are
    /// landed or searched for the bad ones, and those are rejected at the end, when it is known what else the round saw.
    pub fn round(&mut self, refs: &[String]) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        let mut red = self.main_red_now();
        // What an earlier run found may be over, or was a lost connection, and nothing else would ever take it back.
        if red && self.only_the_queue_says_red() {
            red = self.check_main_again() != Some(false);
        }
        if !red {
            out = self.isolate_and_process(refs);
            out.fold(self.reject_reds());
            red = self.state.main_red && self.main_red_now();
        }
        if red {
            out.fold(self.on_a_red_main(refs));
        }
        out
    }

    fn main_red_now(&mut self) -> bool {
        self.main_tip()
            .is_some_and(|main| self.main_is_red(&main) == Some(true))
    }

    /// Main is red. An entry may repair it, alone or together with others, so at most two batches are made: the newest
    /// entry which was not tried alone on this commit of main, then the oldest such, so that new ones never keep an old
    /// one from its turn. Where only one is left or none, all of them together, unless just these were red on it before.
    /// Entries whose checks did not end before ([`UNENDED`]) are none of these; each is tried alone when a batch is left.
    /// Nothing is rejected, and the next push begins again.
    fn on_a_red_main(&mut self, refs: &[String]) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        self.state.main_red = true;
        self.state.tried.clear();
        self.state.red_main_tries = Some(2);
        let (_, newest_first) = self.git.capture(&[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(objectname) %(refname:strip=4)",
            "refs/remotes/origin/queue/",
        ]);
        // Those whose checks did not end before come last here too: the repair may stand between them, or need all
        // the others together.
        let unended = self.unended();
        let mut waiting: VecDeque<String> = VecDeque::new();
        let mut hanging: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for (tip, name) in newest_first.lines().filter_map(|l| l.split_once(' ')) {
            match unended.get(tip) {
                None | Some(0) => waiting.push_back(name.to_owned()),
                Some(n) => hanging.entry(*n).or_default().push(name.to_owned()),
            }
        }
        let together: Vec<String> = refs
            .iter()
            .filter(|r| waiting.contains(r))
            .cloned()
            .collect();
        let mut hanging: VecDeque<String> = hanging.into_values().flatten().collect();
        let mut stopped = self.try_alone(&mut waiting, true, &mut out)
            || self.try_alone(&mut waiting, false, &mut out);
        if !stopped && out.kept.is_empty() && together.len() > 1 {
            out.fold(self.process_batch(&together));
        }
        while !stopped && self.state.red_main_tries > Some(0) && !hanging.is_empty() {
            stopped = !out.kept.is_empty() || self.try_alone(&mut hanging, true, &mut out);
        }
        self.state.red_main_tries = None;
        out.fault |= out.kept.is_empty();
        out
    }

    /// The next of `waiting` which was not red alone on this main yet, from the front or the back. `true`: no batch
    /// can be made now (no time left, or the forge does not answer), and the next entry would fare no better.
    fn try_alone(
        &mut self,
        waiting: &mut VecDeque<String>,
        front: bool,
        out: &mut RoundOutcome,
    ) -> bool {
        let made = self.state.tried.len();
        while out.kept.is_empty() && self.state.tried.len() == made {
            let next = if front {
                waiting.pop_front()
            } else {
                waiting.pop_back()
            };
            let Some(entry) = next else {
                break;
            };
            let one = self.process_batch(&[entry]);
            let stopped = one.fault && self.state.tried.len() == made;
            out.fold(one);
            if stopped {
                return true;
            }
        }
        false
    }

    /// Reject the entries which were red alone in this round. Where several were and no batch was green, the reason may
    /// lie outside them all and main be red by now too: it is checked once more before anybody is rejected.
    fn reject_reds(&mut self) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        let reds = std::mem::take(&mut self.state.reds);
        if reds.is_empty() || self.state.main_red {
            return out;
        }
        let mut main_was = String::new();
        if !self.state.checks_work {
            // A detached run sees one red at a time, so one red is not enough to leave main unread.
            if reds.len() > 1 || self.cfg.detach {
                match self.check_main_again() {
                    Some(false) => {}
                    red => {
                        self.state.main_red = red.is_some();
                        self.state.fault |= red.is_none();
                        out.fault = true;
                        return out;
                    }
                }
            } else if let Some(when) = self.main_last_green() {
                main_was = format!("main was last found green at {when}; ");
            }
        }
        if !self.refresh() {
            self.state.fault = true;
            out.fault = true;
            return out;
        }
        for red in reds {
            // Pushed again or landed since: what the checks said is about another tip.
            if self.batch.queue_sha(&red.entry).as_ref() != Some(&red.tip)
                || self.batch.main_holds_ref(&red.entry)
            {
                continue;
            }
            let workflows = format!("{main_was}{}", red.workflows);
            if self
                .batch
                .reject(&red.entry, &cidn::Reason::Red { workflows })
            {
                out.aside.push(red.entry);
            } else {
                self.state.fault = true;
                out.fault = true;
                out.refusals.push(red.entry);
            }
        }
        out
    }

    /// Whether main is red only by a check of the queue's own, made in an earlier run, or by one which was cancelled:
    /// main's own runs did not fail.
    fn only_the_queue_says_red(&mut self) -> bool {
        self.main_tip().is_some_and(|main| {
            main != self.state.main_checked
                && !ci::runs_on(&*self.api, &self.repo, &main)
                    .is_some_and(|runs| ci::main_failed(&runs, &self.cfg.ci_list()))
        })
    }

    /// Check the commit main is at once more, on a batch branch of its own. `None`: no verdict.
    fn check_main_again(&mut self) -> Option<bool> {
        let main = self.main_tip()?;
        if let Some(why) = self.no_more(&[]) {
            self.say_line(&format!(
                "queue: main is not checked again in this run: {why}; nobody is rejected"
            ));
            return None;
        }
        self.say_line("queue: main itself is checked once more before anybody is rejected");
        self.state.main_checked.clone_from(&main);
        self.state.seq += 1;
        let batch_ref = format!("queue-batch/{}-{}", self.cfg.run_id, self.state.seq);
        self.say_notice(&cidn::Notice::BatchMade {
            batch_ref: batch_ref.clone(),
            entries: vec!["main".to_owned()],
            sha: main.clone(),
        });
        let record = self.publish(&main, &batch_ref, &main, &[], &[])?;
        if !self.start_checks(&batch_ref, &main, &record) {
            return None;
        }
        let (outcome, runner_fault) = self.wait_for_checks(&batch_ref, &main, &record, true);
        if outcome != WaitOutcome::Green && !runner_fault && self.goes_on(&main, &batch_ref) {
            self.leave(&batch_ref);
            return None;
        }
        self.state.done_with.insert(batch_ref.clone());
        let list = self.cfg.ci_list();
        let judged = !runner_fault
            && ci::unjudged_red_api(&*self.api, &self.repo, &main, &batch_ref, &list).is_none()
            && ci::red_transient_api(&*self.api, &self.repo, &main, &batch_ref, &list)
                == ci::RedLogs::Judged;
        let red = match outcome {
            WaitOutcome::Green => Some(false),
            WaitOutcome::Red if judged => Some(true),
            _ => None,
        };
        let tree = self.tree_of(&main);
        let recorded = match red {
            Some(true) => self.mark_red(&tree, &main),
            Some(false) => {
                self.set_verdict_ref(&tree, &main);
                true
            }
            None => true,
        };
        if recorded {
            self.delete_own_batch(&batch_ref, &record, &main);
        }
        self.say_line(match red {
            Some(false) => "queue: main is green",
            Some(true) => "queue: main itself is red now: nobody is rejected",
            None => "queue: that check of main judged nothing: nobody is rejected",
        });
        red
    }

    /// When main's own checks, or those of its tree in a batch, were last seen green, in the forge's words.
    fn main_last_green(&mut self) -> Option<String> {
        let main = self.main_tip()?;
        let list = self.cfg.ci_list();
        let tree = self.tree_of(&main);
        [Some(main), self.verdict_ref(&tree)]
            .into_iter()
            .flatten()
            .filter_map(|sha| ci::runs_on(&*self.api, &self.repo, &sha))
            .flatten()
            .filter(|r| list.contains(&r.workflow) && r.status == RunStatus::Success)
            .map(|r| r.updated)
            .filter(|when| !when.is_empty())
            .max()
    }

    fn tree_of(&self, commit: &str) -> String {
        let (_, tree) = self
            .git
            .capture(&["rev-parse", &format!("{commit}^{{tree}}")]);
        tree.trim().to_owned()
    }

    /// Whether the last checks the queue itself made of this commit were red.
    fn batch_red(&self, sha: &str) -> bool {
        ci::runs_on(&*self.api, &self.repo, sha)
            .is_some_and(|runs| ci::batch_red(&runs, &self.cfg.ci_list()))
    }

    /// The last job of a batch's workflow starts the queue, so its run is not over yet: wait for that one
    /// (`QUEUE_AFTER_RUN`), else its batch reads as still going.
    pub fn wait_for_the_run_which_started_this(&mut self) {
        let until = self.deadline();
        let Some(id) = self.cfg.after_run else {
            return;
        };
        while matches!(self.api.run(&self.repo, id), Ok(Some(run)) if !ci::is_finished(&run.status))
            && self.clock.epoch_secs() < until
        {
            self.clock.sleep(Duration::from_secs(self.cfg.poll.max(1)));
        }
    }

    /// A commit which landed because its tree was green before has no run of its own: its status says which commit was
    /// checked.
    fn say_where_checked(&mut self, tree: &str, sha: &str) {
        let Some(checked) = self.verdict_ref(tree).filter(|checked| checked != sha) else {
            return;
        };
        let status = cidn::Status {
            state: cidf::StatusState::Success,
            description: format!("checked at {checked}: the same tree"),
            target_url: None,
        };
        if self.sink.set_status(sha, &status).is_err() {
            self.say_line(&format!("queue: could not set the status of {sha}"));
        }
    }

    /// The checks of `sha` made this tree green; a mark that it was red goes.
    fn set_verdict_ref(&self, tree: &str, sha: &str) {
        let green = format!("+{sha}:refs/verdicts/{tree}");
        let red = self.tried_ref(tree).map(|_| format!(":{TRIED}/{tree}"));
        let mut push = vec!["push", "-q", "origin", &green];
        push.extend(red.as_deref());
        let _ = self.gitq_quiet(&push);
    }

    /// The batch of this tree which was red, as of the last fetch.
    fn tried_ref(&self, tree: &str) -> Option<String> {
        let mark = format!("{TRIED_HERE}/{tree}");
        let (code, out) = self.git.capture(&["rev-parse", "--verify", "-q", &mark]);
        (code == 0).then(|| out.trim().to_owned())
    }

    /// The checks of `sha` made this tree red: it is marked, and an older green of it goes in the same push, all or
    /// nothing. `false`: that green is still there, or nobody can say, and the branch of the batch has to stay.
    fn mark_red(&mut self, tree: &str, sha: &str) -> bool {
        let mark = format!("+{sha}:{TRIED}/{tree}");
        for attempt in 1..=DISPATCH_TRIES {
            let green = self.green_of(tree);
            let there = green != Some(None);
            let mut push = vec!["push", "-q", "--atomic", "origin", &mark];
            let old = format!(":refs/verdicts/{tree}");
            if there {
                push.push(&old);
            }
            if green.is_some() && self.gitq_quiet(&push) == 0 {
                return true;
            }
            if !there {
                self.say_line(&format!(
                    "queue: {TRIED}/{tree} cannot be written: on a red main the next run tries the same again"
                ));
                return true;
            }
            if attempt < DISPATCH_TRIES {
                self.clock.sleep(DISPATCH_PAUSE);
            }
        }
        self.say_line(&format!(
            "queue: {sha} is red, but refs/verdicts/{tree} still says that this tree is green, or cannot be read, and is not deleted: the batch branch stays, and its red counts before that green"
        ));
        false
    }

    /// Whether the checks of a batch whose branch is still there, or of a commit of main, as of the last fetch, were
    /// anything but green on this tree after those of `green`.
    /// Where the forge does not say, the tree is checked again.
    fn was_not_green_since(&self, tree: &str, green: &str) -> bool {
        let Some(checked) =
            crate::batch::checked_with_tree(&self.git, BATCHES_HERE, MAIN_HERE, tree)
        else {
            return true;
        };
        !checked.is_empty()
            && ci::runs_on(&*self.api, &self.repo, green).is_none_or(|runs| {
                let list = self.cfg.ci_list();
                let later =
                    |c: &String| ci::not_green_since(&*self.api, &self.repo, c, &runs, &list);
                checked.iter().any(|c| later(c) != Some(false))
            })
    }

    /// Whether the branch of an earlier run's batch may go: where its checks were not green, no older green of its tree
    /// may be left behind it.
    fn no_green_behind(&self, sha: &str) -> bool {
        let list = self.cfg.ci_list();
        let Some(runs) = ci::runs_on(&*self.api, &self.repo, sha) else {
            return false;
        };
        if ci::batch_green(&runs, &list) {
            return true;
        }
        let Some(tree) = self.tree_of_batch(sha) else {
            return false;
        };
        let Some(green) = self.green_of(&tree) else {
            return false;
        };
        let Some(green) = green else {
            return true;
        };
        let since = ci::runs_on(&*self.api, &self.repo, &green)
            .and_then(|runs| ci::not_green_since(&*self.api, &self.repo, sha, &runs, &list));
        let old = format!(":refs/verdicts/{tree}");
        since == Some(false) || self.gitq_quiet(&["push", "-q", "origin", &old]) == 0
    }

    /// Main moved: what was red on another commit of it says nothing any more. A mark whose batch holds this very
    /// commit of main stays.
    fn delete_old_marks(&self, main: &str) {
        let (code, out) = self.git.capture(&[
            "for-each-ref",
            "--format=%(refname:strip=3)",
            "--no-contains",
            main,
            TRIED_HERE,
        ]);
        let old: Vec<String> = out.lines().map(|t| format!(":{TRIED}/{t}")).collect();
        if code != 0 || old.is_empty() {
            return;
        }
        let mut push = vec!["push", "-q", "origin"];
        push.extend(old.iter().map(String::as_str));
        if self.gitq_quiet(&push) != 0 {
            self.say_line(&format!("queue: old marks under {TRIED} cannot be deleted"));
        }
    }

    /// Take over what the forge refused of the batch: the round fails.
    fn fold_refused(&mut self, out: &mut RoundOutcome) {
        for entry in self.batch.build_refused() {
            if !out.refusals.contains(entry) {
                out.refusals.push(entry.clone());
            }
            self.state.fault = true;
        }
    }

    /// Note which tips wait, and whether one that waited is gone.
    fn note_waiting(&mut self) {
        let (code, out) = self.git.capture(&[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/remotes/origin/queue/",
        ]);
        if code != 0 {
            return;
        }
        let now: std::collections::HashSet<String> = out.lines().map(str::to_owned).collect();
        self.state.moved |= !self.state.seen.is_subset(&now);
        self.state.seen.extend(now);
    }

    /// The checks of these entries judged nothing, for a reason outside them (`why`). Several are halved, so that
    /// one whose checks never judge anything does not hold up the others; one alone stays queued, goes behind the
    /// others for the rest of the run, and the round fails.
    fn dropped(&mut self, kept: &[String], why: &str) -> RoundOutcome {
        println!("queue: no verdict for {}: {why}", kept.join(" "));
        if kept.len() > 1 {
            return self.halve(kept);
        }
        self.stays_behind(kept)
    }

    /// These entries stay queued, behind the others for the rest of the run, and the round fails.
    fn stays_behind(&mut self, kept: &[String]) -> RoundOutcome {
        println!("queue: {} stays queued, behind the others", kept.join(" "));
        self.forget_lost_after_a_new_main();
        for entry in kept {
            let tip = self.batch.queue_sha(entry);
            self.state.lost.extend(tip);
        }
        self.state.fault = true;
        RoundOutcome {
            fault: true,
            ..RoundOutcome::default()
        }
    }

    /// Whether a runner took any job of this batch. What cannot be read shows none.
    fn any_job_started(&self, sha: &str, batch_ref: &str) -> bool {
        let list = self.cfg.ci_list();
        ci::runs_of_api(&*self.api, &self.repo, sha, batch_ref, &list)
            .unwrap_or_default()
            .iter()
            .filter_map(|run| self.api.run_jobs(&self.repo, run.id).ok().flatten())
            .flatten()
            .any(|job| !matches!(job.status.as_str(), "waiting" | "blocked" | "skipped"))
    }

    /// No job of the batch `sha` started in the whole wait. Halving it would cost that wait again for every half, so
    /// it is split by what can be the reason: a workflow file an entry changes, or else the runners.
    fn nothing_started(&mut self, kept: &[String], sha: &str) -> RoundOutcome {
        println!("queue: no job of the checks of {} started", kept.join(" "));
        let changing = self.changing_workflows(kept, sha);
        let alone = kept.len() == 1;
        if alone && !changing.is_empty() && !self.state.runners {
            self.state.in_a_row += 1;
        }
        if changing.is_empty() || self.state.in_a_row >= 2 {
            self.state.runners_dead = true;
        }
        for entry in &changing {
            if let Some(tip) = self.batch.queue_sha(entry) {
                self.state.unstarted.insert(tip, alone);
            }
        }
        if alone || self.state.runners_dead {
            return self.stays_behind(kept);
        }
        let others: Vec<String> = kept
            .iter()
            .filter(|e| !changing.contains(e))
            .cloned()
            .collect();
        if others.is_empty() {
            return self.process(kept);
        }
        // Those which may be the reason come up again behind the rest of the queue.
        let mut out = self.process(&others);
        out.fold(self.stays_behind(&changing));
        out
    }

    /// The entries of the batch `sha` which change a workflow file. Where the generator changed one that none of them
    /// changes itself, nothing says for which it did, and every entry counts.
    fn changing_workflows(&self, kept: &[String], sha: &str) -> Vec<String> {
        // A commit git cannot compare may have changed one.
        let files = |commit: &str| -> Option<Vec<String>> {
            let range = format!("origin/main...{commit}");
            let mut args = vec!["diff", "--name-only", "--no-renames", &range, "--"];
            args.extend(crate::workflow::DIRS);
            let (code, out) = self.git.capture(&args);
            (code == 0).then(|| out.lines().map(str::to_owned).collect())
        };
        let own: Vec<_> = kept
            .iter()
            .map(|e| (e, files(&format!("origin/queue/{e}"))))
            .collect();
        let known: Vec<&String> = own
            .iter()
            .filter_map(|(_, f)| f.as_ref())
            .flatten()
            .collect();
        let generated = files(sha).is_none_or(|all| all.iter().any(|f| !known.contains(&f)));
        own.iter()
            .filter(|(_, files)| generated || files.as_ref().is_none_or(|f| !f.is_empty()))
            .map(|(entry, _)| (*entry).clone())
            .collect()
    }

    /// Check each half of a batch which got no verdict.
    fn halve(&mut self, kept: &[String]) -> RoundOutcome {
        println!("queue: {} are halved", kept.join(" "));
        let before = std::mem::replace(&mut self.state.halving, true);
        let (first, second) = kept.split_at(kept.len() / 2);
        let mut out = self.process(first);
        out.fold(self.process(second));
        self.state.halving = before;
        out
    }

    /// What got no verdict on another main is tried in its old place again, and what was red on it is forgotten.
    fn forget_lost_after_a_new_main(&mut self) {
        let Some(main) = self.main_tip() else {
            return;
        };
        if main != self.state.lost_main {
            self.state.lost.clear();
            self.delete_old_marks(&main);
            self.state.lost_main = main;
        }
    }

    /// Nothing can be read about the failed checks of these entries, also at the second try. Several are halved;
    /// one alone is set aside as without a verdict, which is no judgement on it, and the line goes on: what has no
    /// verdict never holds up what is behind it. The status text says how often it was tried: a batch which was
    /// halved and then found unreadable alone was tried fewer times than one found so twice.
    fn no_verdict(&mut self, kept: &[String]) -> RoundOutcome {
        let mut out = RoundOutcome::default();
        if kept.len() > 1 {
            println!("queue: no verdict for {}", kept.join(" "));
            return self.halve(kept);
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

    /// The marks of [`UNENDED`], by this run or an earlier one: how many batches with a tip did not end in time.
    fn unended(&self) -> std::collections::HashMap<String, usize> {
        let (_, out) =
            self.git
                .capture(&["for-each-ref", "--format=%(refname:strip=3)", UNENDED_HERE]);
        let mut marks = std::collections::HashMap::new();
        for (tip, n) in out.lines().filter_map(|l| l.split_once('/')) {
            let at = marks.entry(tip.to_owned()).or_insert(0);
            *at = n.parse().unwrap_or(0).max(*at);
        }
        marks.extend(self.state.unended.clone());
        marks
    }

    /// Whether one of these entries has a mark of [`UNENDED`].
    fn marked_unended(&mut self, entries: &[String]) -> bool {
        let marks = self.unended();
        entries
            .iter()
            .filter_map(|e| self.batch.queue_sha(e))
            .any(|tip| marks.get(&tip).is_some_and(|n| *n > 0))
    }

    /// The checks of a batch with these tips did not end in time.
    fn mark_unended(&mut self, tips: &[Option<String>]) {
        self.change_unended(tips, |n| n + 1);
    }

    /// The checks of a batch with these tips ended with a verdict.
    fn clear_unended(&mut self, tips: &[Option<String>]) {
        self.change_unended(tips, |_| 0);
    }

    fn change_unended(&mut self, tips: &[Option<String>], change: impl Fn(usize) -> usize) {
        let marks = self.unended();
        let mut specs = Vec::new();
        for tip in tips.iter().flatten() {
            let before = marks.get(tip).copied().unwrap_or(0);
            let now = change(before);
            if now == before {
                continue;
            }
            if now > 0 {
                specs.push(format!("+{tip}:{UNENDED}/{tip}/{now}"));
            }
            if before > 0 {
                specs.push(format!(":{UNENDED}/{tip}/{before}"));
            }
            self.state.unended.insert(tip.clone(), now);
        }
        if specs.is_empty() {
            return;
        }
        let mut push = vec!["push", "-q", "origin"];
        push.extend(specs.iter().map(String::as_str));
        if self.gitq_quiet(&push) != 0 {
            self.say_line(&format!(
                "queue: the marks under {UNENDED} cannot be changed: the next run may try the entries in another order"
            ));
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
        self.green_of(tree).flatten()
    }

    /// The commit `refs/verdicts/<tree>` names, `Some(None)` where there is none, `None` when the forge does not say.
    fn green_of(&self, tree: &str) -> Option<Option<String>> {
        if tree.is_empty() {
            return Some(None);
        }
        let spec = format!("refs/verdicts/{tree}");
        let (code, out) = self.gitq_capture(&["ls-remote", "origin", &spec]);
        (code == 0).then(|| out.split_whitespace().next().map(str::to_owned))
    }
}

impl LockRun for QueueRun<'_> {
    fn waiting(&mut self) -> Vec<String> {
        self.read_fresh(|run| {
            run.forget_lost_after_a_new_main();
            run.note_waiting();
            let unended = run.unended();
            run.batch
                .try_waiting_by(|tip| (run.unjudged(tip), unended.get(tip).copied()))
        })
        .unwrap_or_default()
    }

    fn blind(&mut self) -> bool {
        self.state.blind
    }

    fn holder(&mut self, run_id: &str) -> Holder {
        self.run_holder(run_id)
    }

    fn moved(&mut self) -> bool {
        self.state.moved
    }

    fn out_of_time(&mut self) -> bool {
        self.state.out_of_time
    }

    fn time_limit(&mut self) -> Option<i64> {
        crate::workflow::read(&self.git, "origin/main", QUEUE_WORKFLOW)
            .and_then(|text| workflow_minutes(&text).into_iter().max())
            .map(|minutes| minutes * 60)
    }

    fn pause(&mut self) {
        self.clock.sleep(DISPATCH_PAUSE);
    }

    fn stranded(&mut self) {
        // One follow-up run, as after a failure on the same picture: nothing else would look at the queue
        // again before the next push.
        if self.cfg.attempt >= 2 {
            self.say_line(
                "queue: nothing is known to take care of the queue; the next push starts a run",
            );
            return;
        }
        let next = self.cfg.attempt + 1;
        self.say_line(&format!(
            "queue: nothing is known to take care of the queue: one follow-up run, attempt {next}"
        ));
        if !self.dispatch(
            "queue.yml",
            "main",
            vec![("attempt".to_owned(), next.to_string())],
            None,
        ) {
            self.say_notice(&cidn::Notice::FollowUpDispatchFailed);
        }
    }

    fn cleanup(&mut self) {
        self.cleanup_batches();
        self.cleanup_rejected();
    }

    fn process(&mut self, refs: &[String]) -> bool {
        self.state.blind = false;
        self.state.rebuilds = 0;
        self.state.main_red = false;
        self.state.fault = false;
        self.state.checks_work = false;
        self.state.reds.clear();
        self.state.pending = false;
        if !self.refresh() {
            return false;
        }
        match self.open_batch() {
            Some(open) if open.going => {
                self.say_line(&format!(
                    "queue: {} is still being checked; the waiting refs are tried when it has its result",
                    open.batch_ref
                ));
                self.state.pending = true;
                return true;
            }
            // Its own entries first: with others beside them they would not make the content which was checked. A
            // check of main itself holds no entry.
            // One whose entries are already known not to end waits its turn like them.
            Some(open)
                if !open.going
                    && !open.entries.is_empty()
                    && (open.ended || !self.marked_unended(&open.entries))
                    && !self.main_red_now() =>
            {
                return self.round(&open.entries).ok()
            }
            _ => {}
        }
        self.round(refs).ok()
    }

    fn pending(&mut self) -> bool {
        self.state.pending
    }

    fn settled_meanwhile(&mut self) -> bool {
        self.refresh() && self.open_batch().is_some_and(|open| !open.going)
    }

    fn signature(&mut self) -> String {
        let main = self.main_tip().unwrap_or_default();
        let (code, tips) = self.git.capture(&[
            "for-each-ref",
            "--format=%(refname:strip=4)=%(objectname)",
            "refs/remotes/origin/queue/",
        ]);
        if code != 0 {
            self.state.blind = true;
        }
        let tips: Vec<&str> = tips.lines().collect();
        // An entry which waits for its try alone makes the picture another one.
        let to_try = self.state.unstarted.values().filter(|tried| !**tried);
        format!("{main} {} {}", tips.join(" "), to_try.count())
    }

    fn gave_up(&mut self, refs: &[String]) -> bool {
        self.queue_gave_up(refs)
    }

    fn handover(&mut self, refs: &[String]) -> bool {
        // A fresh run at attempt 1 would do what this one did, and so on without an end.
        if self.state.moved {
            self.queue_handover(refs)
        } else {
            self.queue_gave_up(refs)
        }
    }

    fn active(&mut self, run_id: &str) -> bool {
        self.run_active(run_id)
    }

    fn say_unreadable_holder(&mut self, unreadable: &crate::lock::UnreadableLock) {
        // The command is built from the ref that was read: the per-id ref
        // for a per-id lock, the shared ref for the shared one.
        let refname = &unreadable.refname;
        let commit = &unreadable.commit;
        if commit.is_empty() {
            println!(
                "queue: {why} (its end is not proven), so it stays; \
                 if you have proven yourself that its run stopped, delete it by its lease: \
                 git push origin --force-with-lease={refname}:<its-commit> :{refname}",
                why = unreadable.why
            );
        } else {
            println!(
                "queue: the lock {refname} (commit {commit}) cannot be read ({why}; its end is not proven), so it stays; \
                 if you have proven yourself that its holder stopped, delete it by its lease: \
                 git push origin --force-with-lease={refname}:{commit} :{refname}",
                why = unreadable.why
            );
        }
    }

    fn now(&mut self) -> i64 {
        self.clock.epoch_secs()
    }

    fn say(&mut self, text: &str) {
        // The drain's own lines carry no `queue: ` yet (see lock.rs); say them as the shell's `say` does.
        println!("queue: {text}");
    }
}

/// How long the forge lets a job work which names no `timeout-minutes`, as documented: `ENDLESS_TASK_TIMEOUT` of the
/// server and `timeout` of the runner are both three hours.
const DEFAULT_MINUTES: i64 = 180;

/// How many minutes a workflow lets each of its jobs work which says so (`timeout-minutes`), and the default when one
/// does not. That of a step, which stands deeper than the `steps:` of its job, is not one.
fn workflow_minutes(text: &str) -> Vec<i64> {
    let of = |key: &str| -> Vec<(usize, String)> {
        text.lines()
            .filter_map(|l| {
                let rest = l.trim_start();
                let value = rest.strip_prefix(key)?.split('#').next()?.trim();
                Some((l.len() - rest.len(), value.to_owned()))
            })
            .collect()
    };
    let jobs: Vec<usize> = of("steps:").into_iter().map(|(indent, _)| indent).collect();
    let mut limits: Vec<i64> = of("timeout-minutes:")
        .into_iter()
        .filter(|(indent, _)| jobs.contains(indent))
        .filter_map(|(_, value)| value.parse().ok())
        .collect();
    if limits.len() < jobs.len() || limits.is_empty() {
        limits.push(DEFAULT_MINUTES);
    }
    limits
}

/// `$QUEUE_LAND_CMD <sha>` through `sh -c '<cmd> "$1"' -- <sha>`, exit code as the shell reports it. The lander finds
/// the batch branch in `QUEUE_BATCH_REF`.
pub fn land(land_cmd: &str, sha: &str, batch_ref: &str) -> i32 {
    match Command::new("sh")
        .args(["-c", &format!("{land_cmd} \"$1\""), "--", sha])
        .env("QUEUE_BATCH_REF", batch_ref)
        // the lander's own git, too
        .envs(crate::gitproc::STALL_ENDS)
        .status()
    {
        Ok(s) => crate::gitproc::code_of(s),
        Err(_) => 127,
    }
}

/// `cidq run`: read the environment, configure the checkout, prune stale reasons, then drain. Returns the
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
    crate::reach::wait_for_the_forge(Some(&cfg.forge));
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
    queue.prune_stale_reasons();
    queue.wait_for_the_run_which_started_this();
    let gitq = Gitq::in_dir(dir, &cfg.token);
    let mut code = crate::lock::queue_drain(&mut queue, &gitq, &cfg.run_id, cfg.hold_max);
    if code == crate::lock::BUSY {
        // A working run takes the refs: this one succeeded.
        queue.say_notice(&cidn::Notice::AnotherRunWorking);
        code = 0;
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

/// The queue's record of one batch, read out of its record commit in
/// this checkout: the first line is the merged batch commit, the next
/// names the branch (`branch: <batch_ref>`), the next the entries
/// (`entries: <entry> <tip> ...`) — in that order and nothing else, or
/// the record names nothing. The record commit itself is the lease a
/// delete of the record ref is made on.
fn recorded_of(git: &Git, record_commit: &str) -> Option<ci::BatchRecord> {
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
    // Second line: `branch: <batch_ref>` in a present record, or the
    // entries line itself in a record written before 0.2.1, which
    // names no branch (`legacy`, branch empty).
    let second = lines.next()?.trim();
    let (branch, entries_line) = match second.strip_prefix("branch: ") {
        Some(named) => {
            let named = named.trim();
            if named.is_empty() {
                return None;
            }
            (named.to_owned(), lines.next()?.trim())
        }
        None => (String::new(), second),
    };
    if !entries_line.starts_with("entries:") {
        return None;
    }
    if lines.next().is_some() {
        return None;
    }
    let mut entries = Vec::new();
    for pair in entries_line["entries:".len()..].split_whitespace() {
        entries.push(pair.to_owned());
    }
    if entries.len() % 2 != 0 {
        return None;
    }
    Some(ci::BatchRecord {
        commit: record_commit.trim().to_owned(),
        sha: sha.to_owned(),
        branch: branch.to_owned(),
        entries,
    })
}

type ForgeClient = (Box<dyn Api>, Arc<dyn cidf::http::Http>, RepoId);

fn client_of(cfg: &Config) -> Result<ForgeClient, String> {
    let forge = Forge::new(Kind::Forgejo, &cfg.forge).map_err(|e| e.to_string())?;
    let repo = RepoId::parse(&cfg.repo).map_err(|e| e.to_string())?;
    let client = Client::with(crate::http::transport(crate::http::SILENT));
    let http: Arc<dyn cidf::http::Http> =
        Arc::new(crate::http::RetryReads::new(client, READ_PAUSE));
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

    /// The client of a run asks again when the forge fails a read on its side.
    #[test]
    fn the_landers_git_ends_a_stalled_transfer_too() {
        let asked = r#"sh -c 'test "$GIT_HTTP_LOW_SPEED_TIME" = 60'"#;
        assert_eq!(land(asked, "sha", "batch"), 0);
    }

    #[test]
    fn the_client_of_a_run_repeats_a_failed_read() {
        use std::io::{BufRead, BufReader, Write};
        let forge = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", forge.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for status in ["503 Service Unavailable", "404 Not Found"] {
                let (stream, _) = forge.accept().unwrap();
                let mut lines = BufReader::new(&stream).lines();
                while lines.next().is_some_and(|l| !l.unwrap().is_empty()) {}
                write!(
                    &stream,
                    "HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });
        let vars = env(&[
            ("QUEUE_FORGE", &address),
            ("QUEUE_REPO", "o/r"),
            ("QUEUE_TOKEN", "t"),
            ("QUEUE_LAND_CMD", "true"),
            ("QUEUE_GIT_NAME", "t"),
            ("QUEUE_GIT_EMAIL", "t@invalid"),
        ]);
        let (api, _, repo) = client_of(&Config::from_env(&vars).unwrap()).unwrap();
        // The second answer is the one that counts: no such run, and no error.
        assert!(matches!(api.run(&repo, 5), Ok(None)));
        server.join().unwrap();
    }

    #[test]
    fn the_time_limit_of_a_workflow_is_that_of_its_jobs() {
        let job = |limit: &str| {
            format!("jobs:\n  queue:\n    runs-on: linux\n{limit}    steps:\n      - run: x\n        timeout-minutes: 5\n")
        };
        assert_eq!(
            workflow_minutes(&job("    timeout-minutes: 90 # enough\n")),
            [90]
        );
        assert_eq!(workflow_minutes(&job("")), [DEFAULT_MINUTES]);
        assert_eq!(
            workflow_minutes(&job("    timeout-minutes: ${{ vars.X }}\n")),
            [DEFAULT_MINUTES]
        );
        assert_eq!(workflow_minutes(""), [DEFAULT_MINUTES]);
        // Two jobs, one of them without a limit of its own.
        let two = format!("{}  b:\n    steps: []\n", job("    timeout-minutes: 20\n"));
        assert_eq!(workflow_minutes(&two), [20, DEFAULT_MINUTES]);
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
        assert_eq!(c.poll, 15);
        assert_eq!(c.attempt, 1);
        assert_eq!(c.hold_max, None);
        assert_eq!(
            c.automation_trailer,
            crate::batch::DEFAULT_AUTOMATION_TRAILER
        );
    }
}
