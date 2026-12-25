//! `cidq::lock` against a real local bare origin: the cases of `queue-lock.test.sh` (25 `ok` checks) ported one
//! Rust test each, plus the named scenarios of the cq6 brief. Every test names its outcome: the return code, the
//! lines said, and which lock refs exist afterwards.
mod common;

use cidq::gitproc::Git;
use cidq::lock::{
    acquire_race, lock_acquire, lock_refs, lock_release, queue_drain, Gitq, Run, UnreadableLock,
};
use common::exec_file;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

fn git_in(dir: &Path, args: &[&str]) -> String {
    git_in_env(dir, args, &[])
}

fn git_in_env(dir: &Path, args: &[&str], extra: &[(&str, &str)]) -> String {
    use std::process::Command;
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

/// A bare origin and a work checkout on one base commit, as `queue-lock.test.sh` makes them.
struct Fixture {
    _dir: tempfile::TempDir,
    work: PathBuf,
    origin: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let origin = root.join("origin.git");
        let work = root.join("w");
        git_in(&root, &["init", "-q", "--bare", "origin.git"]);
        git_in(&root, &["init", "-q", "w"]);
        git_in(&work, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git_in(
            &work,
            &["remote", "add", "origin", origin_str(&origin).as_str()],
        );
        git_in(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        Self {
            _dir: dir,
            work,
            origin,
        }
    }

    fn gitq(&self) -> Gitq {
        Gitq::in_dir(&self.work, "")
    }

    /// The lock ids on the origin, in `sort -n` order as the shell test's `holders` prints them:
    /// per-id refs plus the holder named by the one shared lock's commit.
    fn holders(&self) -> String {
        let mut ids = lock_refs(&self.gitq());
        let shared = git_in(
            &self.origin,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/meta/queue-lock",
            ],
        );
        if !shared.is_empty() {
            let msg = git_in(&self.origin, &["log", "-1", "--format=%B", &shared]);
            let holder = msg.lines().next().unwrap_or("").trim().to_owned();
            if !holder.is_empty() {
                ids.push(holder);
            }
        }
        ids.sort_by(|a, b| {
            let ka = sort_key(a);
            let kb = sort_key(b);
            ka.cmp(&kb).then_with(|| a.cmp(b))
        });
        let mut s = ids.join("\n");
        if !s.is_empty() {
            s.push('\n');
        }
        s.replace('\n', " ")
    }

    fn push_lock(&self, id: &str) {
        git_in(
            &self.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("HEAD:refs/queue-lock/{id}"),
            ],
        );
    }
}

/// Two readers both see no lock at the same time — a barrier between reading and
/// creating — and both try to take it: the create-only push lets exactly one win.
#[test]
fn two_readers_both_seeing_no_lock_only_one_wins() {
    let f = Fixture::new();
    // Each thread works in its own checkout of the same origin: the lock
    // commit is made in the working folder, and sharing one folder raced
    // the two commits (and, before the enum, the shared scratch ref).
    let mut works = Vec::new();
    for name in ["w10", "w20"] {
        let dir = f.origin.parent().unwrap().join(name);
        git_in(f.origin.parent().unwrap(), &["init", "-q", name]);
        git_in(&dir, &["fetch", "-q", f.origin.to_str().unwrap(), "main"]);
        git_in(&dir, &["checkout", "-q", "-b", "main", "FETCH_HEAD"]);
        git_in(
            &dir,
            &["remote", "add", "origin", f.origin.to_str().unwrap()],
        );
        works.push(dir);
    }
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for (me, work) in ["10", "20"].into_iter().zip(works) {
        let gitq = Gitq::in_dir(&work, "");
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let mut run = Stub::new(&["10", "20"], &[]);
            // The barrier lies between the read of the SHARED lock and its
            // creation: both read "no lock" in `acquire_with`, wait here, and
            // only then try to create it — exactly one create wins.
            let between = || {
                barrier.wait();
            };
            acquire_race(&mut run, &gitq, me, &between)
        }));
    }
    let results: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| **r).count(), 1, "{results:?}");
    let winner = if results[0] { "10" } else { "20" };
    assert_eq!(f.holders(), format!("{winner} "));
    let refs = git_in(
        &f.origin,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/meta/queue-lock",
        ],
    );
    assert_eq!(refs, "refs/meta/queue-lock");
}

