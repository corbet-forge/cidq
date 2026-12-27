//! Batch building, rejection and regen-after-merge: the port of `queue-run.sh` lines 31-164 plus
//! `landed_cleanup` (lines 386-396), over [`crate::gitproc`], [`cidf::Api`] through a [`cidn::Sink`] and
//! [`cidn`] notices.
//!
//! Accepted divergences from the shell, deliberate and named here:
//!
//! * The commit-status POST goes through `cidf::Api` (via the sink), not `curl`; a refused status is
//!   non-fatal and said, as the shell's `status` does (`StatusNotSet`).
//! * [`Batch::queue_ref_gone`] writes its line to standard error, as the shell's `>&2`, and so does the
//!   end of a failed generator's error output; every other line goes to the sink's `say` (standard output
//!   for [`cidn::ForgeStatusSink`]).
//! * [`Batch::reject`]'s refusal status carries `reason.text()` of the typed [`cidn::Reason`], and its
//!   log line is [`cidn::Notice::RejectRefusedLog`]; a successful rejection is
//!   [`cidn::Notice::Rejected`] (line first, then the `failure` status).
//! * The generator command is opaque: it is invoked with `sh -c`, so this crate stays independent of any
//!   repository's build system. No repository path or generator is hardcoded here.
//! * [`resolve_generated`] completes a merge that conflicts only on generated files with `--ours`, runs
//!   the generator, and commits once with `queue: <ref> (generated files regenerated: <paths>)`.
//! * [`regen_after_merge`] runs only when the batch contains a merge commit or a
//!   `Generated-by: flake-update` trailer, never commits a signed path, and stamps its commit with a
//!   `Queue-Automation:` trailer (configurable; default `cidq run regen_after_merge`). When the generator
//!   fails there, an entry of the generator lane ([`BatchConfig::generator_lane`]) that is alone in its
//!   batch is rejected with the generator's error.
//! * [`build`] returns the kept refs in batch order; a rejection inside `build` is the same atomic push
//!   as [`Batch::reject`] (cf. spec rule 4: one atomic push, never a ref left with neither name).
//! * [`waiting`] orders by committer date ascending and caps at `max_batch`, matching
//!   `git for-each-ref --sort=committerdate ... | head -n max` (the shell's `head` is the cap; the
//!   listing itself is taken from the fetched remote refs).

use crate::gitproc::Git;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The runs of a generator which says nothing about the tree (no network, ended by a signal, not started), the first
/// one included.
const NETWORK_TRIES: u32 = 3;

/// What a generator's error output says where the network, not the tree, stopped it (nix, curl, git).
const NETWORK_ERRORS: [&str; 17] = [
    "disabling binary cache",
    "could not resolve host",
    "couldn't resolve host",
    "temporary failure in name resolution",
    "failed to connect",
    "couldn't connect",
    "connection refused",
    "connection timed out",
    "connection reset",
    "network is unreachable",
    "timeout was reached",
    "operation timed out",
    "ssl connect error",
    "http error 502",
    "http error 503",
    "http error 504",
    "recv failure",
];

/// How a regeneration after the merges ended.
enum Regen {
    /// Nothing to add to the batch.
    Unchanged,
    Committed,
    /// The generator failed on what the batch holds: its error output.
    Failed(String),
    /// The generator said nothing about the tree: what happened to it in its last run ([`no_answer`]).
    NoAnswer(String),
}

/// What running the generator along a failed batch showed.
enum Found {
    /// This entry is left out of the batch.
    Cause(String),
    /// The generator fails on main too, or nothing could be told: the batch stays as merged.
    Nothing,
    /// The generator passes on the whole batch now.
    PassesNow,
}

/// The default `Queue-Automation:` trailer of a regen-after-merge commit.
pub const DEFAULT_AUTOMATION_TRAILER: &str = "cidq run regen_after_merge";
/// The trailer `cidq qbatch` puts on a chain it replayed onto another commit than the chain's
/// base: a textual merge without a merge commit, which can leave generated files stale.
pub const REPLAYED_TRAILER: &str = "Queue-Replayed: true";

/// Where the reason of a rejection is written: `<REASONS>/<tip>/<word>`, pointing at the tip.
pub const REASONS: &str = "refs/queue-reasons";

/// Where the queue records, for a batch it built, the merged batch commit:
/// `<BATCHES_REFS>/<batch_ref>` pointing at that commit (written where the batch
/// is built, beside the `in batch` statuses). This record is the one source
/// for whose batch a ref is; deleting a batch ref needs it.
pub const BATCHES_REFS: &str = "refs/queue-batches";
/// The tree of a batch which was judged red: `<TRIED>/<tree>`, pointing at the batch. Only `cidq run` reads it, so as
/// not to try the same again on the same red main; `refs/verdicts` stays what it is to everybody: green.
pub(crate) const TRIED: &str = "refs/tried";
/// Where a fetch puts [`TRIED`].
pub(crate) const TRIED_HERE: &str = "refs/remotes/tried";
/// `<UNENDED>/<tip>/<n>`: the last `n` batches with this tip had checks which did not end in time. Only `cidq run`
/// reads it, and only for the order of its tries.
pub(crate) const UNENDED: &str = "refs/queue-unended";
/// Where a fetch puts [`UNENDED`].
pub(crate) const UNENDED_HERE: &str = "refs/remotes/queue-unended";

/// The one word of [`REASONS`] which lies in the change itself; every other says where main or the queue stood,
/// or (`generator`) leaves open which of them failed.
pub const REASON_RED: &str = "red";

/// The word of [`REASONS`] of an entry about whose failed checks nothing could be read.
pub const REASON_NO_VERDICT: &str = "no-verdict";

/// The word of [`REASONS`] of an entry which holds a commit the lander would refuse.
pub const REASON_SIGNATURE: &str = "signature";

/// The word of [`REASONS`] of an entry whose checks ran into their time limit twice in a row.
pub const REASON_TIME_LIMIT: &str = "time-limit";

/// How many lines of a failed generator's error output are shown.
const ERROR_TAIL_LINES: usize = 40;

/// The machine-readable word for why an entry was refused.
pub fn reason_word(reason: &cidn::Reason) -> &'static str {
    match reason {
        cidn::Reason::Conflict => "conflict",
        cidn::Reason::SignedPaths { .. } => "signed-paths",
        cidn::Reason::Red { .. } => REASON_RED,
        cidn::Reason::Generator { .. } => "generator",
    }
}

/// The conditions a batch run needs beyond git and the forge.
#[derive(Debug, Clone)]
pub struct BatchConfig {
    /// `QUEUE_SIGNED_PATHS`: space-separated paths whose commits must keep their own signature.
    pub signed_paths: String,
    /// `QUEUE_GENERATED_CMD`: the opaque generator command (`--list` prints its paths). Empty: none.
    pub generated_cmd: String,
    /// `QUEUE_GENERATOR_LANE`: the lane under `queue/` whose entries change what the generated files are made
    /// from, so that one of them cannot be green when the generator fails on it. Empty: no such lane, and a
    /// failed generator rejects nobody.
    pub generator_lane: String,
    /// `QUEUE_MAX_BATCH`: the most refs one batch takes (default 20 in the shell).
    pub max_batch: usize,
    /// The `Queue-Automation:` trailer of a regen-after-merge commit.
    pub automation_trailer: String,
    /// The pause before a generator which could not reach the network is run again: the time nix itself keeps a
    /// cache it could not reach out of use.
    pub network_pause: Duration,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self::new("", "", 20)
    }
}

