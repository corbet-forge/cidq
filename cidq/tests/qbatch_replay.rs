//! `cidq::qbatch` replay: reviewed chains cherry-picked onto a work checkout with the
//! same-lines proof, the union merge for list files, the parse check, the signing check and
//! the verdict lines. Every test names its outcome: the refusal kind, HEAD and the tree.

use cidq::gitproc::Git;
use cidq::qbatch::{
    classify, load_candidates, prepare_union, replay_one, same_lines, Config, Kind, ReplayConfig,
    ReplayError,
};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const NOW: &str = "2026-12-21T00:00:00Z";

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

/// A work checkout (whose Git carries the same identity env as the test git calls, so a
/// replay's commits are the test's commits) and one source checkout per candidate chain.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
    work_git: Git,
    start: String,
}

const HOT_TOML: &str = "configs/forge/release-permit.toml";
const BASE_TOML: &str = "[rules]\npermit = 1\nmode = \"base\"\n";

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["config", "commit.gpgsign", "false"]);
        write(&work.join(HOT_TOML), BASE_TOML);
        write(&work.join("forge-state.json"), "{\"v\": 1}\n");
        write(&work.join("hosts/x.nix"), "x = 1;\n");
        write(&work.join("hosts/y.nix"), "y = 1;\n");
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "start"]);
        let start = git(&work, &["rev-parse", "HEAD"]);
        let work_git = Git::in_dir(&work)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@invalid")
            .env("LC_ALL", "C");
        Self {
            root: dir.path().to_owned(),
            _dir: dir,
            work,
            work_git,
            start,
        }
    }

    fn head(&self) -> String {
        git(&self.work, &["rev-parse", "HEAD"])
    }

    fn clean(&self) -> bool {
        git(&self.work, &["status", "--porcelain"]).is_empty()
    }

    /// A source checkout sharing the work history, with `commits` of (path, text) applied in
    /// order on successive commits above the start. Returns (base, tip, source_dir).
    fn source(&self, name: &str, commits: &[Vec<(&str, &str)>]) -> (String, String, PathBuf) {
        let src = self.root.join(name);
        fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "main"]);
        git(&src, &["config", "commit.gpgsign", "false"]);
        // Clone the work tree content by copying the start commit over: the fixture's first
        // commit (the chains branch from where the work checkout began, not from wherever
        // an earlier replay has since taken it).
        let start = self.start.clone();
        git(&src, &["fetch", "-q", self.work.to_str().unwrap(), &start]);
        git(&src, &["checkout", "-q", &start]);
        let base = git(&src, &["rev-parse", "HEAD"]);
        for (i, changes) in commits.iter().enumerate() {
            for (path, text) in changes {
                write(&src.join(path), text);
            }
            git(&src, &["add", "-A"]);
            git(
                &src,
                &["commit", "-q", "--allow-empty", "-m", &format!("c{i}")],
            );
        }
        let tip = git(&src, &["rev-parse", "HEAD"]);
        (base, tip, src)
    }

    /// The replay candidate for a chain made by [`Fixture::source`], with its real fingerprint.
    fn candidate(
        &self,
        name: &str,
        base: &str,
        tip: &str,
        src: &Path,
        reviewer: &str,
    ) -> cidq::qbatch::Candidate {
        let files: Vec<String> = git(src, &["diff", "--name-only", &format!("{base}..{tip}")])
            .lines()
            .map(str::to_owned)
            .filter(|l| !l.is_empty())
            .collect();
        let diff = git(src, &["diff", &format!("{base}..{tip}")]);
        cidq::qbatch::Candidate {
            kind: classify(
                &files,
                &[HOT_TOML.to_owned(), "forge-state.json".to_owned()],
            ),
            lines: same_lines(&diff),
            ipmi: diff.contains("ipmi"),
            name: name.to_owned(),
            tip: tip.to_owned(),
            reviewer: reviewer.to_owned(),
            base: base.to_owned(),
            source_dir: src.to_owned(),
            files,
        }
    }
}