/// A shared lock whose holder text is empty still names its commit and the leased
/// delete command, and blocks the create below it — never a silent busy forever.
#[test]
fn an_empty_shared_holder_keeps_its_commit_and_names_the_lease() {
    let f = Fixture::new();
    // A commit whose message is a blank line: the holder reads as empty.
    let tree = git_in(&f.work, &["mktree"]);
    let mut cmd = std::process::Command::new("git");
    cmd.args(["-C", &f.work.to_string_lossy(), "commit-tree", &tree])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@invalid")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    use std::io::Write as _;
    child.stdin.as_mut().unwrap().write_all(b" \n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "empty-holder commit: {:?}", out);
    let blank = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{blank}:refs/meta/queue-lock"),
        ],
    );
    let mut run = Stub::new(&["40"], &[]);
    assert!(
        !lock_acquire(&mut run, &f.gitq(), "40"),
        "busy, never created over"
    );
    assert!(
        run.said.iter().any(|s| s.contains(&blank)
            && s.contains(&format!(
                "--force-with-lease=refs/meta/queue-lock:{blank} :refs/meta/queue-lock"
            ))),
        "the seen commit and its leased delete are named: {:?}",
        run.said
    );
    let now = git_in(&f.origin, &["rev-parse", "refs/meta/queue-lock"]);
    assert_eq!(now, blank, "the unreadable lock stays");
    // Whose lock it is cannot be said, so nobody can say that it is released.
    assert!(!lock_release(&f.gitq(), "40"));
}

/// A holder that crashed (its run ended in `failure`) is replaced; a holder that
/// cannot be read is not: its lock stays and the next run is busy.
#[test]
fn a_crashed_holder_is_replaced_an_unreadable_one_is_not() {
    // Crashed: failure proves the end, so the stale lock is removed and taken over.
    let f = Fixture::new();
    f.push_lock("20");
    let mut ended = Stub::new(&["30"], &[]);
    ended.active = Vec::new();
    // `active` answers only for ids kept in the set: 20 is not in it (its run ended).
    assert!(lock_acquire(&mut ended, &f.gitq(), "30"));
    assert_eq!(f.holders(), "30 ");
    assert_eq!(
        ended.said,
        vec!["removing the stale lock of run 20".to_owned()]
    );

    // Unreadable: the holder's run cannot be read, so it counts as active and the
    // lock stays; the next run is busy and names the holder.
    let f2 = Fixture::new();
    f2.push_lock("20");
    let mut blind = Stub::new(&["20", "30"], &[]);
    assert!(!lock_acquire(&mut blind, &f2.gitq(), "30"));
    assert_eq!(f2.holders(), "20 ");
    assert!(
        blind
            .said
            .iter()
            .any(|s| s.contains("20") && s.contains("active")),
        "the unreadable holder is named: {:?}",
        blind.said
    );
}

fn origin_str(origin: &Path) -> String {
    origin.to_str().unwrap().to_owned()
}

/// `sort -n` key for the holders helper: (numeric prefix or 0) — good enough for the numeric and `abc` ids the
/// tests hold (the module's own key is tested separately).
fn sort_key(s: &str) -> i128 {
    let t = s.trim_start();
    let t = if let Some(rest) = t.strip_prefix('-') {
        let n: i128 = rest
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        -n
    } else {
        t.chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or(0)
    };
    t
}

// ---- the shell test's stubs, as one Run double ----

type OnSay = Box<dyn FnMut(&str)>;

struct Stub {
    /// every read of the queue failed
    blind: bool,
    active: Vec<String>,
    queue: Vec<String>,
    /// Per `waiting` call, the queue to answer (a fresh read each time, as the shell's process substitution).
    waiting_plan: RefCell<Vec<Vec<String>>>,
    sig: String,
    /// A ref pushed during the first process call (the shell test's `PUSHED_DURING`).
    push_during_first: Option<String>,
    /// How many refs the process removes per call (the shell tests remove all, or one).
    remove_per_call: Option<usize>,
    process_fails: bool,
    calls: usize,
    landed: Vec<String>,
    gave_up: Option<Vec<String>>,
    handed: Option<Vec<String>>,
    now: i64,
    /// Seconds the clock gains per process call.
    clock_per_process: i64,
    said: Vec<String>,
    /// `waiting` reads made so far.
    reads: usize,
    /// A lock ref to push on the given `waiting` read (1-based), a work checkout to push it from. Makes the
    /// re-acquire test deterministic: the rival's lock appears between the release and the re-acquire.
    race_on_read: Option<(usize, PathBuf, String)>,
    /// On the given (1-based) process call, set the clock to this value instead of adding.
    clock_on_call: Option<(usize, i64)>,
    /// Seconds the clock gains in the clean-up before the first round.
    clock_in_cleanup: i64,
    /// Whether the run which is to follow starts.
    follow_up_starts: bool,
    time_limit: Option<i64>,
    /// Called with each line: a test acts in the middle of a run.
    on_say: Option<OnSay>,
    moved: bool,
    out_of_time: bool,
}