impl BatchConfig {
    pub fn new(signed_paths: &str, generated_cmd: &str, max_batch: usize) -> Self {
        Self {
            signed_paths: signed_paths.to_owned(),
            generated_cmd: generated_cmd.to_owned(),
            generator_lane: String::new(),
            max_batch,
            automation_trailer: DEFAULT_AUTOMATION_TRAILER.to_owned(),
            network_pause: Duration::from_secs(60),
        }
    }

    /// The signed paths as separate arguments (the shell word-splits `$signed_paths`).
    fn signed_args(&self) -> Vec<&str> {
        self.signed_paths.split_whitespace().collect()
    }
}

/// Whether `entry` (`lane/topic`) lies in `lane`, written with or without its closing `/`. No entry lies in an
/// empty lane.
pub(crate) fn in_lane(entry: &str, lane: &str) -> bool {
    let lane = lane.trim_end_matches('/');
    !lane.is_empty()
        && entry
            .strip_prefix(lane)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// One batch-building run: git in one directory, notices to one sink.
pub struct Batch<'a> {
    git: Git,
    /// The checkout git runs in and the generator runs in (`None`: the caller's directory, as the shell).
    dir: Option<PathBuf>,
    sink: &'a dyn cidn::Sink,
    cfg: BatchConfig,
    /// The shell's standard error: the `QueueRefGone` line and the end of a failed generator's error output.
    stderr_sink: Box<dyn FnMut(&str) + 'a>,
    /// The entries whose rejection's reason the forge did not take.
    unwritten: Vec<String>,
    /// The entries of the last [`Batch::build`] whose rejection the forge refused.
    refused: Vec<String>,
    /// The entries the last [`Batch::build`] left out because they conflict with an entry before them.
    later: Vec<String>,
    /// The error output of a generator the network stopped while a conflict was resolved.
    unreached: Option<String>,
    /// The generator could not be started while a conflict was resolved.
    unstarted: bool,
}

impl<'a> Batch<'a> {
    /// Git in `dir` with the `gitq` environment (no machine configuration; the token as an authorization
    /// header, never logged), notices to `sink`.
    pub fn in_dir(dir: &Path, token: &str, sink: &'a dyn cidn::Sink, cfg: BatchConfig) -> Self {
        Self {
            git: Git::in_dir(dir).with_token(token),
            dir: Some(dir.to_owned()),
            sink,
            cfg,
            unwritten: Vec::new(),
            refused: Vec::new(),
            later: Vec::new(),
            unreached: None,
            unstarted: false,
            stderr_sink: Box::new(|line| {
                let _ = writeln!(std::io::stderr(), "{line}");
            }),
        }
    }

    /// [`Batch::in_dir`] with the lines for standard error routed to `gone`; for tests that capture them.
    pub fn in_dir_with_gone_sink<F>(
        dir: &Path,
        token: &str,
        sink: &'a dyn cidn::Sink,
        cfg: BatchConfig,
        gone: F,
    ) -> Self
    where
        F: FnMut(&str) + 'a,
    {
        Self {
            git: Git::in_dir(dir).with_token(token),
            dir: Some(dir.to_owned()),
            sink,
            cfg,
            unwritten: Vec::new(),
            refused: Vec::new(),
            later: Vec::new(),
            unreached: None,
            unstarted: false,
            stderr_sink: Box::new(gone),
        }
    }

    /// The shell's `fetch`: prune, and mirror every head to its remote-tracking ref; the marks of [`TRIED`] and
    /// [`UNENDED`] too.
    pub fn fetch(&self) -> i32 {
        self.git.run(&[
            "fetch",
            "-q",
            "--prune",
            "origin",
            "+refs/heads/*:refs/remotes/origin/*",
            &format!("+{TRIED}/*:{TRIED_HERE}/*"),
            &format!("+{UNENDED}/*:{UNENDED_HERE}/*"),
        ])
    }

    /// The waiting queue refs (`refs/remotes/origin/queue/`, prefix stripped), oldest first by committer
    /// date, capped at `max_batch`. An unreadable listing is empty, as `head` of nothing is nothing.
    pub fn waiting(&self) -> Vec<String> {
        self.try_waiting().unwrap_or_default()
    }

    /// [`Batch::waiting`], `None` when the listing failed.
    pub fn try_waiting(&self) -> Option<Vec<String>> {
        self.try_waiting_by(|_| ())
    }

    /// [`Batch::try_waiting`], sorted by the `place` of each tip before the batch is cut to its size; the oldest first
    /// where that is the same.
    pub fn try_waiting_by<K: Ord>(&self, place: impl Fn(&str) -> K) -> Option<Vec<String>> {
        let fmt = "%(objectname) %(refname:strip=4)";
        let (code, out) = self.git.capture(&[
            "for-each-ref",
            "--sort=committerdate",
            &format!("--format={fmt}"),
            "refs/remotes/origin/queue/",
        ]);
        if code != 0 {
            return None;
        }
        let mut tips: Vec<(&str, &str)> = out.lines().filter_map(|l| l.split_once(' ')).collect();
        tips.sort_by_key(|(sha, _)| place(sha));
        let mut refs: Vec<String> = tips.into_iter().map(|(_, name)| name.to_owned()).collect();
        refs.truncate(self.cfg.max_batch);
        Some(refs)
    }

    /// The tip of `origin/queue/<entry>`; a ref that vanished between the listing and its use is skipped
    /// with one line on stderr ([`cidn::Notice::QueueRefGone`]) and `None`, never an error.
    pub fn queue_sha(&mut self, entry: &str) -> Option<String> {
        let target = format!("origin/queue/{entry}");
        let (code, out) = self.git.capture(&["rev-parse", "--verify", "-q", &target]);
        let sha = out.trim().to_owned();
        if code != 0 || sha.is_empty() {
            let notice = cidn::Notice::QueueRefGone {
                entry: entry.to_owned(),
            };
            if let Some(line) = notice.line() {
                (self.stderr_sink)(&line);
            }
            return None;
        }
        Some(sha)
    }

    /// The rejected entries whose reason the forge did not take.
    pub fn unwritten_reasons(&self) -> &[String] {
        &self.unwritten
    }

