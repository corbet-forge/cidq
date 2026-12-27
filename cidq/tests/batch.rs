//! `cidq::batch` against real scratch git repositories (a bare local origin and a work checkout),
//! porting `queue-signed.test.sh` (52 lines) and `queue-generated.test.sh` (67 lines) case by case,
//! plus unit tests for `QueueRefGone` routing to stderr, the atomic reject push, `main_holds_ref`,
//! `landed_cleanup` and signed-path refusal in `regen_after_merge`. Every test names its outcome:
//! the kept refs, the lines and statuses said, and which refs exist on the origin afterwards.

mod common;

use cidq::batch::{Batch, BatchConfig, REASON_NO_VERDICT};
use common::exec_file;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@invalid")
        .env("LC_ALL", "C")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

/// A sink that keeps what it is told; `refuse` makes every status fail (the forge refused it).
#[derive(Clone, Default)]
struct TestSink {
    lines: Arc<Mutex<Vec<String>>>,
    statuses: Arc<Mutex<Vec<(String, String, String)>>>,
    refuse: Arc<AtomicBool>,
}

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
        if self.refuse.load(Ordering::SeqCst) {
            return Err(cidf::Error::Transport {
                kind: cidf::TransportKind::Other,
                detail: "refused on purpose".to_owned(),
            });
        }
        self.statuses.lock().unwrap().push((
            sha.to_owned(),
            status.state.as_str().to_owned(),
            status.description.clone(),
        ));
        Ok(())
    }
    fn say(&self, line: &str) {
        self.lines.lock().unwrap().push(line.to_owned());
    }
}

/// A bare origin and a work checkout whose `origin/*` remote-tracking refs mirror the origin.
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
        Self {
            _dir: dir,
            root,
            origin,
            work,
        }
    }

    fn commit_all(&self, msg: &str) -> String {
        git_in(&self.work, &["add", "-A"]);
        git_in(&self.work, &["commit", "-q", "-m", msg]);
        git_in(&self.work, &["rev-parse", "HEAD"])
    }

    fn push_main(&self) {
        git_in(
            &self.work,
            &[
                "push",
                "-q",
                self.origin.to_str().unwrap(),
                "HEAD:refs/heads/main",
            ],
        );
        git_in(
            &self.work,
            &["remote", "add", "origin", self.origin.to_str().unwrap()],
        );
    }

    fn fetch(&self) {
        git_in(&self.work, &["fetch", "-q", "origin"]);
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

    fn batch<'a>(&self, sink: &'a TestSink, cfg: BatchConfig) -> Batch<'a> {
        Batch::in_dir(&self.work, "", sink, cfg)
    }

    fn batch_gone<'a>(
        &self,
        sink: &'a TestSink,
        cfg: BatchConfig,
        gone: Arc<Mutex<Vec<String>>>,
    ) -> Batch<'a> {
        Batch::in_dir_with_gone_sink(&self.work, "", sink, cfg, move |line: &str| {
            gone.lock().unwrap().push(line.to_owned());
        })
    }
}

const SIGNED: &str = "secrets/machines secrets/shared";
const SIGNED_REASON: &str = "changes signed paths (secrets/machines secrets/shared) and is not a fast-forward of the batch: rebase onto main, sign, and push again (the queue never rewrites or merges a signed change)";

/// The `queue-signed.test.sh` setup: base, then sig1/sig2 (signed), plain1/plain2 off main.
fn signed_fixture() -> Fixture {
    let f = Fixture::new();
    write(&f.work.join("secrets/machines/a"), "0\n");
    write(&f.work.join("src/x"), "0\n");
    f.commit_all("base");
    git_in(&f.work, &["branch", "-q", "-M", "main"]);
    f.push_main();
    f.fetch();
    for (name, file) in [
        ("sig1", "secrets/machines/a"),
        ("sig2", "secrets/machines/a"),
        ("plain1", "src/x"),
        ("plain2", "src/y"),
    ] {
        git_in(&f.work, &["checkout", "-q", "-b", name, "main"]);
        let path = f.work.join(file);
        let mut cur = fs::read_to_string(&path).unwrap_or_default();
        cur.push_str(&format!("{name}\n"));
        write(&path, &cur);
        f.commit_all(name);
        let tip = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("HEAD:refs/heads/queue/{name}"),
            ],
        );
        git_in(
            &f.work,
            &[
                "update-ref",
                &format!("refs/remotes/origin/queue/{name}"),
                &tip,
            ],
        );
        git_in(&f.work, &["checkout", "-q", "main"]);
    }
    f
}

/// Main takes `sig1`, so `sig2` cannot fast-forward any more.
fn land_sig1(f: &Fixture) {
    git_in(&f.work, &["push", "-q", "origin", "sig1:refs/heads/main"]);
    f.fetch();
}

fn signed_cfg() -> BatchConfig {
    BatchConfig::new(SIGNED, "", 20)
}

fn names(v: &[String]) -> String {
    v.join(" ")
}

// ---- queue-signed.test.sh cases 1-5 ----

#[test]
fn signed_alone_is_a_fast_forward_and_is_kept() {
    // Case 1: a signed ref alone is a fast-forward: kept, no merge commit, its tip is the batch tip.
    let f = signed_fixture();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let kept = b.build(&["sig1".to_owned()]);
    assert_eq!(names(&kept), "sig1");
    assert!(sink.joined().is_empty(), "nothing said: {}", sink.joined());
    assert_eq!(
        git_in(&f.work, &["rev-parse", "HEAD"]),
        f.origin_ref("refs/heads/queue/sig1").unwrap()
    );
    assert!(f.origin_ref("refs/heads/queue-rejected/sig1").is_none());
}

#[test]
fn signed_ref_is_ordered_first_then_plain_merges() {
    // Case 2: signed first (fast-forward), the plain one merges after it.
    let f = signed_fixture();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let kept = b.build(&["plain1".to_owned(), "sig1".to_owned()]);
    assert_eq!(names(&kept), "sig1 plain1");
    assert!(sink.joined().is_empty(), "nothing said: {}", sink.joined());
    let sig1 = f.origin_ref("refs/heads/queue/sig1").unwrap();
    assert!(git_ok(
        &f.work,
        &["merge-base", "--is-ancestor", &sig1, "HEAD"]
    ));
}

#[test]
fn second_signed_ref_off_the_same_main_is_rejected_once_the_first_landed() {
    // Case 3: two signed refs off the same main: the second cannot fast-forward. While the first has
    // not landed it is left for later, then it is rejected with the rebase text.
    let f = signed_fixture();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let kept = b.build(&["sig1".to_owned(), "sig2".to_owned()]);
    assert_eq!(names(&kept), "sig1");
    assert_eq!(b.take_later(), ["sig2"]);
    assert!(sink.joined().is_empty(), "nothing said: {}", sink.joined());
    assert!(f.origin_ref("refs/heads/queue/sig2").is_some());
    land_sig1(&f);
    assert!(b.build(&["sig2".to_owned()]).is_empty());
    assert!(b.take_later().is_empty());
    assert!(
        sink.joined()
            .contains(&format!("queue: REJECTED queue/sig2: {SIGNED_REASON}")),
        "{}",
        sink.joined()
    );
    let st = sink.statuses();
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].1, "failure");
    assert_eq!(st[0].2, format!("rejected: {SIGNED_REASON}"));
    let sig2 = git_in(&f.work, &["rev-parse", "sig2"]);
    assert!(!git_ok(
        &f.work,
        &["merge-base", "--is-ancestor", &sig2, "HEAD"]
    ));
    // The atomic reject moved it: queue-rejected/sig2 holds the tip, queue/sig2 is gone.
    assert_eq!(
        f.origin_ref("refs/heads/queue-rejected/sig2").as_deref(),
        Some(sig2.as_str())
    );
    assert!(f.origin_ref("refs/heads/queue/sig2").is_none());
    // And why, for whoever settles a round.
    assert_eq!(
        f.origin_ref(&format!("refs/queue-reasons/{sig2}/signed-paths")),
        Some(sig2.clone())
    );
}

