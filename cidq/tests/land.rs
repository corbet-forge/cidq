//! `cidq land` and `cidq land-remote` against a real local bare git remote, the scripted fake forge and a fake service
//! manager. Every test names an outcome: the exit code, the lines said, and which refs exist in the origin afterwards.
#[path = "../src/bin/fakeforge.rs"]
#[allow(dead_code)]
mod fakeforge;

mod common;

use cidq::gitproc::Git;
use cidq::landcheck::{check, Refused, Rules};
use common::exec_file;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REPO: &str = "Example-Org/Example-Repo";
const TOKEN: &str = "tok";

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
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
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

/// A bare origin with main (c1, c2, c3) and the batch refs a queue run leaves.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    origin: PathBuf,
    /// An ancestor of main, the tip of `queue-batch/10511699-1`.
    c2: String,
    /// The tip of main.
    c3: String,
    /// A batch on top of main, the tip of `queue-batch/10511700-6` and `-7`.
    b1: String,
    /// A second batch on top of main: `queue-batch/10511701-1`.
    b2: String,
    /// A batch on top of c2, so main has moved on since: `queue-batch/10511702-1`.
    stale: String,
    /// A commit on top of main that is on no branch the queue reads.
    moved: String,
    tree_b2: String,
    /// A commit with b2's tree under `refs/verdicts/<tree of b2>`.
    v2: String,
    /// A commit with the tree of `stale` under `refs/verdicts/<tree of b1>`.
    vwrong: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let origin = root.join("origin.git");
        let work = root.join("work");
        std::fs::create_dir(root.join("tmp")).unwrap();
        git_in(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git_in(&root, &["init", "-q", "-b", "main", "work"]);
        let commit = |name: &str| {
            std::fs::write(work.join(name), name).unwrap();
            git_in(&work, &["add", "-A"]);
            git_in(&work, &["commit", "-q", "-m", name]);
            git_in(&work, &["rev-parse", "HEAD"])
        };
        commit("c1");
        let c2 = commit("c2");
        let c3 = commit("c3");
        let on_top = |base: &str, name: &str| {
            git_in(&work, &["checkout", "-q", "-B", name, base]);
            commit(name)
        };
        let b1 = on_top(&c3, "b1");
        let b2 = on_top(&c3, "b2");
        let stale = on_top(&c2, "stale");
        let moved = on_top(&c3, "moved");
        let tree_of = |c: &str| git_in(&work, &["rev-parse", &format!("{c}^{{tree}}")]);
        let (tree_b1, tree_b2, tree_stale) = (tree_of(&b1), tree_of(&b2), tree_of(&stale));
        let v2 = git_in(
            &work,
            &["commit-tree", &tree_b2, "-p", &c3, "-m", "checked"],
        );
        let vwrong = git_in(
            &work,
            &["commit-tree", &tree_stale, "-p", &c3, "-m", "other"],
        );
        let url = origin.to_str().unwrap();
        let push = |pairs: Vec<String>| {
            let mut args = vec!["push", "-q", url];
            args.extend(pairs.iter().map(String::as_str));
            git_in(&work, &args);
        };
        push(vec![
            format!("{c3}:refs/heads/main"),
            format!("{b1}:refs/heads/queue-batch/10511700-6"),
            format!("{b1}:refs/heads/queue-batch/10511700-7"),
            format!("{b2}:refs/heads/queue-batch/10511701-1"),
            format!("{stale}:refs/heads/queue-batch/10511702-1"),
            format!("{c2}:refs/heads/queue-batch/10511699-1"),
            format!("{moved}:refs/heads/elsewhere"),
            format!("{v2}:refs/verdicts/{tree_b2}"),
            format!("{vwrong}:refs/verdicts/{tree_b1}"),
        ]);
        Self {
            _dir: dir,
            root,
            origin,
            c2,
            c3,
            b1,
            b2,
            stale,
            moved,
            tree_b2,
            v2,
            vwrong,
        }
    }

    fn url(&self) -> String {
        format!("file://{}", self.origin.display())
    }

    fn main_tip(&self) -> String {
        git_in(&self.origin, &["rev-parse", "refs/heads/main"])
    }

    fn refs(&self) -> String {
        git_in(
            &self.origin,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    }

    fn hook(&self, name: &str, body: &str) {
        let dir = self.origin.join("hooks");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        exec_file(&path, &format!("#!/bin/sh\n{body}\n"));
    }

    fn scratch_leftovers(&self) -> Vec<String> {
        std::fs::read_dir(self.root.join("tmp"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }
}

/// The scripted fake forge, run as its own process.
struct Forge {
    child: Child,
    dir: PathBuf,
    port: u16,
}

impl Forge {
    fn start(parent: &Path, script: &Value) -> Self {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = parent.join(format!("forge{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("child_script"), script.to_string()).unwrap();
        // The test binary is its own fake forge: the test named by these three file names runs the program's `main`.
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["child_script", "child_log", "child_port"])
            .current_dir(&dir)
            .env("FAKEFORGE_MAIN_CHILD", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Owned from here on, so a panic while waiting for the port still kills the child.
        let mut forge = Self {
            child,
            dir,
            port: 0,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        forge.port = loop {
            if let Ok(text) = std::fs::read_to_string(forge.dir.join("child_port")) {
                if let Ok(port) = text.trim().parse() {
                    break port;
                }
            }
            assert!(Instant::now() < deadline, "the fake forge wrote no port");
            std::thread::sleep(Duration::from_millis(10));
        };
        forge
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The requests the forge received, one `METHOD target<TAB>credential` line each
    /// (the log's `<epoch-ms> ` stamp prefix, an additive of the break-glass proof, is stripped).
    fn requests(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("child_log"))
            .unwrap_or_default()
            .lines()
            .map(|l| match l.split_once(' ') {
                Some((h, r)) if !h.is_empty() && h.chars().all(|c| c.is_ascii_digit()) => {
                    r.to_owned()
                }
                _ => l.to_owned(),
            })
            .collect()
    }
}

impl Drop for Forge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_json(id: u64, workflow: &str, status: &str, git_ref: &str, sha: &str) -> Value {
    json!({
        "id": id, "title": "ci", "workflow_id": workflow, "index_in_repo": id,
        "prettyref": git_ref, "is_ref_deleted": false, "commit_sha": sha, "event": "push",
        "trigger_event": "push", "status": status, "created": "2026-12-18T11:11:21Z",
        "updated": "2026-12-18T11:11:31Z", "html_url": "https://forge.example/o/r/actions/runs/1"
    })
}

const BATCH: &str = "queue-batch/10511700-6";

fn script(runs: &[(&str, Vec<Value>)]) -> Value {
    let mut table = serde_json::Map::new();
    for (sha, list) in runs {
        table.insert((*sha).to_owned(), Value::Array(list.clone()));
    }
    json!({"token": TOKEN, "runs": table})
}

struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn cidq(
    fx: &Fixture,
    forge_url: &str,
    subcommand: &str,
    sha: &str,
    extra: &[(&str, &str)],
) -> Outcome {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cidq"));
    command
        .args([subcommand, sha])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("TMPDIR", fx.root.join("tmp"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("LC_ALL", "C")
        .env("QUEUE_FORGE", forge_url)
        .env("QUEUE_REPO", REPO)
        .env("QUEUE_READ_TOKEN", TOKEN)
        .env("QUEUE_KEY_FILE", "/dev/null")
        .env("QUEUE_SSH_URL", fx.url());
    for (name, value) in extra {
        command.env(name, value);
    }
    let out = command.output().unwrap();
    Outcome {
        code: out.status.code(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

/// Run `cidq land` against a fake forge scripted with `runs`; the scratch directory must be gone afterwards.
fn land(fx: &Fixture, forge: &Forge, sha: &str, extra: &[(&str, &str)]) -> Outcome {
    let outcome = cidq(fx, &forge.url(), "land", sha, extra);
    assert_eq!(fx.scratch_leftovers(), Vec::<String>::new());
    outcome
}

fn start(fx: &Fixture, runs: &[(&str, Vec<Value>)]) -> Forge {
    Forge::start(&fx.root, &script(runs))
}

fn ok_run(sha: &str) -> Vec<Value> {
    vec![run_json(1, "ci.yml", "success", BATCH, sha)]
}

#[test]
fn a_green_batch_tip_is_landed_by_fast_forward() {
    let fx = Fixture::new();
    let forge = start(&fx, &[(&fx.b1, ok_run(&fx.b1))]);
    let before = fx.refs();
    let out = land(&fx, &forge, &fx.b1, &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, format!("queue-land: main is now {}\n", fx.b1));
    assert_eq!(out.stderr, "");
    assert_eq!(fx.main_tip(), fx.b1);
    let expected = before.replace(
        &format!("refs/heads/main {}", fx.c3),
        &format!("refs/heads/main {}", fx.b1),
    );
    assert_eq!(fx.refs(), expected, "only main moves");
    let requests = forge.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(
        requests[0].starts_with(&format!(
            "GET /api/v1/repos/{REPO}/actions/runs?head_sha={}",
            fx.b1
        )),
        "{requests:?}"
    );
    assert!(
        requests[0].ends_with(&format!("\tBearer {TOKEN}"))
            || requests[0].ends_with(&format!("\ttoken {TOKEN}"))
    );
}

#[test]
fn a_commit_that_is_the_tip_of_no_batch_is_refused_without_asking_the_forge() {
    let fx = Fixture::new();
    let forge = start(&fx, &[]);
    let before = fx.refs();
    for sha in [&fx.moved, &fx.c3, &"0".repeat(40)] {
        let out = land(&fx, &forge, sha, &[]);
        assert_eq!(out.code, Some(1), "{sha}");
        assert_eq!(out.stdout, "");
        assert_eq!(
            out.stderr,
            format!("queue-land: {sha} is not the tip of a queue-batch ref\n")
        );
    }
    assert_eq!(forge.requests(), Vec::<String>::new());
    assert_eq!(fx.refs(), before);
}

#[test]
fn a_batch_that_is_already_part_of_main_is_done_without_a_landing() {
    let fx = Fixture::new();
    let forge = start(&fx, &[]);
    let before = fx.refs();
    let out = land(&fx, &forge, &fx.c2, &[]);
    assert_eq!(out.code, Some(0));
    assert_eq!(
        out.stdout,
        format!("queue-land: {} is already part of main\n", fx.c2)
    );
    assert_eq!(out.stderr, "");
    assert_eq!(forge.requests(), Vec::<String>::new());
    assert_eq!(fx.refs(), before);
}

#[test]
fn a_batch_without_a_success_for_every_wanted_workflow_is_not_landed() {
    let fx = Fixture::new();
    let before = fx.refs();
    let cases: [(&str, Vec<Value>); 4] = [
        (
            "failed",
            vec![run_json(1, "ci.yml", "failure", BATCH, &fx.b1)],
        ),
        (
            "running",
            vec![run_json(1, "ci.yml", "running", BATCH, &fx.b1)],
        ),
        ("no runs", vec![]),
        (
            "another workflow only",
            vec![run_json(1, "other.yml", "success", BATCH, &fx.b1)],
        ),
    ];
    for (name, runs) in cases {
        let word = match name {
            "failed" | "running" => "not green",
            _ => "missing",
        };
        let forge = start(&fx, &[(&fx.b1, runs)]);
        let out = land(&fx, &forge, &fx.b1, &[]);
        assert_eq!(out.code, Some(1), "{name}");
        assert_eq!(out.stdout, "", "{name}");
        assert_eq!(
            out.stderr,
            format!(
                "queue-land: the ci.yml runs on {} are '{word}', not success\n",
                fx.b1
            ),
            "{name}"
        );
        assert_eq!(fx.refs(), before, "{name}");
    }
}

#[test]
fn every_workflow_the_setting_names_must_be_green() {
    let fx = Fixture::new();
    let only_ci = start(&fx, &[(&fx.b1, ok_run(&fx.b1))]);
    let out = land(
        &fx,
        &only_ci,
        &fx.b1,
        &[("QUEUE_CI_WORKFLOWS", "ci.yml render.yml")],
    );
    assert_eq!(out.code, Some(1));
    assert_eq!(
        out.stderr,
        format!(
            "queue-land: the ci.yml render.yml runs on {} are 'not green', not success\n",
            fx.b1
        )
    );
    assert_eq!(fx.main_tip(), fx.c3);
    drop(only_ci);
    let both = start(
        &fx,
        &[(
            &fx.b1,
            vec![
                run_json(1, "ci.yml", "success", BATCH, &fx.b1),
                run_json(2, "render.yml", "success", BATCH, &fx.b1),
            ],
        )],
    );
    let out = land(
        &fx,
        &both,
        &fx.b1,
        &[("QUEUE_CI_WORKFLOWS", "ci.yml render.yml")],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(fx.main_tip(), fx.b1);
}

#[test]
fn a_forge_that_does_not_answer_a_listing_makes_the_verdict_unreadable() {
    let fx = Fixture::new();
    let forge = Forge::start(
        &fx.root,
        &json!({"token": TOKEN, "runs_status": 500, "runs_body": "boom"}),
    );
    let out = land(&fx, &forge, &fx.b1, &[]);
    assert_eq!(out.code, Some(4));
    assert!(
        out.stderr
            .starts_with(&format!("queue-land: reading the runs of {}: ", fx.b1)),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.ends_with(&format!(
            "queue-land: the ci.yml runs on {} are 'unreadable', not success\n",
            fx.b1
        )),
        "{}",
        out.stderr
    );
    assert_eq!(fx.main_tip(), fx.c3);
}

#[test]
fn a_wrong_read_token_is_an_unreadable_verdict_not_a_landing() {
    let fx = Fixture::new();
    let forge = Forge::start(&fx.root, &script(&[(&fx.b1, ok_run(&fx.b1))]));
    let out = land(&fx, &forge, &fx.b1, &[("QUEUE_READ_TOKEN", "wrong")]);
    assert_eq!(out.code, Some(4));
    assert!(
        out.stderr.contains("'unreadable', not success"),
        "{}",
        out.stderr
    );
    assert_eq!(fx.main_tip(), fx.c3);
}

/// A commit that is the tip of two batches: with the branch named, only its own runs are the verdict; an earlier batch
/// that was red on the same commit no longer holds it back, and the red one itself still lands nothing.
#[test]
fn the_named_batch_is_judged_by_its_own_runs() {
    let fx = Fixture::new();
    let (red, green) = ("queue-batch/10511700-6", "queue-batch/10511700-7");
    let runs = vec![
        run_json(1, "ci.yml", "failure", red, &fx.b1),
        run_json(2, "ci.yml", "success", green, &fx.b1),
    ];
    let forge = start(&fx, &[(fx.b1.as_str(), runs)]);
    for (named, code) in [("", 1), (red, 1), ("queue-batch/1-1", 1), (green, 0)] {
        let out = land(&fx, &forge, &fx.b1, &[("QUEUE_BATCH_REF", named)]);
        assert_eq!(out.code, Some(code), "{named:?}");
    }
}

#[test]
fn only_the_runs_of_the_batch_refs_of_that_commit_count() {
    let fx = Fixture::new();
    let before = fx.refs();
    let not_this_commit = vec![run_json(1, "ci.yml", "success", BATCH, &fx.b2)];
    let other_ref = vec![run_json(
        1,
        "ci.yml",
        "success",
        "queue-batch/10511701-1",
        &fx.b1,
    )];
    let held_ref = vec![run_json(1, "ci.yml", "success", "hold/worker", &fx.b1)];
    for (name, runs) in [
        ("another commit", not_this_commit),
        ("another batch ref", other_ref),
        ("a hold ref", held_ref),
    ] {
        let forge = start(&fx, &[(&fx.b1, runs)]);
        let out = land(&fx, &forge, &fx.b1, &[]);
        assert_eq!(out.code, Some(1), "{name}");
        assert!(out.stderr.contains("'missing'"), "{name}: {}", out.stderr);
        assert_eq!(fx.refs(), before, "{name}");
    }
    for batch in ["queue-batch/10511700-6", "queue-batch/10511700-7"] {
        let forge = start(
            &fx,
            &[(
                &fx.b1,
                vec![run_json(1, "ci.yml", "success", batch, &fx.b1)],
            )],
        );
        let out = land(&fx, &forge, &fx.b1, &[]);
        assert_eq!(out.code, Some(0), "{batch}: {}", out.stderr);
        git_in(&fx.origin, &["update-ref", "refs/heads/main", &fx.c3]);
    }
}

#[test]
fn a_tree_that_was_green_under_another_commit_is_landed() {
    let fx = Fixture::new();
    let forge = start(
        &fx,
        &[
            (&fx.b2, vec![]),
            (
                &fx.v2,
                vec![run_json(1, "ci.yml", "success", "main", &fx.v2)],
            ),
        ],
    );
    let out = land(&fx, &forge, &fx.b2, &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        format!(
            "queue-land: tree {} was green at {}\nqueue-land: main is now {}\n",
            fx.tree_b2, fx.v2, fx.b2
        )
    );
    assert_eq!(fx.main_tip(), fx.b2);
    let asked: Vec<String> = forge.requests();
    // each for its verdict, then again for which was the later one
    assert_eq!(asked.len(), 4, "{asked:?}");
    for (request, sha) in asked.iter().zip([&fx.b2, &fx.v2, &fx.v2, &fx.b2]) {
        assert!(request.contains(&format!("head_sha={sha}")), "{asked:?}");
    }
}

/// The tree was green under `v2`. That counts only where the batch has no run of its own: a run of it which says anything
/// but green is the later word, and an answer the forge does not give is none.
#[test]
fn an_older_green_of_the_tree_counts_only_where_the_batch_has_no_run() {
    let batch = "queue-batch/10511701-1";
    let fx = Fixture::new();
    let run = |status: &str| json!([run_json(2, "ci.yml", status, batch, &fx.b2)]);
    let green = || json!([run_json(1, "ci.yml", "success", "main", &fx.v2)]);
    for (own, code, said) in [
        (run("failure"), 1, "'not green'"),
        (run("running"), 1, "'not green'"),
        (run("waiting"), 1, "'not green'"),
        (run("cancelled"), 1, "'not green'"),
        (run("skipped"), 1, "'not green'"),
        (json!(500), 4, "'unreadable'"),
        (json!([]), 0, ""),
    ] {
        let runs = json!({ fx.b2.as_str(): own, fx.v2.as_str(): green() });
        let forge = Forge::start(&fx.root, &json!({"token": TOKEN, "runs": runs}));
        let out = land(&fx, &forge, &fx.b2, &[]);
        assert_eq!(out.code, Some(code), "{own}: {}{}", out.stdout, out.stderr);
        assert!(out.stderr.contains(said), "{own}: {}", out.stderr);
        assert_eq!(fx.main_tip() == fx.b2, code == 0, "{own}");
        // Refused at its own runs: nobody asks about the older commit.
        assert_eq!(
            forge.requests().len(),
            if code == 0 { 4 } else { 1 },
            "{own}"
        );
    }
}

/// Another batch with the same tree was red after the older commit was green: that is the later word. A red before it is
/// not, nor one which a newer run of that batch took back, and where nobody can say, nothing lands.
#[test]
fn a_red_batch_of_the_tree_counts_before_an_older_green() {
    let red = "queue-batch/10511690-1";
    let v2 = |fx: &Fixture| json!([run_json(5, "ci.yml", "success", "main", &fx.v2)]);
    let run = |id: u64, status: &str| (id, status.to_owned());
    for (runs, code, said) in [
        (Some(vec![run(6, "failure")]), 1, "'not green'"),
        // a job of it was red, and the queue stopped the others
        (Some(vec![run(6, "cancelled")]), 1, "'not green'"),
        (Some(vec![run(6, "running")]), 1, "'not green'"),
        (Some(vec![run(4, "failure")]), 0, ""),
        (Some(vec![run(4, "cancelled")]), 0, ""),
        (Some(vec![run(6, "failure"), run(7, "success")]), 0, ""),
        (Some(vec![]), 0, ""),
        (None, 4, "'unreadable'"),
    ] {
        let fx = Fixture::new();
        let work = fx.root.join("work");
        let other = git_in(&work, &["commit-tree", &fx.tree_b2, "-m", "red"]);
        let spec = format!("{other}:refs/heads/{red}");
        git_in(&work, &["push", "-q", &fx.url(), &spec]);
        let of = |(id, status): &(u64, String)| run_json(*id, "ci.yml", status, red, &other);
        let listed = match &runs {
            Some(runs) => json!(runs.iter().map(of).collect::<Vec<_>>()),
            None => json!(500),
        };
        let all = json!({ fx.b2.as_str(): [], fx.v2.as_str(): v2(&fx), other.as_str(): listed });
        let forge = Forge::start(&fx.root, &json!({"token": TOKEN, "runs": all}));
        let out = land(&fx, &forge, &fx.b2, &[]);
        assert_eq!(out.code, Some(code), "{runs:?}: {}", out.stderr);
        assert!(out.stderr.contains(said), "{runs:?}: {}", out.stderr);
        assert_eq!(fx.main_tip() == fx.b2, code == 0, "{runs:?}");
    }
}

/// The tree landed on the older green, main's own checks of it were red, and it was taken out of main again: when it comes
/// back, no branch of a batch tells of that red, but the commit of main does.
#[test]
fn a_red_on_a_commit_of_main_counts_before_an_older_green_of_its_tree() {
    for (listed, code, said) in [
        (json!([[9, "failure"]]), 1, "'not green'"),
        (json!([[9, "cancelled"]]), 1, "'not green'"),
        (json!([[4, "failure"]]), 0, ""),
        (json!([[9, "failure"], [11, "success"]]), 0, ""),
        (json!([]), 0, ""),
        (Value::Null, 4, "'unreadable'"),
    ] {
        let fx = Fixture::new();
        let work = fx.root.join("work");
        let commit = |tree: &str, on: &str, what: &str| {
            git_in(&work, &["commit-tree", tree, "-p", on, "-m", what])
        };
        let bad = commit(&fx.tree_b2, &fx.c3, "landed");
        let back = commit(&format!("{}^{{tree}}", fx.c3), &bad, "taken out");
        let again = commit(&fx.tree_b2, &back, "again");
        let main = format!("{back}:refs/heads/main");
        let batch = format!("{again}:refs/heads/queue-batch/20-1");
        git_in(&work, &["push", "-q", &fx.url(), &main, &batch]);
        let of = |r: &Value| {
            let (id, status) = (r[0].as_u64().unwrap(), r[1].as_str().unwrap());
            run_json(id, "ci.yml", status, "main", &bad)
        };
        let of_bad = match listed.as_array() {
            Some(runs) => json!(runs.iter().map(of).collect::<Vec<_>>()),
            None => json!(500),
        };
        let green = run_json(5, "ci.yml", "success", "queue-batch/1-1", &fx.v2);
        let all = json!({
            again.as_str(): [], fx.b2.as_str(): [], fx.v2.as_str(): [green], bad.as_str(): of_bad,
        });
        let forge = Forge::start(&fx.root, &json!({"token": TOKEN, "runs": all}));
        let out = land(&fx, &forge, &again, &[]);
        assert_eq!(out.code, Some(code), "{listed}: {}", out.stderr);
        assert!(out.stderr.contains(said), "{listed}: {}", out.stderr);
        assert_eq!(fx.main_tip() == again, code == 0, "{listed}");
    }
}

/// Git fails to list the batches, or the commits of main, after an answer which looks whole: a red one may be missing in it.
#[test]
fn commits_git_cannot_list_land_nothing() {
    for (fails, code) in [
        ("--format=%(tree) %(objectname)", 4),
        ("--format=%T %H", 4),
        ("--format=nobody asks", 0),
    ] {
        let fx = Fixture::new();
        std::fs::create_dir(fx.root.join("bin")).unwrap();
        exec_file(
            &fx.root.join("bin/git"),
            &format!("#!/bin/sh\nPATH=${{PATH#*:}}\ncase \" $* \" in *\" {fails} \"*) git \"$@\"; exit 128 ;; esac\nexec git \"$@\"\n"),
        );
        let green = run_json(5, "ci.yml", "success", "main", &fx.v2);
        let all = json!({ fx.b2.as_str(): [], fx.v2.as_str(): [green] });
        let forge = Forge::start(&fx.root, &json!({"token": TOKEN, "runs": all}));
        let path = std::env::var("PATH").unwrap();
        let path = format!("{}:{path}", fx.root.join("bin").display());
        let out = land(&fx, &forge, &fx.b2, &[("PATH", &path)]);
        assert_eq!(out.code, Some(code), "{fails}: {}", out.stderr);
        assert_eq!(fx.main_tip() == fx.b2, code == 0, "{fails}");
    }
}

/// Of several batches with the tree each one is asked, before and behind the one which is to land.
#[test]
fn every_batch_of_the_tree_is_asked_for_a_later_red() {
    for name in ["queue-batch/1-1", "queue-batch/9-9"] {
        let fx = Fixture::new();
        let work = fx.root.join("work");
        let other = git_in(&work, &["commit-tree", &fx.tree_b2, "-m", "red"]);
        let spec = format!("{other}:refs/heads/{name}");
        git_in(&work, &["push", "-q", &fx.url(), &spec]);
        let red = run_json(6, "ci.yml", "failure", name, &other);
        let green = run_json(5, "ci.yml", "success", "main", &fx.v2);
        let all = json!({ fx.b2.as_str(): [], fx.v2.as_str(): [green], other.as_str(): [red] });
        let forge = Forge::start(&fx.root, &json!({"token": TOKEN, "runs": all}));
        let out = land(&fx, &forge, &fx.b2, &[]);
        assert_eq!(out.code, Some(1), "{name}: {}", out.stderr);
        assert_ne!(fx.main_tip(), fx.b2, "{name}");
    }
}

/// The red batch is on another branch, but on the very commit which is to land.
#[test]
fn a_red_on_another_branch_of_the_same_commit_counts_before_an_older_green() {
    for (id, code) in [(6, 1), (4, 0)] {
        let fx = Fixture::new();
        let spec = format!("{}:refs/heads/queue-batch/9-9", fx.b2);
        git_in(&fx.root.join("work"), &["push", "-q", &fx.url(), &spec]);
        let red = run_json(id, "ci.yml", "failure", "queue-batch/10511701-1", &fx.b2);
        let green = run_json(5, "ci.yml", "success", "main", &fx.v2);
        let all = json!({ fx.b2.as_str(): [red], fx.v2.as_str(): [green] });
        let forge = Forge::start(&fx.root, &json!({"token": TOKEN, "runs": all}));
        let set = [("QUEUE_BATCH_REF", "queue-batch/9-9")];
        let out = land(&fx, &forge, &fx.b2, &set);
        assert_eq!(out.code, Some(code), "{id}: {}", out.stderr);
        assert_eq!(fx.main_tip() == fx.b2, code == 0, "{id}");
    }
}

/// A wanted workflow which did not run is no green, and the batch has runs which count: no older green helps. A run of a
/// workflow nobody asked about is none of them.
#[test]
fn a_batch_with_a_part_of_its_runs_is_not_one_without_any() {
    let batch = "queue-batch/10511701-1";
    for (workflow, status, lands) in [("ci.yml", "success", false), ("other.yml", "failure", true)]
    {
        let fx = Fixture::new();
        let older = ["ci.yml", "render.yml"].map(|w| run_json(1, w, "success", "main", &fx.v2));
        let own = vec![run_json(1, workflow, status, batch, &fx.b2)];
        let forge = start(&fx, &[(&fx.b2, own), (&fx.v2, older.to_vec())]);
        let two = [("QUEUE_CI_WORKFLOWS", "ci.yml render.yml")];
        let out = land(&fx, &forge, &fx.b2, &two);
        assert_eq!(out.code, Some(i32::from(!lands)), "{}", out.stderr);
        assert_eq!(fx.main_tip() == fx.b2, lands, "{workflow}");
    }
}

/// The older commit is held to the same: one green run of its past is not enough, and no answer is no green.
#[test]
fn the_older_commit_of_the_tree_is_judged_as_strictly() {
    let fx = Fixture::new();
    let run = |id: u64, status: &str| run_json(id, "ci.yml", status, "main", &fx.v2);
    for (older, code, said) in [
        (
            json!([run(1, "success"), run(2, "failure")]),
            1,
            "'not green'",
        ),
        (
            json!([run(1, "success"), run(2, "running")]),
            1,
            "'not green'",
        ),
        (json!([]), 1, "'missing'"),
        (json!(500), 4, "'unreadable'"),
    ] {
        let runs = json!({ fx.b2.as_str(): [], fx.v2.as_str(): older });
        let forge = Forge::start(&fx.root, &json!({"token": TOKEN, "runs": runs}));
        let out = land(&fx, &forge, &fx.b2, &[]);
        assert_eq!(
            out.code,
            Some(code),
            "{older}: {}{}",
            out.stdout,
            out.stderr
        );
        assert!(out.stderr.contains(said), "{older}: {}", out.stderr);
        let named = format!("the ci.yml runs on {} are", fx.v2);
        assert!(out.stderr.contains(&named), "{older}: {}", out.stderr);
        assert_eq!(fx.main_tip(), fx.c3, "{older}");
    }
}

#[test]
fn a_verdict_whose_commit_has_another_tree_does_not_count() {
    let fx = Fixture::new();
    let forge = start(
        &fx,
        &[
            (&fx.b1, vec![]),
            (
                &fx.vwrong,
                vec![run_json(1, "ci.yml", "success", "main", &fx.vwrong)],
            ),
        ],
    );
    let out = land(&fx, &forge, &fx.b1, &[]);
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("'missing'"), "{}", out.stderr);
    assert_eq!(fx.main_tip(), fx.c3);
}

/// The verdict ref moves between the listing and the fetch: the commit whose tree matches and the
/// commit whose runs are green must be the one fetched object, or nothing lands.
#[test]
fn a_verdict_ref_that_moves_between_reads_supplies_no_green_tree() {
    let fx = Fixture::new();
    // v2 carries b2's tree and is green. A second commit with the same tree is not green. The
    // verdict ref starts at v2: the listing reads v2, and the fetch must not take the other
    // commit's tree under v2's green runs (or v2's name over the other's runs).
    let work = fx.root.join("work");
    let other = git_in(
        &work,
        &["commit-tree", &fx.tree_b2, "-p", &fx.c3, "-m", "moved"],
    );
    git_in(
        &work,
        &[
            "push",
            "-q",
            fx.origin.to_str().unwrap(),
            &format!("{other}:refs/heads/moved-verdict"),
        ],
    );
    // The verdict ref starts at the green v2 (as the fixture leaves it). Through an `ext::`
    // wrapper the lander's reads are counted: 1 fetches main and the batches, 2 lists the
    // verdict ref, 3 fetches it. On 3 the ref moves to the not-green commit, so the fetch brings
    // that commit while the listing named the green one.
    let counter = fx.origin.join("verdict-moves");
    let wrap = fx.root.join("wrap.sh");
    exec_file(
        &wrap,
        &format!(
            "#!/bin/sh\nc=$(cat {counter} 2>/dev/null || echo 0); c=$((c+1)); echo $c > {counter}\nif [ $c -eq 3 ]; then git --git-dir={origin} update-ref refs/verdicts/{tree} {other} 2>/dev/null || true; fi\nexec git-upload-pack {origin}\n",
            counter = counter.display(),
            origin = fx.origin.display(),
            tree = fx.tree_b2,
            other = other,
        ),
    );
    let url = format!("ext::{}", wrap.display());
    let forge = start(
        &fx,
        &[
            (&fx.b2, vec![]),
            (
                &fx.v2,
                vec![run_json(1, "ci.yml", "success", "main", &fx.v2)],
            ),
            (
                &other,
                vec![run_json(2, "ci.yml", "failure", "main", &other)],
            ),
        ],
    );
    let out = land(
        &fx,
        &forge,
        &fx.b2,
        &[
            ("QUEUE_SSH_URL", &url),
            ("GIT_ALLOW_PROTOCOL", "ext"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "protocol.ext.allow"),
            ("GIT_CONFIG_VALUE_0", "always"),
        ],
    );
    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("'missing'"), "{}", out.stderr);
    assert_eq!(fx.main_tip(), fx.c3);
}

#[test]
fn a_verdict_of_the_same_tree_that_was_not_green_does_not_count() {
    let fx = Fixture::new();
    let forge = start(
        &fx,
        &[
            (&fx.b2, vec![]),
            (
                &fx.v2,
                vec![run_json(1, "ci.yml", "failure", "main", &fx.v2)],
            ),
        ],
    );
    let out = land(&fx, &forge, &fx.b2, &[]);
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("'not green'"), "{}", out.stderr);
    assert!(!out.stdout.contains("was green"), "{}", out.stdout);
    assert_eq!(fx.main_tip(), fx.c3);
}

#[test]
fn a_batch_that_is_not_a_fast_forward_of_main_is_refused_with_code_three() {
    let fx = Fixture::new();
    let forge = start(
        &fx,
        &[(
            &fx.stale,
            vec![run_json(
                1,
                "ci.yml",
                "success",
                "queue-batch/10511702-1",
                &fx.stale,
            )],
        )],
    );
    let out = land(&fx, &forge, &fx.stale, &[]);
    assert_eq!(out.code, Some(3));
    assert_eq!(out.stdout, "");
    assert_eq!(
        out.stderr,
        format!(
            "queue-land: main moved; {} is not a fast-forward of it\n",
            fx.stale
        )
    );
    assert_eq!(fx.main_tip(), fx.c3);
}

#[test]
fn a_green_check_comes_before_the_fast_forward_check() {
    let fx = Fixture::new();
    let forge = start(
        &fx,
        &[(
            &fx.stale,
            vec![run_json(
                1,
                "ci.yml",
                "failure",
                "queue-batch/10511702-1",
                &fx.stale,
            )],
        )],
    );
    let out = land(&fx, &forge, &fx.stale, &[]);
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("'not green'"), "{}", out.stderr);
}

#[test]
fn a_refused_push_with_main_unchanged_is_code_one() {
    let fx = Fixture::new();
    fx.hook("pre-receive", "echo no >&2\nexit 1");
    let forge = start(&fx, &[(&fx.b1, ok_run(&fx.b1))]);
    let out = land(&fx, &forge, &fx.b1, &[]);
    assert_eq!(out.code, Some(1));
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr.ends_with("queue-land: the push was refused\n"),
        "{}",
        out.stderr
    );
    assert_eq!(fx.main_tip(), fx.c3);
}

#[test]
fn a_main_that_moved_while_the_push_failed_is_code_three() {
    let fx = Fixture::new();
    fx.hook(
        "pre-receive",
        &format!(
            "env -u GIT_QUARANTINE_PATH git update-ref refs/heads/main {}\nexit 1",
            fx.moved
        ),
    );
    let forge = start(&fx, &[(&fx.b1, ok_run(&fx.b1))]);
    let out = land(&fx, &forge, &fx.b1, &[]);
    assert_eq!(out.code, Some(3));
    assert!(
        out.stderr
            .ends_with("queue-land: main moved during the push\n"),
        "{}",
        out.stderr
    );
    assert_eq!(fx.main_tip(), fx.moved);
}

/// A tag named `main` on a commit outside the batch's ancestry must not be taken for the branch:
/// with tags followed the short name resolves to the tag and the fast-forward check goes astray.
#[test]
fn a_tag_named_main_does_not_shadow_the_branch() {
    let fx = Fixture::new();
    // Tag `main` on the stale commit, whose ancestry the green batch does not have.
    git_in(&fx.origin, &["update-ref", "refs/tags/main", &fx.stale]);
    let forge = start(&fx, &[(&fx.b1, ok_run(&fx.b1))]);
    let out = land(&fx, &forge, &fx.b1, &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(fx.main_tip(), fx.b1);
}

#[test]
fn a_fetch_that_fails_ends_the_run_with_gits_own_code() {
    let fx = Fixture::new();
    let forge = start(&fx, &[]);
    let gone = format!("file://{}/gone.git", fx.root.display());
    let out = land(&fx, &forge, &fx.b1, &[("QUEUE_SSH_URL", &gone)]);
    assert_eq!(out.code, Some(128));
    assert_eq!(out.stdout, "");
    assert!(out.stderr.contains("gone.git"), "{}", out.stderr);
    assert_eq!(forge.requests(), Vec::<String>::new());
}

#[test]
fn a_repository_name_that_is_not_owner_slash_name_is_refused_before_the_forge_is_asked() {
    let fx = Fixture::new();
    let forge = start(&fx, &[(&fx.b1, ok_run(&fx.b1))]);
    let out = land(&fx, &forge, &fx.b1, &[("QUEUE_REPO", "no-slash")]);
    assert_eq!(out.code, Some(1));
    assert_eq!(out.stdout, "");
    assert!(out.stderr.starts_with("queue-land: "), "{}", out.stderr);
    assert!(out.stderr.contains("no-slash"), "{}", out.stderr);
    assert_eq!(forge.requests(), Vec::<String>::new());
    assert_eq!(fx.main_tip(), fx.c3);
}

#[test]
fn a_readable_local_copy_is_offered_as_alternate_objects_and_an_unreadable_one_is_not() {
    let fx = Fixture::new();
    let copies = fx.root.join("copies");
    let objects = copies.join("example-org/example-repo.git/objects");
    std::fs::create_dir_all(&objects).unwrap();
    let forge = start(&fx, &[(&fx.b1, ok_run(&fx.b1))]);
    let copy = copies.to_str().unwrap();
    let out = land(&fx, &forge, &fx.b1, &[("QUEUE_GIT_COPY", copy)]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        format!(
            "queue-land: the local copy's objects are this fetch's alternate\nqueue-land: main is now {}\n",
            fx.b1
        )
    );

    git_in(&fx.origin, &["update-ref", "refs/heads/main", &fx.c3]);
    std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&objects).is_err() {
        let out = land(&fx, &forge, &fx.b1, &[("QUEUE_GIT_COPY", copy)]);
        assert_eq!(out.code, Some(0), "{}", out.stderr);
        assert_eq!(out.stdout, format!("queue-land: main is now {}\n", fx.b1));
    }
    std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o755)).unwrap();

    git_in(&fx.origin, &["update-ref", "refs/heads/main", &fx.c3]);
    let missing = fx.root.join("no-copies");
    let out = land(
        &fx,
        &forge,
        &fx.b1,
        &[("QUEUE_GIT_COPY", missing.to_str().unwrap())],
    );
    assert_eq!(out.stdout, format!("queue-land: main is now {}\n", fx.b1));
}

#[test]
fn a_terminated_land_removes_its_scratch_directory_and_exits_with_128_plus_the_signal() {
    let fx = Fixture::new();
    let bin = fx.root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let ssh = bin.join("ssh");
    exec_file(
        &ssh,
        &format!(
            "#!/bin/sh\necho $$ > {0}/ssh.pid\nexec sleep 60\n",
            fx.root.display()
        ),
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let mut child = Command::new(env!("CARGO_BIN_EXE_cidq"))
        .args(["land", &fx.b1])
        .env_clear()
        .env("PATH", path)
        .env("TMPDIR", fx.root.join("tmp"))
        .env("QUEUE_FORGE", "http://127.0.0.1:9")
        .env("QUEUE_REPO", REPO)
        .env("QUEUE_READ_TOKEN", TOKEN)
        .env("QUEUE_KEY_FILE", "/dev/null")
        .env("QUEUE_SSH_URL", "ssh://git@forge.example/x.git")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let sleeper = loop {
        if let Ok(text) = std::fs::read_to_string(fx.root.join("ssh.pid")) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                break pid;
            }
        }
        assert!(Instant::now() < deadline, "the fetch never started");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        fx.scratch_leftovers().len(),
        1,
        "the scratch directory exists while the fetch runs"
    );
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let ended = child.wait().unwrap();
    let _ = Command::new("kill").arg(sleeper.to_string()).status();
    assert_eq!(ended.code(), Some(143));
    assert_eq!(fx.scratch_leftovers(), Vec::<String>::new());
}

/// A forge that answers every request with `respond(request line)` and keeps the requests (request line and headers).
/// A request the raw forge saw: its request line and its headers (names in lower case).
type Seen = (String, Vec<(String, String)>);

struct RawForge {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl RawForge {
    fn start(respond: impl Fn(&str) -> String + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut start = String::new();
                if reader.read_line(&mut start).is_err() {
                    continue;
                }
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((n, v)) = line.split_once(':') {
                        headers.push((n.to_ascii_lowercase(), v.trim().to_owned()));
                    }
                }
                let start = start.trim().to_owned();
                let answer = respond(&start);
                log.lock().unwrap().push((start, headers));
                let mut stream: TcpStream = stream;
                let _ = stream.write_all(answer.as_bytes());
                let _ = stream.flush();
            }
        });
        Self { port, seen }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn http(status: &str, extra: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn the_queue_names_itself_to_the_forge_in_the_user_agent() {
    let fx = Fixture::new();
    let forge = RawForge::start(|_| http("200 OK", "", r#"{"total_count":0,"workflow_runs":[]}"#));
    let out = cidq(&fx, &forge.url(), "land", &fx.b1, &[]);
    assert_eq!(out.code, Some(1));
    let seen = forge.requests();
    assert_eq!(seen.len(), 1, "{seen:?}");
    let agent = seen[0]
        .1
        .iter()
        .find(|(n, _)| n == "user-agent")
        .map(|(_, v)| v.as_str());
    assert_eq!(agent, Some(concat!("cidq/", env!("CARGO_PKG_VERSION"))));
    let auth = seen[0]
        .1
        .iter()
        .find(|(n, _)| n == "authorization")
        .map(|(_, v)| v.as_str());
    assert!(auth.is_some_and(|a| a.ends_with(TOKEN)), "{auth:?}");
}

#[test]
fn a_redirect_from_the_forge_is_not_followed_and_the_verdict_is_unreadable() {
    let fx = Fixture::new();
    let elsewhere =
        RawForge::start(|_| http("200 OK", "", r#"{"total_count":0,"workflow_runs":[]}"#));
    let target = format!("{}/elsewhere", elsewhere.url());
    let forge =
        RawForge::start(move |_| http("302 Found", &format!("Location: {target}\r\n"), "{}"));
    let out = cidq(&fx, &forge.url(), "land", &fx.b1, &[]);
    assert_eq!(out.code, Some(4));
    assert!(
        out.stderr.contains("'unreadable', not success"),
        "{}",
        out.stderr
    );
    assert_eq!(forge.requests().len(), 1);
    assert_eq!(elsewhere.requests().len(), 0, "the redirect was followed");
    assert_eq!(fx.main_tip(), fx.c3);
}

/// A fake service manager: it records `start <unit>` and then does `body`, then ends with `rc`.
fn systemctl(fx: &Fixture, body: &str, rc: i32) -> PathBuf {
    let path = fx.root.join("systemctl");
    exec_file(
        &path,
        &format!(
            "#!/bin/sh\necho \"$@\" >> {}/systemctl.calls\n{body}\nexit {rc}\n",
            fx.root.display()
        ),
    );
    path
}

fn unit_calls(fx: &Fixture) -> Vec<String> {
    std::fs::read_to_string(fx.root.join("systemctl.calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn land_remote(fx: &Fixture, sha: &str, systemctl: &Path, extra: &[(&str, &str)]) -> Outcome {
    let checkout = fx.root.join("checkout");
    if !checkout.exists() {
        git_in(
            &fx.root,
            &["clone", "-q", fx.origin.to_str().unwrap(), "checkout"],
        );
    }
    let log_dir = fx.root.join("log");
    std::fs::create_dir_all(&log_dir).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_cidq"));
    command
        .args(["land-remote", sha])
        .current_dir(&checkout)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("LC_ALL", "C")
        .env("QUEUE_SYSTEMCTL", systemctl)
        .env("QUEUE_LAND_UNIT", "queue-land@{sha}.service")
        .env("QUEUE_LAND_LOG_DIR", &log_dir)
        .env("QUEUE_TOKEN", TOKEN);
    for (name, value) in extra {
        command.env(name, value);
    }
    let out = command.output().unwrap();
    Outcome {
        code: out.status.code(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

fn set_main(fx: &Fixture, sha: &str) -> String {
    format!(
        "git --git-dir={} update-ref refs/heads/main {sha}",
        fx.origin.display()
    )
}

#[test]
fn land_remote_starts_the_unit_of_the_commit_and_succeeds_when_main_holds_it() {
    let fx = Fixture::new();
    let unit = systemctl(&fx, &set_main(&fx, &fx.b1), 0);
    let out = land_remote(&fx, &fx.b1, &unit, &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        format!("queue-land-remote: {} is part of main\n", fx.b1)
    );
    assert_eq!(
        unit_calls(&fx),
        [format!("start queue-land@{}.service", fx.b1)]
    );
}

#[test]
fn land_remote_does_not_trust_the_units_word_only_main() {
    let fx = Fixture::new();
    let unit = systemctl(&fx, "", 0);
    let out = land_remote(&fx, &fx.b1, &unit, &[]);
    assert_eq!(out.code, Some(1));
    assert_eq!(
        out.stderr,
        format!(
            "queue-land-remote: the unit ended (0) and {} is not on main\n",
            fx.b1
        )
    );
    let unit = systemctl(&fx, &set_main(&fx, &fx.b1), 5);
    let out = land_remote(&fx, &fx.b1, &unit, &[]);
    assert_eq!(
        out.code,
        Some(0),
        "a failed unit that did land is a landing: {}",
        out.stderr
    );
}

#[test]
fn land_remote_reports_the_exit_code_of_a_unit_that_failed() {
    let fx = Fixture::new();
    let unit = systemctl(&fx, "", 5);
    let out = land_remote(&fx, &fx.b1, &unit, &[]);
    assert_eq!(out.code, Some(1));
    assert_eq!(
        out.stderr,
        format!(
            "queue-land-remote: the unit ended (5) and {} is not on main\n",
            fx.b1
        )
    );
    let missing = fx.root.join("no-such-systemctl");
    let out = land_remote(&fx, &fx.b1, &missing, &[]);
    assert_eq!(out.code, Some(1));
    assert!(
        out.stderr.contains("the unit ended (127)"),
        "{}",
        out.stderr
    );
}

#[test]
fn land_remote_is_code_three_when_main_moved_away_from_the_batch() {
    let fx = Fixture::new();
    let unit = systemctl(&fx, &set_main(&fx, &fx.moved), 1);
    let out = land_remote(&fx, &fx.b1, &unit, &[]);
    assert_eq!(out.code, Some(3));
    assert_eq!(out.stderr, "queue-land-remote: main moved\n");
    assert_eq!(out.stdout, "");
}

#[test]
fn land_remote_prints_the_last_twenty_lines_of_the_units_log() {
    let fx = Fixture::new();
    let unit = systemctl(&fx, &set_main(&fx, &fx.b1), 0);
    std::fs::create_dir_all(fx.root.join("log")).unwrap();
    let lines: String = (1..=25).map(|i| format!("l{i}\n")).collect();
    std::fs::write(
        fx.root
            .join("log")
            .join(format!("queue-land@{}.service.log", fx.b1)),
        &lines,
    )
    .unwrap();
    let out = land_remote(&fx, &fx.b1, &unit, &[]);
    let tail: String = (6..=25).map(|i| format!("l{i}\n")).collect();
    assert_eq!(
        out.stdout,
        format!("{tail}queue-land-remote: {} is part of main\n", fx.b1)
    );
}

#[test]
fn land_remote_waits_for_a_forge_which_is_not_there_and_then_judges() {
    let fx = Fixture::new();
    let unit = systemctl(&fx, "", 0);
    land_remote(&fx, &fx.b1, &unit, &[]);
    let checkout = fx.root.join("checkout");
    let away = fx.root.join("away");
    let gate = fx.root.join("gate.sh");
    std::fs::write(
        &gate,
        format!(
            "[ -e {} ] && {{ echo 'fatal: Connection refused' >&2; exit 1; }}\nexec \"$1\" \"$2\"\n",
            away.display()
        ),
    )
    .unwrap();
    let url = format!("ext::sh {} %S {}", gate.display(), fx.origin.display());
    git_in(&checkout, &["config", "protocol.ext.allow", "always"]);
    git_in(&checkout, &["remote", "set-url", "origin", &url]);
    std::fs::write(&away, "").unwrap();
    // the forge: nothing listens at first, then its version is answered
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let forge = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        std::fs::remove_file(away).unwrap();
        for stream in forge.incoming() {
            use std::io::{Read, Write};
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    let url = format!("http://127.0.0.1:{port}");
    let out = land_remote(&fx, &fx.b1, &unit, &[("QUEUE_FORGE", &url)]);
    assert!(
        out.stdout.contains("the forge does not answer")
            && out.stdout.contains("the forge answers again"),
        "{}",
        out.stdout
    );
    assert_ne!(out.code, Some(128));
}

#[test]
fn land_remote_needs_the_token_that_reads_main_but_starts_the_unit_first() {
    let fx = Fixture::new();
    let unit = systemctl(&fx, "", 0);
    let out = land_remote(&fx, &fx.b1, &unit, &[("QUEUE_TOKEN", "")]);
    assert_eq!(out.code, Some(1));
    assert_eq!(
        out.stderr,
        "queue-land-remote: QUEUE_TOKEN: parameter null or not set\n"
    );
    assert_eq!(unit_calls(&fx).len(), 1);
}

// ---- the lander's own look at unsigned commits ----

const RULES: [(&str, &str); 2] = [
    ("QUEUE_LAND_SIGNATURE_RULES", "rules.toml"),
    ("QUEUE_LAND_UNSIGNED_PATHS", "unsigned.json"),
];
const LIST: &str = r#"{"merge":["gen"],"trailers":{"Made-by: queue":["gen","made/"]}}"#;

/// The fixture with both rule files on main, and a `verifysig` of the test's own on the path: it refuses when the rules it
/// is handed hold the word `refuse`, and writes down how it was called.
struct Ruled {
    fx: Fixture,
    work: PathBuf,
    path: String,
    main: String,
    /// The signer's private key file, and the list the stand-in forge serves (status line, body).
    key: PathBuf,
    keys: Arc<Mutex<(&'static str, String)>>,
    signers: RawForge,
}

/// A new key pair at `path`; the public line.
fn keygen(path: &Path) -> String {
    let made = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "t", "-f"])
        .arg(path)
        .status()
        .unwrap();
    assert!(made.success());
    std::fs::read_to_string(path.with_extension("pub")).unwrap()
}

impl Ruled {
    fn new(list: &str) -> Self {
        let fx = Fixture::new();
        let work = fx.root.join("work");
        git_in(&work, &["checkout", "-q", "-B", "main", &fx.c3]);
        std::fs::write(work.join("rules.toml"), "# main's rules\n").unwrap();
        std::fs::write(work.join("unsigned.json"), list).unwrap();
        let main = Self::commit_in(&work, &["rules.toml", "unsigned.json"], "rules");
        git_in(&work, &["push", "-q", &fx.url(), "main:refs/heads/main"]);
        let bin = fx.root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let stub = bin.join("verifysig");
        exec_file(
            &stub,
            &format!(
                "#!/bin/sh\necho \"$1 $2 $4 $6\" > {}\ncat \"$5\" >> {0}\ngrep -q refuse \"$5\" && exit 1\na=${{6%..*}}; [ \"$a\" = \"${{6#*..}}\" ] && exit 0\ngrep -q odd \"$5\" && exit 2\n! grep -q deny \"$5\"\n",
                fx.root.join("verifysig.log").display()
            ),
        );
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let key = fx.root.join("signer");
        let keys = Arc::new(Mutex::new(("200 OK", keygen(&key))));
        let served = Arc::clone(&keys);
        let signers = RawForge::start(move |_| {
            let (status, body) = served.lock().unwrap().clone();
            http(status, "", &body)
        });
        Self {
            fx,
            work,
            path,
            main,
            key,
            keys,
            signers,
        }
    }

    fn commit_in(work: &Path, files: &[&str], message: &str) -> String {
        let mut args = vec!["add", "--"];
        args.extend(files);
        git_in(work, &args);
        git_in(work, &["commit", "-q", "-m", message]);
        git_in(work, &["rev-parse", "HEAD"])
    }

    /// A commit on the current head which writes `files`.
    fn change(&self, files: &[&str], message: &str) -> String {
        for file in files {
            let path = self.work.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, message).unwrap();
        }
        Self::commit_in(&self.work, files, message)
    }

    fn start_on_main(&self) {
        git_in(&self.work, &["checkout", "-q", "--detach", &self.main]);
    }

    /// The same commit signed with the signer's key.
    fn signed(&self, commit: &str) -> String {
        self.signed_with(commit, &self.key)
    }

    fn signed_with(&self, commit: &str, key: &Path) -> String {
        git_in(&self.work, &["checkout", "-q", "--detach", commit]);
        let key = format!("user.signingkey={}", key.display());
        git_in(
            &self.work,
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
        git_in(&self.work, &["rev-parse", "HEAD"])
    }

    /// The commit object of `commit`, changed by `change` in its text.
    fn rewritten(&self, commit: &str, change: impl Fn(&str, &str) -> (String, String)) -> String {
        let object = git_in(&self.work, &["cat-file", "commit", commit]);
        let (head, body) = object.split_once("\n\n").unwrap();
        let (head, body) = change(head, body);
        let file = self.fx.root.join("object");
        std::fs::write(&file, format!("{head}\n\n{body}\n")).unwrap();
        let id = git_in(
            &self.work,
            &["hash-object", "-t", "commit", "-w", file.to_str().unwrap()],
        );
        git_in(&self.work, &["checkout", "-q", "--detach", &id]);
        id
    }

    /// Land `tip` as a green batch.
    fn land(&self, tip: &str) -> Outcome {
        git_in(
            &self.work,
            &[
                "push",
                "-q",
                &self.fx.url(),
                &format!("{tip}:refs/heads/{BATCH}"),
                "--force",
            ],
        );
        let forge = start(&self.fx, &[(tip, ok_run(tip))]);
        let url = format!("{}/signer.keys", self.signers.url());
        let mut extra = RULES.to_vec();
        extra.push(("PATH", &self.path));
        extra.push(("QUEUE_LAND_SIGNER_KEYS_URL", &url));
        land(&self.fx, &forge, tip, &extra)
    }

    fn refused(&self, tip: &str, words: &str) {
        let out = self.land(tip);
        assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("REFUSED, nothing pushed"),
            "{}",
            out.stderr
        );
        assert!(out.stderr.contains(words), "{words}: {}", out.stderr);
        assert_eq!(self.fx.main_tip(), self.main);
    }

    fn landed(&self, tip: &str) {
        let out = self.land(tip);
        assert_eq!(out.code, Some(0), "{}", out.stderr);
        assert_eq!(self.fx.main_tip(), tip);
    }
}

#[test]
fn an_unsigned_commit_lands_when_nothing_is_asked_of_the_lander() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    let tip = ruled.change(&["code"], "by hand");
    git_in(
        &ruled.work,
        &[
            "push",
            "-q",
            &ruled.fx.url(),
            &format!("{tip}:refs/heads/{BATCH}"),
            "--force",
        ],
    );
    let forge = start(&ruled.fx, &[(&tip, ok_run(&tip))]);
    assert_eq!(land(&ruled.fx, &forge, &tip, &[]).code, Some(0));
}

#[test]
fn verifysig_gets_mains_rules_and_its_refusal_lands_nothing() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    // the batch edits the rules file: main's is the one handed over
    std::fs::write(ruled.work.join("rules.toml"), "# the batch's rules\n").unwrap();
    let edited = Ruled::commit_in(&ruled.work, &["rules.toml"], "edits the check");
    let tip = ruled.signed(&edited);
    ruled.landed(&tip);
    let log = std::fs::read_to_string(ruled.fx.root.join("verifysig.log")).unwrap();
    assert!(
        log.contains(&format!("present --repo --rules {}..{tip}", ruled.main)),
        "{log}"
    );
    assert!(
        log.contains("# main's rules") && !log.contains("batch's"),
        "{log}"
    );

    let ruled = Ruled::new(LIST);
    std::fs::write(ruled.work.join("rules.toml"), "deny\n").unwrap();
    let main = Ruled::commit_in(&ruled.work, &["rules.toml"], "strict");
    git_in(
        &ruled.work,
        &[
            "push",
            "-q",
            &ruled.fx.url(),
            &format!("{main}:refs/heads/main"),
        ],
    );
    let tip = ruled.change(&["code"], "anything");
    let out = ruled.land(&tip);
    assert_eq!(out.code, Some(1));
    assert!(
        out.stderr.contains("verifysig present refused"),
        "{}",
        out.stderr
    );
    assert_eq!(ruled.fx.main_tip(), main);
}

#[test]
fn an_unsigned_commit_changes_only_what_mains_list_allows_its_trailer() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    let hand = ruled.change(&["code"], "by hand");
    ruled.refused(
        &hand,
        "nobody may change unsigned (not in unsigned.json): code",
    );
    ruled.start_on_main();
    let wide = ruled.change(&["gen", "code"], "regenerated\n\nMade-by: queue");
    ruled.refused(
        &wide,
        "nobody may change unsigned (not in unsigned.json): code",
    );
    // the batch edits the list: main's list still judges
    ruled.start_on_main();
    std::fs::write(
        ruled.work.join("unsigned.json"),
        r#"{"trailers":{"Made-by: queue":["code","unsigned.json"]}}"#,
    )
    .unwrap();
    git_in(&ruled.work, &["add", "unsigned.json"]);
    let widened = ruled.change(&["code"], "widens the list\n\nMade-by: queue");
    ruled.refused(&widened, "unsigned.json");
    ruled.start_on_main();
    let generated = ruled.change(&["gen", "made/deep/file"], "regenerated\n\nMade-by: queue");
    ruled.landed(&generated);
}

/// Every commit of the batch is looked at, not only its tip: a forbidden one between two allowed ones is found.
#[test]
fn a_forbidden_commit_below_an_allowed_one_is_refused() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    let allowed = "regenerated\n\nMade-by: queue";
    ruled.change(&["gen"], allowed);
    let forbidden = ruled.change(&["code"], "by hand");
    let tip = ruled.change(&["made/file"], allowed);
    let below = git_in(&ruled.work, &["rev-parse", &format!("{tip}^")]);
    assert_eq!(below, forbidden);
    ruled.refused(
        &tip,
        "nobody may change unsigned (not in unsigned.json): code",
    );
}

/// A rename out of a path the trailer does not allow removes a file there.
#[test]
fn a_file_moved_out_of_a_forbidden_path_is_a_change_there() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    std::fs::create_dir(ruled.work.join("made")).unwrap();
    git_in(&ruled.work, &["mv", "rules.toml", "made/rules.toml"]);
    git_in(
        &ruled.work,
        &["commit", "-q", "-m", "regenerated\n\nMade-by: queue"],
    );
    let tip = git_in(&ruled.work, &["rev-parse", "HEAD"]);
    ruled.refused(
        &tip,
        "nobody may change unsigned (not in unsigned.json): rules.toml",
    );
}

/// Any end of `verifysig` but 0 and 1 says nothing about the commits.
#[test]
fn a_verifysig_which_ends_in_another_way_lands_nothing() {
    let ruled = Ruled::new(LIST);
    std::fs::write(ruled.work.join("rules.toml"), "odd\n").unwrap();
    let main = Ruled::commit_in(&ruled.work, &["rules.toml"], "odd");
    git_in(
        &ruled.work,
        &[
            "push",
            "-q",
            &ruled.fx.url(),
            &format!("{main}:refs/heads/main"),
        ],
    );
    let tip = ruled.change(&["gen"], "regenerated\n\nMade-by: queue");
    let out = ruled.land(&tip);
    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("verifysig present ended with 2 on"),
        "{}",
        out.stderr
    );
    assert_eq!(ruled.fx.main_tip(), main);
}

/// Puts a `git` before the lander's own which does the command and then ends with 128 where its arguments hold `word`.
fn git_failing_at(ruled: &Ruled, word: &str) {
    exec_file(
        &ruled.fx.root.join("bin/git"),
        &format!("#!/bin/sh\nPATH=${{PATH#*:}}\ncase \" $* \" in *\" {word} \"*) git \"$@\"; exit 128 ;; esac\nexec git \"$@\"\n"),
    );
}

#[test]
fn a_git_which_fails_on_a_signature_does_not_make_it_good() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    let ours = ruled.signed(&ruled.change(&["code"], "work"));
    git_failing_at(&ruled, "--format=%G?");
    ruled.refused(&ours, "git log ended with 128 on the signature");
}

/// A replace ref puts a well signed commit in the place of another: the one which would be pushed is judged.
#[test]
fn a_replacement_does_not_lend_its_signature() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    let plain = ruled.change(&["code"], "work");
    let other = ruled.fx.root.join("other");
    keygen(&other);
    let foreign = ruled.signed_with(&plain, &other);
    let ours = ruled.signed(&plain);
    git_in(&ruled.work, &["replace", &foreign, &ours]);
    let allowed = ruled.fx.root.join("allowed");
    std::fs::write(&allowed, format!("signer {}", ruled.keys.lock().unwrap().1)).unwrap();
    // the lander fetches no replace refs, so the look is asked directly, in the repository which has one
    let rules = Rules {
        signatures: "rules.toml".to_owned(),
        unsigned_paths: "unsigned.json".to_owned(),
        signer_keys_url: String::new(),
        program: ruled.fx.root.join("bin/verifysig").display().to_string(),
    };
    let answer = check(
        &Git::in_dir(&ruled.work),
        &ruled.work,
        &ruled.fx.root,
        &ruled.main,
        &foreign,
        &rules,
        &allowed,
    );
    let Err(Refused::Commits(reasons)) = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(
        reasons[0].contains("not verifiably with a key of the signer"),
        "{reasons:?}"
    );
}

/// The marks a conflict leaves stand in no parent: committed unresolved, they are the merge's own change.
#[test]
fn the_marks_of_a_conflict_in_a_merge_are_its_own_change() {
    let ruled = Ruled::new(LIST);
    let side = |message: &str| {
        ruled.start_on_main();
        ruled.signed(&ruled.change(&["code"], message))
    };
    let (first, second) = (side("one"), side("two"));
    // git ends with 1 on a conflict, so it is not asked through `git_in`
    let out = Command::new("git")
        .args([
            "merge-tree",
            "--write-tree",
            "--no-messages",
            &first,
            &second,
        ])
        .current_dir(&ruled.work)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let out = String::from_utf8(out.stdout).unwrap();
    let tree = out.lines().next().unwrap();
    let merge = git_in(
        &ruled.work,
        &[
            "commit-tree",
            tree,
            "-p",
            &first,
            "-p",
            &second,
            "-m",
            "merge",
        ],
    );
    ruled.refused(
        &merge,
        "nobody may change unsigned (not in unsigned.json): code",
    );
}

#[test]
fn a_merge_git_could_not_repeat_is_refused() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    let side = ruled.change(&["code"], "signed work");
    let side = ruled.signed(&side);
    ruled.start_on_main();
    git_in(
        &ruled.work,
        &["merge", "-q", "--no-ff", "--no-commit", &side],
    );
    std::fs::write(ruled.work.join("gen"), "queue: side").unwrap();
    git_in(&ruled.work, &["add", "gen"]);
    git_in(&ruled.work, &["commit", "-q", "-m", "queue: side"]);
    let tip = git_in(&ruled.work, &["rev-parse", "HEAD"]);
    // git says its answer first, so only the exit code tells of the failure
    git_failing_at(&ruled, "merge-tree");
    ruled.refused(&tip, "git merge-tree ended with 128");
}

/// Everything about this commit is allowed but the number of its parents.
#[test]
fn an_unsigned_commit_with_three_parents_is_refused() {
    let ruled = Ruled::new(LIST);
    let allowed = "regenerated\n\nMade-by: queue";
    ruled.start_on_main();
    let one = ruled.change(&["gen"], allowed);
    ruled.start_on_main();
    let two = ruled.change(&["made/file"], allowed);
    let tree = git_in(&ruled.work, &["rev-parse", &format!("{one}^{{tree}}")]);
    let tip = git_in(
        &ruled.work,
        &[
            "commit-tree",
            &tree,
            "-p",
            &ruled.main,
            "-p",
            &one,
            "-p",
            &two,
            "-m",
            allowed,
        ],
    );
    ruled.refused(&tip, "is unsigned and has 3 parents");
}

#[test]
fn an_unsigned_merge_is_held_to_its_own_changes() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    let side = ruled.change(&["code"], "signed work");
    let side = ruled.signed(&side);
    let merge = |message: &str, own: &[&str]| {
        ruled.start_on_main();
        git_in(
            &ruled.work,
            &["merge", "-q", "--no-ff", "--no-commit", &side],
        );
        for file in own {
            std::fs::write(ruled.work.join(file), message).unwrap();
            git_in(&ruled.work, &["add", file]);
        }
        git_in(&ruled.work, &["commit", "-q", "-m", message]);
        git_in(&ruled.work, &["rev-parse", "HEAD"])
    };
    ruled.refused(
        &merge("evil merge", &["slipped"]),
        "nobody may change unsigned (not in unsigned.json): slipped",
    );
    ruled.landed(&merge("queue: side", &["gen"]));
}

#[test]
fn a_list_that_main_lacks_or_that_is_no_list_refuses_and_half_a_setting_ends_the_run() {
    let ruled = Ruled::new("not a list");
    ruled.start_on_main();
    let tip = ruled.change(&["gen"], "x");
    ruled.refused(&tip, "is not a list");
    let ruled = Ruled::new(LIST);
    let forge = start(&ruled.fx, &[]);
    let out = land(&ruled.fx, &forge, &ruled.main, &RULES[..1]);
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("set both or neither"), "{}", out.stderr);
}