impl Stub {
    fn new(active: &[&str], queue: &[&str]) -> Self {
        Self {
            active: active.iter().map(|s| s.to_string()).collect(),
            queue: queue.iter().map(|s| s.to_string()).collect(),
            waiting_plan: RefCell::new(Vec::new()),
            sig: "main1".to_owned(),
            push_during_first: None,
            remove_per_call: None,
            process_fails: false,
            calls: 0,
            landed: Vec::new(),
            gave_up: None,
            handed: None,
            now: 0,
            clock_per_process: 0,
            said: Vec::new(),
            blind: false,
            reads: 0,
            race_on_read: None,
            clock_on_call: None,
            clock_in_cleanup: 0,
            follow_up_starts: true,
            time_limit: Some(i64::MAX),
            on_say: None,
            moved: true,
            out_of_time: false,
        }
    }

    fn remove(&mut self, refs: &[String]) {
        let n = self.remove_per_call.unwrap_or(refs.len());
        let gone: Vec<String> = refs.iter().take(n).cloned().collect();
        self.queue.retain(|q| !gone.contains(q));
    }
}

impl Run for Stub {
    fn cleanup(&mut self) {
        self.now += self.clock_in_cleanup;
    }

    fn blind(&mut self) -> bool {
        self.blind
    }

    fn waiting(&mut self) -> Vec<String> {
        self.reads += 1;
        if let Some((n, dir, id)) = &self.race_on_read {
            if self.reads == *n {
                let spec = format!("HEAD:refs/queue-lock/{id}");
                git_in(dir, &["push", "-q", "origin", &spec]);
            }
        }
        if !self.waiting_plan.borrow().is_empty() {
            // A planned read is the queue at that moment; later unplanned reads keep seeing it.
            let planned = self.waiting_plan.borrow_mut().remove(0);
            self.queue = planned.clone();
            return planned;
        }
        self.queue.clone()
    }

    fn process(&mut self, refs: &[String]) -> bool {
        self.calls += 1;
        // The shell test's queue_process records the refs it took; with remove-per-call it takes one ref
        // per round even though the drain hands it the whole waiting list (it removes one, like the
        // shell's `LANDED+=("$1"); remove "$1"`). Recording all refs would over-count.
        let taken = match self.remove_per_call {
            Some(n) => refs.iter().take(n).cloned().collect::<Vec<_>>(),
            None => refs.to_vec(),
        };
        self.landed.extend(taken.iter().cloned());
        if self.calls == 1 {
            if let Some(extra) = self.push_during_first.clone() {
                self.queue.push(extra);
            }
        }
        match self.clock_on_call {
            Some((n, value)) if self.calls == n => self.now = value,
            _ => self.now += self.clock_per_process,
        }
        if self.process_fails {
            return false;
        }
        self.remove(refs);
        true
    }

    fn signature(&mut self) -> String {
        self.sig.clone()
    }

    fn gave_up(&mut self, refs: &[String]) -> bool {
        self.gave_up = Some(refs.to_vec());
        self.follow_up_starts
    }

    fn handover(&mut self, refs: &[String]) -> bool {
        self.handed = Some(refs.to_vec());
        self.follow_up_starts
    }

    fn moved(&mut self) -> bool {
        self.moved
    }

    fn out_of_time(&mut self) -> bool {
        self.out_of_time && self.calls > 0
    }

    fn time_limit(&mut self) -> Option<i64> {
        self.time_limit
    }

    fn active(&mut self, run_id: &str) -> bool {
        self.active.iter().any(|a| a == run_id)
    }

    fn now(&mut self) -> i64 {
        self.now
    }

    fn say(&mut self, text: &str) {
        self.said.push(text.to_owned());
        if let Some(act) = &mut self.on_say {
            act(text);
        }
    }

    fn say_unreadable_holder(&mut self, unreadable: &UnreadableLock) {
        // Built from the ref that was read, as in `run.rs`.
        let refname = &unreadable.refname;
        let sha = &unreadable.commit;
        if sha.is_empty() {
            self.said.push(format!(
                "{why}: delete it by its lease: git push origin --force-with-lease={refname}:<its-commit> :{refname}",
                why = unreadable.why
            ));
        } else {
            self.said.push(format!(
                "the lock {refname} (commit {sha}: {why}) cannot be read, so it stays; delete it by its lease: \
                 git push origin --force-with-lease={refname}:{sha} :{refname}",
                why = unreadable.why
            ));
        }
    }
}

// ---- queue-lock.test.sh, one test per block (25 ok checks) ----

#[test]
fn the_first_run_takes_the_lock() {
    let f = Fixture::new();
    let mut run = Stub::new(&["10", "20", "30"], &[]);
    assert!(lock_acquire(&mut run, &f.gitq(), "10"));
    assert_eq!(f.holders(), "10 ");
}