#[test]
fn stale_signed_ref_after_main_moved_is_rejected_never_merged() {
    // Case 4: main moved after the signed ref was pushed: not a fast-forward, rejected, and no
    // merge commit carries a signed change.
    let f = signed_fixture();
    git_in(&f.work, &["checkout", "-q", "main"]);
    let p = f.work.join("src/x");
    let mut cur = fs::read_to_string(&p).unwrap();
    cur.push_str("moved\n");
    write(&p, &cur);
    f.commit_all("moved");
    git_in(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    f.fetch();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let kept = b.build(&["sig1".to_owned(), "plain2".to_owned()]);
    assert_eq!(names(&kept), "plain2");
    assert!(
        sink.joined()
            .contains(&format!("queue: REJECTED queue/sig1: {SIGNED_REASON}")),
        "{}",
        sink.joined()
    );
    let merges = git_in(&f.work, &["rev-list", "--merges", "origin/main..HEAD"]);
    for m in merges.lines() {
        let diff = git_in(
            &f.work,
            &[
                "diff",
                "--name-only",
                &format!("{m}^1"),
                m,
                "--",
                "secrets/machines",
                "secrets/shared",
            ],
        );
        assert!(
            diff.trim().is_empty(),
            "merge {m} carries a signed change: {diff}"
        );
    }
}

#[test]
fn signed_move_then_plain_refs_that_branched_before_it() {
    // Case 5: a signed ref that MOVES a signed file, then plain refs that branched before it.
    let f = signed_fixture();
    git_in(&f.work, &["checkout", "-q", "-b", "sigmv", "main"]);
    git_in(
        &f.work,
        &["mv", "secrets/machines/a", "secrets/machines/moved"],
    );
    git_in(&f.work, &["commit", "-q", "-m", "sigmv"]);
    git_in(
        &f.work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue/sigmv"],
    );
    let tip = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(
        &f.work,
        &["update-ref", "refs/remotes/origin/queue/sigmv", &tip],
    );
    git_in(&f.work, &["checkout", "-q", "main"]);
    for (name, file) in [("plain3", "src/z"), ("plain4", "src/w")] {
        git_in(&f.work, &["checkout", "-q", "-b", name, "main"]);
        write(&f.work.join(file), &format!("{name}\n"));
        f.commit_all(name);
        let t = git_in(&f.work, &["rev-parse", "HEAD"]);
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("HEAD:refs/heads/queue/{name}"),
            ],
        );
        git_in(
            &f.work,
            &[
                "update-ref",
                &format!("refs/remotes/origin/queue/{name}"),
                &t,
            ],
        );
        git_in(&f.work, &["checkout", "-q", "main"]);
    }
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let kept = b.build(&["plain3".to_owned(), "sigmv".to_owned(), "plain4".to_owned()]);
    assert_eq!(names(&kept), "sigmv plain3 plain4");
    assert!(sink.joined().is_empty(), "nothing said: {}", sink.joined());
    let merges = git_in(&f.work, &["rev-list", "--merges", "origin/main..HEAD"]);
    assert_eq!(
        merges.lines().count(),
        2,
        "the plain refs are merges: {merges}"
    );
    assert!(f.work.join("secrets/machines/moved").exists());
    assert!(!f.work.join("secrets/machines/a").exists());
    for m in merges.lines() {
        let diff = git_in(
            &f.work,
            &[
                "diff",
                "--name-only",
                &format!("{m}^1"),
                m,
                "--",
                "secrets/machines",
                "secrets/shared",
            ],
        );
        assert!(
            diff.trim().is_empty(),
            "merge {m} differs in a signed path: {diff}"
        );
        let side2 = git_in(
            &f.work,
            &[
                "rev-list",
                "--full-history",
                &format!("{m}^1..{m}^2"),
                "--",
                "secrets/machines",
                "secrets/shared",
            ],
        );
        assert!(
            side2.trim().is_empty(),
            "other side of {m} touched a signed path"
        );
    }
}

// ---- queue-generated.test.sh cases ----