    /// `reject REF REASON`: rename `queue/<ref>` to `queue-rejected/<ref>` in one atomic push, so a
    /// rejected ref is never left with neither name. On refusal the entry stays queued, both the log
    /// line and the status say so, and the answer is `false`: the caller must not report progress.
    /// A vanished ref is nothing to reject (still `true`): the run goes on.
    ///
    /// The reason is written first, as the ref `refs/queue-reasons/<tip>/<word>` ([`reason_word`]), so
    /// that whoever sees the rejection finds it. Without it `qbatch --settle` counts the rejection
    /// against nobody, so a forge which refuses the ref costs a repeated round and no wrong verdict.
    /// The entry is rejected all the same and is named by [`Batch::unwritten_reasons`].
    pub fn reject(&mut self, entry: &str, reason: &cidn::Reason) -> bool {
        let Some(sha) = self.queue_sha(entry) else {
            return true;
        };
        if self.rename_rejected(entry, &sha, reason_word(reason)) {
            let _ = cidn::announce(
                self.sink,
                &cidn::Notice::Rejected {
                    entry: entry.to_owned(),
                    reason: reason.clone(),
                },
                Some(&sha),
            );
            return true;
        }
        {
            let _ = cidn::announce(
                self.sink,
                &cidn::Notice::RejectRefusedLog {
                    entry: entry.to_owned(),
                    reason: reason.text(),
                },
                None,
            );
            let _ = cidn::announce(
                self.sink,
                &cidn::Notice::RejectRefused {
                    reason: reason.text(),
                },
                Some(&sha),
            );
        }
        false
    }

    /// Take the entry out of the queue for a reason [`cidn::Reason`] has no words for: `word` names it in [`REASONS`],
    /// `why` is what the run says and what the commit's status in `state` carries. `false` when the forge
    /// refused the rename (the entry stays queued); `true` when it is set aside or already gone.
    pub fn set_aside(
        &mut self,
        entry: &str,
        word: &str,
        state: cidf::StatusState,
        why: &str,
    ) -> bool {
        let Some(sha) = self.queue_sha(entry) else {
            return true;
        };
        if !self.rename_rejected(entry, &sha, word) {
            self.sink.say(&format!("queue: could not reject queue/{entry}: the forge refused the rename to queue-rejected, so it stays queued ({why})"));
            return false;
        }
        self.sink
            .say(&format!("queue: REJECTED queue/{entry}: {why}"));
        let status = cidn::Status {
            state,
            description: why.to_owned(),
            target_url: None,
        };
        if self.sink.set_status(&sha, &status).is_err() {
            self.sink
                .say(&format!("queue: could not set the status of {sha}"));
        }
        true
    }

    /// The reason ref first, then `queue/<entry>` becomes `queue-rejected/<entry>` in one update.
    fn rename_rejected(&mut self, entry: &str, sha: &str, word: &str) -> bool {
        let src = format!("+{sha}:refs/heads/queue-rejected/{entry}");
        let dst = format!(":refs/heads/queue/{entry}");
        let word = format!("+{sha}:{REASONS}/{sha}/{word}");
        if self.git.run(&["push", "-q", "origin", &word]) != 0 {
            self.unwritten.push(entry.to_owned());
        }
        // only while the ref is what was judged: a push since the last fetch keeps it queued
        let lease = format!("--force-with-lease=refs/heads/queue/{entry}:{sha}");
        self.git
            .run(&["push", "-q", "--atomic", &lease, "origin", &src, &dst])
            == 0
    }

    /// Whether the ref changes a configured signed path against main.
    pub fn touches_signed(&self, entry: &str) -> bool {
        let args = self.cfg.signed_args();
        if args.is_empty() {
            return false;
        }
        let target = format!("origin/main...origin/queue/{entry}");
        let mut argv: Vec<&str> = vec!["diff", "--name-only", &target, "--"];
        argv.extend(args);
        let (code, out) = self.git.capture(&argv);
        code == 0 && !out.trim().is_empty()
    }

    /// [`resolve_generated`] REF: complete a conflicted merge when the only conflicted paths are
    /// generated ones. `true` completed (one merge commit, regenerated); `false` not resolvable.
    pub fn resolve_generated(&mut self, entry: &str) -> bool {
        if self.cfg.generated_cmd.trim().is_empty() {
            return false;
        }
        let (code, out) = self
            .git
            .capture(&["diff", "--name-only", "--diff-filter=U"]);
        if code != 0 {
            return false;
        }
        let conflicted: Vec<String> = out
            .lines()
            .map(str::to_owned)
            .filter(|l| !l.is_empty())
            .collect();
        if conflicted.is_empty() {
            return false;
        }
        let list = format!("{} --list", self.cfg.generated_cmd);
        let (code, out, errors) = self.run_generator(&list, true);
        if code != 0 {
            self.note_no_answer(code, &errors);
            return false;
        }
        let gen = listed_paths(&out);
        for p in &conflicted {
            if !gen.iter().any(|g| g == p) {
                return false;
            }
        }
        for p in &conflicted {
            if self.git.run(&["checkout", "-q", "--ours", "--", p]) != 0 {
                return false;
            }
            if self.git.run(&["add", "--", p]) != 0 {
                return false;
            }
        }
        let cmd = self.cfg.generated_cmd.clone();
        let (code, _, errors) = self.run_generator(&cmd, false);
        if code != 0 {
            self.show_errors(&errors);
            self.note_no_answer(code, &errors);
            return false;
        }
        for p in &gen {
            if self.git.run(&["add", "--", p]) != 0 {
                return false;
            }
        }
        let joined = format!("{} ", conflicted.join(" "));
        let msg = format!("queue: {entry} (generated files regenerated: {joined})");
        if self.git.run(&[
            "-c",
            "core.editor=true",
            "commit",
            "-q",
            "--no-edit",
            "-m",
            &msg,
        ]) != 0
        {
            return false;
        }
        let _ = cidn::announce(
            self.sink,
            &cidn::Notice::ConflictRegenerated {
                entry: entry.to_owned(),
                paths: conflicted,
            },
            None,
        );
        true
    }

    /// [`regen_after_merge`]: after the refs are merged, regenerate once when the batch holds a merge
    /// commit, a replayed commit ([`REPLAYED_TRAILER`]) or a `Generated-by: flake-update` trailer. A
    /// failed generator, a touched signed path or a refused commit leaves the batch as merged; it never fails the run. Returns `true` committed.
    ///
    /// One case changes `kept`: the generator fails and the batch is one entry of the generator lane. That entry is
    /// rejected with the generator's error ([`cidn::Reason::Generator`]) and `kept` is left empty. A generator
    /// which says nothing about the tree ([`no_answer`]) is run again, [`NETWORK_TRIES`] times in all.
    pub fn regen_after_merge(&mut self, kept: &mut Vec<String>) -> bool {
        match self.regenerate(kept) {
            Regen::Committed => true,
            Regen::Unchanged => false,
            Regen::Failed(_) => {
                if !kept.is_empty() {
                    self.say_notice(&cidn::Notice::RegenerationFailed);
                }
                false
            }
            Regen::NoAnswer(what) => {
                self.say_no_answer(kept, &what);
                false
            }
        }
    }