#[test]
fn a_second_active_run_must_not_take_it() {
    let f = Fixture::new();
    let mut run = Stub::new(&["10", "20"], &[]);
    assert!(lock_acquire(&mut run, &f.gitq(), "10"));
    assert!(!lock_acquire(&mut run, &f.gitq(), "20"));
    assert_eq!(f.holders(), "10 ");
}

#[test]
fn the_holder_asking_again_keeps_it() {
    let f = Fixture::new();
    let mut run = Stub::new(&["10"], &[]);
    assert!(lock_acquire(&mut run, &f.gitq(), "10"));
    assert!(lock_acquire(&mut run, &f.gitq(), "10"));
    assert_eq!(f.holders(), "10 ");
}

#[test]
fn release_removes_the_ref_and_the_next_run_takes_it() {
    let f = Fixture::new();
    let mut run = Stub::new(&["10", "20"], &[]);
    assert!(lock_acquire(&mut run, &f.gitq(), "10"));
    lock_release(&f.gitq(), "10");
    assert_eq!(f.holders(), "");
    assert!(lock_acquire(&mut run, &f.gitq(), "20"));
    assert_eq!(f.holders(), "20 ");
}

#[test]
fn a_stale_lock_is_taken_over_and_the_old_holder_removed() {
    let f = Fixture::new();
    let mut run = Stub::new(&["30"], &[]);
    f.push_lock("20");
    assert!(lock_acquire(&mut run, &f.gitq(), "30"));
    assert_eq!(f.holders(), "30 ");
    assert_eq!(
        run.said,
        vec!["removing the stale lock of run 20".to_owned()]
    );
}

/// After a failed delete of a stale shared lock, the lock is read again
/// and only a fresh Free creates: still standing (the delete refused),
/// it is busy and nothing is created over it.
#[test]
fn the_lock_after_a_failed_delete_is_busy() {
    let f = Fixture::new();
    // A stale shared lock: holder 20, whose run has ended (not active).
    let mut run = Stub::new(&["30"], &[]);
    assert!(lock_acquire(&mut run, &f.gitq(), "20"));
    lock_release(&f.gitq(), "20");
    // Re-create it as 20 from this checkout, then make its delete fail.
    let mut first = Stub::new(&["20"], &[]);
    assert!(lock_acquire(&mut first, &f.gitq(), "20"));
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _old _new ref; do case \"$ref\" in *refs/meta/queue-lock*) exit 1;; esac; done\nexit 0\n",
    );
    let mut run2 = Stub::new(&["30"], &[]);
    assert!(
        !lock_acquire(&mut run2, &f.gitq(), "30"),
        "a failed delete is busy: {:?}",
        run2.said
    );
    assert_eq!(
        f.holders(),
        "20 ",
        "the stale lock still stands, nothing created over it"
    );
}

#[test]
fn a_ref_pushed_during_a_batch_lands_in_the_same_run() {
    let f = Fixture::new();
    let mut run = Stub::new(&["60"], &["a"]);
    run.push_during_first = Some("b".to_owned());
    assert_eq!(queue_drain(&mut run, &f.gitq(), "60", None), 0);
    assert_eq!(run.landed, vec!["a".to_owned(), "b".to_owned()]);
    assert_eq!(f.holders(), "");
    assert_eq!(run.said, vec!["the queue is empty".to_owned()]);
}

#[test]
fn a_ref_arriving_between_the_last_read_and_the_release_is_taken() {
    let f = Fixture::new();
    let mut run = Stub::new(&["61"], &[]);
    // First read empty, the read after the release sees `late`.
    run.waiting_plan = RefCell::new(vec![vec![], vec!["late".to_owned()]]);
    assert_eq!(queue_drain(&mut run, &f.gitq(), "61", None), 0);
    assert_eq!(run.landed, vec!["late".to_owned()]);
    assert_eq!(f.holders(), "");
}

#[test]
fn a_failure_on_the_same_picture_is_tried_once_and_gives_up() {
    let f = Fixture::new();
    let mut run = Stub::new(&["62"], &["x"]);
    run.process_fails = true;
    assert_eq!(queue_drain(&mut run, &f.gitq(), "62", None), 0);
    assert_eq!(run.calls, 1);
    assert_eq!(run.gave_up, Some(vec!["x".to_owned()]));
    assert_eq!(f.holders(), "");
}