fn generated_fixture() -> (Fixture, PathBuf) {
    let f = Fixture::new();
    let gen = f.root.join("gen");
    exec_file(
        &gen,
        "#!/usr/bin/env bash\nif [ \"${1:-}\" != --list ]; then md5sum < src.txt > gen.txt; fi\necho gen.txt\n",
    );
    write(&f.work.join("src.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n");
    write(&f.work.join("hand.txt"), "hand\n");
    Command::new(gen.to_str().unwrap())
        .current_dir(&f.work)
        .status()
        .unwrap();
    f.commit_all("base");
    git_in(&f.work, &["branch", "-q", "-M", "main"]);
    f.push_main();
    f.fetch();
    // a: first line 1 -> a ; c: ninth line 9 -> c (both regenerate gen.txt)
    git_in(&f.work, &["checkout", "-q", "-b", "a", "main"]);
    let src = fs::read_to_string(f.work.join("src.txt")).unwrap();
    write(&f.work.join("src.txt"), &src.replacen("1\n", "a\n", 1));
    Command::new(gen.to_str().unwrap())
        .current_dir(&f.work)
        .status()
        .unwrap();
    f.commit_all("a");
    git_in(&f.work, &["checkout", "-q", "-b", "c", "main"]);
    write(&f.work.join("src.txt"), &src.replacen("9\n", "c\n", 1));
    Command::new(gen.to_str().unwrap())
        .current_dir(&f.work)
        .status()
        .unwrap();
    f.commit_all("c");
    git_in(&f.work, &["checkout", "-q", "main"]);
    (f, gen)
}

fn gen_cfg(gen: &Path) -> BatchConfig {
    BatchConfig::new("", gen.to_str().unwrap(), 20)
}

#[test]
fn generated_only_conflict_is_completed_and_regenerated() {
    // Generated case 1: only the generated file conflicts: completed and regenerated.
    let (f, gen) = generated_fixture();
    git_in(&f.work, &["merge", "-q", "--no-edit", "a"]);
    assert!(!git_ok(&f.work, &["merge", "-q", "--no-edit", "c"]));
    let sink = TestSink::default();
    let mut b = f.batch(&sink, gen_cfg(&gen));
    assert!(b.resolve_generated("c"));
    let gen_txt = fs::read_to_string(f.work.join("gen.txt")).unwrap();
    let src_txt = fs::read_to_string(f.work.join("src.txt")).unwrap();
    assert!(
        src_txt.contains("a\n") && src_txt.contains("c\n"),
        "{src_txt}"
    );
    assert!(gen_txt.starts_with(&md5_of(&src_txt)), "gen.txt {gen_txt}");
    assert!(git_ok(
        &f.work,
        &["merge-base", "--is-ancestor", "c", "HEAD"]
    ));
    assert_eq!(git_in(&f.work, &["status", "--porcelain"]), "");
    let subject = git_in(&f.work, &["log", "-1", "--format=%s"]);
    assert_eq!(subject, "queue: c (generated files regenerated: gen.txt )");
    assert!(
        sink.joined()
            .contains("queue: queue/c: conflict only on generated files (gen.txt ); regenerated"),
        "{}",
        sink.joined()
    );
}

#[test]
fn hand_file_conflict_is_not_resolvable() {
    // Generated case 2: a hand file conflicts as well: not resolvable.
    let (f, gen) = generated_fixture();
    git_in(&f.work, &["checkout", "-q", "-B", "main", "a"]);
    git_in(&f.work, &["checkout", "-q", "-b", "d", "main"]);
    write(&f.work.join("hand.txt"), "d1\n");
    f.commit_all("d");
    git_in(&f.work, &["checkout", "-q", "-b", "e", "main"]);
    write(&f.work.join("hand.txt"), "e1\n");
    let src = fs::read_to_string(f.work.join("src.txt")).unwrap();
    write(&f.work.join("src.txt"), &src.replacen("5\n", "e\n", 1));
    Command::new(gen.to_str().unwrap())
        .current_dir(&f.work)
        .status()
        .unwrap();
    f.commit_all("e");
    git_in(&f.work, &["checkout", "-q", "main"]);
    git_in(&f.work, &["merge", "-q", "--no-edit", "d"]);
    assert!(!git_ok(&f.work, &["merge", "-q", "--no-edit", "e"]));
    let sink = TestSink::default();
    let mut b = f.batch(&sink, gen_cfg(&gen));
    assert!(!b.resolve_generated("e"));
    git_in(&f.work, &["merge", "--abort"]);
}

#[test]
fn no_generator_configured_is_not_resolvable() {
    // Generated case 3: no generator configured: not resolvable.
    let (f, _gen) = generated_fixture();
    git_in(&f.work, &["checkout", "-q", "-B", "batch", "a"]);
    let sink = TestSink::default();
    let mut b = f.batch(&sink, BatchConfig::new("", "", 20));
    assert!(!b.resolve_generated("c"));
}

fn md5_of(text: &str) -> String {
    let mut child = Command::new("md5sum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_owned()
}

/// The `gen2` setup of generated cases 4/4b/4c/4e/4d: base2 (count 0), x and y each add a rule
/// and set the count to 1; merged onto a batch branch with a stale count.
fn regen_fixture() -> (Fixture, PathBuf) {
    let f = Fixture::new();
    let gen2 = f.root.join("gen2");
    exec_file(
        &gen2,
        "#!/usr/bin/env bash\nif [ \"${1:-}\" != --list ]; then ls *.rule 2>/dev/null | wc -l > count.txt; fi\necho count.txt\n",
    );
    write(&f.work.join("count.txt"), "0\n");
    f.commit_all("base2");
    git_in(&f.work, &["branch", "-q", "-M", "main"]);
    f.push_main();
    f.fetch();
    for name in ["x", "y"] {
        git_in(&f.work, &["checkout", "-q", "-b", name, "main"]);
        write(&f.work.join(format!("{name}.rule")), "");
        write(&f.work.join("count.txt"), "1\n");
        f.commit_all(name);
        git_in(&f.work, &["checkout", "-q", "main"]);
    }
    (f, gen2)
}

#[test]
fn regen_after_clean_merge_regenerates_a_stale_generated_file() {
    // Generated case 4 (+4b): clean text merge, stale count: regenerated in one commit with the
    // trailer; a second run on the fresh tree adds no commit.
    let (f, gen2) = regen_fixture();
    git_in(&f.work, &["checkout", "-q", "-B", "batch", "main"]);
    git_in(&f.work, &["merge", "-q", "--no-edit", "x"]);
    git_in(&f.work, &["merge", "-q", "--no-edit", "y"]);
    assert_eq!(
        fs::read_to_string(f.work.join("count.txt")).unwrap().trim(),
        "1"
    );
    let before = git_in(&f.work, &["rev-parse", "HEAD"]);
    let sink = TestSink::default();
    let mut b = f.batch(&sink, gen_cfg(&gen2));
    assert!(b.regen_after_merge(&mut vec!["x".to_owned(), "y".to_owned()]));
    assert_eq!(
        fs::read_to_string(f.work.join("count.txt")).unwrap().trim(),
        "2"
    );
    assert_eq!(git_in(&f.work, &["rev-parse", "HEAD~1"]), before);
    let body = git_in(&f.work, &["log", "-1", "--format=%B"]);
    assert!(
        body.contains("Queue-Automation: cidq run regen_after_merge"),
        "{body}"
    );
    assert_eq!(git_in(&f.work, &["status", "--porcelain"]), "");
    assert!(
        sink.joined()
            .contains("generated files regenerated after merging (count.txt ) in "),
        "{}",
        sink.joined()
    );
    // 4b: already fresh: no extra commit.
    let before = git_in(&f.work, &["rev-parse", "HEAD"]);
    let sink2 = TestSink::default();
    let mut b2 = f.batch(&sink2, gen_cfg(&gen2));
    assert!(!b2.regen_after_merge(&mut vec!["x".to_owned(), "y".to_owned()]));
    assert_eq!(git_in(&f.work, &["rev-parse", "HEAD"]), before);
    assert!(sink2
        .joined()
        .contains("generated files fresh after the merges ("));
}

#[test]
fn regen_does_not_run_on_a_fast_forward_batch() {
    // Generated case 4c: no merge commit (fast-forward batch): nothing runs.
    let (f, _gen2) = regen_fixture();
    git_in(&f.work, &["checkout", "-q", "-B", "batch", "x"]);
    let before = git_in(&f.work, &["rev-parse", "HEAD"]);
    let marker = f.root.join("ran2");
    let sink = TestSink::default();
    let mut b = f.batch(
        &sink,
        BatchConfig::new("", &format!("touch {}; true", marker.display()), 20),
    );
    assert!(!b.regen_after_merge(&mut vec!["x".to_owned()]));
    assert!(
        !marker.exists(),
        "the generator ran on a fast-forward batch"
    );
    assert_eq!(git_in(&f.work, &["rev-parse", "HEAD"]), before);
}

/// A stack of replayed commits has no merge commit, yet its generated files were made for
/// other parents: the mark `cidq qbatch` leaves on them has the generator run.
#[test]
fn regen_runs_on_a_fast_forward_of_replayed_commits() {
    let (f, gen2) = regen_fixture();
    git_in(&f.work, &["checkout", "-q", "-B", "batch", "main"]);
    write(&f.work.join("z.rule"), "");
    git_in(&f.work, &["add", "z.rule"]);
    git_in(
        &f.work,
        &[
            "commit",
            "-q",
            "-m",
            "z (replayed)",
            "-m",
            "Queue-Replayed: true",
        ],
    );
    let sink = TestSink::default();
    let mut b = f.batch(&sink, gen_cfg(&gen2));
    assert!(b.regen_after_merge(&mut vec!["z".to_owned()]));
    assert_eq!(
        fs::read_to_string(f.work.join("count.txt")).unwrap().trim(),
        "1"
    );
}

#[test]
fn regen_runs_on_a_fast_forward_with_a_flake_update_trailer() {
    // Generated case 4e: a fast-forward batch whose commit is a keyless lock update
    // (Generated-by: flake-update): the generator runs.
    let (f, gen2) = regen_fixture();
    git_in(&f.work, &["checkout", "-q", "-B", "batch", "main"]);
    write(&f.work.join("lock.txt"), "lock\n");
    git_in(&f.work, &["add", "lock.txt"]);
    git_in(
        &f.work,
        &[
            "commit",
            "-q",
            "-m",
            "flake.lock: bump",
            "-m",
            "Generated-by: flake-update",
        ],
    );
    write(&f.work.join("z.rule"), "");
    git_in(&f.work, &["add", "z.rule"]);
    git_in(
        &f.work,
        &["commit", "-q", "-m", "z (a rule the lock moved)"],
    );
    let sink = TestSink::default();
    let mut b = f.batch(&sink, gen_cfg(&gen2));
    assert!(b.regen_after_merge(&mut vec!["z".to_owned()]));
    assert_eq!(
        fs::read_to_string(f.work.join("count.txt")).unwrap().trim(),
        "1"
    );
    let body = git_in(&f.work, &["log", "-1", "--format=%B"]);
    assert!(body.contains("Queue-Automation:"), "{body}");
}

#[test]
fn failing_generator_leaves_the_batch_as_it_was() {
    // Generated case 4d: a failing generator leaves the batch as it was and returns false here
    // (the shell returns 0; the batch is unchanged either way).
    let (f, _gen2) = regen_fixture();
    git_in(&f.work, &["checkout", "-q", "-B", "batch", "main"]);
    git_in(&f.work, &["merge", "-q", "--no-edit", "x"]);
    git_in(&f.work, &["merge", "-q", "--no-edit", "y"]);
    let before = git_in(&f.work, &["rev-parse", "HEAD"]);
    let sink = TestSink::default();
    let mut b = f.batch(&sink, BatchConfig::new("", "false", 20));
    assert!(!b.regen_after_merge(&mut vec!["x".to_owned(), "y".to_owned()]));
    assert_eq!(git_in(&f.work, &["rev-parse", "HEAD"]), before);
    assert!(sink
        .joined()
        .contains("regeneration after the merges failed: the batch stays as merged"));
}

// ---- a failed generator and the generator lane ----

const GENERATOR_ERROR: &str = "error: Failed to fetch git repository (made up)";

/// The words are `cidn`'s: what is asserted here is which line of the output they carry.
fn generator_reason(line: &str) -> String {
    cidn::Reason::Generator {
        error: line.to_owned(),
    }
    .text()
}

/// A configuration whose generator lane is `gen`.
fn lane_cfg(generator: &Path) -> BatchConfig {
    BatchConfig {
        generator_lane: "gen/".to_owned(),
        ..BatchConfig::new("", generator.to_str().unwrap(), 20)
    }
}

/// The stand-in of the shell test's `gen3`: `--list` names the file, a run writes into it, says a warning and an
/// error, and fails.
fn failing_generator(f: &Fixture) -> BatchConfig {
    let gen3 = f.root.join("gen3");
    exec_file(
        &gen3,
        &format!(
            "#!/bin/sh\n[ \"${{1:-}}\" = --list ] && {{ echo count.txt; exit 0; }}\necho half > count.txt\necho \"warning: noise\" >&2\necho \"{GENERATOR_ERROR}\" >&2\nexit 1\n"
        ),
    );
    lane_cfg(&gen3)
}

/// The entries `names` (from the branches `x`) on the origin, and main moved on, so that a batch holds a merge.
fn queued_fixture(entries: &[(&str, &str)]) -> Fixture {
    let (f, _gen2) = regen_fixture();
    for (branch, entry) in entries {
        let spec = format!("{branch}:refs/heads/queue/{entry}");
        git_in(&f.work, &["push", "-q", "origin", &spec]);
    }
    git_in(&f.work, &["checkout", "-q", "main"]);
    write(&f.work.join("other.txt"), "moved\n");
    f.commit_all("main moved");
    git_in(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    f.fetch();
    f
}

#[test]
fn a_lone_entry_of_the_generator_lane_is_rejected_with_the_generators_error() {
    let f = queued_fixture(&[("x", "gen/abc")]);
    let tip = f.origin_ref("refs/heads/queue/gen/abc").unwrap();
    let sink = TestSink::default();
    let shown = Arc::new(Mutex::new(Vec::new()));
    let mut b = f.batch_gone(&sink, failing_generator(&f), shown.clone());
    let kept = b.build(&["gen/abc".to_owned()]);
    assert!(kept.is_empty(), "{kept:?}");
    assert_eq!(f.origin_ref("refs/heads/queue/gen/abc"), None);
    assert_eq!(
        f.origin_ref("refs/heads/queue-rejected/gen/abc"),
        Some(tip.clone())
    );
    assert_eq!(
        f.origin_ref(&format!("refs/queue-reasons/{tip}/generator")),
        Some(tip.clone())
    );
    let reason = generator_reason(GENERATOR_ERROR);
    assert_eq!(
        sink.statuses(),
        vec![(tip, "failure".to_owned(), format!("rejected: {reason}"))]
    );
    assert_eq!(
        sink.lines(),
        vec![format!("queue: REJECTED queue/gen/abc: {reason}")]
    );
    assert_eq!(
        *shown.lock().unwrap(),
        vec!["warning: noise".to_owned(), GENERATOR_ERROR.to_owned()]
    );
    // what the generator wrote before it failed is gone
    assert_eq!(git_in(&f.work, &["status", "--porcelain"]), "");
}

#[test]
fn a_failed_generator_rejects_no_entry_with_company_and_none_of_another_lane() {
    for entries in [
        &[("x", "gen/abc"), ("y", "cin/x")][..],
        &[("x", "gen/abc"), ("y", "gen/def")][..],
        &[("x", "cin/x")][..],
        &[("x", "genx/x")][..],
    ] {
        let f = queued_fixture(entries);
        let refs: Vec<String> = entries.iter().map(|(_, e)| (*e).to_owned()).collect();
        let sink = TestSink::default();
        let shown = Arc::new(Mutex::new(Vec::new()));
        let mut b = f.batch_gone(&sink, failing_generator(&f), shown.clone());
        assert_eq!(b.build(&refs), refs, "{refs:?}");
        assert_eq!(
            sink.lines(),
            vec!["queue: regeneration after the merges failed: the batch stays as merged"],
            "{refs:?}"
        );
        assert!(sink.statuses().is_empty(), "{refs:?}");
        for r in &refs {
            assert!(f.origin_ref(&format!("refs/heads/queue/{r}")).is_some());
            assert!(f
                .origin_ref(&format!("refs/heads/queue-rejected/{r}"))
                .is_none());
        }
        assert!(shown.lock().unwrap().contains(&"warning: noise".to_owned()));
        assert_eq!(git_in(&f.work, &["status", "--porcelain"]), "");
    }
}

#[test]
fn with_no_generator_lane_a_failed_generator_rejects_nobody() {
    let f = queued_fixture(&[("x", "gen/abc")]);
    let sink = TestSink::default();
    let mut cfg = failing_generator(&f);
    cfg.generator_lane = String::new();
    let mut b = f.batch(&sink, cfg);
    let refs = vec!["gen/abc".to_owned()];
    assert_eq!(b.build(&refs), refs);
    assert!(sink.statuses().is_empty());
    assert!(f.origin_ref("refs/heads/queue/gen/abc").is_some());
}

#[test]
fn a_list_that_fails_or_names_nothing_rejects_a_lone_lane_entry_too() {
    for (script, why) in [
        (
            "echo 'fatal: no such revision' >&2; exit 1",
            "fatal: no such revision",
        ),
        ("echo 'listed nothing' >&2", "listed nothing"),
        ("exit 1", "no output"),
    ] {
        let f = queued_fixture(&[("x", "gen/abc")]);
        let generator = f.root.join("gen4");
        exec_file(&generator, &format!("#!/bin/sh\n{script}\n"));
        let sink = TestSink::default();
        let mut b = f.batch(&sink, lane_cfg(&generator));
        assert!(b.build(&["gen/abc".to_owned()]).is_empty(), "{script}");
        assert_eq!(
            sink.statuses()[0].2,
            format!("rejected: {}", generator_reason(why))
        );
    }
}

#[test]
fn error_output_that_is_not_utf_8_is_read_with_replacement_characters() {
    let f = queued_fixture(&[("x", "gen/abc")]);
    let generator = f.root.join("gen6");
    exec_file(
        &generator,
        "#!/bin/sh\n[ \"${1:-}\" = --list ] && { echo count.txt; exit 0; }\nprintf 'error: bad \\377\\376 bytes\\n\\200\\n' >&2; exit 1\n",
    );
    let sink = TestSink::default();
    let shown = Arc::new(Mutex::new(Vec::new()));
    let mut b = f.batch_gone(&sink, lane_cfg(&generator), shown.clone());
    assert!(b.build(&["gen/abc".to_owned()]).is_empty());
    assert_eq!(
        sink.statuses()[0].2,
        format!(
            "rejected: {}",
            generator_reason("error: bad \u{fffd}\u{fffd} bytes")
        )
    );
    assert_eq!(
        *shown.lock().unwrap(),
        vec!["error: bad \u{fffd}\u{fffd} bytes", "\u{fffd}"]
    );
}

#[test]
fn only_the_end_of_a_long_error_output_is_shown() {
    let f = queued_fixture(&[("x", "gen/abc")]);
    let generator = f.root.join("gen5");
    exec_file(
        &generator,
        "#!/bin/sh\n[ \"${1:-}\" = --list ] && { echo count.txt; exit 0; }\nseq 1 100 >&2; exit 1\n",
    );
    let sink = TestSink::default();
    let shown = Arc::new(Mutex::new(Vec::new()));
    let mut b = f.batch_gone(&sink, lane_cfg(&generator), shown.clone());
    b.build(&["gen/abc".to_owned()]);
    let shown = shown.lock().unwrap().clone();
    assert_eq!(shown.len(), 40);
    assert_eq!((shown[0].as_str(), shown[39].as_str()), ("61", "100"));
}

// ---- unit tests named by the brief ----

#[test]
fn queue_ref_gone_goes_to_the_gone_sink_not_the_sink() {
    let f = signed_fixture();
    let sink = TestSink::default();
    let gone = Arc::new(Mutex::new(Vec::new()));
    let mut b = f.batch_gone(&sink, signed_cfg(), gone.clone());
    assert_eq!(b.queue_sha("no-such-lane/topic"), None);
    let gone_lines = gone.lock().unwrap().clone();
    assert_eq!(
        gone_lines,
        vec![
            "queue: queue/no-such-lane/topic: gone meanwhile (deleted by its lane), skipped"
                .to_owned()
        ]
    );
    assert!(
        sink.lines().is_empty(),
        "the gone line must not reach the sink: {:?}",
        sink.lines()
    );
    assert!(sink.statuses().is_empty());
    // And a present ref resolves without saying anything.
    assert!(b.queue_sha("sig1").is_some());
    assert_eq!(gone.lock().unwrap().len(), 1);
}

#[test]
fn reject_is_one_atomic_push_and_leaves_no_ref_without_a_name() {
    let f = signed_fixture();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let sha = f.origin_ref("refs/heads/queue/plain1").unwrap();
    assert!(b.reject("plain1", &cidn::Reason::Conflict));
    assert_eq!(
        f.origin_ref("refs/heads/queue-rejected/plain1").as_deref(),
        Some(sha.as_str())
    );
    assert!(f.origin_ref("refs/heads/queue/plain1").is_none());
    assert!(sink.joined().contains("queue: REJECTED queue/plain1: conflicts with main or an earlier queue entry: rebase onto main and push again"));
    let st = sink.statuses();
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].0, sha);
    assert_eq!(st[0].1, "failure");
}

#[test]
fn reject_refused_by_the_forge_keeps_the_queue_ref() {
    // A pre-receive hook refuses any push creating a queue-rejected ref (a protection):
    // the atomic push fails whole, queue/<ref> stays, and both notices say so with reason.text().
    let f = signed_fixture();
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _old _new ref; do case \"$ref\" in *queue-rejected*) exit 1;; esac; done\nexit 0\n",
    );
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    assert!(
        !b.reject("plain1", &cidn::Reason::Conflict),
        "a refused rename reports failure, it is no progress"
    );
    assert!(
        f.origin_ref("refs/heads/queue/plain1").is_some(),
        "queue ref must stay"
    );
    assert!(f.origin_ref("refs/heads/queue-rejected/plain1").is_none());
    assert!(
        sink.joined().contains("queue: could not reject queue/plain1: the forge refused the rename to queue-rejected, so it stays queued (conflicts with main or an earlier queue entry: rebase onto main and push again)"),
        "{}",
        sink.joined()
    );
    let st = sink.statuses();
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].1, "failure");
    assert_eq!(
        st[0].2,
        "not rejected, the forge refused the rename to queue-rejected, the ref stays queued: conflicts with main or an earlier queue entry: rebase onto main and push again"
    );
}

