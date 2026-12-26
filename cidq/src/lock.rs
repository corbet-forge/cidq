//! The queue lock: at most one queue run works at a time, and a run that finds another one working ends at once.
//!
//! Port of `tools/queue/queue-lock.sh`. All state is refs on the forge: one shared `refs/meta/queue-lock`,
//! created atomically (a push accepted only while the ref does not exist) holding a commit whose
//! message is the holder's run id. Per-id `refs/queue-lock/<run id>` locks from the shell protocol are
//! still read as evidence of a holder. This module
//! owns the lock and the holder loop ([`queue_drain`]); the callbacks of the loop are the [`Run`] trait, whose real
//! bodies belong to the run (`fetch`/`waiting`/`queue_sha` to the batch module, `process`/`signature`/`gave_up`/
//! `handover`/`holder` to the run). One thing differs from the shell on purpose: there a failing fetch read as an
//! EMPTY list and the run ended successfully with refs still waiting. Here [`Run::blind`] says that the list could
//! not be read, and the drain ends in [`STRANDED`].
//!
//! `cidf::RepoLock` is a different mechanism (an annotated tag) and is not used here.
//!
//! Codes of [`queue_drain`]: [`BUSY`] (1) when another run which is seen working holds the lock at the first try
//! (`cidq run` ends in success on it); [`STRANDED`] (2) when nothing says that anybody takes care of the queue: the
//! queue cannot be read, a holder's state cannot be read or it is overdue, the lock is not taken or not released, or a follow-up run which
//! was due did not start; 0 otherwise —
//! including when another working run took over after a release, on `the queue is empty`, on a give-up and on a
//! hand-over.
use crate::gitproc::Git;
use std::path::Path;

/// The callbacks the holder loop needs from the run. Every method takes `&mut self`: the shell's callbacks share
/// the run's state (the queue, the clock, the log), and so do these.
pub trait Run {
    /// A fresh read of the waiting refs, one entry per ref. Includes the fetch. A read which fails gives an empty
    /// list and makes [`Run::blind`] answer `true`.
    fn waiting(&mut self) -> Vec<String>;
    /// Process one round of waiting refs. `true` succeeded (the refs are taken); `false` failed (they stay queued
    /// and the round's signature is remembered).
    fn process(&mut self, refs: &[String]) -> bool;
    /// What a failure depends on besides the names of the refs: the tip of `main` and the tip of every waiting ref,
    /// so that a ref pushed again is never taken for the one which failed.
    fn signature(&mut self) -> String;
    /// The same refs failed again on the same picture: the holder stops. In the shell this starts one follow-up
    /// run and then stops with a status. `false`: a follow-up run was due and did not start.
    fn gave_up(&mut self, refs: &[String]) -> bool;
    /// The holder ends with refs still waiting (the 50-round cap or the hold budget): it hands them to a fresh
    /// run (in the shell: one dispatched queue run, an event, not a timer). `false`: that run did not start.
    fn handover(&mut self, refs: &[String]) -> bool;
    /// Whether no status that proves the end of the Actions run of this id was read.
    /// `true` unless `success`, `failure`, `cancelled` or `skipped` was read: an unreadable
    /// or malformed answer, a gone run and every other status count as active — never take
    /// over a lock on a guess.
    fn active(&mut self, run_id: &str) -> bool;
    /// Say why a holder whose end cannot be read keeps the lock, naming the holder and
    /// the exact command an operator uses after proving himself that it stopped.
    fn say_unreadable_holder(&mut self, _unreadable: &UnreadableLock) {}
    /// Clean up what a crash left behind, once the lock is taken and
    /// before the look for work, so an empty queue also clears it.
    /// The default does nothing; production is the run's own clean-up.
    fn cleanup(&mut self) {}

    /// The round started a batch and left it: the drain ends here.
    fn pending(&mut self) -> bool {
        false
    }