    fn regenerate(&mut self, kept: &mut Vec<String>) -> Regen {
        if self.cfg.generated_cmd.trim().is_empty() {
            return Regen::Unchanged;
        }
        if !self.needs_regen() {
            return Regen::Unchanged;
        }
        let t0 = now_secs();
        let list = format!("{} --list", self.cfg.generated_cmd);
        let (code, out, errors) = self.run_generator(&list, true);
        let gen = listed_paths(&out);
        if code != 0 || gen.is_empty() {
            return self.regeneration_failed(kept, code, errors);
        }
        let cmd = self.cfg.generated_cmd.clone();
        let (code, _, errors) = self.run_generator(&cmd, false);
        if code != 0 {
            return self.regeneration_failed(kept, code, errors);
        }
        let changed = self.changed_paths(&gen);
        if changed.is_empty() {
            self.say_notice(&cidn::Notice::GeneratedFresh {
                seconds: now_secs() - t0,
            });
            return Regen::Unchanged;
        }
        let signed = self.cfg.signed_args();
        if !signed.is_empty()
            && self
                .status_porcelain(&signed)
                .is_some_and(|s| !s.is_empty())
        {
            self.reset_hard();
            self.clean_paths(&signed);
            self.say_notice(&cidn::Notice::RegenerationTouchedSigned);
            return Regen::Unchanged;
        }
        let mut add_argv: Vec<&str> = vec!["add", "--"];
        let changed_refs: Vec<&str> = changed.iter().map(String::as_str).collect();
        add_argv.extend(changed_refs.iter().copied());
        if self.git.run(&add_argv) != 0 {
            self.reset_hard();
            self.say_notice(&cidn::Notice::RegenerationCommitFailed);
            return Regen::Unchanged;
        }
        let msg = format!(
            "queue: generated files regenerated after merging {}",
            kept.join(" ")
        );
        let trailer = format!("Queue-Automation: {}", self.cfg.automation_trailer);
        let mut commit_argv: Vec<&str> = vec!["commit", "-q", "-m", &msg, "-m", &trailer, "--"];
        commit_argv.extend(changed_refs.iter().copied());
        if self.git.run(&commit_argv) != 0 {
            self.reset_hard();
            self.say_notice(&cidn::Notice::RegenerationCommitFailed);
            return Regen::Unchanged;
        }
        self.say_notice(&cidn::Notice::Regenerated {
            changed,
            seconds: now_secs() - t0,
        });
        Regen::Committed
    }

    /// The generator of [`Batch::regen_after_merge`] failed: the checkout is put back and the end of its error
    /// output is shown. An entry of the generator lane that is alone in its batch is rejected with the error,
    /// unless the run says nothing about the tree.
    fn regeneration_failed(&mut self, kept: &mut Vec<String>, code: i32, errors: String) -> Regen {
        self.reset_hard();
        self.show_errors(&errors);
        if let Some(what) = no_answer(code, &errors) {
            return Regen::NoAnswer(what);
        }
        // one which did not start is the entry's only where main's starts: the run on main tells (`find_cause`)
        if !could_not_start(code)
            && matches!(kept.as_slice(), [entry] if in_lane(entry, &self.cfg.generator_lane))
        {
            self.reject_for_generator(&kept[0], &errors);
            kept.clear();
        }
        Regen::Failed(errors)
    }

    fn reject_for_generator(&mut self, entry: &str, errors: &str) {
        let reason = cidn::Reason::Generator {
            error: error_line(errors).to_owned(),
        };
        if !self.reject(entry, &reason) {
            self.refuse(entry);
        }
    }

    fn show_errors(&mut self, errors: &str) {
        let lines: Vec<&str> = errors.split_terminator('\n').collect();
        for line in &lines[lines.len().saturating_sub(ERROR_TAIL_LINES)..] {
            (self.stderr_sink)(line);
        }
    }

    /// Run the generator, again while it says nothing about the tree: the exit code, what it wrote to standard output (where
    /// `keep_output` asks for it) and the error output, of the last run.
    fn run_generator(&mut self, cmd: &str, keep_output: bool) -> (i32, String, String) {
        let mut tried = 1;
        loop {
            let stdout = if keep_output {
                Stdio::piped()
            } else {
                Stdio::null()
            };
            let ran = run_shell_errors(&self.git_dir(), cmd, stdout);
            let what = no_answer(ran.0, &ran.2);
            let Some(what) = what.filter(|_| tried < NETWORK_TRIES) else {
                return ran;
            };
            tried += 1;
            (self.stderr_sink)(&format!(
                "queue: the generator {what}, run {tried} of {NETWORK_TRIES} in {}s",
                self.cfg.network_pause.as_secs()
            ));
            std::thread::sleep(self.cfg.network_pause);
        }
    }

    fn note_no_answer(&mut self, code: i32, errors: &str) {
        self.unstarted |= could_not_start(code);
        if let Some(what) = no_answer(code, errors) {
            self.unreached = Some(what);
        }
    }

    fn say_no_answer(&mut self, entries: &[String], what: &str) {
        (self.stderr_sink)(&format!(
            "queue: nothing is checked, {} stays queued: in {NETWORK_TRIES} runs the generator {what}",
            entries.join(" ")
        ));
    }

    /// `nothing_to_land REF`: the ref adds nothing to main: said, statused success, and dropped.
    /// A sibling of the cleanup wrappers: today's tip is put in the place of a recorded
    /// one only through [`Batch::nothing_to_land_at`] with that recorded tip; this form
    /// records none, so it drops nothing and names the entry. (Batch-internal uses call
    /// the `_at` forms with the tips the batch was built from.)
    pub fn nothing_to_land(&mut self, entry: &str) -> bool {
        (self.stderr_sink)(&format!(
            "queue: queue/{entry} skipped by cleanup: no recorded tip"
        ));
        true
    }

    /// Drop `entry` as nothing to land, but only while its tip still is the recorded
    /// `expected`: a ref the batch was built from keeps its new tip in the line when
    /// it was pushed again. No recorded tip, no drop (the callers name the skip).
    fn nothing_to_land_at(&mut self, entry: &str, expected: &str) -> Option<()> {
        let sha = self.queue_sha(entry)?;
        if expected != sha {
            return None;
        }
        let _ = cidn::announce(
            self.sink,
            &cidn::Notice::NothingToLandLog {
                entry: entry.to_owned(),
            },
            None,
        );
        let _ = cidn::announce(self.sink, &cidn::Notice::NothingToLand, Some(&sha));
        self.delete_entry(entry, &sha);
        Some(())
    }

    /// `main_holds_ref REF`: `true` when merging the ref onto main alone gives main's own tree.
    pub fn main_holds_ref(&self, entry: &str) -> bool {
        let target = format!("origin/queue/{entry}");
        let (code, out) = self
            .git
            .capture(&["merge-tree", "--write-tree", "origin/main", &target]);
        if code != 0 {
            return false;
        }
        let merged_tree = out.lines().next().unwrap_or("").trim();
        if merged_tree.is_empty() {
            return false;
        }
        let (code, tree) = self.git.capture(&["rev-parse", "origin/main^{tree}"]);
        code == 0 && tree.trim() == merged_tree
    }

