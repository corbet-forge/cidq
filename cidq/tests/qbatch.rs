//! `cidq::qbatch` planning: pure classification, fingerprint and summary parsing, plus candidate
//! loading over real scratch git repositories. Every test names its outcome.

use cidq::qbatch::{classify, load_candidates, parse_summary_line, same_lines, Config, Kind};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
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

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn sha40(c: char) -> String {
    c.to_string().repeat(40)
}

// ---------- classify (pure) ----------

#[test]
fn classify_is_h_for_hot_only_m_for_mixed_g_for_none() {
    let hot = vec![
        "release-permit.toml".to_owned(),
        "forge-state.json".to_owned(),
    ];
    assert_eq!(
        classify(&["configs/forge/release-permit.toml".to_owned()], &hot),
        Kind::H
    );
    assert_eq!(classify(&["forge-state.json".to_owned()], &hot), Kind::H);
    assert_eq!(
        classify(
            &[
                "configs/forge/release-permit.toml".to_owned(),
                "hosts/x.nix".to_owned()
            ],
            &hot
        ),
        Kind::M
    );
    assert_eq!(classify(&["hosts/x.nix".to_owned()], &hot), Kind::G);
    // Suffix matching is against the configured list, wherever it lives.
    let custom = vec!["permit.toml".to_owned()];
    assert_eq!(classify(&["a/b/permit.toml".to_owned()], &custom), Kind::H);
    assert_eq!(
        classify(&["a/release-permit.toml".to_owned()], &custom),
        Kind::H
    );
}

// ---------- same_lines (pure) ----------

#[test]
fn same_lines_keeps_sorted_plus_minus_drops_headers() {
    let diff = "\
--- a/hosts/x.nix
+++ b/hosts/x.nix
@@ -1,2 +1,2 @@
 context
-zeta = 1;
+alpha = 1;
-beta = 2;
+ipmi = true;
";
    assert_eq!(
        same_lines(diff),
        vec![
            "+alpha = 1;".to_owned(),
            "+ipmi = true;".to_owned(),
            "-beta = 2;".to_owned(),
            "-zeta = 1;".to_owned(),
        ]
    );
}

/// A removed `-- comment` reads `--- comment` and an added `++x` reads `+++x`: inside a
/// hunk they are changed lines like any other, not file headers.
#[test]
fn same_lines_counts_lines_that_look_like_headers_inside_a_hunk() {
    let diff = "\
diff --git a/q.sql b/q.sql
--- a/q.sql
+++ b/q.sql
@@ -1,3 +1,3 @@
 select 1;
--- the old remark
+++counter;
 select 2;
@@ -9 +9 @@
-a
+b
diff --git a/r b/r
--- a/r
+++ b/r
@@ -0,0 +1 @@
+new
\\ No newline at end of file
";
    assert_eq!(
        same_lines(diff),
        vec!["+++counter;", "+b", "+new", "--- the old remark", "-a"]
    );
}

#[test]
fn same_lines_is_order_independent_across_hunks() {
    let a = "--- a/f\n+++ b/f\n-one\n+two\n--- a/g\n+++ b/g\n-three\n+four\n";
    let b = "--- a/g\n+++ b/g\n-three\n+four\n--- a/f\n+++ b/f\n-one\n+two\n";
    assert_eq!(same_lines(a), same_lines(b));
    assert_eq!(
        same_lines(a),
        vec![
            "+four".to_owned(),
            "+two".to_owned(),
            "-one".to_owned(),
            "-three".to_owned(),
        ]
    );
}

// ---------- parse_summary_line (pure) ----------

#[test]
fn parse_summary_line_accepts_ready_and_rejects_the_rest() {
    let tip = sha40('a');
    let line = format!("chain-a\tfoo\ttip {tip} READY for the queue LAND by alice");
    assert_eq!(
        parse_summary_line(&line),
        Some(("chain-a".to_owned(), tip.clone(), "alice".to_owned()))
    );
    // No LAND by: the reviewer falls back to the literal word.
    let line = format!("chain-b\tfoo\ttip {tip} READY for the queue");
    assert_eq!(
        parse_summary_line(&line),
        Some(("chain-b".to_owned(), tip.clone(), "reviewer".to_owned()))
    );
    // Not ready.
    let line = format!("chain-a\tfoo\ttip {tip} not landed LAND by alice");
    assert_eq!(parse_summary_line(&line), None);
    // Ready but no tip.
    assert_eq!(
        parse_summary_line("chain-a\tfoo\tREADY for the queue LAND by alice"),
        None
    );
    // Tip present but not 40 hex.
    assert_eq!(
        parse_summary_line("chain-a\tfoo\ttip abc123 READY for the queue LAND by alice"),
        None
    );
    // Fewer than three fields.
    assert_eq!(parse_summary_line("chain-a\ttip xyz"), None);
    assert_eq!(parse_summary_line(""), None);
}

// ---------- Config (through from_env, the get-closure style) ----------