#[test]
fn a_signature_counts_only_when_the_signers_key_made_it() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    let plain = ruled.change(&["code"], "work");

    let other = ruled.fx.root.join("other");
    keygen(&other);
    let foreign = ruled.signed_with(&plain, &other);
    ruled.refused(&foreign, "not verifiably with a key of the signer");

    let ours = ruled.signed(&plain);
    // the message changed after it was signed
    let broken = ruled.rewritten(&ours, |head, body| {
        (head.to_owned(), format!("{body} and more"))
    });
    ruled.refused(&broken, "not verifiably with a key of the signer");

    let pgp = ruled.rewritten(&plain, |head, body| {
        (
            format!(
                "{head}\ngpgsig -----BEGIN PGP SIGNATURE-----\n x\n -----END PGP SIGNATURE-----"
            ),
            body.to_owned(),
        )
    });
    ruled.refused(&pgp, "OpenPGP, which is not accepted");

    let made_up = ruled.rewritten(&plain, |head, body| {
        (format!("{head}\ngpgsig x"), body.to_owned())
    });
    ruled.refused(&made_up, "cannot be verified");

    ruled.landed(&ours);
}

#[test]
fn nothing_lands_when_the_signers_keys_cannot_be_read() {
    let ruled = Ruled::new(LIST);
    ruled.start_on_main();
    let work = ruled.change(&["code"], "work");
    let tip = ruled.signed(&work);
    for (status, body, words) in [
        ("200 OK", "", "is empty"),
        ("404 Not Found", "", "the answer is 404"),
        (
            "200 OK",
            "<html>not a list</html>",
            "does not hold a list of keys",
        ),
        ("200 OK", "ssh-ed25519 not-a-key", "does not take the keys"),
    ] {
        *ruled.keys.lock().unwrap() = (status, body.to_owned());
        ruled.refused(&tip, words);
    }
}