    /// `drop_if_main_holds SHA REF...`: `true` (and every ref dropped) when SHA's tree is exactly
    /// main's tree; `false` otherwise, dropped nothing. A ref whose tip moved since the batch was
    /// built keeps its new tip: only the tip the batch held is dropped, by lease on that tip.
    pub fn drop_if_main_holds(&mut self, sha: &str, refs: &[String]) -> bool {
        // No recorded tips: every entry is skipped and named. Today's tip is never
        // put in a built tip's place — an old matching tree could then delete a
        // replacement pushed since the batch was built.
        let built: Vec<Option<String>> = refs.iter().map(|_| None).collect();
        self.drop_if_main_holds_at(sha, refs, &built)
    }

    /// [`Batch::drop_if_main_holds`] with the tips the batch was built from, one per ref: an
    /// entry without a recorded tip (`None`, or none listed) is skipped, its ref stays; a
    /// moved tip drops nothing and says nothing.
    pub fn drop_if_main_holds_at(
        &mut self,
        sha: &str,
        refs: &[String],
        built: &[Option<String>],
    ) -> bool {
        let arg = format!("{sha}^{{tree}}");
        let (code_a, tree_a) = self.git.capture(&["rev-parse", &arg]);
        let (code_b, tree_b) = self.git.capture(&["rev-parse", "origin/main^{tree}"]);
        if code_a != 0 || code_b != 0 || tree_a.trim() != tree_b.trim() {
            return false;
        }
        for (i, entry) in refs.iter().enumerate() {
            let Some(want) = built.get(i).and_then(Option::as_deref) else {
                (self.stderr_sink)(&format!(
                    "queue: queue/{entry} skipped by cleanup: no recorded tip"
                ));
                continue;
            };
            self.nothing_to_land_at(entry, want);
        }
        true
    }

    /// The entries whose rejection the forge refused, or whose ref it did not delete, since the last build began
    /// (all of them, where the build could not begin on main),
    /// so the run reports failure instead of reading an empty batch as success.
    pub fn build_refused(&self) -> &[String] {
        &self.refused
    }

    /// The entries the last build left out: they conflict with an entry which is in the batch, which says nothing
    /// about them while that one has not landed. They wait for a batch of their own.
    pub fn take_later(&mut self) -> Vec<String> {
        std::mem::take(&mut self.later)
    }

    /// `entry` cannot be put on what the batch holds. With nothing `kept` before it that is main itself, and it is
    /// rejected; else it is left for later, when fewer are before it.
    fn does_not_fit(&mut self, entry: &str, kept: &[String], reason: &cidn::Reason) {
        if !kept.is_empty() {
            self.later.push(entry.to_owned());
        } else if !self.reject(entry, reason) {
            self.refuse(entry);
        }
    }

    /// Record a rejection or a delete the forge refused.
    fn refuse(&mut self, entry: &str) {
        if !self.refused.iter().any(|e| e == entry) {
            self.refused.push(entry.to_owned());
        }
    }

    /// `build REF...`: the batch on branch `batch`, signed refs first. Returns the kept refs in batch
    /// order. Refs which conflict with main are rejected, those which conflict with a ref before them are
    /// handed up through [`Batch::take_later`]; a ref main already holds is dropped. A rejection the
    /// forge refuses, and an entry git itself could not merge, is handed up through [`Batch::build_refused`].
    pub fn build(&mut self, refs: &[String]) -> Vec<String> {
        self.refused.clear();
        self.later.clear();
        let mut refs = refs.to_vec();
        // how often the batch was made again because the generator passed on it after all
        let mut again = 1;
        loop {
            let before = self.untracked();
            self.unreached = None;
            self.unstarted = false;
            let (mut kept, points) = self.merge_all(&refs, &before);
            if let Some(what) = self.unreached.take() {
                self.say_no_answer(&refs, &what);
                refs.iter().for_each(|entry| self.refuse(entry));
                kept.clear();
            }
            if kept.is_empty() {
                return kept;
            }
            let ended = self.regenerate(&mut kept);
            if before.is_some() {
                self.reset_hard();
            }
            self.remove_new(&before);
            match ended {
                Regen::Unchanged | Regen::Committed => return kept,
                Regen::NoAnswer(what) => {
                    self.say_no_answer(&kept, &what);
                    kept.iter().for_each(|entry| self.refuse(entry));
                    return Vec::new();
                }
                // rejected already: alone, and of the generator lane
                Regen::Failed(_) if kept.is_empty() => return kept,
                Regen::Failed(errors) => match self.find_cause(&kept, &points, &before) {
                    Ok(Found::Cause(cause)) => {
                        refs = kept;
                        refs.retain(|entry| *entry != cause);
                    }
                    Ok(Found::Nothing) => {
                        self.say_notice(&cidn::Notice::RegenerationFailed);
                        return kept;
                    }
                    Ok(Found::PassesNow) if again < NETWORK_TRIES => {
                        again += 1;
                        refs = kept;
                    }
                    Ok(Found::PassesNow) => {
                        self.show_errors(&errors);
                        (self.stderr_sink)(&format!(
                            "queue: nothing is checked, {} stays queued: the generator fails on the batch and passes when run again",
                            kept.join(" ")
                        ));
                        kept.iter().for_each(|entry| self.refuse(entry));
                        return Vec::new();
                    }
                    Err(what) => {
                        self.show_errors(&errors);
                        self.say_no_answer(&kept, &what);
                        kept.iter().for_each(|entry| self.refuse(entry));
                        return Vec::new();
                    }
                },
            }
        }
    }

    /// The generator failed on the batch: find the entry it fails on by running it alone, on main and on the
    /// batch as it stood after each entry (`points`). The entry the generator also fails on alone on main is
    /// rejected; one it fails on only behind the others is left for a later batch. The error is what happened to a
    /// run which said nothing about the tree.
    fn find_cause(
        &mut self,
        kept: &[String],
        points: &[String],
        before: &Option<HashSet<String>>,
    ) -> Result<Found, String> {
        let (code, head) = self.git.capture(&["rev-parse", "HEAD"]);
        if code != 0 || points.len() != kept.len() {
            return Ok(Found::Nothing);
        }
        let cause = self.probe_for_cause(kept, points, before);
        if !matches!(cause, Ok(Found::Cause(_))) {
            let _ = self
                .git
                .run(&["checkout", "-q", "-B", "batch", head.trim()]);
        }
        cause
    }