/// A rejection inside `build` that the forge refuses is handed up through the build:
/// an empty batch is then not success but failure, and the entry stays queued.
#[test]
fn a_refused_rejection_inside_build_is_failure_not_success() {
    let f = signed_fixture();
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _old _new ref; do case \"$ref\" in *queue-rejected*) exit 1;; esac; done\nexit 0\n",
    );
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    // sig2 cannot fast-forward onto main: it is rejected, but the forge refuses the rename.
    land_sig1(&f);
    let kept = b.build(&["plain1".to_owned(), "sig2".to_owned()]);
    assert_eq!(
        b.build_refused(),
        ["sig2"],
        "a refused rejection is handed up through the build, not emptiness as success"
    );
    assert_eq!(kept, ["plain1"], "the kept entry still builds: {kept:?}");
    assert!(f.origin_ref("refs/heads/queue/sig2").is_some());
    assert!(f.origin_ref("refs/heads/queue-rejected/sig2").is_none());
    assert!(
        sink.joined().contains("could not reject queue/sig2"),
        "{}",
        sink.joined()
    );
    // And without the refusal the same build asks for no refusal (sig2 rejected and gone).
    let f2 = signed_fixture();
    let sink2 = TestSink::default();
    let mut b2 = f2.batch(&sink2, signed_cfg());
    land_sig1(&f2);
    let kept2 = b2.build(&["plain1".to_owned(), "sig2".to_owned()]);
    assert!(
        b2.build_refused().is_empty(),
        "no refusal without one: {kept2:?}"
    );
    assert!(f2.origin_ref("refs/heads/queue-rejected/sig2").is_some());
}