/// Main moves to a stricter descendant between the lander's own look and its push: the push is
/// leased on the main that was checked, so nothing lands under the old rules. The batch descends
/// from the stricter main, so only the lease, not the fast-forward, can refuse the push.
#[test]
fn a_main_that_moves_after_the_look_is_not_landed_under_the_old_rules() {
    let ruled = Ruled::new(LIST);
    // A stricter rules file on main's descendant, signed like the batch on top of it. What the
    // lander checks against is the main before it; what the forge holds when it pushes is this one.
    git_in(&ruled.work, &["checkout", "-q", "--detach", &ruled.main]);
    std::fs::write(ruled.work.join("rules.toml"), "refuse\n").unwrap();
    let strict = ruled.signed(&Ruled::commit_in(&ruled.work, &["rules.toml"], "strict"));
    let tip = ruled.signed(&ruled.change(&["code"], "by hand"));
    git_in(
        &ruled.work,
        &[
            "push",
            "-q",
            &ruled.fx.url(),
            &format!("{tip}:refs/heads/{BATCH}"),
            "--force",
        ],
    );
    // While the lander reads the signer's keys (just before its look), main moves to the stricter
    // descendant: the look still passes on the checked main, the push must not land.
    let moved = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let origin = ruled.fx.origin.clone();
    let for_signers = strict.clone();
    let public = std::fs::read_to_string(ruled.key.with_extension("pub")).unwrap();
    let signers = RawForge::start(move |_| {
        if !moved.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let _ = std::process::Command::new("git")
                .args([
                    &format!("--git-dir={}", origin.display()),
                    "update-ref",
                    "refs/heads/main",
                    &for_signers,
                ])
                .status();
        }
        http("200 OK", "", &public)
    });
    let forge = start(&ruled.fx, &[(&tip, ok_run(&tip))]);
    let url = format!("{}/signer.keys", signers.url());
    let mut extra = RULES.to_vec();
    extra.push(("PATH", &ruled.path));
    extra.push(("QUEUE_LAND_SIGNER_KEYS_URL", &url));
    let out = land(&ruled.fx, &forge, &tip, &extra);
    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert_eq!(ruled.fx.main_tip(), strict);
}