    fn probe_for_cause(
        &mut self,
        kept: &[String],
        points: &[String],
        before: &Option<HashSet<String>>,
    ) -> Result<Found, String> {
        if let Some((code, _)) = self.probe("origin/main", before)? {
            if could_not_start(code) {
                return Err(format!(
                    "could not be started, on main either (exit {code})"
                ));
            }
            return Ok(Found::Nothing);
        }
        // the first point the generator fails on: it passes before `low` and fails at `high`
        let (mut low, mut high) = (0, points.len() - 1);
        let Some((_, mut errors)) = self.probe(&points[high], before)? else {
            return Ok(Found::PassesNow);
        };
        while low < high {
            let middle = low + (high - low) / 2;
            match self.probe(&points[middle], before)? {
                Some((_, failed)) => (high, errors) = (middle, failed),
                None => low = middle + 1,
            }
        }
        let cause = kept[high].clone();
        if high > 0 {
            let target = format!("origin/queue/{cause}");
            let alone = self.git.run(&["checkout", "-q", "--detach", "origin/main"]) == 0
                && self.git.run_silent(&["merge", "-q", "--no-edit", &target]) == 0;
            let failed = match alone {
                true => self.probe("HEAD", before)?,
                false => {
                    let _ = self.git.run_quiet(&["merge", "--abort"]);
                    None
                }
            };
            let Some((_, failed)) = failed else {
                (self.stderr_sink)(&format!(
                    "queue: the generator fails on queue/{cause} only behind the entries before it; it waits for a later batch"
                ));
                self.later.push(cause.clone());
                return Ok(Found::Cause(cause));
            };
            errors = failed;
        }
        self.show_errors(&errors);
        self.reject_for_generator(&cause, &errors);
        Ok(Found::Cause(cause))
    }

    /// Run the generator on `commit`: `None` it succeeds, else its exit code and error output. The checkout is put
    /// back.
    fn probe(
        &mut self,
        commit: &str,
        before: &Option<HashSet<String>>,
    ) -> Result<Option<(i32, String)>, String> {
        if self.git.run(&["checkout", "-q", "--detach", commit]) != 0 {
            return Err(format!("could not be run: {commit} cannot be checked out"));
        }
        let cmd = self.cfg.generated_cmd.clone();
        let (code, _, errors) = self.run_generator(&cmd, false);
        self.reset_hard();
        self.remove_new(before);
        match no_answer(code, &errors) {
            _ if code == 0 => Ok(None),
            Some(what) => Err(what),
            None => Ok(Some((code, errors))),
        }
    }

    /// Merge `refs` onto main on the branch `batch`: the kept ones, and the commit the branch was at after each.
    fn merge_all(
        &mut self,
        refs: &[String],
        before: &Option<HashSet<String>>,
    ) -> (Vec<String>, Vec<String>) {
        // else this batch would stand on the last one
        if self
            .git
            .run(&["checkout", "-q", "-B", "batch", "origin/main"])
            != 0
        {
            (self.stderr_sink)(&format!(
                "queue: the checkout cannot be put on main; {} stays queued",
                refs.join(" ")
            ));
            refs.iter().for_each(|entry| self.refuse(entry));
            return (Vec::new(), Vec::new());
        }
        let mut points: Vec<String> = Vec::with_capacity(refs.len());
        let mut ordered: Vec<String> = Vec::with_capacity(refs.len());
        for r in refs {
            if self.touches_signed(r) {
                ordered.push(r.clone());
            }
        }
        for r in refs {
            if !self.touches_signed(r) {
                ordered.push(r.clone());
            }
        }
        let mut kept: Vec<String> = Vec::new();
        for r in &ordered {
            // where the branch stands after the entry kept last
            if kept.len() > points.len() {
                points.push(self.head());
            }
            let target = format!("origin/queue/{r}");
            if self
                .git
                .succeeds(&["merge-base", "--is-ancestor", &target, "HEAD"])
            {
                kept.push(r.clone());
                continue;
            }
            if self.main_holds_ref(r) {
                match self.queue_sha(r) {
                    Some(tip) => {
                        self.nothing_to_land_at(r, &tip);
                    }
                    None => {
                        (self.stderr_sink)(&format!(
                            "queue: queue/{r} skipped by cleanup: no recorded tip"
                        ));
                    }
                }
                continue;
            }
            if self.touches_signed(r) {
                let mut code =
                    self.git
                        .run_silent(&["merge-base", "--is-ancestor", "HEAD", &target]);
                if code == 0 {
                    // Nothing but git itself can stop a fast-forward.
                    code = match self.git.run_silent(&["merge", "-q", "--ff-only", &target]) {
                        0 => 0,
                        failed => failed.max(2),
                    };
                }
                match code {
                    0 => kept.push(r.clone()),
                    1 => {
                        let paths = self.cfg.signed_paths.clone();
                        self.does_not_fit(r, &kept, &cidn::Reason::SignedPaths { paths });
                    }
                    code => {
                        self.reset_hard();
                        self.not_merged(r, code);
                    }
                }
                continue;
            }
            let msg = format!("queue: {r}");
            let code = self
                .git
                .run_silent(&["merge", "-q", "--no-edit", "-m", &msg, &target]);
            if code == 0 || code == 1 && self.resolve_generated(r) {
                kept.push(r.clone());
                continue;
            }
            let _ = self.git.run_quiet(&["merge", "--abort"]);
            self.reset_hard();
            self.remove_new(before);
            // a generator the network stopped says nothing about the entry
            if self.unreached.is_some() {
                break;
            }
            // nor does one which does not start on main either; the others go on
            if std::mem::take(&mut self.unstarted) && !self.starts_on_main(before) {
                (self.stderr_sink)(&format!(
                    "queue: queue/{r} stays queued: its conflict needs the generator, which does not start on main"
                ));
                self.refuse(r);
                continue;
            }
            // Git says 1 for a conflict, and for a fast-forward it could not write. What has no commit in common with
            // main never merges either.
            let conflict = match code {
                1 => {
                    self.git
                        .run_silent(&["merge-base", "--is-ancestor", "HEAD", &target])
                        == 1
                }
                _ => self.git.run_silent(&["merge-base", "HEAD", &target]) == 1,
            };
            if conflict {
                self.does_not_fit(r, &kept, &cidn::Reason::Conflict);
            } else {
                self.not_merged(r, code);
            }
        }
        if kept.len() > points.len() {
            points.push(self.head());
        }
        (kept, points)
    }

    /// Whether the generator can be started on main; the checkout is left on the branch `batch`.
    fn starts_on_main(&mut self, before: &Option<HashSet<String>>) -> bool {
        let probed = self.probe("origin/main", before);
        let _ = self.git.run(&["checkout", "-q", "batch"]);
        !matches!(probed, Ok(Some((code, _))) if could_not_start(code))
    }

    fn head(&self) -> String {
        self.git.capture(&["rev-parse", "HEAD"]).1.trim().to_owned()
    }

    /// Git could not do the merge (a full disk, a file it may not write), which says nothing about the entry.
    fn not_merged(&mut self, entry: &str, code: i32) {
        (self.stderr_sink)(&format!(
            "queue: git could not merge queue/{entry} (exit code {code}), which is no conflict; it stays queued"
        ));
        self.refuse(entry);
    }