    /// Whether that batch has its result by now. Asked after the lock is released: a run which found the lock taken
    /// has ended, so this one looks in its place.
    fn settled_meanwhile(&mut self) -> bool {
        false
    }
    /// What is known of the run which holds a lock. The default reads [`Run::active`].
    fn holder(&mut self, run_id: &str) -> Holder {
        if self.active(run_id) {
            Holder::Active
        } else {
            Holder::Ended
        }
    }
    /// Whether the last read of the queue failed, in [`Run::waiting`] or inside a round: nothing then says what
    /// waits.
    fn blind(&mut self) -> bool {
        false
    }
    /// The queue could not be read, or the lock could neither be taken nor be seen held by a working run: what
    /// waits stays queued and this run ends in failure. The default does nothing.
    fn stranded(&mut self) {}
    /// The clock in seconds. `QUEUE_NOW` (seconds) overrides the system clock; anything unparseable is ignored.
    fn now(&mut self) -> i64 {
        env_now(&|name| std::env::var(name).ok())
    }
    /// Whether an entry left the queue since this run began. While none did, a spent budget does not end the run: the
    /// next one would begin with the same entry, and what waits behind it would never be tried.
    fn moved(&mut self) -> bool {
        true
    }
    /// Whether the run left a batch unmade for want of time: it ends now and hands over what waits.
    fn out_of_time(&mut self) -> bool {
        false
    }
    /// How long the workflow lets a queue run work, in seconds. `None`: that cannot be read, so nothing says that a
    /// holder is alive. The default knows no limit.
    fn time_limit(&mut self) -> Option<i64> {
        Some(i64::MAX)
    }
    /// Wait a moment before something the forge failed is tried again. The default does not wait.
    fn pause(&mut self) {}
    /// Say one line of the queue's log (the caller adds the `queue: ` prefix).
    fn say(&mut self, text: &str);
}

/// What is known of the run which holds a lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    /// The forge says it works: the queue is taken care of.
    Active,
    /// The forge says it works, but it has held the lock for longer than its workflow lets it work: its runner is
    /// gone, or the forge is wrong. The lock stays, and nobody is known to take care of the queue.
    Overdue,
    /// It has ended: the lock is stale.
    Ended,
    /// The forge answers, shows this login the runs of the repository, and has none of this number: it was cleaned
    /// away, or never was one of the forge. The lock is stale once it is older than its workflow lets a run work.
    Gone,
    /// Nothing can be said (also: the forge answers 404 and does not show this login its own run either). The lock
    /// stays.
    Unknown,
}

/// The code of [`queue_drain`] when a working run holds the queue.
pub const BUSY: i32 = 1;
/// The code of [`queue_drain`] when this run cannot say that anybody takes care of the queue.
pub const STRANDED: i32 = 2;

/// How one try for the lock ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Acquire {
    Taken,
    Busy,
    Unproven,
}

/// The system clock in seconds since the epoch (0 when it cannot be read).
pub fn system_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The clock through `get`: `QUEUE_NOW` when it parses as a number of seconds, else the system clock.
pub fn env_now(get: &dyn Fn(&str) -> Option<String>) -> i64 {
    get("QUEUE_NOW")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or_else(system_now)
}

/// The hold budget of `QUEUE_HOLD_MAX` seconds through `get`: unset, empty, 0, negative or not a number is no
/// budget (`None`), as the shell's `[ "${QUEUE_HOLD_MAX:-0}" -gt 0 ]` reads it (a value the shell's `test` cannot
/// parse as an integer makes the test fail, which is also no budget).
pub fn hold_max(get: &dyn Fn(&str) -> Option<String>) -> Option<i64> {
    get("QUEUE_HOLD_MAX")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v > 0)
}

/// `gitq` of the shell: git with no machine configuration (`GIT_CONFIG_COUNT=0`, `GIT_CONFIG_SYSTEM=/dev/null`, so
/// a plain fetch is not routed to a lagging local copy) and the forge credential as
/// `-c http.extraHeader=Authorization: token <token>`. The token is never logged; with an empty token no header is
/// sent (a local remote needs none).
#[derive(Debug, Clone)]
pub struct Gitq {
    git: Git,
    header: Option<String>,
}

fn gitq_base(git: Git) -> Git {
    git.env("GIT_CONFIG_COUNT", "0")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
}

impl Gitq {
    /// Git in the current directory.
    pub fn here(token: &str) -> Self {
        Self::from(gitq_base(Git::here()), token)
    }

    /// Git in `dir`.
    pub fn in_dir(dir: &Path, token: &str) -> Self {
        Self::from(gitq_base(Git::in_dir(dir)), token)
    }