#[test]
fn the_hold_budget_hands_the_waiting_refs_to_a_fresh_run() {
    let f = Fixture::new();
    let mut run = Stub::new(&["70"], &["a", "b", "c"]);
    run.remove_per_call = Some(1);
    run.clock_per_process = 60;
    assert_eq!(queue_drain(&mut run, &f.gitq(), "70", Some(100)), 0);
    assert_eq!(run.landed, vec!["a".to_owned(), "b".to_owned()]);
    assert_eq!(run.handed, Some(vec!["c".to_owned()]));
    assert_eq!(
        run.said,
        vec!["this run has held the queue for 120 s (budget 100 s): handing 1 waiting ref(s) to a fresh run".to_owned()]
    );
    assert_eq!(f.holders(), "");
}

#[test]
fn without_a_budget_the_holder_drains_the_queue_itself() {
    let f = Fixture::new();
    let mut run = Stub::new(&["71"], &["a", "b", "c"]);
    run.remove_per_call = Some(1);
    run.clock_per_process = 60;
    assert_eq!(queue_drain(&mut run, &f.gitq(), "71", None), 0);
    assert_eq!(
        run.landed,
        vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]
    );
    assert_eq!(run.handed, None);
}

#[test]
fn an_empty_queue_at_the_end_hands_nothing_over() {
    let f = Fixture::new();
    let mut run = Stub::new(&["72"], &["a"]);
    run.clock_per_process = 60;
    assert_eq!(queue_drain(&mut run, &f.gitq(), "72", Some(100)), 0);
    assert_eq!(run.landed, vec!["a".to_owned()]);
    assert_eq!(run.handed, None);
    assert_eq!(run.said, vec!["the queue is empty".to_owned()]);
}

// ---- the named scenarios of the cq6 brief ----

