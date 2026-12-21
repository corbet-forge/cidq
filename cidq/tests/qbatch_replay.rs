//! `cidq::qbatch` replay: reviewed chains cherry-picked onto a work checkout with the
//! same-lines proof, the appends to list files, the parse check, the signing check and
//! the verdict lines. Every test names its outcome: the refusal kind, HEAD and the tree.

use cidq::gitproc::Git;
use cidq::qbatch::{
    classify, load_candidates, replay_one, same_lines, Config, Kind, ReplayConfig, ReplayError,
    Trailer,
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
        source_dir_name: "app".to_owned(),
        group: 6,
        hot_suffixes: vec![HOT_TOML.to_owned(), "forge-state.json".to_owned()],
        sign,
        ..Default::default()
    }
}

fn rcfg() -> ReplayConfig {
    ReplayConfig {
        repo: "lab/app".to_owned(),
        trailer: None,
    }
}

// ---------- ReplayConfig (through from_env) ----------

#[test]
fn replay_config_names_the_repository_and_takes_a_whole_trailer_rule() {
    let none = |_name: &str| None;
    assert_eq!(ReplayConfig::from_env(&none).unwrap_err(), "QUEUE_REPO");

    let env = |name: &str| match name {
        "QUEUE_REPO" => Some("lab/app".to_owned()),
        "QUEUE_QBATCH_REPO" => Some("  ".to_owned()),
        _ => None,
    };
    let r = ReplayConfig::from_env(&env).unwrap();
    assert_eq!(r.repo, "lab/app");
    assert_eq!(r.trailer, None, "no trailer is built in");

    let env = |name: &str| match name {
        "QUEUE_QBATCH_REPO" => Some("example/repo".to_owned()),
        "QUEUE_QBATCH_TRAILER_WHEN" => Some("needle".to_owned()),
        "QUEUE_QBATCH_TRAILER" => Some("Allow: x".to_owned()),
        _ => None,
    };
    let r = ReplayConfig::from_env(&env).unwrap();
    assert_eq!(
        r.trailer,
        Some(Trailer {
            when: "needle".to_owned(),
            line: "Allow: x".to_owned()
        })
    );

    // Half a rule is a mistake, and the other half is named.
    for (set, missing) in [
        ("QUEUE_QBATCH_TRAILER_WHEN", "QUEUE_QBATCH_TRAILER"),
        ("QUEUE_QBATCH_TRAILER", "QUEUE_QBATCH_TRAILER_WHEN"),
    ] {
        let env = |name: &str| match name {
            "QUEUE_REPO" => Some("lab/app".to_owned()),
            n if n == set => Some("x".to_owned()),
            _ => None,
        };
        assert_eq!(ReplayConfig::from_env(&env).unwrap_err(), missing);
    }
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
            "LAND lab/app {} alice-samelines-{} {}",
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
    assert_eq!(err, ReplayError::Conflict(vec!["hosts/x.nix".to_owned()]));
    assert_eq!(f.head(), after_first);
    assert!(f.clean());
    assert!(!f.work.join(".git/CHERRY_PICK_HEAD").exists());
    assert_eq!(
        fs::read_to_string(f.work.join("hosts/x.nix")).unwrap(),
        "x = 2;\n"
    );
}

// ---------- 3. nothing left of a chain ----------

#[test]
fn a_change_only_an_unlanded_chain_made_is_deferred_not_called_landed() {
    let f = Fixture::new();
    git(
        &f.work,
        &["update-ref", "refs/remotes/origin/main", &f.start],
    );
    let (base, tip, src) = f.source("again", &[vec![("hosts/x.nix", "x = 2;\n")]]);
    let cand = f.candidate("again", &base, &tip, &src, "alice");
    replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).unwrap();
    let after = f.head();
    let err = replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).unwrap_err();
    assert_eq!(err, ReplayError::EmptyInEntry);
    assert_eq!(f.head(), after);
    assert!(f.clean());
    assert!(!f.work.join(".git/CHERRY_PICK_HEAD").exists());
}

#[test]
fn a_chain_main_already_holds_says_so_and_is_no_conflict() {
    let f = Fixture::new();
    let (base, tip, src) = f.source("landed", &[vec![("hosts/x.nix", "x = 2;\n")]]);
    let cand = f.candidate("landed", &base, &tip, &src, "alice");
    replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).unwrap();
    // It has landed: main is where the replay left the checkout.
    let landed = f.head();
    git(
        &f.work,
        &["update-ref", "refs/remotes/origin/main", &landed],
    );
    let err = replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).unwrap_err();
    assert_eq!(err, ReplayError::AlreadyInMain);
    assert_eq!(f.head(), landed);
    assert!(f.clean());
}