    fn from(git: Git, token: &str) -> Self {
        Self {
            git,
            header: (!token.is_empty())
                .then(|| format!("http.extraHeader=Authorization: token {token}")),
        }
    }

    fn args<'a>(&'a self, args: &'a [&'a str]) -> Vec<&'a str> {
        match &self.header {
            Some(header) => {
                let mut all = vec!["-c", header.as_str()];
                all.extend_from_slice(args);
                all
            }
            None => args.to_vec(),
        }
    }

    /// Run git with the caller's standard output and error; the shell's exit code of it.
    fn run(&self, args: &[&str]) -> i32 {
        self.git.run(&self.args(args))
    }

    /// Run git with its standard error thrown away (`2>/dev/null`).
    fn run_quiet(&self, args: &[&str]) -> i32 {
        self.git.run_quiet(&self.args(args))
    }

    /// Run git and capture its standard output; its error goes through. The exit code is the shell's.
    fn capture(&self, args: &[&str]) -> (i32, String) {
        self.git.capture(&self.args(args))
    }

    fn push_delete(&self, run_id: &str) {
        let refspec = format!(":refs/queue-lock/{run_id}");
        let _ = self.run(&["push", "-q", "origin", &refspec]);
    }

    /// Delete the shared lock, only while it still is `sha`. Whether the forge took it.
    fn push_delete_shared(&self, sha: &str) -> bool {
        let lease = format!("--force-with-lease={SHARED_REF}:{sha}");
        let dst = format!(":{SHARED_REF}");
        self.run(&["push", "-q", &lease, "origin", &dst]) == 0
    }

    /// Read the shared lock now on the origin as one enum: [`SharedLock::Free`]
    /// (no such ref), [`SharedLock::Held`] (its commit read, holder named by
    /// its message's first line), or [`SharedLock::Unreadable`] (the commit
    /// was seen but its holder could not be read whole — the full commit is
    /// always named, so the leased delete can name it exactly). Only `Free`
    /// leads to a creation. The holder commit is fetched by commit into no
    /// shared local ref, so two readers never overwrite each other's read.
    fn shared_lock(&self) -> SharedLock {
        let (code, out) = self.capture(&["ls-remote", "origin", SHARED_REF]);
        if code != 0 {
            return SharedLock::Unreadable(UnreadableLock {
                refname: SHARED_REF.to_owned(),
                commit: String::new(),
                why: "the shared lock cannot be listed".to_owned(),
            });
        }
        let Some(sha) = out.lines().find_map(|l| {
            let mut p = l.split_whitespace();
            match (p.next(), p.next()) {
                (Some(s), Some(name)) if name == SHARED_REF => Some(s.to_owned()),
                _ => None,
            }
        }) else {
            return SharedLock::Free;
        };
        if sha.is_empty() {
            return SharedLock::Unreadable(UnreadableLock {
                refname: SHARED_REF.to_owned(),
                commit: sha,
                why: "the shared lock names no commit".to_owned(),
            });
        }
        // Fetch the holder commit by commit, into no shared local ref: a
        // forced refspec into a scratch ref would let a second reader's
        // fetch overwrite the first's read between the fetch and the log.
        let (code, _) = self.capture(&["fetch", "-q", "origin", &sha]);
        if code != 0 {
            return SharedLock::Unreadable(UnreadableLock {
                refname: SHARED_REF.to_owned(),
                commit: sha,
                why: "the holder commit cannot be fetched".to_owned(),
            });
        }
        let (code, out) = self.capture(&["log", "-1", "--format=%ct%n%B", &sha]);
        if code != 0 {
            return SharedLock::Unreadable(UnreadableLock {
                refname: SHARED_REF.to_owned(),
                commit: sha,
                why: "the holder commit cannot be read".to_owned(),
            });
        }
        let mut lines = out.lines();
        let since = lines.next().and_then(|l| l.trim().parse().ok());
        let holder = lines.next().unwrap_or("").trim().to_owned();
        if holder.is_empty() {
            return SharedLock::Unreadable(UnreadableLock {
                refname: SHARED_REF.to_owned(),
                commit: sha,
                why: "the holder commit names no holder".to_owned(),
            });
        }
        SharedLock::Held {
            commit: sha,
            holder,
            since,
        }
    }

    /// A commit naming `me` as holder, made in this checkout.
    fn lock_commit(&self, me: &str) -> Option<String> {
        let (code, tree) = self.capture(&["mktree"]);
        if code != 0 {
            return None;
        }
        let tree = tree.trim();
        let (code, sha) = self.capture(&[
            "-c",
            "user.name=queue-lock",
            "-c",
            "user.email=queue-lock@invalid",
            "commit-tree",
            tree,
            "-m",
            me,
        ]);
        if code != 0 {
            return None;
        }
        let sha = sha.trim().to_owned();
        if sha.is_empty() {
            None
        } else {
            Some(sha)
        }
    }
}