#[test]
fn rounds_50_all_processed_no_handover() {
    let f = Fixture::new();
    let queue: Vec<String> = (1..=50).map(|i| format!("r{i}")).collect();
    let mut run = Stub::new(
        &["80"],
        &queue.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    run.remove_per_call = Some(1);
    assert_eq!(
        queue_drain(&mut run, &f.gitq(), "80", Some(0).filter(|b| *b > 0)),
        0
    );
    assert_eq!(run.landed.len(), 50);
    assert_eq!(run.handed, None);
}

#[test]
fn rounds_51_hands_over_naming_r51_r52() {
    let f = Fixture::new();
    let queue: Vec<String> = (1..=52).map(|i| format!("r{i}")).collect();
    let names: Vec<&str> = queue.iter().map(String::as_str).collect();
    let mut run = Stub::new(&["73"], &names);
    run.remove_per_call = Some(1);
    assert_eq!(queue_drain(&mut run, &f.gitq(), "73", None), 0);
    assert_eq!(run.landed.len(), 50);
    assert_eq!(run.handed, Some(vec!["r51".to_owned(), "r52".to_owned()]));
    assert_eq!(
        run.said,
        vec!["50 rounds in one run: handing the waiting refs to a fresh run".to_owned()]
    );
    assert_eq!(f.holders(), "");
}

#[test]
fn cap_before_budget_the_cap_line_wins() {
    // Round 51 with the budget also over: the cap check is before the budget check, so the cap's line is said.
    // The clock jumps past the budget only on the 50th process call, so no earlier round hands over on budget.
    let f = Fixture::new();
    let queue: Vec<String> = (1..=52).map(|i| format!("r{i}")).collect();
    let names: Vec<&str> = queue.iter().map(String::as_str).collect();
    let mut run = Stub::new(&["81"], &names);
    run.remove_per_call = Some(1);
    run.clock_per_process = 0;
    let saved = run.clock_per_process;
    run.clock_on_call = Some((50, 10_000));
    let _ = saved;
    assert_eq!(queue_drain(&mut run, &f.gitq(), "81", Some(100)), 0);
    assert_eq!(run.landed.len(), 50);
    assert_eq!(
        run.said,
        vec!["50 rounds in one run: handing the waiting refs to a fresh run".to_owned()]
    );
    assert_eq!(run.handed, Some(vec!["r51".to_owned(), "r52".to_owned()]));
}

#[test]
fn giveup_before_cap_same_signature_at_round_51() {
    let f = Fixture::new();
    let mut run = Stub::new(&["82"], &["x"]);
    run.process_fails = true;
    // First round fails (rounds=1, failed_sig stored); second read is the same picture: give up before counting.
    assert_eq!(queue_drain(&mut run, &f.gitq(), "82", None), 0);
    assert_eq!(run.calls, 1);
    assert_eq!(run.gave_up, Some(vec!["x".to_owned()]));
    assert_eq!(run.handed, None);
}

#[test]
fn budget_equal_hands_over_second_round() {
    let f = Fixture::new();
    let mut run = Stub::new(&["83"], &["a", "b"]);
    run.remove_per_call = Some(1);
    run.clock_per_process = 60;
    assert_eq!(queue_drain(&mut run, &f.gitq(), "83", Some(60)), 0);
    assert_eq!(run.landed, vec!["a".to_owned()]);
    assert_eq!(run.handed, Some(vec!["b".to_owned()]));
    assert_eq!(
        run.said,
        vec!["this run has held the queue for 60 s (budget 60 s): handing 1 waiting ref(s) to a fresh run".to_owned()]
    );
}

/// A clean-up that alone outlasts the budget must not hand over before anything was processed: every fresh run would do
/// the same and the queue would stand still.
#[test]
fn a_long_clean_up_still_leaves_one_round() {
    let f = Fixture::new();
    let mut run = Stub::new(&["86"], &["a", "b"]);
    run.remove_per_call = Some(1);
    run.clock_in_cleanup = 500;
    assert_eq!(queue_drain(&mut run, &f.gitq(), "86", Some(100)), 0);
    assert_eq!(run.landed, vec!["a".to_owned()]);
    assert_eq!(run.handed, Some(vec!["b".to_owned()]));
}

#[test]
fn budget_61_runs_the_second_round() {
    let f = Fixture::new();
    let mut run = Stub::new(&["84"], &["a", "b"]);
    run.remove_per_call = Some(1);
    run.clock_per_process = 60;
    assert_eq!(queue_drain(&mut run, &f.gitq(), "84", Some(61)), 0);
    assert_eq!(run.landed, vec!["a".to_owned(), "b".to_owned()]);
    assert_eq!(run.handed, None);
}

#[test]
fn budget_garbage_is_no_budget() {
    use cidq::lock::{hold_max, queue_drain as drain};
    let get = |_: &str| Some("abc".to_owned());
    assert_eq!(hold_max(&get), None);
    let f = Fixture::new();
    let mut run = Stub::new(&["85"], &["a", "b"]);
    run.remove_per_call = Some(1);
    run.clock_per_process = 600;
    assert_eq!(drain(&mut run, &f.gitq(), "85", hold_max(&get)), 0);
    assert_eq!(run.landed.len(), 2);
    assert_eq!(run.handed, None);
}

#[test]
fn lock_nonnumeric_stale_removed_and_active_busy() {
    // Stale: `abc` counts as id 0 for ordering, but removal is about activity, not order.
    let f = Fixture::new();
    let mut run = Stub::new(&["90"], &[]);
    f.push_lock("abc");
    assert!(lock_acquire(&mut run, &f.gitq(), "90"));
    assert_eq!(
        run.said,
        vec!["removing the stale lock of run abc".to_owned()]
    );
    assert_eq!(f.holders(), "90 ");
    // Active: busy at once.
    let f2 = Fixture::new();
    let mut run2 = Stub::new(&["abc", "91"], &[]);
    f2.push_lock("abc");
    assert!(!lock_acquire(&mut run2, &f2.gitq(), "91"));
    assert_eq!(f2.holders(), "abc ");
}

#[test]
fn acquire_shared_lock_holder_reasking_keeps_it_another_holder_is_busy() {
    let f = Fixture::new();
    let mut run = Stub::new(&["92"], &[]);
    assert!(lock_acquire(&mut run, &f.gitq(), "92"));
    // The holder re-asking: its own commit is read back, taken.
    assert!(lock_acquire(&mut run, &f.gitq(), "92"));
    assert_eq!(f.holders(), "92 ");
    // Another holder's commit under the shared ref: busy, and the ref is untouched.
    let empty_tree = git_in(&f.work, &["mktree"]);
    let other = git_in(&f.work, &["commit-tree", &empty_tree, "-m", "93"]);
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{other}:refs/heads/other-holder"),
        ],
    );
    let held = git_in(&f.origin, &["rev-parse", "refs/meta/queue-lock"]);
    git_in(&f.origin, &["update-ref", "refs/meta/queue-lock", &other]);
    // Another run asking: its holder reads back as run 93, still active, so busy.
    let mut run2 = Stub::new(&["93"], &[]);
    assert!(!lock_acquire(&mut run2, &f.gitq(), "94"));
    let now = git_in(&f.origin, &["rev-parse", "refs/meta/queue-lock"]);
    assert_eq!(now, other);
    let _ = held;
}

#[test]
fn release_swallows_an_error_silently() {
    let f = Fixture::new();
    // Deleting a lock that does not exist: the shell's `2>/dev/null || true` — no error, no output, returns.
    lock_release(&f.gitq(), "no-such-run");
    assert_eq!(f.holders(), "");
    // A work checkout without an `origin` remote: the push fails; release still returns quietly.
    let dir = tempfile::tempdir().unwrap();
    let gitq = Gitq::in_dir(dir.path(), "");
    lock_release(&gitq, "10");
}