// ---------- 4. appends to a list file ----------

/// A list file of the shape that `merge=union` broke: stanzas that all end alike.
const LIST: &str = "schema = 1\n\n[[repository]]\nname = \"a\"\nchannels = []\n";

fn stanza(name: &str) -> String {
    format!("\n[[repository]]\nname = \"{name}\"\nchannels = []\n")
}

/// The fixture with [`LIST`] as its list file, on main.
fn with_list() -> Fixture {
    let mut f = Fixture::new();
    write(&f.work.join(HOT_TOML), LIST);
    git(&f.work, &["commit", "-q", "-am", "list"]);
    f.start = f.head();
    git(
        &f.work,
        &["update-ref", "refs/remotes/origin/main", &f.start],
    );
    f
}

#[test]
fn two_appended_stanzas_both_land_whole_and_every_line_stays() {
    let f = with_list();
    let (b1, t1, s1) = f.source(
        "list-b",
        &[vec![(HOT_TOML, &format!("{LIST}{}", stanza("b")))]],
    );
    let c1 = f.candidate("list-b", &b1, &t1, &s1, "alice");
    let (b2, t2, s2) = f.source(
        "list-c",
        &[vec![(HOT_TOML, &format!("{LIST}{}", stanza("c")))]],
    );
    let c2 = f.candidate("list-c", &b2, &t2, &s2, "bob");

    replay_one(&f.work_git, &c1, &cfg(false), &rcfg(), NOW).unwrap();
    let played = replay_one(&f.work_git, &c2, &cfg(false), &rcfg(), NOW).unwrap();
    assert_eq!(played.commits, vec![f.head()]);
    assert_eq!(
        fs::read_to_string(f.work.join(HOT_TOML)).unwrap(),
        format!("{LIST}{}{}", stanza("b"), stanza("c"))
    );
    // The replayed commit keeps the reviewed message and author.
    assert_eq!(
        git(&f.work, &["log", "-1", "--format=%an|%ae|%ad|%s"]),
        git(&s2, &["log", "-1", "--format=%an|%ae|%ad|%s"])
    );
    assert!(f.clean());
    assert!(!f.work.join(".git/info/attributes").exists());
    assert!(!f.work.join(".git/CHERRY_PICK_HEAD").exists());
}

#[test]
fn an_append_main_already_took_is_not_appended_twice() {
    let f = with_list();
    let (base, tip, src) = f.source(
        "list-b",
        &[vec![(HOT_TOML, &format!("{LIST}{}", stanza("b")))]],
    );
    let cand = f.candidate("list-b", &base, &tip, &src, "alice");
    // Main took the stanza, and another one after it.
    write(
        &f.work.join(HOT_TOML),
        &format!("{LIST}{}{}", stanza("b"), stanza("z")),
    );
    git(&f.work, &["commit", "-q", "-am", "landed, and more"]);
    let main = f.head();
    git(&f.work, &["update-ref", "refs/remotes/origin/main", &main]);
    let err = replay_one(&f.work_git, &cand, &cfg(false), &rcfg(), NOW).unwrap_err();
    assert_eq!(err, ReplayError::AlreadyInMain);
    assert_eq!(f.head(), main);
    assert!(f.clean());
}

#[test]
fn two_descriptions_of_one_name_stay_a_conflict() {
    let f = with_list();
    let (b1, t1, s1) = f.source(
        "one",
        &[vec![(HOT_TOML, &format!("{LIST}{}", stanza("b")))]],
    );
    let other = format!("{LIST}\n[[repository]]\nname = \"b\"\nchannels = [\"x\"]\n");
    let (b2, t2, s2) = f.source("two", &[vec![(HOT_TOML, &other)]]);
    let c1 = f.candidate("one", &b1, &t1, &s1, "alice");
    let c2 = f.candidate("two", &b2, &t2, &s2, "bob");
    replay_one(&f.work_git, &c1, &cfg(false), &rcfg(), NOW).unwrap();
    let after = f.head();
    let err = replay_one(&f.work_git, &c2, &cfg(false), &rcfg(), NOW).unwrap_err();
    assert_eq!(err, ReplayError::Conflict(vec![HOT_TOML.to_owned()]));
    assert_eq!(f.head(), after);
    assert!(f.clean());
}