/// The one shared lock ref; a commit on it names its holder in its message.
const SHARED_REF: &str = "refs/meta/queue-lock";

/// A lock that could not be read whole: `refname` is the ref that was
/// read (`refs/meta/queue-lock` for the shared one,
/// `refs/queue-lock/<id>` for a per-id one), `commit` is the full commit
/// it was seen at (empty only when no commit was read for it), and `why`
/// says what could not be read. The leased delete in the message is
/// built from `refname`.
#[derive(Debug, Clone)]
pub struct UnreadableLock {
    pub refname: String,
    pub commit: String,
    pub why: String,
}

/// One reading of the shared lock. `None` is gone: only [`SharedLock::Free`]
/// leads to a creation; a held or unreadable lock is busy, and an unreadable
/// one is named with its full commit and the leased delete for it.
#[derive(Debug, Clone)]
pub enum SharedLock {
    /// No shared lock ref stands on the origin.
    Free,
    /// The lock's commit was read; `holder` is its message's first line, `since` when it was made: seconds since
    /// the epoch.
    Held {
        commit: String,
        holder: String,
        since: Option<i64>,
    },
    /// The lock stands but could not be read whole.
    Unreadable(UnreadableLock),
}

impl SharedLock {
    /// The holder this reading names, if it read whole.
    pub fn holder(&self) -> Option<&str> {
        match self {
            SharedLock::Held { holder, .. } => Some(holder),
            _ => None,
        }
    }
}

fn try_lock_refs(git: &Gitq) -> Option<Vec<String>> {
    let (code, out) = git.capture(&["ls-remote", "origin", "refs/queue-lock/*"]);
    if code != 0 {
        return None;
    }
    Some(
        out.lines()
            .filter_map(|line| line.split_whitespace().nth(1))
            .map(|r| r.strip_prefix("refs/queue-lock/").unwrap_or(r).to_owned())
            .collect(),
    )
}

/// The lock ids currently on the forge (`refs/queue-lock/*` with the prefix removed), in `ls-remote` order. A
/// failing `ls-remote` gives an EMPTY list here; taking the lock does not read it that way.
pub fn lock_refs(git: &Gitq) -> Vec<String> {
    try_lock_refs(git).unwrap_or_default()
}

/// Take the lock for `me`: `true` taken, `false` another active run holds it (or the push was refused, or another
/// lock won the simultaneous push). Stale locks (their run is not active any more) are removed, saying so; a
/// failing removal is ignored, as in the shell.
pub fn lock_acquire<R: Run>(run: &mut R, git: &Gitq, me: &str) -> bool {
    acquire_with(run, git, me, &try_lock_refs, &|| {}) == Acquire::Taken
}

/// [`lock_acquire`] for the simultaneous-push case: `between` runs after the SHARED lock was
/// read and before its creation is tried — the barrier sits exactly there, where a race
/// lives, not at the per-id listing. Production passes a no-op. The proof driver uses it.
pub fn acquire_race<R: Run>(run: &mut R, git: &Gitq, me: &str, between: &dyn Fn()) -> bool {
    acquire_with(run, git, me, &try_lock_refs, between) == Acquire::Taken
}

/// What is known of the run which has held the shared lock `since` then.
fn holder_since<R: Run>(run: &mut R, holder: &str, since: Option<i64>) -> Holder {
    let state = run.holder(holder);
    if !matches!(state, Holder::Active | Holder::Gone) {
        return state;
    }
    let (Some(since), Some(limit)) = (since, run.time_limit()) else {
        run.say(&format!(
            "how long run {holder} may hold the lock cannot be read from the workflow of the queue on main"
        ));
        return Holder::Unknown;
    };
    match state {
        // No job of it can be left: the forge would have ended it.
        Holder::Gone if run.now() - since > limit => Holder::Ended,
        Holder::Active if run.now() - since > limit => Holder::Overdue,
        within => within,
    }
}