#[test]
fn rules_of_main_which_verifysig_cannot_read_are_named_as_such() {
    let ruled = Ruled::new(LIST);
    std::fs::write(ruled.work.join("rules.toml"), "refuse\n").unwrap();
    let main = Ruled::commit_in(&ruled.work, &["rules.toml"], "broken");
    git_in(
        &ruled.work,
        &[
            "push",
            "-q",
            &ruled.fx.url(),
            &format!("{main}:refs/heads/main"),
        ],
    );
    let tip = ruled.change(&["code"], "anything");
    let out = ruled.land(&tip);
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("on an empty range"), "{}", out.stderr);
}

/// The forge moves main and the connection breaks before its answer: that is a landing, and it is said as one.
#[test]
fn a_landing_whose_answer_is_lost_is_a_landing() {
    let fx = Fixture::new();
    exec_file(
        &fx.origin.join("hooks/reference-transaction"),
        "#!/bin/sh\n[ \"$1\" = committed ] || exit 0\nwhile read -r _ _ name; do [ \"$name\" = refs/heads/main ] && kill -9 $PPID; done\nexit 0\n",
    );
    let forge = start(&fx, &[(&fx.b1, ok_run(&fx.b1))]);
    let out = land(&fx, &forge, &fx.b1, &[]);
    assert_eq!(git_in(&fx.origin, &["rev-parse", "main"]), fx.b1);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let said = format!("queue-land: main is now {}\n", fx.b1);
    assert!(out.stdout.ends_with(&said), "{}", out.stdout);
}

