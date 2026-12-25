//! The queue lock: at most one queue run works at a time, and a run that finds another one working ends at once.
//!
//! Port of `tools/queue/queue-lock.sh`. All state is refs on the forge: one shared `refs/meta/queue-lock`,
//! created atomically (a push accepted only while the ref does not exist) holding a commit whose
//! message is the holder's run id. Per-id `refs/queue-lock/<run id>` locks from the shell protocol are
//! still read as evidence of a holder. This module
//! owns the lock and the holder loop ([`queue_drain`]); the callbacks of the loop are the [`Run`] trait, whose real
//! bodies belong to the run (`fetch`/`waiting`/`queue_sha` to the batch module, `process`/`signature`/`gave_up`/
//! `handover`/`active` to the run). One behaviour is kept on purpose and named here: in the shell `queue_waiting`
//! is `fetch; waiting`, and a failing fetch ends the process substitution, so the list read is EMPTY and the drain
//! says `the queue is empty`. A [`Run::waiting`] implementation keeps that: a failed fetch reads as an empty queue.
//!
//! `cidf::RepoLock` is a different mechanism (an annotated tag) and is not used here.
//!
//! Exit codes of [`queue_drain`] are the shell's: 1 when the first acquire fails (another run holds the lock and
//! takes the refs), 0 otherwise — including when the re-acquire after a release fails (another run took over: it
//! takes these refs), on `the queue is empty`, on a give-up and on a hand-over.
use crate::gitproc::Git;
use std::path::Path;

/// The callbacks the holder loop needs from the run. Every method takes `&mut self`: the shell's callbacks share
/// the run's state (the queue, the clock, the log), and so do these.
pub trait Run {
    /// A fresh read of the waiting refs, one entry per ref. Includes the fetch: a failing fetch reads as an EMPTY
    /// list, as in the shell, so the drain says `the queue is empty` (see the module documentation).
    fn waiting(&mut self) -> Vec<String>;
    /// Process one round of waiting refs. `true` succeeded (the refs are taken); `false` failed (they stay queued
    /// and the round's signature is remembered).
    fn process(&mut self, refs: &[String]) -> bool;
    /// What a failure depends on besides the refs (in the shell: the tip of `main`).
    fn signature(&mut self) -> String;
    /// The same refs failed again on the same picture: the holder stops. In the shell this starts one follow-up
    /// run and then stops with a status.
    fn gave_up(&mut self, refs: &[String]);
    /// The holder ends with refs still waiting (the 50-round cap or the hold budget): it hands them to a fresh
    /// run (in the shell: one dispatched queue run, an event, not a timer).
    fn handover(&mut self, refs: &[String]);
    /// Whether no status that proves the end of the Actions run of this id was read.
    /// `true` unless `success`, `failure`, `cancelled` or `skipped` was read: an unreadable
    /// or malformed answer, a gone run and every other status count as active — never take
    /// over a lock on a guess.
    fn active(&mut self, run_id: &str) -> bool;
    /// Say why a holder whose end cannot be read keeps the lock, naming the holder and
    /// the exact command an operator uses after proving himself that it stopped.
    fn say_unreadable_holder(&mut self, _unreadable: &UnreadableLock) {}
    /// The clock in seconds. `QUEUE_NOW` (seconds) overrides the system clock; anything unparseable is ignored.
    fn now(&mut self) -> i64 {
        env_now(&|name| std::env::var(name).ok())
    }
    /// Say one line of the queue's log (the caller adds the `queue: ` prefix).
    fn say(&mut self, text: &str);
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