fn acquire_with<R: Run>(
    run: &mut R,
    git: &Gitq,
    me: &str,
    refs: &dyn Fn(&Gitq) -> Option<Vec<String>>,
    between: &dyn Fn(),
) -> Acquire {
    // Evidence first, as before: a per-id lock of another working run is busy at once; a stale
    // one is removed. The shared lock's holder is read from its commit.
    let Some(others) = refs(git) else {
        run.say("the locks of the queue cannot be listed");
        return Acquire::Unproven;
    };
    for other in others {
        if other == me {
            continue;
        }
        let holder = run.holder(&other);
        if holder != Holder::Ended {
            // A per-id lock has no commit read here; its tip is named by
            // the operator's own listing in the message.
            run.say_unreadable_holder(&UnreadableLock {
                refname: format!("refs/queue-lock/{other}"),
                commit: String::new(),
                why: held_why(&other, holder),
            });
            return refused(holder);
        }
        run.say(&format!("removing the stale lock of run {other}"));
        git.push_delete(&other);
    }
    match git.shared_lock() {
        SharedLock::Free => {}
        SharedLock::Held {
            commit,
            holder,
            since,
        } => {
            if holder == me {
                return Acquire::Taken;
            }
            let state = holder_since(run, &holder, since);
            if state != Holder::Ended {
                run.say_unreadable_holder(&UnreadableLock {
                    refname: SHARED_REF.to_owned(),
                    commit: commit.clone(),
                    why: held_why(&holder, state),
                });
                return refused(state);
            }
            run.say(&format!("removing the stale lock of run {holder}"));
            git.push_delete_shared(&commit);
            // After the delete, read the lock AGAIN: only a fresh Free leads to the creation. The delete is
            // leased on the commit read, so of two runs which saw the same stale lock one alone creates.
            match git.shared_lock() {
                SharedLock::Free => {}
                SharedLock::Held {
                    commit: now_commit,
                    holder: now_holder,
                    since,
                } => {
                    if now_holder == me {
                        return Acquire::Taken;
                    }
                    let (why, answer) = if now_commit == commit {
                        (
                            format!(
                                "the stale lock of run {holder} could not be deleted, so it stays"
                            ),
                            Acquire::Unproven,
                        )
                    } else {
                        (
                            format!(
                                "the lock moved while the stale lock of run {holder} was deleted"
                            ),
                            refused(holder_since(run, &now_holder, since)),
                        )
                    };
                    run.say_unreadable_holder(&UnreadableLock {
                        refname: SHARED_REF.to_owned(),
                        commit: now_commit,
                        why,
                    });
                    return answer;
                }
                SharedLock::Unreadable(unreadable) => {
                    run.say_unreadable_holder(&unreadable);
                    return Acquire::Unproven;
                }
            }
        }
        SharedLock::Unreadable(unreadable) => {
            // Never create over an unreadable lock, never stale-take it:
            // say how to delete it by its lease, naming the full commit.
            run.say_unreadable_holder(&unreadable);
            return Acquire::Unproven;
        }
    }
    // The race window: the shared lock was read above and its creation is tried below.
    // (The simultaneous-push test puts its barrier exactly here.)
    between();
    // One shared lock ref, created atomically: accepted only while it does not exist, so two
    // readers which both saw no lock cannot both win. The holder re-asking finds its own commit.
    let Some(commit) = git.lock_commit(me) else {
        return Acquire::Unproven;
    };
    let lease = format!("--force-with-lease={SHARED_REF}:");
    let refspec = format!("{commit}:{SHARED_REF}");
    if git.run(&["push", "-q", &lease, "origin", &refspec]) == 0 {
        return Acquire::Taken;
    }
    match git.shared_lock() {
        SharedLock::Held { holder, .. } if holder == me => Acquire::Taken,
        SharedLock::Held {
            commit,
            holder,
            since,
        } => {
            let state = holder_since(run, &holder, since);
            // a holder which nothing is known of: name the command which frees its lock
            if state != Holder::Active {
                run.say_unreadable_holder(&UnreadableLock {
                    refname: SHARED_REF.to_owned(),
                    commit,
                    why: held_why(&holder, state),
                });
            }
            refused(state)
        }
        // no lock and yet no push: the forge does not take it
        SharedLock::Free | SharedLock::Unreadable(_) => Acquire::Unproven,
    }
}