#[test]
fn a_file_not_declared_a_list_is_never_appended_to() {
    let f = Fixture::new();
    let (b1, t1, s1) = f.source("one", &[vec![("hosts/x.nix", "x = 1;\nb = 1;\n")]]);
    let (b2, t2, s2) = f.source("two", &[vec![("hosts/x.nix", "x = 1;\nc = 1;\n")]]);
    let c1 = f.candidate("one", &b1, &t1, &s1, "alice");
    let c2 = f.candidate("two", &b2, &t2, &s2, "bob");
    replay_one(&f.work_git, &c1, &cfg(false), &rcfg(), NOW).unwrap();
    let err = replay_one(&f.work_git, &c2, &cfg(false), &rcfg(), NOW).unwrap_err();
    assert_eq!(err, ReplayError::Conflict(vec!["hosts/x.nix".to_owned()]));
    assert!(f.clean());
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
fn replay_with_bare_list_suffixes_checks_the_nested_list_files() {
    // With bare suffixes the hot parse check must find the nested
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
    let bare_cfg = Config {
        hot_suffixes: vec![
            "release-permit.toml".to_owned(),
            "forge-state.json".to_owned(),
        ],
        ..cfg(false)
    };
    let played = replay_one(&f.work_git, &cand, &bare_cfg, &rcfg(), NOW)
        .expect("bare suffixes resolve nested list files");
    assert_eq!(played.commits.len(), 1);
    assert!(f.clean());
}

// ---------- 6. trailers ----------

/// Only a chain replayed onto another commit than its base is a textual merge: it is marked,
/// so that the queue regenerates the generated files.
#[test]
fn a_replay_off_the_chains_base_is_marked_for_regeneration() {
    let f = Fixture::new();
    let (b1, t1, s1) = f.source("one", &[vec![("hosts/x.nix", "x = 2;\n")]]);
    let (b2, t2, s2) = f.source("two", &[vec![("hosts/y.nix", "y = 2;\n")]]);
    let c1 = f.candidate("one", &b1, &t1, &s1, "alice");
    let c2 = f.candidate("two", &b2, &t2, &s2, "bob");
    let mark = || {
        git(
            &f.work,
            &["log", "-1", "--format=%(trailers:key=Queue-Replayed)"],
        )
    };
    replay_one(&f.work_git, &c1, &cfg(false), &rcfg(), NOW).unwrap();
    assert_eq!(mark(), "", "on its own base nothing is merged");
    let played = replay_one(&f.work_git, &c2, &cfg(false), &rcfg(), NOW).unwrap();
    assert_eq!(mark(), "Queue-Replayed: true");
    assert_eq!(
        played.commits,
        vec![f.head()],
        "the verdict names the marked commit"
    );
}

// ---------- 6b. a declared trailer ----------

#[test]
fn a_tip_whose_diff_holds_the_declared_text_gains_the_declared_trailer() {
    let rcfg = ReplayConfig {
        trailer: Some(Trailer {
            when: "needle".to_owned(),
            line: "Allow-Restart: ^needle\\.service$".to_owned(),
        }),
        ..rcfg()
    };
    let f = Fixture::new();
    let (base, tip, src) = f.source("with", &[vec![("hosts/x.nix", "x = 1;\nneedle = true;\n")]]);
    let cand = f.candidate("with", &base, &tip, &src, "alice");
    replay_one(&f.work_git, &cand, &cfg(false), &rcfg, NOW).unwrap();
    let trailers = git(&f.work, &["log", "-1", "--format=%(trailers)"]);
    assert!(
        trailers.contains("Allow-Restart: ^needle\\.service$"),
        "{trailers}"
    );

    let f2 = Fixture::new();
    let (b, t, s) = f2.source("plain", &[vec![("hosts/x.nix", "x = 2;\n")]]);
    let plain = f2.candidate("plain", &b, &t, &s, "bob");
    replay_one(&f2.work_git, &plain, &cfg(false), &rcfg, NOW).unwrap();
    let trailers = git(&f2.work, &["log", "-1", "--format=%(trailers)"]);
    assert!(!trailers.contains("Allow-Restart"), "{trailers}");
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
    let layout_src = chain_dir.join("app");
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
        source_dir_name: "app".to_owned(),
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