/// A commit is taken back from main after a batch was built on it. The batch is a fast-forward of main still, and would bring
/// that commit back. The batch which was built on this main lands.
#[test]
fn a_batch_built_on_a_commit_main_no_longer_holds_is_refused_with_code_three() {
    let fx = Fixture::new();
    let work = fx.root.join("work");
    let tree = format!("{}^{{tree}}", fx.b1);
    let next = git_in(&work, &["commit-tree", &tree, "-p", &fx.b1, "-m", "next"]);
    let record = |base: &str| git_in(&work, &["commit-tree", &tree, "-p", base, "-m", "record"]);
    let (on_b1, on_main) = (record(&fx.b1), record(&fx.c3));
    let push = |spec: String| {
        git_in(
            &work,
            &["push", "-q", "-f", fx.origin.to_str().unwrap(), &spec],
        )
    };
    push(format!("{next}:refs/heads/queue-batch/9-9"));
    push(format!("{on_b1}:refs/queue-batches/queue-batch/9-9"));
    let run = vec![run_json(99, "ci.yml", "success", "queue-batch/9-9", &next)];
    let forge = start(&fx, &[(&next, run)]);
    let out = land(&fx, &forge, &next, &[]);
    assert_eq!(out.code, Some(3), "{}{}", out.stdout, out.stderr);
    assert_eq!(
        out.stderr,
        format!("queue-land: main moved; it is not the commit {next} was built on\n")
    );
    assert_eq!(fx.main_tip(), fx.c3);

    push(format!("{on_main}:refs/queue-batches/queue-batch/9-9"));
    let out = land(&fx, &forge, &next, &[]);
    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert_eq!(fx.main_tip(), next);
}