#[test]
fn config_defaults_and_env_overrides() {
    let get = |name: &str| -> Option<String> {
        match name {
            "QUEUE_QBATCH_CHAINS" => Some("/some/chains".into()),
            "QUEUE_REPO" => Some("lab/app".into()),
            _ => None,
        }
    };
    let c = Config::from_env(&get).unwrap();
    assert_eq!(c.chains_dir, Path::new("/some/chains"));
    assert_eq!(c.repo, "lab/app");
    assert_eq!(c.source_dir_name, "app", "the repository's own name");
    assert_eq!(c.group, 6);
    assert!(c.hot_suffixes.is_empty(), "no list file is built in");
    assert!(c.sign);
    assert!(c.check_cmd.is_empty() && c.push_cmd.is_empty());

    let get = |name: &str| -> Option<String> {
        match name {
            "QUEUE_QBATCH_CHAINS" => Some("/some/chains".into()),
            "QUEUE_QBATCH_REPO" => Some("lab/other".into()),
            "QUEUE_REPO" => Some("lab/app".into()),
            "QUEUE_QBATCH_SOURCE_DIR" => Some("src".into()),
            "QUEUE_QBATCH_GROUP" => Some("2".into()),
            "QUEUE_QBATCH_HOT" => Some("custom.toml other.json".into()),
            "QUEUE_QBATCH_SIGN" => Some("0".into()),
            _ => None,
        }
    };
    let c = Config::from_env(&get).unwrap();
    assert_eq!(c.repo, "lab/other");
    assert_eq!(c.source_dir_name, "src");
    assert_eq!(c.group, 2);
    assert_eq!(
        c.hot_suffixes,
        vec!["custom.toml".to_owned(), "other.json".to_owned()]
    );
    assert!(!c.sign);

    // The chains directory and the repository are required.
    let get = |_name: &str| None;
    assert_eq!(Config::from_env(&get).unwrap_err(), "QUEUE_QBATCH_CHAINS");
    let get = |name: &str| (name == "QUEUE_QBATCH_CHAINS").then(|| "/c".to_owned());
    assert_eq!(Config::from_env(&get).unwrap_err(), "QUEUE_REPO");
}

/// The environment of the loading tests.
fn loading(chains: &Path) -> Config {
    Config::from_env(&|name: &str| match name {
        "QUEUE_QBATCH_CHAINS" => Some(chains.to_string_lossy().into_owned()),
        "QUEUE_REPO" => Some("lab/app".to_owned()),
        "QUEUE_QBATCH_HOT" => Some("release-permit.toml".to_owned()),
        _ => None,
    })
    .unwrap()
}

// ---------- load_candidates (real git processes) ----------

/// One chain under `chains`: a source checkout with a base commit and one tip commit applying
/// `changes`. Returns (base sha, tip sha). `with_base` writes `ctx/BASE`.
fn make_chain(
    chains: &Path,
    name: &str,
    changes: &[(&str, &str)],
    with_base: bool,
) -> (String, String) {
    let src = chains.join(name).join("app");
    fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-q", "-b", "main"]);
    write(
        &src.join("configs/forge/release-permit.toml"),
        "permit = 1\n",
    );
    write(&src.join("hosts/x.nix"), "x = 1;\n");
    write(&src.join("hosts/y.nix"), "y = 1;\n");
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "-m", "base"]);
    let base = git(&src, &["rev-parse", "HEAD"]);
    for (path, text) in changes {
        write(&src.join(path), text);
    }
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "--allow-empty", "-m", "tip"]);
    let tip = git(&src, &["rev-parse", "HEAD"]);
    if with_base {
        write(&chains.join(name).join("ctx/BASE"), &format!("{base}\n"));
    }
    (base, tip)
}