fn cfg(sign: bool) -> Config {
    Config {
        chains_dir: PathBuf::from("/nonexistent/chains"),
        source_dir_name: "infra-corbet-ch".to_owned(),
        group: 6,
        hot_suffixes: vec![HOT_TOML.to_owned(), "forge-state.json".to_owned()],
        sign,
        ..Default::default()
    }
}

fn rcfg() -> ReplayConfig {
    ReplayConfig::defaults()
}

// ---------- ReplayConfig (through from_env) ----------

#[test]
fn replay_config_defaults_and_env_overrides() {
    let r = ReplayConfig::from_env(&|_name: &str| None);
    assert_eq!(r.repo, "corbet-infra/infra-corbet-ch");
    assert_eq!(
        r.ipmi_trailer,
        "Srv-Allow-Units: ^ipmi\\-metrics\\.service$"
    );

    let r = ReplayConfig::from_env(&|name: &str| match name {
        "QUEUE_QBATCH_REPO" => Some("example/repo".into()),
        "QUEUE_QBATCH_IPMI_TRAILER" => Some("Allow: x".into()),
        _ => None,
    });
    assert_eq!(r.repo, "example/repo");
    assert_eq!(r.ipmi_trailer, "Allow: x");

    // An empty value falls back to the default, as Config::from_env does for its strings.
    let r = ReplayConfig::from_env(&|name: &str| match name {
        "QUEUE_QBATCH_REPO" => Some("  ".into()),
        _ => None,
    });
    assert_eq!(r.repo, "corbet-infra/infra-corbet-ch");
}

// ---------- prepare_union ----------

#[test]
fn prepare_union_lists_each_present_hot_file_once() {
    let f = Fixture::new();
    let hot = vec![HOT_TOML.to_owned(), "absent.toml".to_owned()];
    assert_eq!(prepare_union(&f.work_git, &hot), 0);
    let attrs = fs::read_to_string(f.work.join(".git/info/attributes")).unwrap();
    assert_eq!(attrs, format!("{HOT_TOML} merge=union\n"));
    // A second call does not list it twice.
    assert_eq!(prepare_union(&f.work_git, &hot), 0);
    let attrs = fs::read_to_string(f.work.join(".git/info/attributes")).unwrap();
    assert_eq!(attrs, format!("{HOT_TOML} merge=union\n"));
    assert_eq!(f.head(), f.head());
    assert!(f.clean());
}

#[test]
fn prepare_union_matches_nested_files_by_default_suffixes() {
    // The defaults are bare suffixes: `configs/forge/release-permit.toml` is present in the
    // checkout, so the suffix match must list the tracked path, never the bare suffix.
    let f = Fixture::new();
    let hot = vec![
        "release-permit.toml".to_owned(),
        "forge-state.json".to_owned(),
    ];
    assert_eq!(prepare_union(&f.work_git, &hot), 0);
    let attrs = fs::read_to_string(f.work.join(".git/info/attributes")).unwrap();
    assert!(
        attrs.contains(&format!("{HOT_TOML} merge=union")),
        "nested hot path listed by its tracked path: {attrs}"
    );
    assert!(
        attrs.contains("forge-state.json merge=union"),
        "root hot path listed: {attrs}"
    );
    assert!(
        !attrs.contains("\nrelease-permit.toml merge=union")
            && !attrs.starts_with("release-permit.toml merge=union"),
        "the bare suffix is never written as a path: {attrs}"
    );
}

// ---------- 1. happy path ----------

#[test]
fn replay_happy_path_lands_verdicts_and_a_clean_tree() {
    let f = Fixture::new();
    let before = f.head();
    let (base, tip, src) = f.source(
        "happy",
        &[vec![
            ("hosts/a.nix", "a = 1;\n"),
            ("hosts/b.nix", "b = 1;\n"),
        ]],
    );
    let cand = f.candidate("happy", &base, &tip, &src, "alice");
    let played =
        replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).expect("the happy chain replays");
    assert_ne!(f.head(), before);
    assert_eq!(played.commits.len(), 1);
    assert_eq!(played.commits[0], f.head());
    assert_eq!(
        played.verdicts,
        vec![format!(
            "LAND corbet-infra/infra-corbet-ch {} alice-samelines-{} {}",
            played.commits[0],
            &tip[..8],
            NOW
        )]
    );
    assert!(f.clean());
    assert!(f.work.join("hosts/a.nix").exists());
}