/// The answer to the landing is lost, and main went on before the lander looked again: a landing. Main went back: none.
#[test]
fn a_landing_whose_answer_is_lost_is_one_only_while_main_holds_it() {
    for back in [false, true] {
        let fx = Fixture::new();
        let work = fx.root.join("work");
        let tree = format!("{}^{{tree}}", fx.b1);
        let next = git_in(&work, &["commit-tree", &tree, "-p", &fx.b1, "-m", "next"]);
        let origin = fx.origin.to_str().unwrap();
        git_in(
            &work,
            &[
                "push",
                "-q",
                origin,
                &format!("{next}:refs/heads/elsewhere-2"),
            ],
        );
        let to = if back { &fx.c3 } else { &next };
        exec_file(
            &fx.origin.join("hooks/reference-transaction"),
            &format!("#!/bin/sh\n[ \"$1\" = committed ] || exit 0\nwhile read -r _ _ name; do [ \"$name\" = refs/heads/main ] && [ ! -e done ] && {{ : > done; git update-ref refs/heads/main {to}; kill -9 $PPID; }}; done\nexit 0\n"),
        );
        let forge = start(&fx, &[(&fx.b1, ok_run(&fx.b1))]);
        let out = land(&fx, &forge, &fx.b1, &[]);
        assert_eq!(&fx.main_tip(), to);
        assert_eq!(
            out.code,
            Some(i32::from(back)),
            "{}{}",
            out.stdout,
            out.stderr
        );
        if !back {
            let said = format!("queue-land: {} is already part of main", fx.b1);
            assert!(out.stdout.contains(&said), "{}", out.stdout);
        }
    }
}