    /// `landed_cleanup REF...`: after a landing, delete the queue refs whose tip is on main.
    pub fn landed_cleanup(&mut self, refs: &[String]) {
        // No recorded tips: every entry is skipped and named (see
        // [`Batch::drop_if_main_holds`]).
        let built: Vec<Option<String>> = refs.iter().map(|_| None).collect();
        self.landed_cleanup_at(refs, &built)
    }

    /// [`Batch::landed_cleanup`] with the tips the batch was built from, one per ref: a ref
    /// pushed again since then keeps its new tip — never marked landed, never deleted — even
    /// when the old batch's content reached main. An entry without a recorded tip is skipped.
    /// The delete is leased on the built tip.
    pub fn landed_cleanup_at(&mut self, refs: &[String], built: &[Option<String>]) {
        // never on stale tracking refs: what stays is found by the next run
        if self.fetch() != 0 {
            (self.stderr_sink)("queue: no cleanup after the landing: the fetch failed");
            return;
        }
        for (i, entry) in refs.iter().enumerate() {
            if built.get(i).and_then(Option::as_deref).is_none() {
                (self.stderr_sink)(&format!(
                    "queue: queue/{entry} skipped by cleanup: no recorded tip"
                ));
                continue;
            }
            let target = format!("origin/queue/{entry}");
            let (code, out) = self.git.capture(&["rev-parse", &target]);
            if code != 0 {
                continue;
            }
            let sha = out.trim().to_owned();
            if sha.is_empty() {
                continue;
            }
            let Some(want) = built.get(i).and_then(Option::as_deref) else {
                continue;
            };
            if want != sha {
                continue;
            }
            if self
                .git
                .succeeds(&["merge-base", "--is-ancestor", &sha, "origin/main"])
            {
                let _ = cidn::announce(self.sink, &cidn::Notice::Landed, Some(&sha));
                self.delete_entry(entry, &sha);
            }
        }
    }

    // -- helpers --

    /// Delete `queue/<entry>`, only while it still is `sha`: what was pushed since stays in the line. A ref which
    /// stands at `sha` after it is a refusal.
    fn delete_entry(&mut self, entry: &str, sha: &str) {
        let lease = format!("--force-with-lease=refs/heads/queue/{entry}:{sha}");
        let name = format!("refs/heads/queue/{entry}");
        let dst = format!(":{name}");
        if self.git.run(&["push", "-q", &lease, "origin", &dst]) == 0 {
            return;
        }
        let (code, out) = self.git.capture(&["ls-remote", "origin", &name]);
        if code != 0 || out.starts_with(sha) {
            (self.stderr_sink)(&format!(
                "queue: queue/{entry} is done with, but the forge did not delete it"
            ));
            self.refuse(entry);
        }
    }

    fn say_notice(&self, notice: &cidn::Notice) {
        let _ = cidn::announce(self.sink, notice, None);
    }

    fn git_dir(&self) -> Option<PathBuf> {
        self.dir.clone()
    }

    fn needs_regen(&self) -> bool {
        let (code, out) =
            self.git
                .capture(&["rev-list", "--merges", "--count", "origin/main..HEAD"]);
        if code == 0 {
            if let Ok(n) = out.trim().parse::<i64>() {
                if n > 0 {
                    return true;
                }
            }
        }
        let (code, out) = self.git.capture(&[
            "log",
            "--format=%(trailers:key=Generated-by)%(trailers:key=Queue-Replayed)",
            "origin/main..HEAD",
        ]);
        if code == 0 {
            return out
                .lines()
                .any(|l| l.trim() == "Generated-by: flake-update" || l.trim() == REPLAYED_TRAILER);
        }
        false
    }

    fn changed_paths(&self, gen: &[String]) -> Vec<String> {
        let mut argv: Vec<&str> = vec!["status", "--porcelain", "--untracked-files=all", "--"];
        argv.extend(gen.iter().map(String::as_str));
        let (code, out) = self.git.capture(&argv);
        if code != 0 {
            return Vec::new();
        }
        out.lines()
            .filter_map(|l| {
                let p = l.get(3..)?;
                let p = p.trim();
                // Porcelain quotes unusual names; the shell's `sed 's/^...//'` keeps the quotes. Keep
                // the raw remainder, trimmed of the separating spaces the shell's `tr` leaves.
                if p.starts_with('"') && p.ends_with('"') && p.len() >= 2 {
                    Some(p[1..p.len() - 1].to_owned())
                } else {
                    Some(p.to_owned())
                }
            })
            .filter(|l| !l.is_empty())
            .collect()
    }

    fn status_porcelain(&self, paths: &[&str]) -> Option<String> {
        let mut argv: Vec<&str> = vec!["status", "--porcelain", "--untracked-files=all", "--"];
        argv.extend(paths.iter().copied());
        let (code, out) = self.git.capture(&argv);
        if code == 0 {
            Some(out)
        } else {
            None
        }
    }

    /// The files of the checkout git does not know, where a generator is configured which may add some.
    fn untracked(&self) -> Option<HashSet<String>> {
        if self.cfg.generated_cmd.trim().is_empty() {
            return None;
        }
        let (code, out) = self
            .git
            .capture(&["ls-files", "-z", "--others", "--exclude-standard"]);
        (code == 0).then(|| {
            out.split('\0')
                .filter(|f| !f.is_empty())
                .map(str::to_owned)
                .collect()
        })
    }

    /// Remove what a generator left behind: the unknown files which were not there `before`. A merge of an entry
    /// which adds such a file would fail, and the entry would look like one in conflict.
    fn remove_new(&self, before: &Option<HashSet<String>>) {
        let (Some(before), Some(now)) = (before, self.untracked()) else {
            return;
        };
        let dir = self.dir.clone().unwrap_or_default();
        for file in now.difference(before) {
            let _ = std::fs::remove_file(dir.join(file));
        }
    }

    fn clean_paths(&self, paths: &[&str]) {
        let mut argv: Vec<&str> = vec!["clean", "-fdq", "--"];
        argv.extend(paths.iter().copied());
        let _ = self.git.run_quiet(&argv);
    }

    fn reset_hard(&self) {
        let _ = self.git.run_quiet(&["reset", "-q", "--hard", "HEAD"]);
    }
}

/// The commits the queue or main may have checked with this very tree: the batches under `refs`, and all of `main`, also
/// one whose change was taken out again. `None`: git cannot read them.
pub(crate) fn checked_with_tree(
    git: &Git,
    refs: &str,
    main: &str,
    tree: &str,
) -> Option<Vec<String>> {
    let batches = ["for-each-ref", "--format=%(tree) %(objectname)", refs];
    let landed = ["log", "--no-show-signature", "--format=%T %H", main, "--"];
    let mut found = Vec::new();
    for ask in [&batches[..], &landed[..]] {
        let (code, out) = git.capture(ask);
        if code != 0 {
            return None;
        }
        let of_tree = out
            .lines()
            .filter_map(|l| l.split_once(' '))
            .filter(|(of, _)| *of == tree)
            .map(|(_, sha)| sha.to_owned());
        found.extend(of_tree);
    }
    Some(found)
}

