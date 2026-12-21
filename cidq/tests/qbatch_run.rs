//! `cidq::qbatch` run: the `h`/`m`/`g` grouping, the `--dry-classify` half, and the whole
//! round over real git with fake injected commands. The runner suite is a stub script echoing
//! `runner-suite: job render exit 0`; the no-home-names check runs `nix build …` in the work
//! checkout, so the test PATH-shadows a `nix` stub that exits 0 through the driver's own
//! environment (the `PATH` the `get` closure reports — a stub only, no real nix is invoked, and
//! the test process's own `PATH` is never mutated); the hand-over push command appends
//! `<tag> <tip>` to a file. The clone origin is a local bare repository. Every test names its
//! outcome.

use cidq::qbatch::{group_entries, utc_label, Candidate, Kind};
use std::collections::HashMap;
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
        ipmi: false,
    }
}

// ---------- 1. pure grouping ----------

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
    let got = group_entries(&cands, "r9", 6);
    assert_eq!(
        got,
        vec![
            (
                "hr9".to_owned(),
                "main".to_owned(),
                vec!["h0".to_owned(), "h1".to_owned()]
            ),
            (
                "mr9x1".to_owned(),
                "h".to_owned(),
                (0..6).map(|i| format!("m{i}")).collect::<Vec<_>>()
            ),
            ("mr9x2".to_owned(), "h".to_owned(), vec!["m6".to_owned()]),
            (
                "gr9x1".to_owned(),
                "main".to_owned(),
                (0..6).map(|i| format!("g{i}")).collect::<Vec<_>>()
            ),
            ("gr9x2".to_owned(), "main".to_owned(), vec!["g6".to_owned()]),
        ]
    );
    // Empty kinds produce no entries.
    assert!(group_entries(&[], "r9", 6).is_empty());
    assert_eq!(
        group_entries(&[cand("only", Kind::G)], "r9", 6),
        vec![(
            "gr9x1".to_owned(),
            "main".to_owned(),
            vec!["only".to_owned()]
        )]
    );
    // The UTC label the driver stamps, by days-from-civil.
    assert_eq!(utc_label(0), "1970-01-01T00:00:00Z");
    assert_eq!(utc_label(1704067200), "2024-01-01T00:00:00Z");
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
    suite: PathBuf,
    stubbin: PathBuf,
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
        let work = state.join("infra");
        let verdicts = root.join("verdicts.txt");
        let pushed = root.join("pushed.txt");

        // Fake runner suite: green render, unless the entry tip's tree carries the
        // marker file the red test plants (`red.txt`), in which case render fails.
        let suite = root.join("runner-suite-stub.sh");
        exec(
            &suite,
            "#!/bin/sh\n\
             if [ -f \"$1/red.txt\" ]; then echo 'runner-suite: job render exit 1'; else echo 'runner-suite: job render exit 0'; fi\n",
        );
        // The fake push command: the driver runs it as `sh -c '<cmd> "$1" "$2"' -- <tag>
        // <tip>`, so the stub script receives the tag and tip as its own "$1" "$2".
        let push_stub = root.join("push-stub.sh");
        exec(
            &push_stub,
            &format!(
                "#!/bin/sh\nprintf '%s %s\\n' \"$1\" \"$2\" >> {}\n",
                pushed.display()
            ),
        );
        // The nix build runs in the work checkout; PATH-shadow a nix that exits 0 through
        // the driver's environment (`PATH` from the `get` closure, applied by the driver to
        // the child it spawns) — the test process's own PATH is never mutated, so parallel
        // tests cannot interfere.
        let stubbin = root.join("stubbin");
        exec(&stubbin.join("nix"), "#!/bin/sh\nexit 0\n");

        Self {
            _dir: dir,
            chains,
            state,
            work,
            origin,
            verdicts,
            pushed,
            push_stub,
            suite,
            stubbin,
        }
    }

    /// One chain under `chains`: a source checkout branched from the bare origin's start,
    /// with `changes` applied in one commit. Returns its tip.
    fn chain(&self, name: &str, reviewer: &str, changes: &[(&str, &str)]) -> String {
        let src = self.chains.join(name).join("infra-corbet-ch");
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
        let _ = reviewer;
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

    /// The environment closure of the driver: real git identity env (so the work checkout
    /// the program clones carries the test's identity through its config files), the stubs,
    /// and the state paths. `QUEUE_QBATCH_HOT` is left unset, so the driver runs with the
    /// bare default suffixes and the nested `configs/forge/release-permit.toml` must be
    /// resolved by suffix — the masking full-path form is gone.
    fn env(&self) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = [
            (
                "QUEUE_QBATCH_CHAINS",
                self.chains.to_string_lossy().into_owned(),
            ),
            (
                "QUEUE_QBATCH_STATE",
                self.state.to_string_lossy().into_owned(),
            ),
            (
                "QUEUE_QBATCH_VERDICTS_FILE",
                self.verdicts.to_string_lossy().into_owned(),
            ),
            (
                "QUEUE_QBATCH_PUSH_CMD",
                self.push_stub.to_string_lossy().into_owned(),
            ),
            (
                "QUEUE_QBATCH_RUNNER_SUITE",
                self.suite.to_string_lossy().into_owned(),
            ),
            (
                "QUEUE_QBATCH_CLONE_URL",
                self.origin.to_string_lossy().into_owned(),
            ),
            ("QUEUE_QBATCH_SIGN", "0".to_owned()),
            ("QUEUE_QBATCH_REPO", "test/repo".to_owned()),
            ("QUEUE_GIT_NAME", "t".to_owned()),
            ("QUEUE_GIT_EMAIL", "t@invalid".to_owned()),
            ("HOME", "/nonexistent".to_owned()),
            (
                "PATH",
                format!(
                    "{}:{}",
                    self.stubbin.display(),
                    std::env::var_os("PATH").unwrap().to_string_lossy()
                ),
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        move |name| m.get(name).cloned()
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
        "alice",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    let tm = r.chain(
        "chain-mixed",
        "bob",
        &[
            (
                HOT_TOML,
                "[rules]\npermit = 1\nmode = \"base\"\nentry_m = true\n",
            ),
            ("hosts/x.nix", "x = 2;\n"),
        ],
    );
    let tg = r.chain("chain-other", "carol", &[("hosts/y.nix", "y = 2;\n")]);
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
fn round_pushes_h_m_g_stacked_with_verdicts_sent_and_refs() {
    let r = Round::new();
    let th = r.chain(
        "chain-hot",
        "alice",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    let tm = r.chain(
        "chain-mixed",
        "bob",
        &[
            (
                HOT_TOML,
                "[rules]\npermit = 1\nmode = \"base\"\nentry_m = true\n",
            ),
            ("hosts/x.nix", "x = 2;\n"),
        ],
    );
    let tg = r.chain("chain-other", "carol", &[("hosts/y.nix", "y = 2;\n")]);
    r.summary(&[
        ("chain-hot".to_owned(), th.clone(), "alice"),
        ("chain-mixed".to_owned(), tm.clone(), "bob"),
        ("chain-other".to_owned(), tg.clone(), "carol"),
    ]);
    let env = r.env();
    let code = cidq::qbatch::run(&env, "r1", false, NOW);
    assert_eq!(code, 0);

    let pushed = r.read(&r.pushed);
    let rows: Vec<Vec<&str>> = pushed
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(rows.len(), 3, "pushed: {pushed}");
    let tip_of = |tag: &str| -> String {
        rows.iter()
            .find(|row| row[0] == tag)
            .unwrap_or_else(|| panic!("no {tag} row in {pushed}"))[1]
            .to_owned()
    };
    let (ht, mt, gt) = (tip_of("hr1"), tip_of("mr1x1"), tip_of("gr1x1"));
    let parent = |sha: &str| git(&r.work, &["rev-parse", &format!("{sha}^")]);
    assert_eq!(parent(&ht), r.main_tip(), "h starts on origin/main");
    assert_eq!(parent(&mt), ht, "m is stacked on h's tip");
    assert_eq!(parent(&gt), r.main_tip(), "g is independent on origin/main");

    let verdicts = r.read(&r.verdicts);
    assert_eq!(verdicts.lines().count(), 3, "verdicts: {verdicts}");
    for (sha, who, tip) in [(&ht, "alice", &th), (&mt, "bob", &tm), (&gt, "carol", &tg)] {
        let line = format!("LAND test/repo {sha} {who}-samelines-{} {NOW}", &tip[..8]);
        assert!(verdicts.contains(&line), "missing {line} in {verdicts}");
    }

    let sent = r.read(&r.state.join("sent"));
    for (name, tag) in [
        ("chain-hot", "hr1"),
        ("chain-mixed", "mr1x1"),
        ("chain-other", "gr1x1"),
    ] {
        assert!(
            sent.contains(&format!("{name}\t{tag}")),
            "sent missing {name}: {sent}"
        );
    }
    let refs = r.read(&r.state.join("refs"));
    for tag in ["hr1", "mr1x1", "gr1x1"] {
        assert!(
            refs.contains(&format!("{tag}\t")),
            "refs missing {tag}: {refs}"
        );
    }
    assert!(refs.contains("\t0\t"), "a rc 0 refs row: {refs}");
    // The work branch is left at the last entry's tip.
    assert_eq!(git(&r.work, &["rev-parse", "HEAD"]), gt);
}

// ---------- 4. one entry red ----------

#[test]
fn a_red_m_entry_logs_out_and_is_never_pushed_or_recorded() {
    let r = Round::new();
    let th = r.chain(
        "chain-hot",
        "alice",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    let tm = r.chain(
        "chain-mixed",
        "bob",
        &[
            (
                HOT_TOML,
                "[rules]\npermit = 1\nmode = \"base\"\nentry_m = true\n",
            ),
            ("hosts/x.nix", "x = 2;\nred = true;\n"),
            ("red.txt", "red\n"),
        ],
    );
    let tg = r.chain("chain-other", "carol", &[("hosts/y.nix", "y = 2;\n")]);
    r.summary(&[
        ("chain-hot".to_owned(), th, "alice"),
        ("chain-mixed".to_owned(), tm, "bob"),
        ("chain-other".to_owned(), tg, "carol"),
    ]);
    let env = r.env();
    let code = cidq::qbatch::run(&env, "r1", false, NOW);
    assert_eq!(code, 0);

    let pushed = r.read(&r.pushed);
    assert!(pushed.contains("hr1 "), "h pushed: {pushed}");
    assert!(pushed.contains("gr1x1 "), "g pushed: {pushed}");
    assert!(!pushed.contains("mr1x1"), "m never pushed: {pushed}");

    let out = r.read(&r.state.join("out"));
    assert!(
        out.contains("chain-mixed\tlocal check failed in mr1x1"),
        "out: {out}"
    );
    let verdicts = r.read(&r.verdicts);
    assert!(
        !verdicts.contains("bob-samelines-"),
        "no m verdict: {verdicts}"
    );
    assert!(verdicts.contains("alice-samelines-"));
    assert!(verdicts.contains("carol-samelines-"));
    let sent = r.read(&r.state.join("sent"));
    assert!(!sent.contains("chain-mixed"), "sent: {sent}");
    assert!(sent.contains("chain-hot\t") && sent.contains("chain-other\t"));
    let refs = r.read(&r.state.join("refs"));
    assert!(!refs.contains("mr1x1"), "refs: {refs}");
}

// ---------- 5. replay conflict inside an entry ----------

#[test]
fn a_replay_conflict_abandons_its_entry_and_the_round_completes() {
    let r = Round::new();
    // Two other chains both rewrite hosts/x.nix from the same base: the second conflicts
    // with the first inside the g entry, which is abandoned; h still lands.
    let th = r.chain(
        "chain-hot",
        "alice",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    let t1 = r.chain("chain-first", "bob", &[("hosts/x.nix", "x = 2;\n")]);
    let t2 = r.chain("chain-second", "carol", &[("hosts/x.nix", "x = 3;\n")]);
    r.summary(&[
        ("chain-hot".to_owned(), th, "alice"),
        ("chain-first".to_owned(), t1, "bob"),
        ("chain-second".to_owned(), t2, "carol"),
    ]);
    let env = r.env();
    let code = cidq::qbatch::run(&env, "r1", false, NOW);
    assert_eq!(code, 0);

    let out = r.read(&r.state.join("out"));
    assert!(out.contains("chain-second\tconflict"), "out: {out}");
    let pushed = r.read(&r.pushed);
    assert!(pushed.contains("hr1 "), "h pushed: {pushed}");
    assert!(
        !pushed.contains("gr1x1"),
        "the g entry is abandoned: {pushed}"
    );
    let verdicts = r.read(&r.verdicts);
    assert!(verdicts.contains("alice-samelines-"));
    assert!(!verdicts.contains("bob-samelines-"));
    let sent = r.read(&r.state.join("sent"));
    assert!(sent.contains("chain-hot\t"));
    assert!(!sent.contains("chain-first"));
}

#[test]
fn a_duplicate_ready_line_replays_once_and_a_space_separated_skip_excludes() {
    let r = Round::new();
    let th = r.chain(
        "chain-hot",
        "alice",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    let tg = r.chain("chain-other", "carol", &[("hosts/y.nix", "y = 2;\n")]);
    let ts = r.chain("chain-skipme", "dave", &[("hosts/x.nix", "x = 9;\n")]);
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
fn a_replay_failure_logs_every_name_of_the_abandoned_entry() {
    let r = Round::new();
    // Two other chains both rewrite hosts/x.nix from the same base: the second conflicts,
    // the g entry is abandoned, and BOTH names are logged in `out` with the entry's reason.
    let t1 = r.chain("chain-first", "bob", &[("hosts/x.nix", "x = 2;\n")]);
    let t2 = r.chain("chain-second", "carol", &[("hosts/x.nix", "x = 3;\n")]);
    r.summary(&[
        ("chain-first".to_owned(), t1, "bob"),
        ("chain-second".to_owned(), t2, "carol"),
    ]);
    let env = r.env();
    let code = cidq::qbatch::run(&env, "r1", false, NOW);
    assert_eq!(code, 0);
    let out = r.read(&r.state.join("out"));
    assert!(out.contains("chain-second\tconflict"), "out: {out}");
    assert!(out.contains("chain-first\tconflict"), "out: {out}");
    assert!(!r.pushed.exists() || !r.read(&r.pushed).contains("gr1x1"));
    let sent = r.read(&r.state.join("sent"));
    assert!(!sent.contains("chain-first"), "sent: {sent}");
}

#[test]
fn a_forge_with_a_scheme_derives_a_single_scheme_clone_url() {
    let r = Round::new();
    let th = r.chain(
        "chain-hot",
        "alice",
        &[(HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n")],
    );
    r.summary(&[("chain-hot".to_owned(), th, "alice")]);
    // No QUEUE_QBATCH_CLONE_URL: the URL derives from QUEUE_FORGE + repo. With a scheme the
    // derivation must not prepend a second one (`https://https://…` never clones).
    let mut m: HashMap<String, String> = [
        (
            "QUEUE_QBATCH_CHAINS",
            r.chains.to_string_lossy().into_owned(),
        ),
        ("QUEUE_QBATCH_STATE", r.state.to_string_lossy().into_owned()),
        (
            "QUEUE_QBATCH_VERDICTS_FILE",
            r.verdicts.to_string_lossy().into_owned(),
        ),
        (
            "QUEUE_QBATCH_PUSH_CMD",
            r.push_stub.to_string_lossy().into_owned(),
        ),
        (
            "QUEUE_QBATCH_RUNNER_SUITE",
            r.suite.to_string_lossy().into_owned(),
        ),
        ("QUEUE_QBATCH_SIGN", "0".to_owned()),
        ("QUEUE_QBATCH_REPO", "test/repo".to_owned()),
        ("QUEUE_GIT_NAME", "t".to_owned()),
        ("QUEUE_GIT_EMAIL", "t@invalid".to_owned()),
        (
            "PATH",
            format!(
                "{}:{}",
                r.stubbin.display(),
                std::env::var_os("PATH").unwrap().to_string_lossy()
            ),
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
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
        "alice",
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