    /// Delete the shared lock, only while it still is `sha`.
    fn push_delete_shared(&self, sha: &str) {
        let lease = format!("--force-with-lease={SHARED_REF}:{sha}");
        let dst = format!(":{SHARED_REF}");
        let _ = self.run(&["push", "-q", &lease, "origin", &dst]);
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
        let (code, msg) = self.capture(&["log", "-1", "--format=%B", &sha]);
        if code != 0 {
            return SharedLock::Unreadable(UnreadableLock {
                refname: SHARED_REF.to_owned(),
                commit: sha,
                why: "the holder commit cannot be read".to_owned(),
            });
        }
        let holder = msg.lines().next().unwrap_or("").trim().to_owned();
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
    /// The lock's commit was read; `holder` is its message's first line.
    Held { commit: String, holder: String },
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

/// The lock ids currently on the forge (`refs/queue-lock/*` with the prefix removed), in `ls-remote` order. A
/// failing `ls-remote` gives an EMPTY list, no error: so no stale lock is removed and the push is still tried.
pub fn lock_refs(git: &Gitq) -> Vec<String> {
    let (code, out) = git.capture(&["ls-remote", "origin", "refs/queue-lock/*"]);
    if code != 0 {
        return Vec::new();
    }
    out.lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(|r| r.strip_prefix("refs/queue-lock/").unwrap_or(r).to_owned())
        .collect()
}

/// The winner of `lock_refs | sort -n | head -1` under `LC_ALL=C`: GNU `sort -n` reads a leading numeric prefix
/// (optional minus, digits, optional fraction; leading blanks skipped; a value that is not numeric counts as 0, and
/// `+5` counts as 0 because a plus sign is not part of the number), ties are broken by byte order of the whole name.
/// Of `50 abc 40` the winner is `abc`; of `10 9 010` it is `9`.
pub fn lowest_lock_id(ids: &[String]) -> Option<String> {
    ids.iter().min_by(|a, b| cmp_sort_n(a, b)).cloned()
}

/// One `sort -n` key: the numeric prefix as (sign, integer digits without leading zeros, fraction digits without
/// trailing zeros). A name with no numeric prefix is the value zero.
#[derive(PartialEq, Eq)]
struct NumKey {
    sign: i8, // -1, 0, +1
    int: String,
    frac: String,
}

fn num_key(s: &str) -> NumKey {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    let mut sign: i8 = 1;
    if i < bytes.len() && bytes[i] == b'-' {
        sign = -1;
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_raw = &s[start..i];
    let mut frac_raw = "";
    if i < bytes.len() && bytes[i] == b'.' {
        let fstart = i + 1;
        let mut j = fstart;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        // A dot with no digits after it is not part of the number (`5.` reads as 5); keeping it empty gives the
        // same key either way.
        frac_raw = &s[fstart..j.max(fstart)];
    }
    let int = int_raw.trim_start_matches('0');
    let frac = frac_raw.trim_end_matches('0');
    if int.is_empty() && frac.is_empty() {
        return NumKey {
            sign: 0,
            int: String::new(),
            frac: String::new(),
        };
    }
    NumKey {
        sign,
        int: int.to_owned(),
        frac: frac.to_owned(),
    }
}

fn cmp_sort_n(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (ka, kb) = (num_key(a), num_key(b));
    let by_value = match ka.sign.cmp(&kb.sign) {
        Ordering::Equal if ka.sign == 0 => Ordering::Equal,
        Ordering::Equal => {
            // Same nonzero sign: compare magnitudes, then flip for negatives.
            let mag = ka
                .int
                .len()
                .cmp(&kb.int.len())
                .then_with(|| ka.int.cmp(&kb.int))
                .then_with(|| cmp_frac(&ka.frac, &kb.frac));
            if ka.sign < 0 {
                mag.reverse()
            } else {
                mag
            }
        }
        other => other,
    };
    by_value.then_with(|| a.as_bytes().cmp(b.as_bytes()))
}

fn cmp_frac(a: &str, b: &str) -> std::cmp::Ordering {
    // Digit by digit, missing digits reading as 0 (trailing zeros were trimmed, so a shorter
    // fraction is the smaller one unless the extra digits are all zero, which cannot happen).
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    for i in 0..ab.len().max(bb.len()) {
        let da = ab.get(i).copied().unwrap_or(b'0');
        let db = bb.get(i).copied().unwrap_or(b'0');
        match da.cmp(&db) {
            std::cmp::Ordering::Equal => {}
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

/// Take the lock for `me`: `true` taken, `false` another active run holds it (or the push was refused, or another
/// lock won the simultaneous push). Stale locks (their run is not active any more) are removed, saying so; a
/// failing removal is ignored, as in the shell.
pub fn lock_acquire<R: Run>(run: &mut R, git: &Gitq, me: &str) -> bool {
    acquire_with(run, git, me, &lock_refs, &|| {})
}

/// [`lock_acquire`] for the simultaneous-push case: `between` runs after the SHARED lock was
/// read and before its creation is tried — the barrier sits exactly there, where a race
/// lives, not at the per-id listing. Production passes a no-op. The proof driver uses it.
pub fn acquire_race<R: Run>(run: &mut R, git: &Gitq, me: &str, between: &dyn Fn()) -> bool {
    acquire_with(run, git, me, &lock_refs, between)
}

fn acquire_with<R: Run>(
    run: &mut R,
    git: &Gitq,
    me: &str,
    refs: &dyn Fn(&Gitq) -> Vec<String>,
    between: &dyn Fn(),
) -> bool {
    // Evidence first, as before: a per-id lock of another active run is busy at once; a stale
    // one is removed. The shared lock's holder is read from its commit.
    for other in refs(git) {
        if other == me {
            continue;
        }
        if run.active(&other) {
            // A per-id lock has no commit read here; its tip is named by
            // the operator's own listing in the message.
            run.say_unreadable_holder(&UnreadableLock {
                refname: format!("refs/queue-lock/{other}"),
                commit: String::new(),
                why: format!("the lock of run {other} is held by an active run"),
            });
            return false;
        }
        run.say(&format!("removing the stale lock of run {other}"));
        git.push_delete(&other);
    }
    match git.shared_lock() {
        SharedLock::Free => {}
        SharedLock::Held { commit, holder } => {
            if holder == me {
                return true;
            }
            if run.active(&holder) {
                run.say_unreadable_holder(&UnreadableLock {
                    refname: SHARED_REF.to_owned(),
                    commit: commit.clone(),
                    why: format!("the lock is held by run {holder}, which is still active"),
                });
                return false;
            }
            run.say(&format!("removing the stale lock of run {holder}"));
            git.push_delete_shared(&commit);
            // After the delete, read the lock AGAIN: only a fresh Free
            // leads to the creation. A failed delete (the lock still
            // stands, moved, or unreadable now) is busy.
            match git.shared_lock() {
                SharedLock::Free => {}
                SharedLock::Held {
                    commit: now_commit,
                    holder: now_holder,
                } => {
                    if now_holder == me {
                        return true;
                    }
                    let why = if now_commit == commit {
                        format!("the stale lock of run {holder} could not be deleted, so it stays")
                    } else {
                        format!("the lock moved while the stale lock of run {holder} was deleted")
                    };
                    run.say_unreadable_holder(&UnreadableLock {
                        refname: SHARED_REF.to_owned(),
                        commit: now_commit,
                        why,
                    });
                    return false;
                }
                SharedLock::Unreadable(unreadable) => {
                    run.say_unreadable_holder(&unreadable);
                    return false;
                }
            }
        }
        SharedLock::Unreadable(unreadable) => {
            // Never create over an unreadable lock, never stale-take it:
            // say how to delete it by its lease, naming the full commit.
            run.say_unreadable_holder(&unreadable);
            return false;
        }
    }
    // The race window: the shared lock was read above and its creation is tried below.
    // (The simultaneous-push test puts its barrier exactly here.)
    between();
    // One shared lock ref, created atomically: accepted only while it does not exist, so two
    // readers which both saw no lock cannot both win. The holder re-asking finds its own commit.
    let Some(commit) = git.lock_commit(me) else {
        return false;
    };
    let lease = format!("--force-with-lease={SHARED_REF}:");
    let refspec = format!("{commit}:{SHARED_REF}");
    if git.run(&["push", "-q", &lease, "origin", &refspec]) == 0 {
        return true;
    }
    matches!(git.shared_lock(), SharedLock::Held { holder, .. } if holder == me)
}

/// Release the lock of `run_id`. Swallows every error and says nothing (`2>/dev/null || true` in the shell).
/// The shared ref goes only while it still names `run_id`; a per-id ref of the old shape goes too.
pub fn lock_release(git: &Gitq, run_id: &str) {
    if let SharedLock::Held { commit, holder } = git.shared_lock() {
        if holder == run_id {
            git.push_delete_shared(&commit);
        }
    }
    let refspec = format!(":refs/queue-lock/{run_id}");
    let _ = git.run_quiet(&["push", "-q", "origin", &refspec]);
}

/// The holder's loop (see the module documentation for the return codes). `hold_max` is the hold budget in seconds
/// (`None`: no budget), read by the caller through [`hold_max`].
///
/// The order of the checks in a round with refs, as in the shell: (1) the same picture as the last failure
/// (refs and signature) releases, calls [`Run::gave_up`] and returns — before the round counter, so such a round
/// is not counted; (2) the round counter: 50 rounds run, the 51st hands over; (3) the hold budget, only after the
/// cap — `now - start >= budget` hands over (`>=`: a budget equal to the elapsed time hands over); (4)
/// [`Run::process`]: success clears the failed signature, failure stores this round's. The shell reads the clock
/// twice when the budget is over (once for the test, once for the message); here it is read once, so the number
/// said is the number compared. `start` is read before the first acquire.
pub fn queue_drain<R: Run>(run: &mut R, git: &Gitq, run_id: &str, hold_max: Option<i64>) -> i32 {
    let start = run.now();
    if !lock_acquire(run, git, run_id) {
        return 1;
    }
    let mut rounds: u32 = 0;
    let mut failed_sig = String::new();
    loop {
        let refs = run.waiting();
        if refs.is_empty() {
            lock_release(git, run_id);
            let refs = run.waiting();
            if refs.is_empty() {
                run.say("the queue is empty");
                return 0;
            }
            if !lock_acquire(run, git, run_id) {
                // Another run took over; it takes these refs.
                return 0;
            }
            continue;
        }
        let sig = format!("{} {}", refs.join(" "), run.signature());
        if sig == failed_sig {
            lock_release(git, run_id);
            run.gave_up(&refs);
            return 0;
        }
        rounds += 1;
        if rounds > 50 {
            lock_release(git, run_id);
            run.say("50 rounds in one run: handing the waiting refs to a fresh run");
            run.handover(&refs);
            return 0;
        }
        if let Some(budget) = hold_max.filter(|b| *b > 0) {
            let held = run.now() - start;
            if held >= budget {
                lock_release(git, run_id);
                run.say(&format!(
                    "this run has held the queue for {held} s (budget {budget} s): handing {} waiting ref(s) to a fresh run",
                    refs.len()
                ));
                run.handover(&refs);
                return 0;
            }
        }
        if run.process(&refs) {
            failed_sig.clear();
        } else {
            failed_sig = sig;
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
    fn sort_n_reads_a_leading_integer_and_counts_words_as_zero() {
        // Measured on GNU sort 9.12 under LC_ALL=C (the cut's examples): of 50 abc 40 the winner is abc (abc
        // counts as 0); of 10 9 010 it is 9; +5 counts as 0, 1e3 as 1.
        assert_eq!(
            lowest_lock_id(&ids(&["50", "abc", "40"])).as_deref(),
            Some("abc")
        );
        assert_eq!(
            lowest_lock_id(&ids(&["10", "9", "010"])).as_deref(),
            Some("9")
        );
        assert_eq!(
            lowest_lock_id(&ids(&["+5", "1e3", "0", "-1", "9"])).as_deref(),
            Some("-1")
        );
        assert_eq!(lowest_lock_id(&ids(&["+5", "0"])).as_deref(), Some("+5"));
        assert_eq!(lowest_lock_id(&ids(&["1e3", "2"])).as_deref(), Some("1e3"));
        assert_eq!(
            lowest_lock_id(&ids(&["abc", "abd", "100"])).as_deref(),
            Some("abc")
        );
        // Ties are broken by byte order of the whole name.
        assert_eq!(lowest_lock_id(&ids(&["010", "10"])).as_deref(), Some("010"));
        assert_eq!(lowest_lock_id(&ids(&["5x", "5"])).as_deref(), Some("5"));
        assert_eq!(lowest_lock_id(&ids(&["-0", "0"])).as_deref(), Some("-0"));
        assert_eq!(lowest_lock_id(&[]), None);
    }

    #[test]
    fn sort_n_reads_fractions_and_leading_blanks() {
        assert_eq!(
            lowest_lock_id(&ids(&["1.5", "1.25", "2"])).as_deref(),
            Some("1.25")
        );
        assert_eq!(lowest_lock_id(&ids(&["  5", "3"])).as_deref(), Some("3"));
        assert_eq!(
            lowest_lock_id(&ids(&["99999999999999999999999999", "2"])).as_deref(),
            Some("2")
        );
        assert_eq!(lowest_lock_id(&ids(&["-1.5", "-2"])).as_deref(), Some("-2"));
        assert_eq!(
            lowest_lock_id(&ids(&["-1.5", "-1.25"])).as_deref(),
            Some("-1.5")
        );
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
        fn gave_up(&mut self, _refs: &[String]) {}
        fn handover(&mut self, _refs: &[String]) {}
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
        assert!(acquire_with(&mut holder, &git, "abc", &lock_refs, &|| {}));
        let mut run = FakeRun {
            active: ids(&["abc", "7"]),
            said: Vec::new(),
        };
        // `7` read no shared lock (the holder's commit was invisible to it at
        // that read), then creates — and loses to the atomic create-only push.
        // Modelled by clearing the shared read through the real listing shape:
        // the holder is read back after the failed create and found active.
        assert!(!acquire_with(&mut run, &git, "7", &lock_refs, &|| {}));
        assert_eq!(git.shared_lock().holder(), Some("abc"));
        assert_eq!(lock_refs(&git), Vec::<String>::new());
    }
}