// ---------- 2. conflict ----------

#[test]
fn replay_conflicting_with_an_earlier_replay_is_refused_and_resets() {
    let f = Fixture::new();
    let (base1, tip1, src1) = f.source("first", &[vec![("hosts/x.nix", "x = 2;\n")]]);
    let cand1 = f.candidate("first", &base1, &tip1, &src1, "alice");
    replay_one(&f.work_git, &cand1, &cfg(false), &rcfg(), NOW).unwrap();
    let after_first = f.head();

    let (base2, tip2, src2) = f.source("second", &[vec![("hosts/x.nix", "x = 3;\n")]]);
    let cand2 = f.candidate("second", &base2, &tip2, &src2, "bob");
    let err = replay_one(&f.work_git, &cand2, &cfg(false), &rcfg(), NOW).unwrap_err();
    assert_eq!(err, ReplayError::Conflict);
    assert_eq!(f.head(), after_first);
    assert!(f.clean());
    assert!(!f.work.join(".git/CHERRY_PICK_HEAD").exists());
    assert_eq!(
        fs::read_to_string(f.work.join("hosts/x.nix")).unwrap(),
        "x = 2;\n"
    );
}

// ---------- 3. lines changed (replay the same candidate twice) ----------

#[test]
fn replaying_the_same_candidate_twice_is_lines_changed_and_never_advances() {
    let f = Fixture::new();
    let (base, tip, src) = f.source("again", &[vec![("hosts/x.nix", "x = 2;\n")]]);
    let cand = f.candidate("again", &base, &tip, &src, "alice");
    replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).unwrap();
    let after = f.head();
    let err = replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).unwrap_err();
    assert_eq!(err, ReplayError::LinesChanged);
    assert_eq!(f.head(), after);
    assert!(f.clean());
    assert!(!f.work.join(".git/CHERRY_PICK_HEAD").exists());
}

// ---------- 4. union ----------

#[test]
fn two_hots_appending_entries_both_replay_after_prepare_union() {
    // List files grow by appending lines (one entry per line). Two candidates each append a
    // different entry to the same hot TOML: both appends land at the same place, which is a
    // conflict without union and a union (both lines kept) with it — failure 6 made impossible.
    // The same-lines proof still holds under union for appends: the replayed diff carries
    // exactly the appended line of the second candidate, as its fingerprint says.
    let entry_a = "[rules]\npermit = 1\nmode = \"base\"\nentry_a = true\n";
    let entry_b = "[rules]\npermit = 1\nmode = \"base\"\nentry_b = true\n";
    let f2 = Fixture::new();
    let (b1, t1, s1) = f2.source("union-a", &[vec![(HOT_TOML, entry_a)]]);
    let c1 = f2.candidate("union-a", &b1, &t1, &s1, "alice");
    let (b2, t2, s2) = f2.source("union-b", &[vec![(HOT_TOML, entry_b)]]);
    let c2 = f2.candidate("union-b", &b2, &t2, &s2, "bob");
    assert_ne!(c2.lines, c1.lines);

    // Without union the second replay conflicts: both appended at the same anchor.
    replay_one(&f2.work_git, &c1, &cfg(false), &rcfg(), NOW).unwrap();
    let after_first = f2.head();
    let err = replay_one(&f2.work_git, &c2, &cfg(false), &rcfg(), NOW).unwrap_err();
    assert_eq!(
        err,
        ReplayError::Conflict,
        "no union yet: same-anchor appends conflict"
    );
    assert_eq!(f2.head(), after_first);

    // With union both entries land and the file still parses as TOML.
    let f3 = Fixture::new();
    let (b1, t1, s1) = f3.source("union-a", &[vec![(HOT_TOML, entry_a)]]);
    let c1 = f3.candidate("union-a", &b1, &t1, &s1, "alice");
    let (b2, t2, s2) = f3.source("union-b", &[vec![(HOT_TOML, entry_b)]]);
    let c2 = f3.candidate("union-b", &b2, &t2, &s2, "bob");
    assert_eq!(prepare_union(&f3.work_git, &[HOT_TOML.to_owned()]), 0);
    replay_one(&f3.work_git, &c1, &cfg(false), &rcfg(), NOW).unwrap();
    replay_one(&f3.work_git, &c2, &cfg(false), &rcfg(), NOW).unwrap();
    let text = fs::read_to_string(f3.work.join(HOT_TOML)).unwrap();
    assert!(text.contains("entry_a = true"), "{text}");
    assert!(text.contains("entry_b = true"), "{text}");
    let parsed: toml::Table = text.parse().unwrap();
    assert_eq!(parsed["rules"]["permit"].as_integer(), Some(1));
    assert_eq!(parsed["rules"]["entry_a"].as_bool(), Some(true));
    assert_eq!(parsed["rules"]["entry_b"].as_bool(), Some(true));
    assert!(f3.clean());
}