/// `gitq` of the shell: no machine configuration (`GIT_CONFIG_COUNT=0`, `GIT_CONFIG_SYSTEM=/dev/null`,
/// so a plain fetch is not routed to a lagging local copy) and the forge credential as
fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// One run of the generator in `regen_after_merge`: its exit code, what it wrote to `stdout` (when that is a
/// pipe) and its error output. The error goes to a file, as the shell's `2>"$err"`, so a process the generator
/// leaves behind cannot hold the run open. Without a temporary file the run happens all the same, unheard.
fn run_shell_errors(dir: &Option<PathBuf>, cmd: &str, stdout: Stdio) -> (i32, String, String) {
    let mut c = Command::new("sh");
    c.args(["-c", cmd]);
    if let Some(d) = dir {
        c.current_dir(d);
    }
    c.stdout(stdout);
    let mut file = tempfile::tempfile().ok();
    match file.as_ref().and_then(|f| f.try_clone().ok()) {
        Some(handle) => c.stderr(Stdio::from(handle)),
        None => c.stderr(Stdio::null()),
    };
    let (code, out) = match c.output() {
        Ok(out) => (
            crate::gitproc::code_of(out.status),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ),
        Err(_) => (127, String::new()),
    };
    let mut errors = Vec::new();
    if let Some(f) = file.as_mut() {
        if f.seek(SeekFrom::Start(0)).is_ok() {
            let _ = f.read_to_end(&mut errors);
        }
    }
    (code, out, String::from_utf8_lossy(&errors).into_owned())
}

/// A shell's exit codes for a command it cannot execute and for one it does not find.
fn could_not_start(code: i32) -> bool {
    matches!(code, 126 | 127)
}

/// What happened to a failed run of the generator which says nothing about the tree: it was ended by a signal
/// (`129` and up is how a shell says that) or the network stopped it. `None`: it judged the tree, or could not be
/// started ([`could_not_start`]: what that says is for the run on main to tell).
fn no_answer(code: i32, errors: &str) -> Option<String> {
    match code {
        0 | 126 | 127 => return None,
        129.. => return Some(format!("was ended by signal {} (exit {code})", code - 128)),
        _ => {}
    }
    stopped_by_network(errors)
        .then(|| format!("could not reach the network ({})", error_line(errors)))
}

/// Of the error output, what follows the generator's own last `error:` or `fatal:` line decides (cargo names the
/// cause below it), without nix's warnings and the log lines of a builder (`> `): a warning about a cache beside a
/// real failure is none. Where no line is such an error, all of it counts. A wrapper's `regen-generated:` summary
/// is none either: the error is above it.
fn stopped_by_network(errors: &str) -> bool {
    let lines: Vec<&str> = errors.lines().map(str::trim_start).collect();
    let from = lines
        .iter()
        .rposition(|line| line.starts_with("error:") || line.starts_with("fatal:"));
    lines[from.unwrap_or(0)..]
        .iter()
        .filter(|line| from.is_none() || !(line.starts_with("warning:") || line.starts_with('>')))
        .any(|line| {
            let line = line.to_ascii_lowercase();
            NETWORK_ERRORS.iter().any(|words| line.contains(words))
        })
}

/// The paths `--list` printed, one per line.
fn listed_paths(out: &str) -> Vec<String> {
    out.lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

/// The one line of a failed generator's error output that a rejection shows: the last one that begins, after
/// spaces, with `error:`, `fatal:` or `regen-generated:` and goes on; else the last line that is not empty; else
/// `no output`.
fn error_line(errors: &str) -> &str {
    let lines = || errors.split_terminator('\n').rev();
    last_error(errors)
        .or_else(|| lines().find(|l| !l.is_empty()))
        .unwrap_or("no output")
}

/// The last line which begins, after spaces, with `error:`, `fatal:` or `regen-generated:` and goes on.
fn last_error(errors: &str) -> Option<&str> {
    errors.split_terminator('\n').rev().find(|line| {
        let line = line.trim_start_matches(' ');
        ["error:", "fatal:", "regen-generated:"]
            .iter()
            .any(|p| line.strip_prefix(p).is_some_and(|rest| !rest.is_empty()))
    })
}

#[cfg(test)]
mod tests {
    use super::{checked_with_tree, error_line, in_lane};
    use crate::gitproc::Git;

    /// Batches or a main which git cannot read are not the same as none.
    #[test]
    fn a_batch_or_a_main_git_cannot_read_is_not_overlooked() {
        let dir = tempfile::tempdir().unwrap();
        let git = Git::in_dir(dir.path());
        assert_eq!(git.run(&["init", "-q"]), 0);
        let refs = "refs/remotes/origin/queue-batch/";
        let tree = "a".repeat(40);
        let look = |main: &str| checked_with_tree(&git, refs, main, &tree);
        assert_eq!(look("main"), None);
        let who = ["-c", "user.name=t", "-c", "user.email=t@invalid"];
        let commit = ["commit", "-q", "--allow-empty", "--no-gpg-sign", "-m", "c"];
        assert_eq!(git.run(&[&who[..], &commit[..]].concat()), 0);
        assert_eq!(look("HEAD"), Some(Vec::new()));
        let lost = dir.path().join(".git").join(refs).join("1-1");
        std::fs::create_dir_all(lost.parent().unwrap()).unwrap();
        std::fs::write(&lost, format!("{}\n", "b".repeat(40))).unwrap();
        assert_eq!(look("HEAD"), None);
    }

    #[test]
    fn an_entry_lies_in_a_lane_by_its_whole_first_part() {
        for lane in ["gen", "gen/"] {
            assert!(in_lane("gen/abc", lane), "{lane}");
            assert!(!in_lane("genx/abc", lane), "{lane}");
            assert!(!in_lane("gen", lane), "{lane}");
        }
        assert!(!in_lane("gen/abc", ""));
        assert!(!in_lane("gen/abc", "/"));
    }

    #[test]
    fn the_line_shown_is_the_last_that_names_an_error() {
        for (errors, line) in [
            ("error: one\nerror: two\ntrace: later\n", "error: two"),
            (
                "error:\n       error: indented\n\n",
                "       error: indented",
            ),
            ("fatal: unable to access\nmore\n", "fatal: unable to access"),
            (
                "regen-generated: stale\nwarning: x\n",
                "regen-generated: stale",
            ),
        ] {
            assert_eq!(error_line(errors), line, "{errors:?}");
        }
    }

    #[test]
    fn without_such_a_line_it_is_the_last_that_is_not_empty() {
        for (errors, line) in [
            // nothing after the colon, a tab before the word and a word inside a line name no error
            ("error:\nlast words\n\n", "last words"),
            ("\terror: tabbed\nafter\n", "after"),
            ("note: error: inside\n", "note: error: inside"),
            ("first\n  \n", "  "),
            ("no line end", "no line end"),
            ("", "no output"),
            ("\n\n", "no output"),
        ] {
            assert_eq!(error_line(errors), line, "{errors:?}");
        }
    }
}