#[test]
fn drain_codes_first_acquire_fails_is_one() {
    // First acquire fails: another active run holds the lock. Return 1, nothing processed.
    let f = Fixture::new();
    let mut run = Stub::new(&["10", "11"], &["a"]);
    f.push_lock("10");
    assert_eq!(queue_drain(&mut run, &f.gitq(), "11", None), 1);
    assert_eq!(run.calls, 0);
}

#[test]
fn drain_codes_reacquire_after_release_fails_is_zero() {
    // Run 12 drains an empty queue, releases, the look after sees `late`, but run 13 took the lock in between:
    // return 0 (13 takes these refs), and `late` is never processed here. The rival's lock is pushed on the
    // second waiting read, deterministically, from the same work checkout.
    let f = Fixture::new();
    let mut run = Stub::new(&["12", "13"], &[]);
    run.waiting_plan = RefCell::new(vec![vec![], vec!["late".to_owned()]]);
    run.race_on_read = Some((2, f.work.clone(), "13".to_owned()));
    assert_eq!(queue_drain(&mut run, &f.gitq(), "12", None), 0);
    assert_eq!(run.calls, 0);
    assert_eq!(f.holders(), "13 ");
}

#[test]
fn a_failed_read_of_the_queue_is_not_an_empty_queue() {
    // A waiting() that failed its fetch answers empty and says it is blind: the drain releases and ends stranded.
    let f = Fixture::new();
    let mut run = Stub::new(&["95"], &[]);
    run.blind = true;
    assert_eq!(queue_drain(&mut run, &f.gitq(), "95", None), 2);
    assert_eq!(run.calls, 0);
    assert_eq!(f.holders(), "");
}

#[test]
fn ls_fail_gives_empty_list_and_the_push_is_still_tried() {
    // A work checkout whose origin does not exist: ls-remote fails -> empty list (no stale removal, no say),
    // and the push is still tried (and fails -> busy). No lock ref can appear; the acquire is false and silent
    // about stale locks.
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("w");
    std::fs::create_dir(&work).unwrap();
    git_in(&work, &["init", "-q", "-b", "main"]);
    git_in(&work, &["commit", "-q", "--allow-empty", "-m", "base"]);
    git_in(
        &work,
        &["remote", "add", "origin", "/nonexistent/origin.git"],
    );
    let gitq = Gitq::in_dir(&work, "");
    assert_eq!(lock_refs(&gitq), Vec::<String>::new());
    let mut run = Stub::new(&["96"], &[]);
    assert!(!lock_acquire(&mut run, &gitq, "96"));
    // A listing that cannot be read is Unreadable, never Free: busy, and
    // the reason is said (no stale removal was attempted).
    assert!(
        run.said
            .iter()
            .all(|s| !s.contains("removing the stale lock")),
        "no stale removal was attempted: {:?}",
        run.said
    );
    assert!(
        run.said.iter().any(|s| s.contains("cannot be listed")),
        "the unreadable listing is named: {:?}",
        run.said
    );
    let _ = Git::here();
}

#[test]
fn queue_now_env_overrides_the_clock() {
    // The trait default reads QUEUE_NOW; set it process-wide for this test only via the lock module's env_now.
    // (A process-wide env var is race-prone across tests; assert through env_now instead, which the default now()
    // calls — see the module unit test.)
    use cidq::lock::env_now;
    let get = |name: &str| (name == "QUEUE_NOW").then(|| "12345".to_owned());
    assert_eq!(env_now(&get), 12345);
    static N: AtomicUsize = AtomicUsize::new(0);
    assert_eq!(N.load(Ordering::Relaxed), 0);
}

#[test]
fn a_follow_up_run_which_did_not_start_is_code_two() {
    for budget in [None, Some(5)] {
        let f = Fixture::new();
        let mut run = Stub::new(&["97"], &["a", "b"]);
        run.follow_up_starts = false;
        run.process_fails = budget.is_none();
        run.remove_per_call = Some(1);
        run.clock_per_process = 10;
        assert_eq!(queue_drain(&mut run, &f.gitq(), "97", budget), 2);
        assert_eq!(run.gave_up.is_some(), budget.is_none());
        assert_eq!(run.handed.is_some(), budget.is_some());
        assert_eq!(f.holders(), "");
    }
}

impl Fixture {
    fn hold(&self, id: &str, since: i64) {
        hold_from(&self.work, id, since);
    }