// ---------- 5. broken list ----------

#[test]
fn a_replay_leaving_a_hot_file_unparseable_is_list_broken_and_resets() {
    let f = Fixture::new();
    let before = f.head();
    let (base, tip, src) = f.source("broken", &[vec![("forge-state.json", "{\"v\": 1,\n")]]);
    let cand = f.candidate("broken", &base, &tip, &src, "alice");
    let err = replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).unwrap_err();
    assert_eq!(err, ReplayError::ListBroken("forge-state.json".to_owned()));
    assert_eq!(f.head(), before);
    assert!(f.clean());
    assert_eq!(
        fs::read_to_string(f.work.join("forge-state.json")).unwrap(),
        "{\"v\": 1}\n"
    );
}

#[test]
fn replay_with_default_hot_suffixes_checks_the_nested_list_files() {
    // With the bare default suffixes the hot parse check must find the nested
    // `configs/forge/release-permit.toml` (suffix match over tracked paths), not read
    // `release-permit.toml` at the root and fail ListBroken on every replay.
    let f = Fixture::new();
    let (base, tip, src) = f.source(
        "defaults",
        &[vec![
            (HOT_TOML, "[rules]\npermit = 2\nmode = \"base\"\n"),
            ("forge-state.json", "{\"v\": 2}\n"),
        ]],
    );
    let mut cand = f.candidate("defaults", &base, &tip, &src, "alice");
    cand.kind = Kind::H;
    let default_cfg = Config {
        hot_suffixes: vec![
            "release-permit.toml".to_owned(),
            "forge-state.json".to_owned(),
        ],
        ..cfg(false)
    };
    let _ = prepare_union(&f.work_git, &default_cfg.hot_suffixes);
    let played = replay_one(&f.work_git, &cand, &default_cfg, &rcfg(), NOW)
        .expect("default suffixes resolve nested hot files");
    assert_eq!(played.commits.len(), 1);
    assert!(f.clean());
}

// ---------- 6. ipmi trailer ----------

#[test]
fn ipmi_candidate_gains_the_trailer_and_a_plain_one_does_not() {
    let f = Fixture::new();
    let (base, tip, src) = f.source("ipmi", &[vec![("hosts/x.nix", "x = 1;\nipmi = true;\n")]]);
    let cand = f.candidate("ipmi", &base, &tip, &src, "alice");
    assert!(cand.ipmi);
    replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).unwrap();
    let trailers = git(&f.work, &["log", "-1", "--format=%(trailers)"]);
    assert!(
        trailers.contains("Srv-Allow-Units: ^ipmi\\-metrics\\.service$"),
        "{trailers}"
    );

    // A candidate whose diff carries no `ipmi` gets no trailer.
    let f2 = Fixture::new();
    let (b, t, s) = f2.source("plain", &[vec![("hosts/x.nix", "x = 2;\n")]]);
    let plain = f2.candidate("plain", &b, &t, &s, "bob");
    assert!(!plain.ipmi);
    replay_one(&f2.work_git, &plain, &cfg(false), &rcfg(), NOW).unwrap();
    let trailers = git(&f2.work, &["log", "-1", "--format=%(trailers)"]);
    assert!(!trailers.contains("Srv-Allow-Units"), "{trailers}");
}