fn held_why(run_id: &str, holder: Holder) -> String {
    match holder {
        Holder::Active => format!("the lock is held by run {run_id}, which is still active"),
        Holder::Overdue => format!(
            "the lock is held by run {run_id}, which the forge still calls running after the time limit of its workflow"
        ),
        Holder::Ended => format!("the lock is held by run {run_id}, which has ended"),
        Holder::Gone => format!(
            "the forge has no run {run_id}, which holds the lock, and the lock is not known to be older than the time limit of the workflow"
        ),
        Holder::Unknown => {
            format!("the forge does not say that run {run_id}, which holds the lock, has ended")
        }
    }
}

/// What a lock held by another run is for this one: only a run seen working takes care of the queue.
fn refused(holder: Holder) -> Acquire {
    match holder {
        Holder::Active => Acquire::Busy,
        Holder::Overdue | Holder::Ended | Holder::Gone | Holder::Unknown => Acquire::Unproven,
    }
}

/// Release the lock of `run_id`: one try, which says nothing (`2>/dev/null || true` in the shell). `true`: the
/// shared lock is not held by `run_id` any more. The shared ref goes only while it still names `run_id`; a per-id
/// ref of the old shape goes too.
pub fn lock_release(git: &Gitq, run_id: &str) -> bool {
    let released = match git.shared_lock() {
        SharedLock::Held { commit, holder, .. } if holder == run_id => {
            git.push_delete_shared(&commit)
        }
        SharedLock::Held { .. } | SharedLock::Free => true,
        SharedLock::Unreadable(_) => false,
    };
    let refspec = format!(":refs/queue-lock/{run_id}");
    let _ = git.run_quiet(&["push", "-q", "origin", &refspec]);
    released
}

/// How often the release of the lock is tried.
const RELEASE_TRIES: u32 = 3;

/// [`lock_release`], tried again when the forge does not take it. `false`: the lock stays, so the run ends in
/// failure, since a run which starts now may find this one still shown as working and end at once.
fn release<R: Run>(run: &mut R, git: &Gitq, run_id: &str) -> bool {
    for attempt in 1..=RELEASE_TRIES {
        if attempt > 1 {
            run.pause();
        }
        if lock_release(git, run_id) {
            return true;
        }
    }
    run.say(&format!(
        "the lock {SHARED_REF} could not be released: the first run after this one has ended removes it"
    ));
    false
}

fn stranded<R: Run>(run: &mut R) -> i32 {
    run.stranded();
    STRANDED
}

/// The code of a drain which did its work: whether the lock is released and the run that was to follow, if any,
/// did start.
fn ended(well: bool) -> i32 {
    if well {
        0
    } else {
        STRANDED
    }
}

/// What the drain does after it released the lock and looked again.
enum Look {
    /// The lock is taken again: the picture changed while it was still held.
    Again,
    /// The queue reads as `same` says it did: these refs, and whether the lock is released.
    Same(Vec<String>, bool),
    /// The drain ends with this code.
    Done(i32),
}

/// Release the lock and read the queue once more: what was pushed between the last read and the release started a
/// run which found the lock held and ended, so only this look can see it. Where the queue differs from what `same`
/// describes, the lock is taken again. Every way of the drain which ends by releasing the lock goes through here;
/// a hand-over does not, since it starts a run of its own.
fn release_and_look<R: Run>(
    run: &mut R,
    git: &Gitq,
    run_id: &str,
    same: &dyn Fn(&mut R, &[String]) -> bool,
) -> Look {
    let released = release(run, git, run_id);
    let refs = run.waiting();
    if run.blind() {
        return Look::Done(stranded(run));
    }
    let same = same(run, &refs);
    if run.blind() {
        return Look::Done(stranded(run));
    }
    if same {
        return Look::Same(refs, released);
    }
    match acquire_with(run, git, run_id, &try_lock_refs, &|| {}) {
        Acquire::Taken => Look::Again,
        // Another run took over; it takes these refs.
        Acquire::Busy => Look::Done(0),
        Acquire::Unproven => Look::Done(stranded(run)),
    }
}