/// What started a run decides whether it counts, and the forge says it in two fields.
#[test]
fn only_runs_of_an_event_which_counts_make_a_commit_or_its_tree_green() {
    for (event, trigger, lands) in [
        ("", "workflow_dispatch", true),
        ("push", "push", true),
        ("push", "", true),
        ("", "", false),
        ("pull_request", "pull_request", false),
        ("push", "pull_request_target", false),
        ("pull_request", "workflow_dispatch", false),
        ("push", "schedule", false),
    ] {
        let named = |git_ref: &str, sha: &str| {
            let mut run = run_json(1, "ci.yml", "success", git_ref, sha);
            run["event"] = json!(event);
            run["trigger_event"] = json!(trigger);
            vec![run]
        };
        for by_tree in [false, true] {
            let fx = Fixture::new();
            let batch = "queue-batch/10511701-1";
            let forge = if by_tree {
                start(&fx, &[(&fx.b2, vec![]), (&fx.v2, named("main", &fx.v2))])
            } else {
                start(&fx, &[(&fx.b2, named(batch, &fx.b2)), (&fx.v2, vec![])])
            };
            let out = land(&fx, &forge, &fx.b2, &[]);
            let what = format!("{event:?} {trigger:?} by tree {by_tree}: {}", out.stderr);
            assert_eq!(out.code, Some(i32::from(!lands)), "{what}");
            assert_eq!(fx.main_tip() == fx.b2, lands, "{what}");
        }
    }
}