// ---------- 7. unsigned (signing unavailable in the scratch checkout) ----------

#[test]
fn signing_on_without_a_signer_is_unsigned_and_never_advances() {
    // The scratch checkout has commit.gpgsign=false and no signing key in its test
    // environment, so the signed cherry-pick cannot write a commit: Unsigned. This is loud
    // wherever signing is unavailable, and silent (the replay lands) only where a signer is
    // configured for the test Git — which these scratch repos deliberately do not configure.
    let f = Fixture::new();
    let before = f.head();
    let (base, tip, src) = f.source("unsigned", &[vec![("hosts/x.nix", "x = 2;\n")]]);
    let cand = f.candidate("unsigned", &base, &tip, &src, "alice");
    let err = replay_one(&f.work_git, &cand, &cfg(true), &rcfg(), NOW).unwrap_err();
    assert_eq!(err, ReplayError::Unsigned);
    assert_eq!(f.head(), before);
    assert!(f.clean());
    assert!(!f.work.join(".git/CHERRY_PICK_HEAD").exists());
}

#[test]
fn fetch_failure_is_named_and_never_advances() {
    let f = Fixture::new();
    let before = f.head();
    let mut cand = f.candidate("gone", &before, &before, &f.work, "alice");
    cand.source_dir = f.root.join("no-such-source");
    cand.tip = "0".repeat(40);
    let err = replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).unwrap_err();
    assert_eq!(err, ReplayError::FetchFailed);
    assert_eq!(f.head(), before);
    assert!(f.clean());
}

// ---------- integration with slice 01: load then replay ----------

#[test]
fn a_loaded_candidate_replays_with_the_same_lines_proof() {
    let f = Fixture::new();
    let (base, tip, src) = f.source("loaded", &[vec![("hosts/y.nix", "y = 2;\n")]]);
    // Lay the chain out as slice 01 finds it, under a chains directory.
    let chains = f.root.join("chains");
    let chain_dir = chains.join("loaded");
    let layout_src = chain_dir.join("infra-corbet-ch");
    fs::create_dir_all(&layout_src).unwrap();
    for entry in fs::read_dir(&src).unwrap() {
        let entry = entry.unwrap();
        let dest = layout_src.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            // `.git` travels with the copy (fetch needs only the tip object).
            let out = Command::new("cp")
                .args(["-r", entry.path().to_str().unwrap(), dest.to_str().unwrap()])
                .status()
                .unwrap();
            assert!(out.success());
        } else {
            fs::copy(entry.path(), &dest).unwrap();
        }
    }
    write(&chain_dir.join("ctx/BASE"), &format!("{base}\n"));
    write(
        &chains.join("SUMMARY.tsv"),
        &format!("loaded\tc\ttip {tip} READY for the queue LAND by carol\n"),
    );
    let loaded = Config {
        chains_dir: chains.clone(),
        source_dir_name: "infra-corbet-ch".to_owned(),
        group: 6,
        hot_suffixes: vec![HOT_TOML.to_owned(), "forge-state.json".to_owned()],
        sign: false,
        ..Default::default()
    };
    let candidates = load_candidates(&loaded, &HashSet::new(), &HashSet::new());
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].kind, Kind::G);
    let played = replay_one(&f.work_git, &candidates[0], &loaded, &rcfg(), NOW).unwrap();
    assert_eq!(played.commits.len(), 1);
    assert!(
        played.verdicts[0].contains("carol-samelines-"),
        "{:?}",
        played.verdicts
    );
    assert!(f.clean());
    let _ = git_ok; // kept for parity with batch.rs helpers
}