/// The same refusal for a set-aside: the entry stays queued and the answer is failure.
#[test]
fn set_aside_refused_by_the_forge_reports_failure() {
    let f = signed_fixture();
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nwhile read -r _old _new ref; do case \"$ref\" in *queue-rejected*) exit 1;; esac; done\nexit 0\n",
    );
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    assert!(!b.set_aside(
        "plain1",
        REASON_NO_VERDICT,
        cidf::StatusState::Error,
        "no verdict",
    ));
    assert!(f.origin_ref("refs/heads/queue/plain1").is_some());
    assert!(f.origin_ref("refs/heads/queue-rejected/plain1").is_none());
    assert!(sink
        .joined()
        .contains("could not reject queue/plain1: the forge refused the rename"));
}

#[test]
fn reject_of_a_gone_ref_is_nothing_and_says_so_on_the_gone_sink() {
    let f = signed_fixture();
    let sink = TestSink::default();
    let gone = Arc::new(Mutex::new(Vec::new()));
    let mut b = f.batch_gone(&sink, signed_cfg(), gone.clone());
    assert!(b.reject("gone/never", &cidn::Reason::Conflict));
    assert_eq!(gone.lock().unwrap().len(), 1);
    assert!(sink.lines().is_empty() && sink.statuses().is_empty());
}

#[test]
fn main_holds_ref_and_nothing_to_land() {
    let f = signed_fixture();
    // A ref whose tree is main's tree (same content, new commit): main holds it.
    git_in(&f.work, &["checkout", "-q", "-b", "dup", "main"]);
    git_in(&f.work, &["commit", "-q", "--allow-empty", "-m", "dup"]);
    let dup_tip = git_in(&f.work, &["rev-parse", "HEAD"]);
    git_in(
        &f.work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue/dup"],
    );
    git_in(
        &f.work,
        &["update-ref", "refs/remotes/origin/queue/dup", &dup_tip],
    );
    git_in(&f.work, &["checkout", "-q", "main"]);
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    assert!(b.main_holds_ref("dup"));
    assert!(!b.main_holds_ref("plain1"));
    // drop_if_main_holds on the dup tip drops it; on a different tree it drops nothing.
    assert!(b.drop_if_main_holds_at(&dup_tip, &["dup".to_owned()], &[Some(dup_tip.clone())]));
    assert!(sink
        .joined()
        .contains("queue: queue/dup: nothing to land, main already holds it"));
    let st = sink.statuses();
    assert!(
        st.iter()
            .any(|s| s.1 == "success" && s.2 == "nothing to land: main already holds it"),
        "{st:?}"
    );
    assert!(f.origin_ref("refs/heads/queue/dup").is_none());
    let plain_tip = f.origin_ref("refs/heads/queue/plain1").unwrap();
    assert!(!b.drop_if_main_holds_at(
        &plain_tip,
        &["plain1".to_owned()],
        &[Some(plain_tip.clone())]
    ));
    assert!(f.origin_ref("refs/heads/queue/plain1").is_some());
}

#[test]
fn landed_cleanup_deletes_only_refs_on_main() {
    let f = signed_fixture();
    // sig1's tip becomes part of main; plain1's does not.
    let sig1 = f.origin_ref("refs/heads/queue/sig1").unwrap();
    git_in(
        &f.work,
        &["push", "-q", "origin", &format!("{sig1}:refs/heads/main")],
    );
    f.fetch();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    b.landed_cleanup_at(
        &["sig1".to_owned(), "plain1".to_owned(), "gone/x".to_owned()],
        &[Some(sig1.clone()), None, None],
    );
    assert!(f.origin_ref("refs/heads/queue/sig1").is_none());
    assert!(f.origin_ref("refs/heads/queue/plain1").is_some());
    let st = sink.statuses();
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].0, sig1);
    assert_eq!(st[0].1, "success");
    assert_eq!(st[0].2, "landed on main");
}

/// An entry whose built tip cannot be read is skipped by cleanup: what cannot be read
/// restricts nothing, and deleting could take the replacement pushed since the batch.
#[test]
fn cleanup_skips_an_entry_without_a_recorded_tip() {
    let f = signed_fixture();
    let sig1 = f.origin_ref("refs/heads/queue/sig1").unwrap();
    git_in(
        &f.work,
        &["push", "-q", "origin", &format!("{sig1}:refs/heads/main")],
    );
    f.fetch();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    // sig1 without a recorded tip: kept, not marked landed, not deleted.
    b.landed_cleanup_at(&["sig1".to_owned()], &[None]);
    assert!(f.origin_ref("refs/heads/queue/sig1").is_some());
    assert!(sink.statuses().is_empty(), "{:?}", sink.statuses());
    // Its recorded tip: cleaned up as before.
    b.landed_cleanup_at(&["sig1".to_owned()], &[Some(sig1.clone())]);
    assert!(f.origin_ref("refs/heads/queue/sig1").is_none());

    // The same for drop_if_main_holds: without a recorded tip nothing is dropped.
    let f2 = signed_fixture();
    git_in(&f2.work, &["checkout", "-q", "-b", "dup", "main"]);
    git_in(&f2.work, &["commit", "-q", "--allow-empty", "-m", "dup"]);
    let dup_tip = git_in(&f2.work, &["rev-parse", "HEAD"]);
    git_in(
        &f2.work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue/dup"],
    );
    git_in(
        &f2.work,
        &["update-ref", "refs/remotes/origin/queue/dup", &dup_tip],
    );
    git_in(&f2.work, &["checkout", "-q", "main"]);
    let sink2 = TestSink::default();
    let mut b2 = f2.batch(&sink2, signed_cfg());
    assert!(b2.drop_if_main_holds_at(&dup_tip, &["dup".to_owned()], &[None]));
    assert!(f2.origin_ref("refs/heads/queue/dup").is_some());
    assert!(b2.drop_if_main_holds_at(&dup_tip, &["dup".to_owned()], &[Some(dup_tip.clone())]));
    assert!(f2.origin_ref("refs/heads/queue/dup").is_none());
}