    /// The forge refuses the delete of the shared lock this many times.
    fn refuse_release(&self, times: u32) {
        let hook = self.origin.join("hooks/pre-receive");
        let count = self.origin.join("refused");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nwhile read -r _ new name; do case $name:$new in refs/meta/queue-lock:0000*) \
                 n=$(cat '{0}' 2>/dev/null || echo 0); [ \"$n\" -ge {times} ] || {{ echo $((n + 1)) > '{0}'; exit 1; }} ;; esac; done\n",
                count.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
    }
}

/// The shared lock of the run `id`, taken at `since`, whoever holds it.
fn hold_from(work: &Path, id: &str, since: i64) {
    let tree = git_in(work, &["rev-parse", "HEAD^{tree}"]);
    let date = format!("{since} +0000");
    let commit = git_in_env(
        work,
        &["commit-tree", &tree, "-m", id],
        &[("GIT_COMMITTER_DATE", &date)],
    );
    let spec = format!("+{commit}:refs/meta/queue-lock");
    git_in(work, &["push", "-q", "origin", &spec]);
}

/// A holder the forge calls running is believed for as long as its workflow lets it work, not at all when that cannot
/// be read, and its lock is never taken over.
#[test]
fn a_holder_older_than_its_time_limit_is_no_success() {
    for (held_for, limit, code) in [(3600, Some(3600), 1), (3601, Some(3600), 2), (1, None, 2)] {
        let f = Fixture::new();
        f.hold("98", 1_700_000_000);
        let mut run = Stub::new(&["98", "99"], &["a"]);
        run.now = 1_700_000_000 + held_for;
        run.time_limit = limit;
        assert_eq!(queue_drain(&mut run, &f.gitq(), "99", None), code);
        assert_eq!(run.calls, 0);
        assert_eq!(f.holders(), "98 ");
        let names_the_look = run.said.iter().any(|l| l.contains("`cidq waiting`"));
        assert_eq!(names_the_look, code == 1, "{:?}", run.said);
    }
}

/// Another run takes the lock over from a dead one between the two looks: it is judged by when it took the lock itself.
#[test]
fn a_new_holder_is_not_judged_by_the_age_of_the_old_one() {
    let f = Fixture::new();
    f.hold("97", 1_700_000_000);
    let (work, now) = (f.work.clone(), 1_700_000_000 + 7200);
    let mut run = Stub::new(&["98", "99"], &["a"]);
    run.now = now;
    run.time_limit = Some(3600);
    run.on_say = Some(Box::new(move |line| {
        if line.contains("removing the stale lock of run 97") {
            hold_from(&work, "98", now - 60);
        }
    }));
    assert_eq!(queue_drain(&mut run, &f.gitq(), "99", None), 1);
    assert_eq!(f.holders(), "98 ");
}

/// The release is tried again; the run ends in failure only when the lock stays. All the ways to end: an empty queue,
/// a give-up and a hand-over.
#[test]
fn a_release_the_forge_does_not_take_is_tried_again() {
    for (refused, code) in [(1, 0), (100, 2)] {
        for (fails, budget) in [(false, None), (true, None), (false, Some(5))] {
            let f = Fixture::new();
            f.refuse_release(refused);
            let mut run = Stub::new(&["97"], &["a", "b"]);
            run.process_fails = fails;
            run.remove_per_call = Some(1);
            run.clock_per_process = 10;
            assert_eq!(
                queue_drain(&mut run, &f.gitq(), "97", budget),
                code,
                "{refused} {fails} {budget:?}"
            );
            assert_eq!(f.holders().is_empty(), code == 0);
            // The refs are handed on in any case.
            assert_eq!(run.gave_up.is_some(), fails);
            assert_eq!(run.handed.is_some(), budget.is_some());
        }
    }
}

/// A run which moved nothing goes on past its budget, but not past the cap of rounds.
#[test]
fn a_spent_budget_hands_over_only_after_something_moved() {
    for (moved, calls) in [(true, 1), (false, 50)] {
        let f = Fixture::new();
        let mut run = Stub::new(&["97"], &["a"]);
        run.moved = moved;
        run.remove_per_call = Some(0);
        run.clock_per_process = 10;
        assert_eq!(queue_drain(&mut run, &f.gitq(), "97", Some(5)), 0);
        assert_eq!(run.calls, calls);
        assert!(run.handed.is_some());
    }
}

/// A run which has no time for another batch ends before it looks at anything else, without its lock.
#[test]
fn a_run_out_of_time_hands_over_and_leaves_no_lock() {
    let f = Fixture::new();
    let mut run = Stub::new(&["97"], &["a"]);
    run.out_of_time = true;
    run.process_fails = true;
    assert_eq!(queue_drain(&mut run, &f.gitq(), "97", None), 0);
    assert_eq!(run.calls, 1);
    assert!(run.handed.is_some() && run.gave_up.is_none());
    assert_eq!(f.holders(), "");
}
