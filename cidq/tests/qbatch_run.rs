//! `cidq qbatch` over whole rounds and real git: the grouping, the entries, the repository's
//! check, the hand-over, the queue's verdicts taken in by `settle`, and one test for each
//! reason a server repository's queue refused entries on one day of 2026-12:
//!
//! 1. entries stacked on each other or sharing a file conflicted in the queue;
//! 2. `merge=union` lost lines of the shared list files;
//! 3. one red entry took every entry stacked on it down, and was queued again as it was;
//! 4. a stack that fast-forwarded was never regenerated (the queue's side: `batch.rs`);
//! 5. a chain already on main was called a conflict;
//! 6. a dropped connection was taken for a verdict (the queue's dispatch: `run.rs`).
//!
//! The check and the hand-over are stub scripts; the clone origin is a local bare
//! repository. No forge and no nix is involved.

use cidq::qbatch::{group_entries, utc_label, Candidate, Kind};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const NOW: &str = "2026-12-21T00:00:00Z";
const HOT_TOML: &str = "configs/forge/release-permit.toml";
const BASE_TOML: &str = "[rules]\npermit = 1\nmode = \"base\"\n";

fn git(dir: &Path, args: &[&str]) -> String {
    git_env(dir, args, &[])
}

fn git_env(dir: &Path, args: &[&str], extra: &[(&str, &str)]) -> String {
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

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn exec(path: &Path, text: &str) {
    write(path, text);
    let mut perm = fs::metadata(path).unwrap().permissions();
    perm.set_mode(0o755);
    fs::set_permissions(path, perm).unwrap();
}

fn cand(name: &str, kind: Kind) -> Candidate {
    Candidate {
        name: name.to_owned(),
        tip: "0".repeat(40),
        reviewer: "r".to_owned(),
        base: "1".repeat(40),
        source_dir: PathBuf::from("/nonexistent"),
        files: Vec::new(),
        kind,
        lines: Vec::new(),
    }
}

// ---------- 1. pure grouping ----------

fn with_files(name: &str, kind: Kind, files: &[&str]) -> Candidate {
    Candidate {
        files: files.iter().map(|f| (*f).to_owned()).collect(),
        ..cand(name, kind)
    }
}

fn entry(tag: &str, names: &[&str]) -> (String, Vec<String>) {
    (
        tag.to_owned(),
        names.iter().map(|n| (*n).to_owned()).collect(),
    )
}

#[test]
fn group_entries_tags_and_chunks_h_m_g_with_group_six() {
    let mut cands = Vec::new();
    for i in 0..2 {
        cands.push(cand(&format!("h{i}"), Kind::H));
    }
    for i in 0..7 {
        cands.push(cand(&format!("m{i}"), Kind::M));
    }
    for i in 0..7 {
        cands.push(cand(&format!("g{i}"), Kind::G));
    }
    let got = group_entries(&cands, "r9", 6, &[], &HashSet::new());
    assert_eq!(
        got.entries,
        vec![
            entry("hr9", &["h0", "h1"]),
            entry("mr9x1", &["m0", "m1", "m2", "m3", "m4", "m5"]),
            entry("mr9x2", &["m6"]),
            entry("gr9x1", &["g0", "g1", "g2", "g3", "g4", "g5"]),
            entry("gr9x2", &["g6"]),
        ]
    );
    assert!(got.deferred.is_empty());
    // Empty kinds produce no entries.
    assert!(group_entries(&[], "r9", 6, &[], &HashSet::new())
        .entries
        .is_empty());
    // The UTC label the driver stamps, by days-from-civil.
    assert_eq!(utc_label(0), "1970-01-01T00:00:00Z");
    assert_eq!(utc_label(1704067200), "2024-01-01T00:00:00Z");
}

#[test]
fn no_file_is_in_two_entries_and_list_files_are_shared_in_one() {
    let hot = ["list.toml".to_owned()];
    let cands = [
        with_files("h1", Kind::H, &["c/list.toml"]),
        with_files("m1", Kind::M, &["c/list.toml", "a"]),
        with_files("g1", Kind::G, &["b"]),
        // Shares `a` with m1, which is no list file: it waits.
        with_files("g2", Kind::G, &["a"]),
        // Shares `b` with g1's entry, and only g1's: it waits all the same.
        with_files("g3", Kind::G, &["b", "d"]),
    ];
    let got = group_entries(&cands, "1", 6, &hot, &HashSet::new());
    assert_eq!(
        got.entries,
        vec![entry("h1", &["h1", "m1"]), entry("g1x1", &["g1"])]
    );
    assert_eq!(
        got.deferred,
        vec![
            ("g2".to_owned(), vec!["a".to_owned()]),
            ("g3".to_owned(), vec!["b".to_owned()]),
        ]
    );
}

#[test]
fn a_chain_that_must_go_alone_gets_an_entry_of_its_own_and_goes_first() {
    let hot = ["list.toml".to_owned()];
    let cands = [
        with_files("g1", Kind::G, &["a"]),
        with_files("g2", Kind::G, &["b"]),
        with_files("g3", Kind::G, &["c"]),
        with_files("h1", Kind::H, &["list.toml"]),
        with_files("h2", Kind::H, &["list.toml"]),
    ];
    let alone = ["g3".to_owned(), "h2".to_owned()].into_iter().collect();
    let got = group_entries(&cands, "1", 6, &hot, &alone);
    assert_eq!(
        got.entries,
        vec![
            entry("h1x1", &["h2"]),
            entry("g1x1", &["g3"]),
            entry("g1x2", &["g1", "g2"]),
        ]
    );
    // h1 cannot join the lone list entry.
    assert_eq!(
        got.deferred,
        vec![("h1".to_owned(), vec!["list.toml".to_owned()])]
    );
}

// ---------- the round fixture ----------

struct Round {
    _dir: tempfile::TempDir,
    chains: PathBuf,
    state: PathBuf,
    work: PathBuf,
    origin: PathBuf,
    verdicts: PathBuf,
    pushed: PathBuf,
    push_stub: PathBuf,
    check_stub: PathBuf,
}

impl Round {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();

        // The bare origin and the chains' shared history: one start commit with the hot
        // file, the json list and two hosts files.
        let seed = root.join("seed");
        fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        git(&seed, &["config", "commit.gpgsign", "false"]);
        write(&seed.join(HOT_TOML), BASE_TOML);
        write(&seed.join("forge-state.json"), "{\"v\": 1}\n");
        write(&seed.join("hosts/x.nix"), "x = 1;\n");
        write(&seed.join("hosts/y.nix"), "y = 1;\n");
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-q", "-m", "start"]);
        let origin = root.join("origin.git");
        git(
            &root,
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                origin.to_str().unwrap(),
            ],
        );
        git(
            &seed,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&seed, &["push", "-q", "origin", "main"]);

        // The chains directory: one source checkout per chain, branched from the start.
        let chains = root.join("chains");
        fs::create_dir_all(&chains).unwrap();
        let state = root.join("state");
        let work = state.join("work");
        let verdicts = root.join("verdicts.txt");
        let pushed = root.join("pushed.txt");

        // The repository's check: red when the entry tip's tree carries the marker file a
        // red chain plants (`red.txt`). It runs in the work checkout with the checkout and
        // the tip as its arguments.
        let check_stub = root.join("check-stub.sh");
        exec(
            &check_stub,
            "#!/bin/sh\n\
             test \"$(git -C \"$1\" rev-parse HEAD)\" = \"$2\" || { echo 'not the tip'; exit 9; }\n\
             if [ -f \"$1/red.txt\" ]; then echo 'red.txt is in the tree'; exit 1; fi\n",
        );
        // The push command: the driver runs it as `sh -c '<cmd> "$1" "$2"' -- <tag> <tip>`.
        // It queues the entry on the origin, as a real hand-over does, and notes it.
        let push_stub = root.join("push-stub.sh");
        exec(
            &push_stub,
            &format!(
                "#!/bin/sh\ngit push -q -f origin \"$2:refs/heads/queue/lane/$1\" && printf '%s %s\\n' \"$1\" \"$2\" >> {}\n",
                pushed.display()
            ),
        );

        Self {
            _dir: dir,
            chains,
            state,
            work,
            origin,
            verdicts,
            pushed,
            push_stub,
            check_stub,
        }
    }

    /// One chain under `chains`: a source checkout branched from the bare origin's main
    /// branch as it is now, with `changes` applied in one commit. Returns its tip.
    fn chain(&self, name: &str, changes: &[(&str, &str)]) -> String {
        let src = self.chains.join(name).join("repo");
        fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "main"]);
        git(&src, &["config", "commit.gpgsign", "false"]);
        git(
            &src,
            &["fetch", "-q", self.origin.to_str().unwrap(), "main"],
        );
        git(&src, &["checkout", "-q", "FETCH_HEAD"]);
        let base = git(&src, &["rev-parse", "HEAD"]);
        for (path, text) in changes {
            write(&src.join(path), text);
        }
        git(&src, &["add", "-A"]);
        git(&src, &["commit", "-q", "--allow-empty", "-m", "tip"]);
        let tip = git(&src, &["rev-parse", "HEAD"]);
        write(
            &self.chains.join(name).join("ctx/BASE"),
            &format!("{base}\n"),
        );
        tip
    }

    fn summary(&self, lines: &[(String, String, &str)]) {
        let mut text = String::new();
        for (name, tip, reviewer) in lines {
            text.push_str(&format!(
                "{name}\tc\ttip {tip} READY for the queue LAND by {reviewer}\n"
            ));
        }
        write(&self.chains.join("SUMMARY.tsv"), &text);
    }

    /// The environment of the driver. The list files are declared by suffix, so the nested
    /// `configs/forge/release-permit.toml` must be resolved by it.
    fn vars(&self) -> HashMap<String, String> {
        [
            ("QUEUE_QBATCH_CHAINS", self.chains.display().to_string()),
            ("QUEUE_QBATCH_STATE", self.state.display().to_string()),
            (
                "QUEUE_QBATCH_VERDICTS_FILE",
                self.verdicts.display().to_string(),
            ),
            (
                "QUEUE_QBATCH_PUSH_CMD",
                self.push_stub.display().to_string(),
            ),
            (
                "QUEUE_QBATCH_CHECK_CMD",
                self.check_stub.display().to_string(),
            ),
            ("QUEUE_QBATCH_CLONE_URL", self.origin.display().to_string()),
            (
                "QUEUE_QBATCH_HOT",
                "release-permit.toml forge-state.json".to_owned(),
            ),
            ("QUEUE_QBATCH_LANE", "lane".to_owned()),
            ("QUEUE_QBATCH_RETRY_WAIT", "0".to_owned()),
            ("QUEUE_QBATCH_SIGN", "0".to_owned()),
            ("QUEUE_REPO", "test/repo".to_owned()),
            ("QUEUE_GIT_NAME", "t".to_owned()),
            ("QUEUE_GIT_EMAIL", "t@invalid".to_owned()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
    }

    fn env(&self) -> impl Fn(&str) -> Option<String> {
        let m = self.vars();
        move |name| m.get(name).cloned()
    }

    /// Run one round; its exit code.
    fn round(&self, round: &str) -> i32 {
        cidq::qbatch::run(&self.env(), round, false, NOW)
    }

    fn settle(&self, round: &str) -> i32 {
        cidq::qbatch::settle(&self.env(), round)
    }

    /// Lift the hold on `names` through the documented retry form of the command.
    fn retry(&self, names: &[&str]) -> i32 {
        let names: Vec<String> = names.iter().map(|s| (*s).to_owned()).collect();
        cidq::qbatch::retry(&self.env(), &names)
    }

    /// The tip the hand-over of `tag` queued.
    fn queued(&self, tag: &str) -> String {
        git(
            &self.origin,
            &["rev-parse", &format!("refs/heads/queue/lane/{tag}")],
        )
    }

    /// The queue lands the entry `tag`: main takes it, merged when main has moved.
    fn land(&self, tag: &str) {
        let tip = self.queued(tag);
        let dir = self.state.parent().unwrap().join(format!("land-{tag}"));
        git(
            self.state.parent().unwrap(),
            &[
                "clone",
                "-q",
                self.origin.to_str().unwrap(),
                dir.to_str().unwrap(),
            ],
        );
        git(
            &dir,
            &["fetch", "-q", "origin", &format!("queue/lane/{tag}")],
        );
        git(&dir, &["merge", "-q", "--no-edit", &tip]);
        git(&dir, &["push", "-q", "origin", "HEAD:main"]);
        git(
            &self.origin,
            &["update-ref", "-d", &format!("refs/heads/queue/lane/{tag}")],
        );
    }

    /// The queue refuses the entry `tag` as red.
    fn reject(&self, tag: &str) {
        self.reject_as(tag, Some("red"));
    }

    /// The queue refuses the entry `tag` and writes `word` as the reason, if any.
    fn reject_as(&self, tag: &str, word: Option<&str>) {
        let tip = self.queued(tag);
        if let Some(word) = word {
            git(
                &self.origin,
                &[
                    "update-ref",
                    &format!("refs/queue-reasons/{tip}/{word}"),
                    &tip,
                ],
            );
        }
        git(
            &self.origin,
            &[
                "update-ref",
                &format!("refs/heads/queue-rejected/lane/{tag}"),
                &tip,
            ],
        );
        git(
            &self.origin,
            &["update-ref", "-d", &format!("refs/heads/queue/lane/{tag}")],
        );
    }

    /// The names a state file's lines start with.
    fn names(&self, file: &str) -> Vec<String> {
        self.read(&self.state.join(file))
            .lines()
            .filter_map(|l| l.split('\t').next().map(str::to_owned))
            .collect()
    }

    /// A file of main on the origin.
    fn on_main(&self, path: &str) -> String {
        git(&self.origin, &["show", &format!("refs/heads/main:{path}")])
    }

    fn main_tip(&self) -> String {
        git(&self.origin, &["rev-parse", "refs/heads/main"])
    }

    fn read(&self, path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }
}

// ---------- 2. dry classify ----------

#[test]
fn dry_classify_prints_counts_and_creates_only_the_log() {
    let r = Round::new();
    let th = r.chain(
        "chain-hot",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    let tm = r.chain(
        "chain-mixed",
        &[
            (
                HOT_TOML,
                "[rules]\npermit = 1\nmode = \"base\"\nentry_m = true\n",
            ),
            ("hosts/x.nix", "x = 2;\n"),
        ],
    );
    let tg = r.chain("chain-other", &[("hosts/y.nix", "y = 2;\n")]);
    r.summary(&[
        ("chain-hot".to_owned(), th, "alice"),
        ("chain-mixed".to_owned(), tm, "bob"),
        ("chain-other".to_owned(), tg, "carol"),
    ]);
    let env = r.env();
    let code = cidq::qbatch::run(&env, "r1", true, NOW);
    assert_eq!(code, 0);
    let log = r.read(&r.state.join("log"));
    assert!(log.contains("h=1 m=1 g=1"), "log: {log}");
    assert!(!r.work.exists(), "dry classify creates no checkout");
    assert!(!r.state.join("refs").exists());
    assert!(!r.state.join("sent").exists());
    assert!(!r.verdicts.exists());
    let entries: Vec<String> = fs::read_dir(&r.state)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec!["log".to_owned()],
        "only the counts log: {entries:?}"
    );
}

// ---------- 3. end-to-end ----------

#[test]
fn a_round_pushes_independent_entries_with_verdicts_sent_and_refs() {
    let r = Round::new();
    let th = r.chain(
        "chain-hot",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    let tm = r.chain(
        "chain-mixed",
        &[
            (
                HOT_TOML,
                "[rules]\npermit = 1\nmode = \"base\"\nentry_m = true\n",
            ),
            ("hosts/x.nix", "x = 2;\n"),
        ],
    );
    let tg = r.chain("chain-other", &[("hosts/y.nix", "y = 2;\n")]);
    r.summary(&[
        ("chain-hot".to_owned(), th.clone(), "alice"),
        ("chain-mixed".to_owned(), tm.clone(), "bob"),
        ("chain-other".to_owned(), tg.clone(), "carol"),
    ]);
    assert_eq!(r.round("r1"), 0);

    let pushed = r.read(&r.pushed);
    assert_eq!(pushed.lines().count(), 2, "pushed: {pushed}");
    let (ht, gt) = (r.queued("hr1"), r.queued("gr1x1"));
    let parent = |sha: &str, up: &str| git(&r.work, &["rev-parse", &format!("{sha}{up}")]);
    // The two chains on the list file share one entry; no entry stands on another.
    assert_eq!(parent(&ht, "~2"), r.main_tip());
    assert_eq!(parent(&gt, "^"), r.main_tip());

    let verdicts = r.read(&r.verdicts);
    assert_eq!(verdicts.lines().count(), 3, "verdicts: {verdicts}");
    for (sha, who, tip) in [
        (parent(&ht, "^"), "alice", &th),
        (ht.clone(), "bob", &tm),
        (gt.clone(), "carol", &tg),
    ] {
        let line = format!("LAND test/repo {sha} {who}-samelines-{} {NOW}", &tip[..8]);
        assert!(verdicts.contains(&line), "missing {line} in {verdicts}");
    }

    let sent = r.read(&r.state.join("sent"));
    for (name, tag) in [
        ("chain-hot", "hr1"),
        ("chain-mixed", "hr1"),
        ("chain-other", "gr1x1"),
    ] {
        assert!(
            sent.contains(&format!("{name}\t{tag}")),
            "sent missing {name}: {sent}"
        );
    }
    let refs = r.read(&r.state.join("refs"));
    assert!(
        refs.contains(&format!("hr1\t{ht}\t0\tchain-hot\tchain-mixed\n")),
        "{refs}"
    );
    assert!(
        refs.contains(&format!("gr1x1\t{gt}\t0\tchain-other\n")),
        "{refs}"
    );

    // The same round name is not used twice: its tags are taken.
    assert_eq!(r.round("r1"), 2);
    assert_eq!(r.read(&r.pushed), pushed, "nothing was pushed again");
}

// ---------- 4. one entry red ----------

#[test]
fn a_red_entry_logs_out_and_is_never_pushed_or_recorded() {
    let r = Round::new();
    let th = r.chain(
        "chain-hot",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    let tm = r.chain(
        "chain-red",
        &[("hosts/x.nix", "x = 2;\n"), ("red.txt", "red\n")],
    );
    r.summary(&[
        ("chain-hot".to_owned(), th, "alice"),
        ("chain-red".to_owned(), tm, "bob"),
    ]);
    assert_eq!(r.round("r1"), 0);

    let pushed = r.read(&r.pushed);
    assert!(pushed.contains("hr1 "), "h pushed: {pushed}");
    assert!(!pushed.contains("gr1x1"), "g never pushed: {pushed}");
    let out = r.read(&r.state.join("out"));
    assert!(
        out.contains("chain-red\tlocal check failed in gr1x1"),
        "{out}"
    );
    let log = r.read(&r.state.join("check.gr1x1.log"));
    assert!(log.contains("red.txt is in the tree"), "{log}");
    let verdicts = r.read(&r.verdicts);
    assert!(!verdicts.contains("bob-samelines-"), "{verdicts}");
    assert!(verdicts.contains("alice-samelines-"));
    assert_eq!(r.names("sent"), vec!["chain-hot"]);
    assert!(!r.read(&r.state.join("refs")).contains("gr1x1"));
}

// ---------- 5. a chain that no longer fits ----------

#[test]
fn a_chain_in_conflict_with_main_is_left_out_alone_and_names_the_file() {
    let r = Round::new();
    let stale = r.chain("chain-stale", &[("hosts/x.nix", "x = 3;\n")]);
    let fine = r.chain("chain-fine", &[("hosts/y.nix", "y = 2;\n")]);
    // Main moves under the first chain.
    let mover = r.chain("mover", &[("hosts/x.nix", "x = 2;\n")]);
    let src = r.chains.join("mover/repo");
    git(
        &src,
        &[
            "push",
            "-q",
            r.origin.to_str().unwrap(),
            &format!("{mover}:main"),
        ],
    );
    r.summary(&[
        ("chain-stale".to_owned(), stale, "alice"),
        ("chain-fine".to_owned(), fine, "bob"),
    ]);
    assert_eq!(r.round("r1"), 0);
    let out = r.read(&r.state.join("out"));
    assert!(out.contains("chain-stale\tconflict [hosts/x.nix]"), "{out}");
    assert_eq!(r.names("sent"), vec!["chain-fine"]);
}

#[test]
fn a_duplicate_ready_line_replays_once_and_a_space_separated_skip_excludes() {
    let r = Round::new();
    let th = r.chain(
        "chain-hot",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    let tg = r.chain("chain-other", &[("hosts/y.nix", "y = 2;\n")]);
    let ts = r.chain("chain-skipme", &[("hosts/x.nix", "x = 9;\n")]);
    // The hot chain has two READY lines (the second must win, once); the skipped chain is
    // named in a space-separated skip file, which the whitespace split must exclude.
    r.summary(&[
        ("chain-hot".to_owned(), th.clone(), "alice"),
        ("chain-other".to_owned(), tg, "carol"),
        ("chain-skipme".to_owned(), ts, "dave"),
        ("chain-hot".to_owned(), th, "alice"),
    ]);
    write(&r.state.join("skip"), "chain-skipme other-name\n");
    let env = r.env();
    let code = cidq::qbatch::run(&env, "r1", true, NOW);
    assert_eq!(code, 0);
    let log = r.read(&r.state.join("log"));
    assert!(
        log.contains("h=1 m=0 g=1 candidates=2"),
        "duplicate collapsed, space-skipped excluded: {log}"
    );

    // The full round: the hot chain replays exactly once (no LinesChanged abandonment).
    let code = cidq::qbatch::run(&env, "r1", false, NOW);
    assert_eq!(code, 0);
    let pushed = r.read(&r.pushed);
    assert!(pushed.contains("hr1 "), "h pushed once: {pushed}");
    assert!(!pushed.contains("mr1x1"), "no mixed entry: {pushed}");
    let out = r.read(&r.state.join("out"));
    assert!(!out.contains("lines changed"), "no duplicate replay: {out}");
    let sent = r.read(&r.state.join("sent"));
    assert_eq!(
        sent.lines()
            .filter(|l| l.starts_with("chain-hot\t"))
            .count(),
        1
    );
    assert!(!sent.contains("chain-skipme"), "sent: {sent}");
}

#[test]
fn a_forge_with_a_scheme_derives_a_single_scheme_clone_url() {
    let r = Round::new();
    let th = r.chain(
        "chain-hot",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    r.summary(&[("chain-hot".to_owned(), th, "alice")]);
    // No QUEUE_QBATCH_CLONE_URL: the URL derives from QUEUE_FORGE + repo. With a scheme the
    // derivation must not prepend a second one (`https://https://…` never clones).
    let mut m = r.vars();
    m.remove("QUEUE_QBATCH_CLONE_URL");
    // The local bare origin stands for the forge web address, scheme and all: laid out as
    // `<forge>/test/repo.git`, so the derived clone URL (scheme kept, `<repo>.git` appended)
    // reaches it.
    let forge_root = r.state.parent().unwrap().join("forge");
    fs::create_dir_all(forge_root.join("test")).unwrap();
    let _ = std::fs::rename(&r.origin, forge_root.join("test/repo.git"));
    let forge = format!("file://{}", forge_root.display());
    m.insert("QUEUE_FORGE".to_owned(), forge);
    let env = move |name: &str| m.get(name).cloned();
    let code = cidq::qbatch::run(&env, "r1", false, NOW);
    assert_eq!(
        code, 0,
        "the scheme-bearing forge clones (no doubled scheme)"
    );
    assert!(r.work.join(".git").exists(), "the work checkout was cloned");
    let pushed = r.read(&r.pushed);
    assert!(pushed.contains("hr1 "), "h pushed: {pushed}");
}

#[test]
fn an_unwritable_verdicts_file_fails_the_round_instead_of_pushing_unrecorded() {
    let r = Round::new();
    let th = r.chain(
        "chain-hot",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    r.summary(&[("chain-hot".to_owned(), th, "alice")]);
    // The verdicts path's parent is a regular file: appending creates nothing.
    let blocker = r.state.join("blocker");
    write(&blocker, "not a directory\n");
    let verdicts = blocker.join("verdicts.txt");
    let base = r.env();
    let v = verdicts.to_string_lossy().into_owned();
    let env = move |name: &str| {
        if name == "QUEUE_QBATCH_VERDICTS_FILE" {
            Some(v.clone())
        } else {
            base(name)
        }
    };
    let code = cidq::qbatch::run(&env, "r1", false, NOW);
    assert_eq!(
        code, 1,
        "a failed verdicts append is a fatal setup error, not exit 0"
    );
    assert!(
        !r.pushed.exists() || !r.read(&r.pushed).contains("hr1"),
        "nothing pushed without its verdicts recorded"
    );
    let sent = r.read(&r.state.join("sent"));
    assert!(!sent.contains("chain-hot"), "sent: {sent}");
}

// ---------- 6. missing configuration ----------

#[test]
fn a_missing_state_variable_exits_two_and_creates_nothing() {
    let r = Round::new();
    let mut m: HashMap<String, String> = HashMap::new();
    m.insert(
        "QUEUE_QBATCH_CHAINS".into(),
        r.chains.to_string_lossy().into_owned(),
    );
    m.insert(
        "QUEUE_QBATCH_VERDICTS_FILE".into(),
        r.verdicts.to_string_lossy().into_owned(),
    );
    let env = move |name: &str| m.get(name).cloned();
    let code = cidq::qbatch::run(&env, "r1", false, NOW);
    assert_eq!(code, 2);
    assert!(
        !r.state.exists(),
        "nothing is created without the state dir"
    );

    // The binary names the missing variable on standard error and exits 2.
    let out = Command::new(env!("CARGO_BIN_EXE_cidq"))
        .args(["qbatch", "r1"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("QUEUE_QBATCH_STATE"),
        "stderr names QUEUE_QBATCH_STATE"
    );
    assert!(out.stdout.is_empty());
}

// ---------- 7. the reasons the queue refused entries ----------

const LIST: &str = "schema = 1\n\n[[repository]]\nname = \"a\"\nchannels = []\n";

fn stanza(name: &str) -> String {
    format!("\n[[repository]]\nname = \"{name}\"\nchannels = []\n")
}

/// Commit `changes` straight to the origin's main, as a landing elsewhere would.
fn move_main(r: &Round, name: &str, changes: &[(&str, &str)]) {
    let tip = r.chain(name, changes);
    let src = r.chains.join(name).join("repo");
    git(
        &src,
        &[
            "push",
            "-q",
            r.origin.to_str().unwrap(),
            &format!("{tip}:main"),
        ],
    );
}

/// Cause 1: chains on one file never meet in a round, stacked or not; the second is taken
/// once the first is on main.
#[test]
fn chains_on_one_file_take_two_rounds_and_every_entry_starts_on_main() {
    let r = Round::new();
    move_main(&r, "seed", &[("hosts/z.nix", "a\nb\nc\nd\ne\nf\ng\n")]);
    let first = r.chain("chain-first", &[("hosts/z.nix", "A\nb\nc\nd\ne\nf\ng\n")]);
    let second = r.chain("chain-second", &[("hosts/z.nix", "a\nb\nc\nd\ne\nf\nG\n")]);
    r.summary(&[
        ("chain-first".to_owned(), first, "alice"),
        ("chain-second".to_owned(), second, "bob"),
    ]);
    assert_eq!(r.round("r1"), 0);
    let out = r.read(&r.state.join("out"));
    assert!(
        out.contains("chain-second\tdeferred: shares [hosts/z.nix] with another entry"),
        "{out}"
    );
    assert_eq!(r.names("sent"), vec!["chain-first"]);
    r.land("gr1x1");
    assert_eq!(r.settle("r1"), 0);

    assert_eq!(r.round("r2"), 0);
    assert_eq!(r.names("sent"), vec!["chain-first", "chain-second"]);
    let tip = r.queued("gr2x1");
    assert_eq!(
        git(&r.work, &["rev-parse", &format!("{tip}^")]),
        r.main_tip()
    );
}

/// Cause 2: two chains appending stanzas that end alike lose no line of either, and no
/// `merge=union` is left in the work checkout, not even one written before.
#[test]
fn appends_to_a_list_file_keep_every_line_without_union() {
    let r = Round::new();
    move_main(&r, "seed", &[(HOT_TOML, LIST)]);
    let b = r.chain("chain-b", &[(HOT_TOML, &format!("{LIST}{}", stanza("b")))]);
    let c = r.chain("chain-c", &[(HOT_TOML, &format!("{LIST}{}", stanza("c")))]);
    git(
        r.state.parent().unwrap(),
        &[
            "clone",
            "-q",
            r.origin.to_str().unwrap(),
            r.work.to_str().unwrap(),
        ],
    );
    write(
        &r.work.join(".git/info/attributes"),
        &format!("{HOT_TOML} merge=union\n*.bin binary\n"),
    );
    r.summary(&[
        ("chain-b".to_owned(), b, "alice"),
        ("chain-c".to_owned(), c, "bob"),
    ]);
    assert_eq!(r.round("r1"), 0);
    r.land("hr1");
    assert_eq!(
        r.on_main(HOT_TOML),
        format!("{LIST}{}{}", stanza("b"), stanza("c")).trim_end()
    );
    assert_eq!(
        r.read(&r.work.join(".git/info/attributes")),
        "*.bin binary\n*release-permit.toml !merge\n*forge-state.json !merge\n"
    );
}

/// Cause 2 again: the repository itself may declare `union` for its list file; the replay
/// still takes the reviewed blocks whole.
#[test]
fn a_union_attribute_of_the_repository_does_not_reach_list_files() {
    let r = Round::new();
    let union = format!("{HOT_TOML} merge=union\n");
    move_main(&r, "seed", &[(HOT_TOML, LIST), (".gitattributes", &union)]);
    let b = r.chain("chain-b", &[(HOT_TOML, &format!("{LIST}{}", stanza("b")))]);
    let c = r.chain("chain-c", &[(HOT_TOML, &format!("{LIST}{}", stanza("c")))]);
    r.summary(&[
        ("chain-b".to_owned(), b, "alice"),
        ("chain-c".to_owned(), c, "bob"),
    ]);
    assert_eq!(r.round("r1"), 0);
    assert_eq!(r.names("sent"), vec!["chain-b", "chain-c"]);
    r.land("hr1");
    assert_eq!(
        r.on_main(HOT_TOML),
        format!("{LIST}{}{}", stanza("b"), stanza("c")).trim_end()
    );
}

/// Settling a round that has not run marks nothing, so its verdicts are still taken in later.
#[test]
fn settling_a_round_that_handed_nothing_over_marks_nothing() {
    let r = Round::new();
    assert_eq!(r.settle("r1"), 0);
    assert!(!r.state.join("settled").exists());
    let a = r.chain("chain-a", &[("a.nix", "a\n")]);
    r.summary(&[("chain-a".to_owned(), a, "alice")]);
    assert_eq!(r.round("r1"), 0);
    r.reject("gr1x1");
    assert_eq!(r.settle("r1"), 0);
    assert!(r.names("sent").is_empty());
}

/// Cause 3: a red entry's chains each go alone in the next round, the innocent ones land,
/// and the one that is red again is set aside until it has a new tip.
#[test]
fn a_red_entry_is_taken_apart_and_its_red_chain_set_aside() {
    let r = Round::new();
    let a = r.chain("chain-a", &[("a.nix", "a\n")]);
    let red = r.chain("chain-red", &[("red.txt", "red\n")]);
    let z = r.chain("chain-z", &[("z.nix", "z\n")]);
    r.summary(&[
        ("chain-a".to_owned(), a.clone(), "alice"),
        ("chain-red".to_owned(), red, "bob"),
        ("chain-z".to_owned(), z.clone(), "carol"),
    ]);
    assert_eq!(r.round("r1"), 0);
    assert!(r.names("sent").is_empty(), "one red chain, one red entry");

    assert_eq!(r.round("r2"), 0);
    assert_eq!(r.names("sent"), vec!["chain-a", "chain-z"]);
    let out = r.read(&r.state.join("out"));
    assert!(
        out.contains("chain-red\tlocal check failed in gr2x2"),
        "{out}"
    );

    assert_eq!(r.round("r3"), 0);
    let out = r.read(&r.state.join("out"));
    assert!(
        out.contains("chain-red\tset aside: red twice at this tip"),
        "{out}"
    );
    assert_eq!(
        r.read(&r.pushed).lines().count(),
        2,
        "nothing red was pushed"
    );

    // Repaired under the same name, it is a chain like any other.
    let repaired = r.chain("chain-red", &[("fixed.nix", "ok\n")]);
    r.summary(&[("chain-red".to_owned(), repaired, "bob")]);
    assert_eq!(r.round("r4"), 0);
    assert!(r.queued("gr4x1").len() == 40);
}

/// Cause 3, the queue's side: a refused entry of one chain sets it aside, a refused bundle
/// sends each of its chains alone, and a waiting entry settles nothing.
#[test]
fn settle_takes_in_the_queues_verdicts_once() {
    let r = Round::new();
    let a = r.chain(
        "chain-a",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    let b = r.chain("chain-b", &[("b.nix", "b\n")]);
    let c = r.chain("chain-c", &[("c.nix", "c\n")]);
    r.summary(&[
        ("chain-a".to_owned(), a, "alice"),
        ("chain-b".to_owned(), b, "bob"),
        ("chain-c".to_owned(), c, "carol"),
    ]);
    // The list chain is alone in its entry, the two others share one.
    assert_eq!(r.round("r1"), 0);
    let before = r.read(&r.state.join("sent"));
    assert_eq!(r.settle("r1"), 3, "both entries still wait");
    assert_eq!(r.read(&r.state.join("sent")), before);
    assert!(!r.state.join("settled").exists());

    r.reject("hr1");
    r.reject("gr1x1");
    assert_eq!(r.settle("r1"), 0);
    assert!(r.names("sent").is_empty());
    let fails = r.read(&r.state.join("fails"));
    let weight = |name: &str| {
        fails
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split('\t').nth(2))
            .unwrap_or_else(|| panic!("{name} not in {fails}"))
            .to_owned()
    };
    assert_eq!(weight("chain-a"), "2", "alone and refused");
    assert_eq!(weight("chain-b"), "1");
    assert_eq!(weight("chain-c"), "1");
    // Settled once: a restart of the loop counts nothing again.
    assert_eq!(r.settle("r1"), 0);
    assert_eq!(r.read(&r.state.join("fails")), fails);

    assert_eq!(r.round("r2"), 0);
    assert_eq!(r.names("sent"), vec!["chain-b", "chain-c"]);
    assert!(r.queued("gr2x1") != r.queued("gr2x2"));
}

/// A rejection the queue could not judge (or would not land for its own rules) holds its
/// chains at that tip: resubmitting the same tip for ever counts against nobody and again.
#[test]
fn a_held_rejection_holds_its_tip_until_it_changes() {
    for word in ["signature", "time-limit", "no-verdict"] {
        let r = Round::new();
        let a = r.chain("chain-a", &[("a.nix", "a\n")]);
        r.summary(&[("chain-a".to_owned(), a, "alice")]);
        assert_eq!(r.round("r1"), 0);
        r.reject_as("gr1x1", Some(word));
        assert_eq!(r.settle("r1"), 0, "{word}");
        let fails = r.read(&r.state.join("fails"));
        assert!(
            fails
                .lines()
                .any(|l| l.starts_with("chain-a") && l.split('\t').nth(2) == Some("2")),
            "{word}: {fails}"
        );
        let log = r.read(&r.state.join("log"));
        assert!(
            log.contains(&format!("counted against nobody: gr1x1 ({word})")),
            "{word}: {log}"
        );
        // The same tip is not handed over again; a changed tip is.
        assert_eq!(r.round("r2"), 0);
        assert!(r.names("sent").is_empty(), "{word}: {:?}", r.names("sent"));
        let out = r.read(&r.state.join("out"));
        assert!(out.contains("set aside"), "{word}: {out}");
        // The real reason is kept and printed, never said as "red twice".
        if word == "no-verdict" {
            assert!(
                out.contains(
                    "set aside: no verdict at this tip (retry it with cidq qbatch --retry chain-a)"
                ),
                "{out}"
            );
            assert!(!out.contains("red twice"), "{out}");
            // The retry is the command itself, not an edit of its state files: it
            // lifts the exclusion for the same tip and the next round takes it.
            assert_eq!(r.retry(&["chain-a"]), 0, "{word}");
            let kept = r.read(&r.state.join("fails"));
            assert!(
                !kept.lines().any(|l| l.starts_with("chain-a\t")),
                "{word}: {kept}"
            );
            assert_eq!(r.round("r2b"), 0);
            assert_eq!(r.names("sent"), vec!["chain-a"], "{word}");
            return;
        }
        let repaired = r.chain("chain-a", &[("a.nix", "a2\n")]);
        r.summary(&[("chain-a".to_owned(), repaired, "alice")]);
        assert_eq!(r.round("r3"), 0);
        assert_eq!(r.names("sent"), vec!["chain-a"], "{word}");
    }
}

/// Cause 5: what main already holds is said, recorded and not tried again; it is judged
/// against main, not against the entry being built.
#[test]
fn a_chain_already_on_main_is_recorded_and_no_conflict() {
    let r = Round::new();
    move_main(&r, "seed", &[(HOT_TOML, LIST)]);
    let code = r.chain("chain-code", &[("hosts/x.nix", "x = 2;\n")]);
    let list = r.chain(
        "chain-list",
        &[(HOT_TOML, &format!("{LIST}{}", stanza("b")))],
    );
    // Both landed by another way, and the list grew again since.
    move_main(&r, "same-code", &[("hosts/x.nix", "x = 2;\n")]);
    move_main(
        &r,
        "same-list",
        &[(HOT_TOML, &format!("{LIST}{}{}", stanza("b"), stanza("z")))],
    );
    r.summary(&[
        ("chain-code".to_owned(), code, "alice"),
        ("chain-list".to_owned(), list, "bob"),
    ]);
    assert_eq!(r.round("r1"), 0);
    let out = r.read(&r.state.join("out"));
    assert!(out.contains("chain-code\talready in main"), "{out}");
    assert!(out.contains("chain-list\talready in main"), "{out}");
    assert!(!out.contains("conflict"), "{out}");
    assert!(!r.pushed.exists(), "nothing to hand over");
    assert_eq!(
        r.read(&r.state.join("sent")),
        "chain-list\talready-in-main\nchain-code\talready-in-main\n"
    );
}

/// Cause 6: a hand-over that drops twice and then works is one hand-over; one that keeps
/// failing leaves its chains for the next round and counts against nobody.
#[test]
fn a_dropped_hand_over_is_tried_again_and_is_no_verdict() {
    let r = Round::new();
    let a = r.chain("chain-a", &[("a.nix", "a\n")]);
    r.summary(&[("chain-a".to_owned(), a, "alice")]);
    let tries = r.state.parent().unwrap().join("tries");
    let flaky = r.state.parent().unwrap().join("flaky.sh");
    exec(
        &flaky,
        &format!(
            "#!/bin/sh\necho t >> {t}\n[ \"$(wc -l < {t})\" -ge 3 ] || exit 35\nexec {push} \"$@\"\n",
            t = tries.display(),
            push = r.push_stub.display()
        ),
    );
    let mut vars = r.vars();
    vars.insert("QUEUE_QBATCH_PUSH_CMD".into(), flaky.display().to_string());
    let env = |name: &str| vars.get(name).cloned();
    assert_eq!(cidq::qbatch::run(&env, "r1", false, NOW), 0);
    assert_eq!(r.read(&tries).lines().count(), 3);
    assert_eq!(r.names("sent"), vec!["chain-a"]);

    let b = r.chain("chain-b", &[("b.nix", "b\n")]);
    r.summary(&[("chain-b".to_owned(), b, "bob")]);
    vars.insert("QUEUE_QBATCH_PUSH_CMD".into(), "false".to_owned());
    let env = |name: &str| vars.get(name).cloned();
    assert_eq!(cidq::qbatch::run(&env, "r2", false, NOW), 0);
    assert!(r.read(&r.state.join("refs")).contains("gr2x1\t"));
    assert_eq!(r.names("sent"), vec!["chain-a"]);
    assert_eq!(r.settle("r2"), 0, "nothing of round r2 was queued");
    assert!(!r.state.join("fails").exists() || r.read(&r.state.join("fails")).is_empty());
}

/// The queue also refuses an entry because main or another entry moved under it: only the
/// reason it writes says whether the fault is in the change.
#[test]
fn a_rejection_counts_only_for_a_reason_in_the_change() {
    for word in [
        Some("signed-paths"),
        Some("conflict"),
        Some("generator"),
        Some("new-word"),
    ] {
        let r = Round::new();
        let a = r.chain("chain-a", &[("a.nix", "a\n")]);
        r.summary(&[("chain-a".to_owned(), a, "alice")]);
        assert_eq!(r.round("r1"), 0);
        move_main(&r, "other", &[("other.nix", "o\n")]);
        r.reject_as("gr1x1", word);
        // The work checkout is made anew: the refused tip is not in it.
        fs::remove_dir_all(&r.work).unwrap();
        git(
            r.state.as_path(),
            &["clone", "-q", r.origin.to_str().unwrap(), "work"],
        );
        assert_eq!(r.settle("r1"), 0, "{word:?}");
        assert!(r.read(&r.state.join("fails")).is_empty(), "{word:?}");
        let log = r.read(&r.state.join("log"));
        let why = word.unwrap_or("no reason written");
        assert!(
            log.contains(&format!("counted against nobody: gr1x1 ({why})")),
            "{log}"
        );
        assert_eq!(r.round("r2"), 0);
        assert_eq!(r.names("sent"), vec!["chain-a"], "{word:?}");
    }
}

/// A batch lane which is the generator lane is refused at start, by the round and by the settling.
#[test]
fn the_generator_lane_is_no_batch_lane() {
    let r = Round::new();
    let a = r.chain("chain-a", &[("a.nix", "a\n")]);
    r.summary(&[("chain-a".to_owned(), a, "alice")]);
    let lane = r.vars()["QUEUE_QBATCH_LANE"].clone();
    let exit = |generator: &str, settle: bool| {
        let mut vars = r.vars();
        vars.insert("QUEUE_GENERATOR_LANE".to_owned(), generator.to_owned());
        let get = move |name: &str| vars.get(name).cloned();
        if settle {
            cidq::qbatch::settle(&get, "r1")
        } else {
            cidq::qbatch::run(&get, "r1", false, NOW)
        }
    };
    for generator in [lane.clone(), format!("{lane}/")] {
        assert_eq!(exit(&generator, false), 2, "{generator}");
        assert_eq!(exit(&generator, true), 2, "{generator}");
    }
    assert!(r.names("sent").is_empty(), "nothing was handed over");
    assert_eq!(exit(&format!("{lane}x"), false), 0, "another lane");
    assert_eq!(r.names("sent"), vec!["chain-a"]);
}

/// A check which does not judge is no verdict: nothing is counted and the round says so.
#[test]
fn a_check_that_cannot_run_counts_against_nobody() {
    let r = Round::new();
    let a = r.chain("chain-a", &[("a.nix", "a\n")]);
    r.summary(&[("chain-a".to_owned(), a, "alice")]);
    let plain = r.state.parent().unwrap().join("not-executable");
    write(&plain, "#!/bin/sh\n");
    let killed = r.state.parent().unwrap().join("killed");
    exec(&killed, "#!/bin/sh\nkill -KILL $$\n");
    let checks = [
        "/nonexistent/check".to_owned(),
        plain.display().to_string(),
        killed.display().to_string(),
        "exit 200 #".to_owned(),
    ];
    for (n, check) in checks.into_iter().enumerate() {
        let mut vars = r.vars();
        vars.insert("QUEUE_QBATCH_CHECK_CMD".to_owned(), check);
        let get = move |name: &str| vars.get(name).cloned();
        assert_eq!(cidq::qbatch::run(&get, &format!("b{n}"), false, NOW), 1);
    }
    assert!(r.read(&r.state.join("fails")).is_empty());
    assert!(r.names("sent").is_empty());
    assert_eq!(r.round("r1"), 0);
    assert_eq!(r.names("sent"), vec!["chain-a"]);
}

/// While main itself is red no chain is at fault, and the chain which repairs main passes.
#[test]
fn a_red_main_counts_against_nobody() {
    let r = Round::new();
    move_main(&r, "seed", &[("red.txt", "red\n")]);
    let a = r.chain("chain-a", &[("a.nix", "a\n")]);
    r.summary(&[("chain-a".to_owned(), a.clone(), "alice")]);
    assert_eq!(r.round("r1"), 0);
    assert_eq!(r.round("r2"), 0);
    assert!(r.read(&r.state.join("fails")).is_empty());
    assert!(r.names("sent").is_empty());
    let out = r.read(&r.state.join("out"));
    assert!(out.contains("but main is red too"), "{out}");

    let repair = r.chain("chain-repair", &[("z.nix", "z\n")]);
    git(
        &r.chains.join("chain-repair").join("repo"),
        &["rm", "-q", "red.txt"],
    );
    git(
        &r.chains.join("chain-repair").join("repo"),
        &["commit", "-q", "--amend", "--no-edit"],
    );
    let repaired = git(
        &r.chains.join("chain-repair").join("repo"),
        &["rev-parse", "HEAD"],
    );
    assert_ne!(repair, repaired);
    r.summary(&[("chain-repair".to_owned(), repaired, "bob")]);
    assert_eq!(r.round("r3"), 0);
    assert_eq!(r.names("sent"), vec!["chain-repair"]);
}

/// A check which is red for everything says nothing about the chain: it runs again on the same main.
#[test]
fn a_red_with_main_red_too_is_checked_again_on_the_same_main() {
    let r = Round::new();
    let tip = r.chain("chain-one", &[("one.nix", "x = 1;\n")]);
    r.summary(&[("chain-one".to_owned(), tip, "bob")]);
    let ill = r.state.parent().unwrap().join("ill");
    let stub = r.state.parent().unwrap().join("ill-check.sh");
    exec(&stub, &format!("#!/bin/sh\n[ ! -e {} ]\n", ill.display()));
    let mut vars = r.vars();
    vars.insert(
        "QUEUE_QBATCH_CHECK_CMD".to_owned(),
        stub.display().to_string(),
    );
    let env = move |name: &str| vars.get(name).cloned();
    write(&ill, "");
    let main = r.main_tip();
    assert_eq!(cidq::qbatch::run(&env, "1", false, NOW), 0);
    assert!(r.names("sent").is_empty());
    fs::remove_file(&ill).unwrap();
    assert_eq!(cidq::qbatch::run(&env, "2", false, NOW), 0);
    assert_eq!(r.main_tip(), main);
    assert_eq!(r.names("sent"), ["chain-one"]);
}

/// A red on an entry of one chain is not asked for again while main and the chain stand: the
/// check does not run a second time. A new main is new sources.
#[test]
fn a_red_chain_alone_is_checked_again_only_on_a_new_main() {
    let r = Round::new();
    let red = r.chain("chain-red", &[("red.txt", "red\n")]);
    r.summary(&[("chain-red".to_owned(), red, "bob")]);
    let checked = |tag: &str| r.state.join(format!("check.{tag}.log")).exists();
    assert_eq!(r.round("r1"), 0);
    assert!(checked("gr1x1"));

    assert_eq!(r.round("r2"), 0);
    assert!(!checked("gr2x1"), "the same sources were checked again");
    let out = r.read(&r.state.join("out"));
    assert!(
        out.contains("chain-red\tred on this main: not checked again"),
        "{out}"
    );
    assert_eq!(
        r.read(&r.state.join("fails")).lines().count(),
        1,
        "counted once"
    );

    move_main(&r, "seed", &[("other.nix", "1\n")]);
    assert_eq!(r.round("r3"), 0);
    assert!(checked("gr3x1"), "a new main was not checked");
    assert_eq!(r.round("r4"), 0);
    let out = r.read(&r.state.join("out"));
    assert!(
        out.contains("chain-red\tset aside: red twice at this tip"),
        "{out}"
    );
}

/// Another lane's entry, not landed yet, appends to the same list: the queue refuses ours.
/// The chain waits for that entry instead of being handed over into the same conflict.
#[test]
fn a_chain_waits_while_the_entry_it_conflicts_with_is_queued() {
    for lands in [true, false] {
        let r = Round::new();
        move_main(&r, "seed", &[(HOT_TOML, LIST)]);
        let b = r.chain("chain-b", &[(HOT_TOML, &format!("{LIST}{}", stanza("b")))]);
        let c = r.chain("chain-c", &[("c.nix", "c\n")]);
        r.summary(&[("chain-b".to_owned(), b, "alice")]);
        assert_eq!(r.round("r1"), 0);

        // The other lane's entry, on the same main; and main moves under both.
        let other = r.chain(
            "chain-o",
            &[(HOT_TOML, &format!("{LIST}{}", stanza("other")))],
        );
        let source = r.chains.join("chain-o").join("repo");
        let origin = r.origin.to_str().unwrap();
        git(
            &source,
            &[
                "push",
                "-q",
                origin,
                &format!("{other}:refs/heads/queue/else/x1"),
            ],
        );
        r.reject_as("hr1", Some("conflict"));
        assert_eq!(r.settle("r1"), 0);

        // A chain that shares nothing with that entry goes on.
        let b = git(
            &r.chains.join("chain-b").join("repo"),
            &["rev-parse", "HEAD"],
        );
        r.summary(&[
            ("chain-b".to_owned(), b, "alice"),
            ("chain-c".to_owned(), c, "carol"),
        ]);
        assert_eq!(r.round("r2"), 0);
        assert_eq!(r.names("sent"), vec!["chain-c"]);
        let out = r.read(&r.state.join("out"));
        assert!(
            out.contains("chain-b\theld: waits until refs/heads/queue/else/x1"),
            "{out}"
        );

        // It lands, or it is refused.
        if lands {
            git(&source, &["push", "-q", origin, &format!("{other}:main")]);
        }
        git(&r.origin, &["update-ref", "-d", "refs/heads/queue/else/x1"]);
        assert_eq!(r.round("r3"), 0);
        assert_eq!(r.names("sent"), vec!["chain-c", "chain-b"], "{lands}");
        assert!(r.read(&r.state.join("held")).is_empty());
    }
}

fn check_of_the_repository(r: &Round) -> impl Fn(&str) -> Option<String> {
    let mut vars = r.vars();
    vars.insert(
        "QUEUE_QBATCH_CHECK_CMD".to_owned(),
        "sh -c 'exec \"$1/ci/check.sh\"' --".to_owned(),
    );
    move |name: &str| vars.get(name).cloned()
}

/// A change which breaks the repository's own check (here: takes its execute bit), beside a good one.
#[test]
fn a_change_that_breaks_the_check_is_set_aside() {
    let r = Round::new();
    let seed = r.chains.join("seed").join("repo");
    move_main(&r, "seed", &[("ci/check.sh", "#!/bin/sh\nexit 0\n")]);
    fs::set_permissions(seed.join("ci/check.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    git(&seed, &["commit", "-qam", "exec"]);
    git(
        &seed,
        &["push", "-q", r.origin.to_str().unwrap(), "HEAD:main"],
    );
    r.chain("chain-bad", &[("bad.nix", "b\n")]);
    let src = r.chains.join("chain-bad").join("repo");
    fs::set_permissions(src.join("ci/check.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    git(&src, &["commit", "-qa", "--amend", "--no-edit"]);
    let bad = git(&src, &["rev-parse", "HEAD"]);
    let good = r.chain("chain-good", &[("good.nix", "g\n")]);
    r.summary(&[
        ("chain-bad".to_owned(), bad, "alice"),
        ("chain-good".to_owned(), good, "bob"),
    ]);
    let get = check_of_the_repository(&r);
    for n in 1..=4 {
        cidq::qbatch::run(&get, &format!("r{n}"), false, NOW);
    }
    assert_eq!(
        r.names("sent"),
        vec!["chain-good"],
        "the good chain gets through"
    );
}

/// A queue which writes no reasons, and a change it always finds red.
#[test]
fn a_queue_without_reasons_does_not_get_a_red_change_for_ever() {
    let r = Round::new();
    let a = r.chain("chain-a", &[("a.nix", "a\n")]);
    r.summary(&[("chain-a".to_owned(), a, "alice")]);
    let mut handed = 0;
    for n in 1..=8 {
        assert_eq!(r.round(&format!("r{n}")), 0);
        if r.names("sent").is_empty() {
            break;
        }
        handed += 1;
        r.reject_as(&format!("gr{n}x1"), None);
        assert_eq!(r.settle(&format!("r{n}")), 0);
    }
    assert!(handed <= 3, "handed over {handed} times");
}

/// The same tip refused as a conflict first and as red later, main unmoved.
#[test]
fn red_after_conflict_on_the_same_tip_counts() {
    let r = Round::new();
    let a = r.chain("chain-a", &[("a.nix", "a\n")]);
    r.summary(&[("chain-a".to_owned(), a, "alice")]);
    assert_eq!(r.round("r1"), 0);
    r.reject_as("gr1x1", Some("conflict"));
    assert_eq!(r.settle("r1"), 0);
    let mut handed = 0;
    for n in 2..=8 {
        assert_eq!(r.round(&format!("r{n}")), 0);
        if r.names("sent").is_empty() {
            break;
        }
        handed += 1;
        r.reject(&format!("gr{n}x1"));
        assert_eq!(r.settle(&format!("r{n}")), 0);
    }
    assert!(handed <= 2, "handed over {handed} times");
}

/// A `skip` line may name several chains: retrying one removes only that
/// chain from the line, the others stay skipped.
#[test]
fn retry_removes_only_the_named_chain_from_a_shared_skip_line() {
    let r = Round::new();
    let a = r.chain("chain-a", &[("a.nix", "a\n")]);
    let b = r.chain("chain-b", &[("b.nix", "b\n")]);
    r.summary(&[
        ("chain-a".to_owned(), a, "alice"),
        ("chain-b".to_owned(), b, "bob"),
    ]);
    // Both chains held: one shared skip line naming both, as a hand-written
    // skip file does.
    write(&r.state.join("skip"), "chain-a chain-b\n");
    write(
        &r.state.join("fails"),
        "chain-a\tx\t2\tsettle:r1:no-verdict\nchain-b\ty\t2\tsettle:r1:no-verdict\n",
    );
    assert_eq!(r.retry(&["chain-a"]), 0);
    let skip = r.read(&r.state.join("skip"));
    assert_eq!(
        skip, "chain-b\n",
        "only chain-a left the shared line: {skip:?}"
    );
    let fails = r.read(&r.state.join("fails"));
    assert!(!fails.contains("chain-a"), "chain-a lifted: {fails}");
    assert!(fails.contains("chain-b"), "chain-b still held: {fails}");
    // And the next round takes chain-a's tip again, not chain-b's.
    assert_eq!(r.round("r2"), 0);
    let sent = r.names("sent");
    assert!(sent.contains(&"chain-a".to_owned()), "{sent:?}");
    assert!(!sent.contains(&"chain-b".to_owned()), "{sent:?}");
}