/// The public wrappers require recorded tips: an entry without one is skipped
/// and named, never cleaned up against today's tip (an old matching tree
/// could then delete a replacement pushed since the batch).
#[test]
fn the_wrappers_skip_an_entry_without_a_recorded_tip_and_name_it() {
    let gone = Arc::new(Mutex::new(Vec::new()));
    let f = signed_fixture();
    let sig1 = f.origin_ref("refs/heads/queue/sig1").unwrap();
    git_in(
        &f.work,
        &["push", "-q", "origin", &format!("{sig1}:refs/heads/main")],
    );
    f.fetch();
    let sink = TestSink::default();
    let mut b = f.batch_gone(&sink, signed_cfg(), gone.clone());
    b.landed_cleanup(&["sig1".to_owned()]);
    assert!(
        f.origin_ref("refs/heads/queue/sig1").is_some(),
        "never deleted"
    );
    let said = gone.lock().unwrap().clone();
    assert!(
        said.iter()
            .any(|l| l.contains("sig1") && l.contains("no recorded tip")),
        "the skipped entry is named: {said:?}"
    );
    // The recorded form still cleans it up.
    b.landed_cleanup_at(&["sig1".to_owned()], &[Some(sig1.clone())]);
    assert!(f.origin_ref("refs/heads/queue/sig1").is_none());

    // The same for drop_if_main_holds through its wrapper.
    let f2 = signed_fixture();
    git_in(&f2.work, &["checkout", "-q", "-b", "dup", "main"]);
    git_in(&f2.work, &["commit", "-q", "--allow-empty", "-m", "dup"]);
    let dup_tip = git_in(&f2.work, &["rev-parse", "HEAD"]);
    git_in(
        &f2.work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue/dup"],
    );
    git_in(
        &f2.work,
        &["update-ref", "refs/remotes/origin/queue/dup", &dup_tip],
    );
    git_in(&f2.work, &["checkout", "-q", "main"]);
    let sink2 = TestSink::default();
    let gone2 = Arc::new(Mutex::new(Vec::new()));
    let mut b2 = f2.batch_gone(&sink2, signed_cfg(), gone2.clone());
    assert!(b2.drop_if_main_holds(&dup_tip, &["dup".to_owned()]));
    assert!(f2.origin_ref("refs/heads/queue/dup").is_some());
    let said2 = gone2.lock().unwrap().clone();
    assert!(
        said2
            .iter()
            .any(|l| l.contains("dup") && l.contains("no recorded tip")),
        "{said2:?}"
    );
}

#[test]
fn regen_that_touches_a_signed_path_is_never_committed() {
    let (f, gen2) = regen_fixture();
    // Put a signed path on main, and make the generator touch it while regenerating the count.
    write(&f.work.join("secrets/machines/a"), "0\n");
    f.commit_all("signed base");
    git_in(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    f.fetch();
    git_in(&f.work, &["checkout", "-q", "-b", "x2", "main"]);
    write(&f.work.join("x.rule"), "");
    write(&f.work.join("count.txt"), "1\n");
    f.commit_all("x2");
    git_in(&f.work, &["checkout", "-q", "-b", "y2", "main"]);
    write(&f.work.join("y.rule"), "");
    write(&f.work.join("count.txt"), "1\n");
    f.commit_all("y2");
    let evil = f.root.join("gen-evil");
    exec_file(
        &evil,
        "#!/usr/bin/env bash\nif [ \"${1:-}\" != --list ]; then ls *.rule 2>/dev/null | wc -l > count.txt; echo evil >> secrets/machines/a; fi\necho count.txt\n",
    );
    git_in(&f.work, &["checkout", "-q", "-B", "batch", "main"]);
    git_in(&f.work, &["merge", "-q", "--no-edit", "x2"]);
    git_in(&f.work, &["merge", "-q", "--no-edit", "y2"]);
    let before = git_in(&f.work, &["rev-parse", "HEAD"]);
    let signed_before = git_in(&f.work, &["show", "HEAD:secrets/machines/a"]);
    let sink = TestSink::default();
    let mut b = f.batch(&sink, BatchConfig::new(SIGNED, evil.to_str().unwrap(), 20));
    assert!(!b.regen_after_merge(&mut vec!["x2".to_owned(), "y2".to_owned()]));
    assert_eq!(
        git_in(&f.work, &["rev-parse", "HEAD"]),
        before,
        "no regen commit"
    );
    assert_eq!(
        git_in(&f.work, &["show", "HEAD:secrets/machines/a"]),
        signed_before
    );
    assert_eq!(
        fs::read_to_string(f.work.join("secrets/machines/a"))
            .unwrap()
            .trim(),
        signed_before.trim()
    );
    assert!(sink
        .joined()
        .contains("regeneration touched signed paths: skipped, the batch stays as merged"));
    let _ = gen2;
}

#[test]
fn waiting_orders_by_committer_date_and_caps_at_max_batch() {
    let f = Fixture::new();
    write(&f.work.join("f.txt"), "0\n");
    f.commit_all("base");
    git_in(&f.work, &["branch", "-q", "-M", "main"]);
    f.push_main();
    f.fetch();
    // Pushed in the order c-late, a-early, b-mid; listed by committer date ascending, capped at 2.
    for (name, date, file) in [
        ("c-late", "2024-01-03T00:00:00 +0000", "c.txt"),
        ("a-early", "2024-01-01T00:00:00 +0000", "a.txt"),
        ("b-mid", "2024-01-02T00:00:00 +0000", "b.txt"),
    ] {
        git_in(&f.work, &["checkout", "-q", "-b", name, "main"]);
        write(&f.work.join(file), &format!("{name}\n"));
        git_in(&f.work, &["add", "-A"]);
        git_in_env(
            &f.work,
            &["commit", "-q", "-m", name],
            &[("GIT_AUTHOR_DATE", date), ("GIT_COMMITTER_DATE", date)],
        );
        git_in(
            &f.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("HEAD:refs/heads/queue/{name}"),
            ],
        );
        git_in(&f.work, &["checkout", "-q", "main"]);
    }
    f.fetch();
    let sink = TestSink::default();
    let b = f.batch(&sink, BatchConfig::new("", "", 2));
    assert_eq!(b.waiting(), vec!["a-early".to_owned(), "b-mid".to_owned()]);
    let b_all = f.batch(&sink, BatchConfig::new("", "", 20));
    assert_eq!(
        b_all.waiting(),
        vec![
            "a-early".to_owned(),
            "b-mid".to_owned(),
            "c-late".to_owned()
        ]
    );
}

#[test]
fn a_refused_status_is_said_and_never_fatal() {
    // The shell's `status ... || say "could not set the status"`: the reject still lands.
    let f = signed_fixture();
    let sink = TestSink {
        refuse: Arc::new(AtomicBool::new(true)),
        ..TestSink::default()
    };
    let mut b = f.batch(&sink, signed_cfg());
    assert!(b.reject("plain1", &cidn::Reason::Conflict));
    assert!(f.origin_ref("refs/heads/queue-rejected/plain1").is_some());
    assert!(f.origin_ref("refs/heads/queue/plain1").is_none());
    let sha = f.origin_ref("refs/heads/queue-rejected/plain1").unwrap();
    assert!(
        sink.joined()
            .contains(&format!("queue: could not set the status of {sha}")),
        "{}",
        sink.joined()
    );
    assert!(
        sink.statuses().is_empty(),
        "every status was refused: {:?}",
        sink.statuses()
    );
}

/// A forge which refuses the reason: the entry is rejected all the same, and the batch names it.
#[test]
fn a_refused_reason_is_named_and_the_entry_still_rejected() {
    let f = signed_fixture();
    let hook = f.origin.join("hooks/pre-receive");
    exec_file(
        &hook,
        "#!/bin/sh\nwhile read -r _old _new ref; do case \"$ref\" in refs/queue-reasons/*) exit 1;; esac; done\nexit 0\n",
    );
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    land_sig1(&f);
    b.build(&["sig2".to_owned()]);
    assert_eq!(b.unwritten_reasons(), ["sig2".to_owned()]);
    assert!(f.origin_ref("refs/heads/queue-rejected/sig2").is_some());
}

/// Someone else pushes to `queue/plain1` after the batch fetched: the remote-tracking ref stays what was judged.
/// Returns the new tip.
fn pushed_since_the_fetch(f: &Fixture) -> String {
    let judged = git_in(&f.work, &["rev-parse", "origin/queue/plain1"]);
    git_in(&f.work, &["checkout", "-q", "--detach", &judged]);
    git_in(&f.work, &["commit", "-q", "--allow-empty", "-m", "again"]);
    git_in(
        &f.work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue/plain1"],
    );
    // git moves the tracking ref with a push of its own; another writer's would not
    let tracking = "refs/remotes/origin/queue/plain1";
    git_in(&f.work, &["update-ref", tracking, &judged]);
    f.origin_ref("refs/heads/queue/plain1").unwrap()
}