/// A `git` in front of the real one which records every command line, and the `PATH` which finds it first.
fn recorded_git(fx: &Fixture) -> (String, PathBuf) {
    let path = std::env::var_os("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .unwrap();
    let dir = fx.root.join("recorded");
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("command_lines");
    exec_file(
        &dir.join("git"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexec {} \"$@\"\n",
            log.display(),
            real.display()
        ),
    );
    let first = format!("{}:{}", dir.display(), path.to_str().unwrap());
    (first, log)
}

/// Every process of a shared runner can read a command line: the forge token goes to git in its environment only.
#[test]
fn the_forge_token_is_never_on_a_command_line_of_git() {
    const SECRET: &str = "s3cret-of-the-job";
    let fx = Fixture::new();
    let (path, log) = recorded_git(&fx);
    let unit = systemctl(&fx, &set_main(&fx, &fx.b1), 0);
    let out = land_remote(
        &fx,
        &fx.b1,
        &unit,
        &[("PATH", &path), ("QUEUE_TOKEN", SECRET)],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);

    // the queue itself, on an empty queue: the lock is taken, the queue read, the lock released
    let forge = start(&fx, &[]);
    let run = Command::new(env!("CARGO_BIN_EXE_cidq"))
        .arg("run")
        .current_dir(fx.root.join("checkout"))
        .env_clear()
        .env("PATH", &path)
        .env("TMPDIR", fx.root.join("tmp"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C")
        .env("QUEUE_FORGE", forge.url())
        .env("QUEUE_REPO", REPO)
        .env("QUEUE_TOKEN", SECRET)
        .env("QUEUE_RUN_ID", "7")
        .env("QUEUE_GIT_NAME", "t")
        .env("QUEUE_GIT_EMAIL", "t@invalid")
        .env("QUEUE_LAND_CMD", "false")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let lines = std::fs::read_to_string(&log).unwrap();
    for needed in ["fetch -q origin main", "refs/meta/queue-lock"] {
        assert!(lines.contains(needed), "{needed} missing in {lines}");
    }
    assert!(!lines.contains(SECRET), "{lines}");
}