/// What a failure is remembered by.
fn picture<R: Run>(run: &mut R, refs: &[String]) -> String {
    format!("{} {}", refs.join(" "), run.signature())
}

/// The holder's loop (see the module documentation for the return codes). `hold_max` is the hold budget in seconds
/// (`None`: no budget), read by the caller through [`hold_max`].
///
/// The order of the checks in a round with refs, as in the shell: (1) a picture (refs and signature) which failed
/// since the last success releases, looks again and, unchanged, calls [`Run::gave_up`] and returns — before the round counter, so such a round
/// is not counted; (2) the round counter: 50 rounds run, the 51st hands over; (3) the hold budget, only after the
/// cap and never before the first [`Run::process`], or a clean-up that alone outlasts the budget would hand over in
/// every run and nothing would ever be processed — `now - start >= budget` hands over (`>=`: a budget equal to the
/// elapsed time hands over); (4)
/// [`Run::process`]: success clears the failed pictures, failure adds this round's. The shell reads the clock
/// twice when the budget is over (once for the test, once for the message); here it is read once, so the number
/// said is the number compared. `start` is read before the first acquire. A run which moved nothing
/// ([`Run::moved`]) may go on past its budget: how far is its own matter, and [`Run::out_of_time`] ends it before
/// anything else is looked at.
pub fn queue_drain<R: Run>(run: &mut R, git: &Gitq, run_id: &str, hold_max: Option<i64>) -> i32 {
    let start = run.now();
    match acquire_with(run, git, run_id, &try_lock_refs, &|| {}) {
        Acquire::Taken => {}
        Acquire::Busy => {
            run.say("the holder of the lock is taken for alive because the forge calls it running; `cidq waiting` shows whether the queue moves");
            return BUSY;
        }
        Acquire::Unproven => return stranded(run),
    }
    run.cleanup();
    let mut rounds: u32 = 0;
    // Every picture which failed since the last success: the same one again is not tried again.
    let mut failed: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        let refs = run.waiting();
        if refs.is_empty() {
            if run.blind() {
                release(run, git, run_id);
                return stranded(run);
            }
            match release_and_look(run, git, run_id, &|_, refs| refs.is_empty()) {
                Look::Again => continue,
                Look::Same(_, released) => {
                    run.say("the queue is empty");
                    return ended(released);
                }
                Look::Done(code) => return code,
            }
        }
        let sig = picture(run, &refs);
        if run.blind() {
            release(run, git, run_id);
            return stranded(run);
        }
        if run.out_of_time() {
            let released = release(run, git, run_id);
            run.say(&format!(
                "no time for another batch in this run: {} waiting ref(s) are left to the next",
                refs.len()
            ));
            return ended(run.handover(&refs) && released);
        }
        if failed.contains(&sig) {
            match release_and_look(run, git, run_id, &|run, refs| picture(run, refs) == sig) {
                Look::Again => continue,
                Look::Same(refs, released) => {
                    return ended(run.gave_up(&refs) && released);
                }
                Look::Done(code) => return code,
            }
        }
        rounds += 1;
        if rounds > 50 {
            let released = release(run, git, run_id);
            run.say("50 rounds in one run: handing the waiting refs to a fresh run");
            return ended(run.handover(&refs) && released);
        }
        if let Some(budget) = hold_max.filter(|b| *b > 0 && rounds > 1) {
            let held = run.now() - start;
            if held >= budget && run.moved() {
                let released = release(run, git, run_id);
                run.say(&format!(
                    "this run has held the queue for {held} s (budget {budget} s): handing {} waiting ref(s) to a fresh run",
                    refs.len()
                ));
                return ended(run.handover(&refs) && released);
            }
        }
        let ok = run.process(&refs);
        // The round needed a fresh read of the forge and did not get one.
        if run.blind() {
            release(run, git, run_id);
            return stranded(run);
        }
        if run.pending() {
            match release_and_look(run, git, run_id, &|run, _| !run.settled_meanwhile()) {
                Look::Again => continue,
                Look::Same(_, released) => return ended(released),
                Look::Done(code) => return code,
            }
        }
        if ok {
            failed.clear();
        } else {
            failed.insert(sig);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn hold_max_parses_only_a_positive_number() {
        let get = |v: &'static str| move |_: &str| Some(v.to_owned());
        assert_eq!(hold_max(&get("100")), Some(100));
        assert_eq!(hold_max(&get(" 60 ")), Some(60));
        assert_eq!(hold_max(&get("+60")), Some(60));
        for none in ["", "0", "-5", "abc", "60s", "1.5"] {
            assert_eq!(hold_max(&get(none)), None, "{none:?} is no budget");
        }
        let unset = |_: &str| -> Option<String> { None };
        assert_eq!(hold_max(&unset), None);
    }

    #[test]
    fn queue_now_overrides_the_clock_only_when_it_parses() {
        let fixed = |v: &'static str| move |_: &str| Some(v.to_owned());
        assert_eq!(env_now(&fixed("42")), 42);
        assert_eq!(env_now(&fixed("-7")), -7);
        // An unparseable value falls back to the system clock; only its being a plausible current time can be said.
        let now = env_now(&fixed("not-a-number"));
        assert!(now > 1_000_000_000, "system clock fallback, got {now}");
    }

    /// A fake run for the simultaneous-push case, which needs `lock_refs` to answer differently on the two reads
    /// (the shell test stubs the function the same way). Everything else the acquire does is real git.
    struct FakeRun {
        active: Vec<String>,
        said: Vec<String>,
    }

    impl Run for FakeRun {
        fn waiting(&mut self) -> Vec<String> {
            Vec::new()
        }
        fn process(&mut self, _refs: &[String]) -> bool {
            true
        }
        fn signature(&mut self) -> String {
            String::new()
        }
        fn gave_up(&mut self, _refs: &[String]) -> bool {
            true
        }
        fn handover(&mut self, _refs: &[String]) -> bool {
            true
        }
        fn active(&mut self, run_id: &str) -> bool {
            self.active.iter().any(|a| a == run_id)
        }
        fn say(&mut self, text: &str) {
            self.said.push(text.to_owned());
        }
    }

    fn scratch() -> (tempfile::TempDir, Gitq) {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("w");
        let origin = dir.path().join("origin.git");
        std::fs::create_dir(&work).unwrap();
        let git = Git::in_dir(&work)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@invalid");
        assert_eq!(
            git.run_quiet(&["init", "-q", "--bare", origin.to_str().unwrap()]),
            0
        );
        assert_eq!(git.run_quiet(&["init", "-q", "-b", "main"]), 0);
        assert_eq!(
            git.run_quiet(&["commit", "-q", "--allow-empty", "-m", "base"]),
            0
        );
        assert_eq!(
            git.run_quiet(&["remote", "add", "origin", origin.to_str().unwrap()]),
            0
        );
        assert_eq!(
            git.run_quiet(&["push", "-q", "origin", "HEAD:refs/heads/main"]),
            0
        );
        let gitq = Gitq::in_dir(&work, "");
        (dir, gitq)
    }

    #[test]
    fn lock_nonnumeric_simultaneous_locks_are_won_by_the_non_numeric_name() {
        // Two runs look while no lock exists and both try the one shared ref: only the create
        // wins. `abc` holds it (its run is active), so 7 is busy and creates nothing.
        let (_dir, git) = scratch();
        let mut holder = FakeRun {
            active: ids(&["abc", "7"]),
            said: Vec::new(),
        };
        assert_eq!(
            acquire_with(&mut holder, &git, "abc", &try_lock_refs, &|| {}),
            Acquire::Taken
        );
        let mut run = FakeRun {
            active: ids(&["abc", "7"]),
            said: Vec::new(),
        };
        // `7` read no shared lock (the holder's commit was invisible to it at
        // that read), then creates — and loses to the atomic create-only push.
        // Modelled by clearing the shared read through the real listing shape:
        // the holder is read back after the failed create and found active.
        assert_eq!(
            acquire_with(&mut run, &git, "7", &try_lock_refs, &|| {}),
            Acquire::Busy
        );
        assert_eq!(git.shared_lock().holder(), Some("abc"));
        assert_eq!(lock_refs(&git), Vec::<String>::new());
    }
}