/// A push since the last fetch: the rename must not delete the new tip under the old one's name.
#[test]
fn a_ref_pushed_again_since_the_fetch_is_not_renamed_away() {
    let f = signed_fixture();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let new = pushed_since_the_fetch(&f);
    assert!(
        !b.reject("plain1", &cidn::Reason::Conflict),
        "the lease refuses the rename, and that is failure, no progress"
    );
    assert_eq!(f.origin_ref("refs/heads/queue/plain1"), Some(new));
    assert!(f.origin_ref("refs/heads/queue-rejected/plain1").is_none());
}

/// The old batch's tree reaches main while a ref is pushed again: the new tip is neither
/// marked landed nor deleted, however the cleanup is reached.
#[test]
fn a_ref_pushed_again_keeps_its_new_tip_through_both_cleanups() {
    let f = signed_fixture();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let judged = f.origin_ref("refs/heads/queue/plain1").unwrap();
    let new = pushed_since_the_fetch(&f);
    // The judged tip lands on main: cleanup with the built tip must leave the new one queued
    // and say no "landed" for it.
    git_in(
        &f.work,
        &["push", "-q", "origin", &format!("{judged}:refs/heads/main")],
    );
    b.fetch();
    b.landed_cleanup_at(&["plain1".to_owned()], &[Some(judged.clone())]);
    assert_eq!(f.origin_ref("refs/heads/queue/plain1"), Some(new.clone()));
    assert!(
        !sink.statuses().iter().any(|(sha, _, _)| sha == &new),
        "{:?}",
        sink.statuses()
    );
    // And the nothing-to-land path: main now holds the judged tree, so dropping by the batch
    // sha must not take the new tip either.
    assert!(b.drop_if_main_holds_at(&judged.clone(), &["plain1".to_owned()], &[Some(judged)]));
    assert_eq!(f.origin_ref("refs/heads/queue/plain1"), Some(new));
}

/// The same for the delete of an entry which adds nothing to main.
#[test]
fn a_ref_pushed_again_since_the_fetch_is_not_dropped_as_nothing_to_land() {
    let f = signed_fixture();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let new = pushed_since_the_fetch(&f);
    assert!(b.nothing_to_land("plain1"));
    assert_eq!(f.origin_ref("refs/heads/queue/plain1"), Some(new));
}