#[test]
fn load_candidates_returns_the_unsent_parseable_chains_classified() {
    let dir = tempfile::tempdir().unwrap();
    let chains = dir.path().join("chains");
    fs::create_dir_all(&chains).unwrap();

    let hot = "configs/forge/release-permit.toml";
    let (base_hot, tip_hot) = make_chain(&chains, "chain-hot", &[(hot, "permit = 2\n")], true);
    let (base_mixed, tip_mixed) = make_chain(
        &chains,
        "chain-mixed",
        &[(hot, "permit = 2\n"), ("hosts/x.nix", "x = 2;\n")],
        true,
    );
    let (base_other, tip_other) =
        make_chain(&chains, "chain-other", &[("hosts/y.nix", "y = 2;\n")], true);
    let (_b, tip_sent) = make_chain(&chains, "chain-sent", &[("hosts/y.nix", "y = 3;\n")], true);
    let (_b, tip_skip) = make_chain(&chains, "chain-skip", &[("hosts/y.nix", "y = 4;\n")], true);
    let (_b, tip_nobase) = make_chain(
        &chains,
        "chain-nobase",
        &[("hosts/y.nix", "y = 5;\n")],
        false,
    );
    // Empty diff: tip is the base itself.
    let (base_empty, _t) = make_chain(&chains, "chain-empty", &[], true);

    let summary = format!(
        "chain-hot\tc\ttip {tip_hot} READY for the queue LAND by alice\n\
         chain-mixed\tc\ttip {tip_mixed} READY for the queue LAND by bob\n\
         chain-other\tc\ttip {tip_other} READY for the queue LAND by carol\n\
         chain-sent\tc\ttip {tip_sent} READY for the queue LAND by alice\n\
         chain-skip\tc\ttip {tip_skip} READY for the queue LAND by bob\n\
         chain-nobase\tc\ttip {tip_nobase} READY for the queue LAND by carol\n\
         chain-empty\tc\ttip {base_empty} READY for the queue LAND by alice\n\
         chain-other\tc\ttip {tip_other} not landed LAND by carol\n"
    );
    write(&chains.join("SUMMARY.tsv"), &summary);

    let cfg = loading(&chains);
    let sent: HashSet<String> = ["chain-sent".to_owned()].into_iter().collect();
    let skip: HashSet<String> = ["chain-skip".to_owned()].into_iter().collect();
    let candidates = load_candidates(&cfg, &sent, &skip);

    let names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["chain-hot", "chain-mixed", "chain-other"]);

    let by_name = |n: &str| candidates.iter().find(|c| c.name == n).unwrap();

    let c = by_name("chain-hot");
    assert_eq!(c.tip, tip_hot);
    assert_eq!(c.reviewer, "alice");
    assert_eq!(c.base, base_hot);
    assert_eq!(c.source_dir, chains.join("chain-hot/app"));
    assert_eq!(c.files, vec!["configs/forge/release-permit.toml"]);
    assert_eq!(c.kind, Kind::H);

    let c = by_name("chain-mixed");
    assert_eq!(c.tip, tip_mixed);
    assert_eq!(c.reviewer, "bob");
    assert_eq!(c.base, base_mixed);
    assert_eq!(
        c.files,
        vec!["configs/forge/release-permit.toml", "hosts/x.nix"]
    );
    assert_eq!(c.kind, Kind::M);

    let c = by_name("chain-other");
    assert_eq!(c.tip, tip_other);
    assert_eq!(c.reviewer, "carol");
    assert_eq!(c.base, base_other);
    assert_eq!(c.files, vec!["hosts/y.nix"]);
    assert_eq!(c.kind, Kind::G);

    // The fingerprint of each candidate is exactly same_lines of the real git diff.
    for c in &candidates {
        let diff = git(&c.source_dir, &["diff", &c.base, &c.tip]);
        assert_eq!(c.lines, same_lines(&diff), "chain {}", c.name);
    }
}

#[test]
fn load_candidates_deduplicates_by_name_last_ready_wins_and_sorts() {
    let dir = tempfile::tempdir().unwrap();
    let chains = dir.path().join("chains");
    fs::create_dir_all(&chains).unwrap();

    let (_bz, tip_zeta) = make_chain(&chains, "chain-zeta", &[("hosts/x.nix", "x = 9;\n")], true);
    let (_ba, tip_alpha) = make_chain(&chains, "chain-alpha", &[("hosts/x.nix", "x = 8;\n")], true);
    let (_bd, tip_dup1) = make_chain(&chains, "chain-dup", &[("hosts/x.nix", "x = 7;\n")], true);
    // A second tip for the same chain, committed on top of the first in its source checkout.
    let dup_src = chains.join("chain-dup/app");
    write(&dup_src.join("hosts/y.nix"), "y = 7;\n");
    git(&dup_src, &["add", "-A"]);
    git(&dup_src, &["commit", "-q", "-m", "tip2"]);
    let tip_dup2 = git(&dup_src, &["rev-parse", "HEAD"]);

    // Deliberately out of order, with the duplicate READY line last (it must win).
    let summary = format!(
        "chain-zeta\tc\ttip {tip_zeta} READY for the queue LAND by carol\n\
         chain-dup\tc\ttip {tip_dup1} READY for the queue LAND by alice\n\
         chain-alpha\tc\ttip {tip_alpha} READY for the queue LAND by bob\n\
         chain-dup\tc\ttip {tip_dup2} READY for the queue LAND by dave\n"
    );
    write(&chains.join("SUMMARY.tsv"), &summary);

    let cfg = loading(&chains);
    let candidates = load_candidates(&cfg, &HashSet::new(), &HashSet::new());
    let names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["chain-alpha", "chain-dup", "chain-zeta"]);
    let dup = candidates.iter().find(|c| c.name == "chain-dup").unwrap();
    assert_eq!(dup.tip, tip_dup2, "the last READY line for a chain wins");
    assert_eq!(dup.reviewer, "dave");
}

#[test]
fn load_candidates_without_a_summary_reads_no_chains() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        chains_dir: dir.path().to_owned(),
        source_dir_name: "app".to_owned(),
        group: 6,
        hot_suffixes: vec!["release-permit.toml".to_owned()],
        sign: true,
        ..Default::default()
    };
    assert!(load_candidates(&cfg, &HashSet::new(), &HashSet::new()).is_empty());
}