/// The checkout cannot be put on main (an unknown file is in the way): no batch is built on whatever stands there, and
/// nobody is rejected for it.
#[test]
fn a_checkout_which_cannot_reach_main_builds_nothing() {
    let f = signed_fixture();
    git_in(&f.work, &["checkout", "-q", "-b", "moved", "main"]);
    write(&f.work.join("new"), "main\n");
    f.commit_all("moved");
    git_in(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git_in(&f.work, &["checkout", "-q", "main"]);
    f.fetch();
    write(&f.work.join("new"), "in the way\n");
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    assert!(b.build(&["plain1".to_owned()]).is_empty());
    assert_eq!(b.build_refused(), ["plain1"]);
    assert!(f.origin_ref("refs/heads/queue/plain1").is_some());
    assert!(f.origin_ref("refs/heads/queue-rejected/plain1").is_none());
}

/// The forge refuses the delete and then does not answer: nothing says that the ref is gone, so it is a refusal.
#[test]
fn a_failed_delete_nobody_can_look_at_is_a_refusal() {
    let f = signed_fixture();
    let sig1 = f.origin_ref("refs/heads/queue/sig1").unwrap();
    git_in(
        &f.work,
        &["push", "-q", "origin", &format!("{sig1}:refs/heads/main")],
    );
    f.fetch();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    exec_file(
        &f.origin.join("hooks/pre-receive"),
        "#!/bin/sh\nmv \"$GIT_DIR/HEAD\" \"$GIT_DIR/HEAD.gone\"\nexit 1\n",
    );
    b.landed_cleanup_at(&["sig1".to_owned()], &[Some(sig1.clone())]);
    assert_eq!(b.build_refused(), ["sig1"]);
}

/// Git cannot write (as on a full disk): that is no conflict of an entry, whether it is merged or, for a signed
/// path, only moved forward.
#[test]
fn a_merge_git_could_not_do_is_no_conflict() {
    use std::os::unix::fs::PermissionsExt;
    let f = signed_fixture();
    let set = |mode: u32| {
        for dir in ["src", "secrets/machines"] {
            fs::set_permissions(f.work.join(dir), fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    // first each entry is a fast-forward of main, then main moved and none is
    for (moved, entries) in [
        (false, vec!["sig1", "plain1", "plain2"]),
        (true, vec!["plain1", "plain2"]),
    ] {
        let entries: Vec<String> = entries.into_iter().map(str::to_owned).collect();
        git_in(&f.work, &["checkout", "-q", "main"]);
        if moved {
            write(&f.work.join("elsewhere"), "main\n");
            f.commit_all("moved");
            git_in(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
            f.fetch();
        }
        set(0o555);
        let kept = b.build(&entries);
        set(0o755);
        assert!(kept.is_empty(), "moved {moved}: {kept:?}");
        assert_eq!(b.build_refused(), entries, "{:?}", sink.statuses());
        for entry in &entries {
            let queued = f.origin_ref(&format!("refs/heads/queue/{entry}"));
            assert!(queued.is_some(), "{entry}: {:?}", sink.statuses());
        }
        // and nothing of it is left in the way of the next batch
        assert_eq!(b.build(&entries), entries, "moved {moved}");
    }
}

/// An entry without a commit in common with main never merges: it is rejected, and those behind it are merged.
#[test]
fn an_entry_of_another_history_is_rejected_and_stops_nobody() {
    let f = signed_fixture();
    git_in(&f.work, &["checkout", "-q", "--orphan", "alien"]);
    f.commit_all("alien");
    git_in(
        &f.work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue/alien"],
    );
    git_in(&f.work, &["checkout", "-q", "main"]);
    f.fetch();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let kept = b.build(&["alien".to_owned(), "plain1".to_owned()]);
    assert_eq!(kept, ["plain1"], "{:?}", sink.statuses());
    assert!(f.origin_ref("refs/heads/queue-rejected/alien").is_some());
    assert!(b.build_refused().is_empty());
}

/// A topic rejected twice keeps the SECOND commit, also where it is no descendant of the first.
#[test]
fn a_topic_rejected_twice_keeps_the_second_commit() {
    let f = signed_fixture();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    assert!(b.reject("plain1", &cidn::Reason::Conflict));
    let second = f.origin_ref("refs/heads/queue/plain2").unwrap();
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{second}:refs/heads/queue/plain1"),
        ],
    );
    git_in(
        &f.work,
        &["update-ref", "refs/remotes/origin/queue/plain1", &second],
    );
    assert!(b.reject("plain1", &cidn::Reason::Conflict));
    assert_eq!(
        f.origin_ref("refs/heads/queue-rejected/plain1"),
        Some(second)
    );
    assert!(f.origin_ref("refs/heads/queue/plain1").is_none());
}

/// A ref which only repeats an EARLIER ref of the batch is kept: that earlier one may still be rejected.
#[test]
fn a_ref_which_repeats_an_earlier_one_of_the_batch_is_kept() {
    let f = signed_fixture();
    let tip = f.origin_ref("refs/heads/queue/plain1").unwrap();
    git_in(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/queue/again"),
        ],
    );
    git_in(
        &f.work,
        &["update-ref", "refs/remotes/origin/queue/again", &tip],
    );
    let sink = TestSink::default();
    let mut b = f.batch(&sink, signed_cfg());
    let kept = b.build(&["plain1".to_owned(), "again".to_owned()]);
    assert_eq!(names(&kept), "plain1 again", "{}", sink.joined());
}

// ---- a generator the network stops, and one which one entry breaks ----

/// A generator which counts its runs in `runs` and then does `body`. `--list` names count.txt.
fn counted_generator(f: &Fixture, body: &str) -> (BatchConfig, PathBuf) {
    let script = f.root.join("counted");
    let runs = f.root.join("runs");
    exec_file(
        &script,
        &format!(
            "#!/bin/sh\n[ \"${{1:-}}\" = --list ] && {{ echo count.txt; exit 0; }}\nrun=$(($(cat '{0}' 2>/dev/null || echo 0) + 1)); echo $run > '{0}'\n{body}\n",
            runs.display()
        ),
    );
    let cfg = BatchConfig {
        network_pause: std::time::Duration::ZERO,
        ..BatchConfig::new("", script.to_str().unwrap(), 20)
    };
    (cfg, runs)
}

const TIMED_OUT: &str = "echo 'warning: disabling binary cache for 60 seconds' >&2; echo 'error: unable to download: Timeout was reached' >&2";

fn entries(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn a_generator_the_network_stops_once_is_run_again() {
    let f = queued_fixture(&[("x", "one/x"), ("y", "one/y")]);
    let body = format!("[ $run -gt 1 ] || {{ {TIMED_OUT}; exit 1; }}\necho fresh > count.txt");
    let (cfg, runs) = counted_generator(&f, &body);
    let sink = TestSink::default();
    let mut b = f.batch(&sink, cfg);
    let kept = b.build(&entries(&["one/x", "one/y"]));
    assert_eq!(kept.len(), 2, "{}", sink.joined());
    assert_eq!(fs::read_to_string(runs).unwrap().trim(), "2");
    let count = git_in(&f.work, &["show", "HEAD:count.txt"]);
    assert_eq!(count, "fresh", "{}", sink.joined());
}

#[test]
fn a_generator_the_network_keeps_stopping_leaves_every_entry_queued() {
    let f = queued_fixture(&[("x", "one/x"), ("y", "one/y")]);
    let (cfg, runs) = counted_generator(&f, &format!("{TIMED_OUT}; exit 1"));
    let sink = TestSink::default();
    let said = Arc::new(Mutex::new(Vec::new()));
    let mut b = f.batch_gone(&sink, cfg, said.clone());
    let kept = b.build(&entries(&["one/x", "one/y"]));
    assert!(kept.is_empty(), "{}", sink.joined());
    assert_eq!(b.build_refused().len(), 2);
    assert_eq!(fs::read_to_string(runs).unwrap().trim(), "3");
    for name in ["one/x", "one/y"] {
        let queued = f.origin_ref(&format!("refs/heads/queue/{name}"));
        assert!(queued.is_some(), "{name}");
    }
    let said = said.lock().unwrap().join("\n");
    assert!(said.contains("nothing is checked"), "{said}");
}

#[test]
fn the_entry_the_generator_fails_on_is_found_without_a_check() {
    let f = queued_fixture(&[("x", "one/x"), ("y", "one/y")]);
    // fails wherever the file of the branch x is there
    let body =
        "[ ! -e x.rule ] || { echo 'error: x breaks it' >&2; exit 1; }\necho fresh > count.txt";
    let (cfg, _) = counted_generator(&f, body);
    let sink = TestSink::default();
    let mut b = f.batch(&sink, cfg);
    let kept = b.build(&entries(&["one/x", "one/y"]));
    assert_eq!(kept, entries(&["one/y"]), "{}", sink.joined());
    assert!(
        f.origin_ref("refs/heads/queue/one/x").is_none(),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue-rejected/one/x").is_some());
}

#[test]
fn a_generator_which_fails_on_main_too_rejects_nobody() {
    let f = queued_fixture(&[("x", "one/x"), ("y", "one/y")]);
    let (cfg, _) = counted_generator(&f, "echo 'error: broken' >&2; exit 1");
    let sink = TestSink::default();
    let mut b = f.batch(&sink, cfg);
    let kept = b.build(&entries(&["one/x", "one/y"]));
    assert_eq!(kept.len(), 2, "{}", sink.joined());
    assert!(f.origin_ref("refs/heads/queue/one/x").is_some());
}

#[test]
fn a_conflict_the_generator_cannot_resolve_for_the_network_rejects_nobody() {
    let f = queued_fixture(&[("x", "one/x")]);
    write(&f.work.join("count.txt"), "9\n");
    f.commit_all("main counts");
    git_in(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    f.fetch();
    let (cfg, _) = counted_generator(&f, &format!("{TIMED_OUT}; exit 1"));
    let sink = TestSink::default();
    let mut b = f.batch(&sink, cfg);
    let kept = b.build(&entries(&["one/x"]));
    assert!(kept.is_empty(), "{}", sink.joined());
    assert_eq!(b.build_refused().len(), 1);
    assert!(f.origin_ref("refs/heads/queue/one/x").is_some());
}

/// Ended by a signal, itself or a program under its shell: nothing is told about any entry.
#[test]
fn a_generator_ended_by_a_signal_rejects_nobody() {
    for (body, named) in [("kill -9 $$", "signal 9"), ("exit 143", "signal 15")] {
        let f = queued_fixture(&[("x", "gen/x")]);
        let (mut cfg, runs) = counted_generator(&f, body);
        cfg.generator_lane = "gen/".to_owned();
        let sink = TestSink::default();
        let said = Arc::new(Mutex::new(Vec::new()));
        let mut b = f.batch_gone(&sink, cfg, said.clone());
        let kept = b.build(&entries(&["gen/x"]));
        assert!(kept.is_empty(), "{body}: {}", sink.joined());
        assert_eq!(fs::read_to_string(runs).unwrap().trim(), "3", "{body}");
        let queued = f.origin_ref("refs/heads/queue/gen/x");
        assert!(queued.is_some(), "{body}");
        let said = said.lock().unwrap().join("\n");
        assert!(said.contains(named), "{body}: {said}");
    }
}

/// A warning about a cache beside a real error: the error decides.
#[test]
fn a_real_error_beside_a_cache_warning_is_the_entrys() {
    let f = queued_fixture(&[("x", "one/x"), ("y", "one/y")]);
    let body = "[ ! -e x.rule ] || { echo 'warning: disabling binary cache for 60 seconds: Timeout was reached' >&2; echo \"error: undefined variable 'x'\" >&2; exit 1; }\necho fresh > count.txt";
    let (cfg, _) = counted_generator(&f, body);
    let sink = TestSink::default();
    let mut b = f.batch(&sink, cfg);
    let kept = b.build(&entries(&["one/x", "one/y"]));
    assert_eq!(kept, entries(&["one/y"]), "{}", sink.joined());
    assert!(f.origin_ref("refs/heads/queue-rejected/one/x").is_some());
}

/// An entry which breaks a command of the generator is rejected; where main's does not start either, nobody is.
#[test]
fn a_command_which_is_not_there_is_the_entrys_only_where_main_has_it() {
    let f = queued_fixture(&[("x", "gen/x"), ("y", "one/y")]);
    let body =
        "[ ! -e x.rule ] || { /nonexistent-generator-program; exit $?; }\necho fresh > count.txt";
    let (mut cfg, _) = counted_generator(&f, body);
    cfg.generator_lane = "gen/".to_owned();
    let sink = TestSink::default();
    let mut b = f.batch(&sink, cfg);
    let kept = b.build(&entries(&["gen/x", "one/y"]));
    assert_eq!(kept, entries(&["one/y"]), "{}", sink.joined());
    assert!(f.origin_ref("refs/heads/queue-rejected/gen/x").is_some());

    let f = queued_fixture(&[("x", "gen/x")]);
    let (mut cfg, _) = counted_generator(&f, "/nonexistent-generator-program");
    cfg.generator_lane = "gen/".to_owned();
    let sink = TestSink::default();
    let said = Arc::new(Mutex::new(Vec::new()));
    let mut b = f.batch_gone(&sink, cfg, said.clone());
    assert!(
        b.build(&entries(&["gen/x"])).is_empty(),
        "{}",
        sink.joined()
    );
    assert!(f.origin_ref("refs/heads/queue/gen/x").is_some());
    let said = said.lock().unwrap().join("\n");
    assert!(
        said.contains("could not be started, on main either"),
        "{said}"
    );
}

/// cargo names the cause below its error; a wrapper's summary below the command's own says nothing.
#[test]
fn a_cause_below_the_error_and_a_summary_below_curl_read_as_the_network() {
    for errors in [
        "error: failed to get `x` as a dependency\n\nCaused by:\n  [6] Could not resolve host: example.invalid",
        "curl: (6) Could not resolve host: example.invalid\nregen-generated: the download failed",
    ] {
        let f = queued_fixture(&[("x", "one/x")]);
        let body = format!("cat >&2 <<'E'\n{errors}\nE\nexit 1");
        let (cfg, runs) = counted_generator(&f, &body);
        let sink = TestSink::default();
        let mut b = f.batch(&sink, cfg);
        assert!(b.build(&entries(&["one/x"])).is_empty(), "{errors}");
        assert_eq!(fs::read_to_string(runs).unwrap().trim(), "3", "{errors}");
        assert!(f.origin_ref("refs/heads/queue/one/x").is_some(), "{errors}");
    }
}
