//! `cidq dependents test` against a small forge of local bare repositories whose crates really build. `ccid` is a
//! stand-in on `PATH` which builds the source it is given.
use cidqt::dependents::run;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const CCID: &str = r#"#!/bin/sh
set -eu
while [ $# -gt 0 ]; do
  case "$1" in --source) source=$2; shift ;; --job) job=$2; shift ;; esac
  shift
done
cd "$source"
if [ "$(git remote get-url origin)" != "$(git config remote.origin.url)" ]; then
  echo 'ccid: Repository identity requires an HTTP(S) or SSH forge URL' >&2
  exit 2
fi
case "$CARGO_TARGET_DIR/" in
  "$source"/*) echo 'ccid: Stable archive source cannot contain its target cache' >&2; exit 2 ;;
esac
mkdir -p target
if [ -e .ci/exit-two ]; then exit 2; fi
if [ -e .ci/stale-lock ]; then
  echo 'error: cannot update the lock file x because --locked was passed to prevent this' >&2
  echo 'ccid: check verify failed: cargo' >&2
  exit 2
fi
if [ -e .ci/killed-always ]; then kill -9 $$; fi
if [ -e .ci/killed-once ] && [ ! -e target/killed ]; then : > target/killed; kill -9 $$; fi
if [ -e .ci/no-runner ]; then echo 'ccid job-run: the runner cannot build this' >&2; exit 1; fi
if [ -e .ci/undo-lock ]; then git checkout --quiet Cargo.lock; fi
checks=$(sed -n "/^\[jobs.$job\]/,\$ s/^checks *= *\[\(.*\)\]/\1/p" .ci/ccid.toml | tr -d '" ' | tr ',' ' ')
# As `ccid check`: the checks in their order, up to the first that fails.
for check in ${checks:-verify}; do
  if [ "$check" = build ] || [ "$check" = verify ]; then
    if ! RUSTC_WRAPPER= CARGO_TARGET_DIR="$source/target" cargo build --quiet --locked; then
      echo "ccid: check $check failed: cargo build" >&2
      exit 1
    fi
  elif [ -e ".ci/red-$check" ] || grep -qs "red-$check" src/lib.rs; then
    echo "ccid: check $check failed: $check" >&2
    exit 1
  fi
done
"#;

fn call(program: &str, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let mut command = Command::new(program);
    command.current_dir(dir).args(args);
    for (name, value) in env {
        command.env(name, value);
    }
    let out = command.output().unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let env = [
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@example.invalid"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@example.invalid"),
    ];
    let mut full = vec![
        "-c",
        "init.defaultBranch=main",
        "-c",
        "commit.gpgsign=false",
    ];
    full.extend(args);
    call("git", dir, &full, &env)
}

const VERDICT: &str =
    "[jobs.verify]\nchecks = [\"verify\"]\ncommand = [\"ccid:run-declared-checks\"]\n";

struct Forge {
    dir: tempfile::TempDir,
    repos: Vec<String>,
}

impl Forge {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("ccid"), CCID).unwrap();
        std::fs::set_permissions(bin.join("ccid"), std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            dir,
            repos: Vec::new(),
        }
    }

    fn url(&self, repo: &str) -> String {
        format!(
            "file://{}",
            self.dir
                .path()
                .join("forge")
                .join(format!("{repo}.git"))
                .display()
        )
    }

    fn work(&self, repo: &str) -> PathBuf {
        self.dir.path().join("work").join(repo)
    }

    fn cargo_home(&self) -> String {
        self.dir.path().join("cargo").display().to_string()
    }

    fn write(&self, repo: &str, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = self.work(repo).join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    fn commit(&self, repo: &str, files: &[(&str, &str)]) -> String {
        self.write(repo, files);
        let work = self.work(repo);
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "c"]);
        git(&work, &["rev-parse", "HEAD"])
    }

    /// A crate `name` with the given library source, which takes the crates of `uses`, on the forge's main with its
    /// lock.
    fn crate_(&mut self, name: &str, lib: &str, uses: &[&str]) {
        let repo = format!("o/{name}");
        let bare = self.dir.path().join("forge").join(format!("{repo}.git"));
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);
        git(&bare, &["config", "uploadpack.allowFilter", "true"]);
        std::fs::create_dir_all(self.work(&repo)).unwrap();
        git(&self.work(&repo), &["init", "-q"]);
        let mut manifest = format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n"
        );
        for used in uses {
            manifest.push_str(&format!(
                "{used} = {{ git = \"{}\", branch = \"main\" }}\n",
                self.url(&format!("o/{used}"))
            ));
        }
        self.write(
            &repo,
            &[
                ("Cargo.toml", &manifest),
                ("src/lib.rs", lib),
                (".ci/ccid.toml", VERDICT),
                (".gitignore", "target\n"),
            ],
        );
        call(
            "cargo",
            &self.work(&repo),
            &["generate-lockfile", "--quiet"],
            &[
                ("CARGO_HOME", &self.cargo_home()),
                ("CARGO_NET_GIT_FETCH_WITH_CLI", "true"),
            ],
        );
        self.commit(&repo, &[]);
        git(
            &self.work(&repo),
            &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
        );
        self.repos.push(repo);
    }

    /// A commit on top of main that the forge does not have, as a change of `repo`: the change and the commit.
    fn candidate(&self, repo: &str, files: &[(&str, &str)]) -> (String, String) {
        let work = self.work(repo);
        let main = git(&work, &["rev-parse", "HEAD"]);
        let commit = self.commit(repo, files);
        git(&work, &["reset", "-q", "--hard", &main]);
        (format!("{repo}={}@{commit}", work.display()), commit)
    }

    /// Add files to the main of `repo` on the forge.
    fn on_main(&self, repo: &str, files: &[(&str, &str)]) {
        self.commit(repo, files);
        let bare = self.dir.path().join("forge").join(format!("{repo}.git"));
        git(
            &self.work(repo),
            &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
        );
    }

    /// Push a new commit on top of main to a non-main ref on the forge and return its id; main does not move.
    fn proposed(&self, repo: &str, ref_name: &str, files: &[(&str, &str)]) -> String {
        let work = self.work(repo);
        let main = git(&work, &["rev-parse", "HEAD"]);
        let commit = self.commit(repo, files);
        let bare = self.dir.path().join("forge").join(format!("{repo}.git"));
        git(
            &work,
            &[
                "push",
                "-q",
                bare.to_str().unwrap(),
                &format!("{commit}:{ref_name}"),
            ],
        );
        git(&work, &["reset", "-q", "--hard", &main]);
        commit
    }

    fn store(&self) -> PathBuf {
        self.dir.path().join("store")
    }

    fn test_commits(&self, content: &str) -> (i32, String, String) {
        let file = self.dir.path().join("commits.toml");
        std::fs::write(&file, content).unwrap();
        self.run_args(&[
            "test",
            "--commits",
            file.to_str().unwrap(),
            self.store().to_str().unwrap(),
        ])
    }

    /// The program a check of ccid is told to use, where a test put one there.
    fn ccid_bin(&self) -> Option<String> {
        let named = self.dir.path().join("named-ccid");
        named.exists().then(|| named.display().to_string())
    }

    /// The cache folder of a runner, where a test made one.
    fn cache_root(&self) -> Option<String> {
        let root = self.dir.path().join("cache");
        root.exists().then(|| root.display().to_string())
    }

    fn run_args(&self, args: &[&str]) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let forge = format!("file://{}", self.dir.path().join("forge").display());
        let path = format!(
            "{}:{}",
            self.dir.path().join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let env = |name: &str| match name {
            "QUEUE_FORGE" => Some(forge.clone()),
            "PATH" => Some(path.clone()),
            "CARGO_HOME" => Some(self.cargo_home()),
            "CCID_BIN" => self.ccid_bin(),
            "CI_CACHE_ROOT" => self.cache_root(),
            _ => None,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&args, &env, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn test(&self, changes: &[&str]) -> (i32, String, String) {
        self.test_in(&self.store().display().to_string(), changes)
    }

    fn test_in(&self, store: &str, changes: &[&str]) -> (i32, String, String) {
        let declaration = self.dir.path().join("repositories.json");
        let entries: Vec<String> = self
            .repos
            .iter()
            .map(|r| format!("\"{r}\": {{}}"))
            .collect();
        std::fs::write(
            &declaration,
            format!("{{\"repositories\": {{{}}}}}", entries.join(",")),
        )
        .unwrap();
        let mut args = vec![
            "test".to_owned(),
            declaration.display().to_string(),
            store.to_owned(),
        ];
        args.extend(changes.iter().map(|c| (*c).to_owned()));
        let forge = format!("file://{}", self.dir.path().join("forge").display());
        let path = format!(
            "{}:{}",
            self.dir.path().join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let env = |name: &str| match name {
            "QUEUE_FORGE" => Some(forge.clone()),
            "PATH" => Some(path.clone()),
            "CARGO_HOME" => Some(self.cargo_home()),
            "CCID_BIN" => self.ccid_bin(),
            "CI_CACHE_ROOT" => self.cache_root(),
            _ => None,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&args, &env, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }
}

/// `p` with two functions, a user of each, an indirect user of the first, and a user which does not build today.
fn forge() -> Forge {
    let mut forge = Forge::new();
    forge.crate_("p", "pub fn one() {}\npub fn two() {}\n", &[]);
    forge.crate_("first", "pub fn go() { p::one() }\n", &["p"]);
    forge.crate_("second", "pub fn go() { p::two() }\n", &["p"]);
    forge.crate_("indirect", "pub fn go() { first::go() }\n", &["first"]);
    forge.crate_("broken", "pub fn go() { p::never() }\n", &["p"]);
    forge
}

fn has(out: &str, line: &str) -> bool {
    out.lines()
        .any(|found| found == format!("dependents: {line}"))
}

/// A change which breaks nobody: a blank line.
const SAME: &str = "pub fn one() {}\npub fn two() {}\n\n";

#[test]
fn a_removed_function_breaks_its_users_and_no_one_else() {
    let forge = forge();
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", "pub fn two() {}\n")]);
    let main = git(&forge.work("o/p"), &["rev-parse", "HEAD"]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(has(&out, "ok o/p: passes with the change"), "{out}");
    for broken in ["o/first", "o/indirect"] {
        let line = format!("RED {broken} verify: fails with the change, passes without it");
        assert!(has(&out, &line), "{out}");
    }
    assert!(has(&out, "ok o/second: passes with the change"), "{out}");
    assert!(
        out.contains("ALREADY RED o/broken verify check verify: "),
        "{out}"
    );
    assert!(
        out.contains(
            "2 fine, 1 already red (not shown to be fine), 2 broken by the change, 0 not judged"
        ),
        "{out}"
    );
    // Neither the caller's repository nor the forge moved.
    assert_eq!(git(&forge.work("o/p"), &["rev-parse", "HEAD"]), main);
    assert_eq!(git(&forge.work("o/p"), &["status", "--porcelain"]), "");
    let bare = forge.dir.path().join("forge/o/p.git");
    assert_eq!(git(&bare, &["rev-parse", "main"]), main);
}

#[test]
fn a_dependent_that_was_red_before_does_not_refuse() {
    let forge = forge();
    let (change, commit) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        out.contains("ALREADY RED o/broken verify check verify: "),
        "{out}"
    );
    for consumer in ["first", "indirect"] {
        let lock = forge
            .store()
            .join("tested/o")
            .join(consumer)
            .join("Cargo.lock");
        let text = std::fs::read_to_string(lock).unwrap();
        assert!(text.contains(&commit), "{consumer}: {text}");
    }
    assert!(!forge.store().join("tested/o/broken").exists());
}

#[test]
fn a_change_that_does_not_pass_itself_is_red_and_nothing_else_is_tested() {
    let forge = forge();
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", "pub fn one() {")]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(
        has(
            &out,
            "RED o/p verify: fails with the change, passes without it"
        ),
        "{out}"
    );
    assert!(
        has(
            &out,
            "refused: the change does not pass itself; no dependent was tested"
        ),
        "{out}"
    );
    assert!(!out.contains("o/first:"), "{out}");
}

#[test]
fn a_changed_repository_that_fails_without_the_change_too_judges_nothing() {
    let forge = forge();
    forge.on_main("o/p", &[("src/lib.rs", "pub fn one() {")]);
    let (change, _) = forge.candidate("o/p", &[("README.md", "p\n")]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 3, "{out}{err}");
    assert!(
        out.contains("ALREADY RED o/p verify check verify: "),
        "{out}"
    );
    assert!(
        out.contains("refused: the changed repository cannot be judged"),
        "{out}"
    );
}

#[test]
fn a_changed_repository_which_cannot_be_prepared_judges_nothing() {
    let forge = forge();
    forge.on_main("o/p", &[(".ci/ccid.toml", "schema = 1\n")]);
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 3, "{out}{err}");
    assert!(
        has(
            &out,
            "NOT JUDGED o/p: .ci/ccid.toml declares no job `verify`"
        ),
        "{out}"
    );
    assert!(
        out.contains("refused: the changed repository cannot be judged"),
        "{out}"
    );
}

#[test]
fn a_dependent_whose_check_cannot_run_is_not_judged() {
    for (marker, reason) in [
        (".ci/exit-two", "job verify: ccid ended with 2"),
        (".ci/killed-always", "job verify was killed twice"),
    ] {
        let forge = forge();
        forge.on_main("o/second", &[(marker, "")]);
        let (change, _) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
        let (code, out, err) = forge.test(&[&change]);
        assert_eq!(code, 3, "{marker}: {out}{err}");
        assert!(
            has(&out, &format!("NOT JUDGED o/second: {reason}")),
            "{marker}: {out}"
        );
    }
}

#[test]
fn one_kill_is_repeated() {
    let forge = forge();
    forge.on_main("o/second", &[(".ci/killed-once", "")]);
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(has(&out, "ok o/second: passes with the change"), "{out}");
}

#[test]
fn a_repository_without_a_verdict_job_is_not_judged() {
    let forge = forge();
    forge.on_main("o/second", &[(".ci/ccid.toml", "schema = 1\n")]);
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 3, "{out}{err}");
    assert!(
        has(
            &out,
            "NOT JUDGED o/second: .ci/ccid.toml declares no job `verify`"
        ),
        "{out}"
    );
}

#[test]
fn a_job_that_builds_the_old_code_is_not_a_pass() {
    let forge = forge();
    forge.on_main("o/second", &[(".ci/undo-lock", "")]);
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 3, "{out}{err}");
    assert!(
        out.contains("NOT JUDGED o/second: Cargo.lock: git+"),
        "{out}"
    );
}

/// The builds run inside the checkouts, so a store named from the caller's folder must still be found from there.
#[test]
fn a_store_given_as_a_relative_path_works() {
    let forge = forge();
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
    let here = std::env::current_dir().unwrap();
    let up = "../".repeat(here.components().count() - 1);
    let store = forge.store();
    let relative = format!("{up}{}", store.strip_prefix("/").unwrap().display());
    let (code, out, err) = forge.test_in(&relative, &[&change]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(has(&out, "ok o/first: passes with the change"), "{out}");
}

#[test]
fn a_test_needs_a_candidate() {
    let forge = forge();
    let (code, _, err) = forge.test(&["o/p"]);
    assert_eq!(code, 2);
    assert!(err.contains("a test needs"), "{err}");
}

/// `mid` took `p` after `deep` was locked: the lock of `deep` does not name `p`.
#[test]
fn a_dependent_through_an_older_lock_is_really_built_against_the_change() {
    let mut forge = Forge::new();
    forge.crate_("p", "pub fn one() {}\npub fn two() {}\n", &[]);
    forge.crate_("mid", "pub fn go() {}\n", &[]);
    forge.crate_("deep", "pub fn go() { mid::go() }\n", &["mid"]);
    let work = forge.work("o/mid");
    let manifest = std::fs::read_to_string(work.join("Cargo.toml")).unwrap()
        + &format!(
            "p = {{ git = \"{}\", branch = \"main\" }}\n",
            forge.url("o/p")
        );
    forge.write(
        "o/mid",
        &[
            ("Cargo.toml", &manifest),
            ("src/lib.rs", "pub fn go() { p::one() }\n"),
        ],
    );
    call(
        "cargo",
        &work,
        &["generate-lockfile", "--quiet"],
        &[
            ("CARGO_HOME", &forge.cargo_home()),
            ("CARGO_NET_GIT_FETCH_WITH_CLI", "true"),
        ],
    );
    forge.on_main("o/mid", &[]);
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", "pub fn two() {}\n")]);
    let (code, out, err) = forge.test(&[&change]);
    assert!(
        !has(&out, "ok o/deep: passes with the change"),
        "deep never saw the candidate: {code} {out}{err}"
    );
}

/// With the change the first check fails; without it only a later one does.
#[test]
fn another_check_failing_without_the_change_is_not_already_red() {
    let mut forge = Forge::new();
    forge.crate_("p", "pub fn one() {}\n", &[]);
    forge.crate_("first", "pub fn go() { p::one() }\n", &["p"]);
    std::fs::write(
        forge.dir.path().join("bin/ccid"),
        r#"#!/bin/sh
while [ $# -gt 0 ]; do case "$1" in --source) source=$2; shift ;; esac; shift; done
cd "$source"
if ! RUSTC_WRAPPER= CARGO_TARGET_DIR="$source/target" cargo build --quiet --locked; then
  echo 'ccid: check build failed: cargo build' >&2; exit 1
fi
if [ -e .ci/lint-red ]; then echo 'ccid: check lint failed: lint' >&2; exit 1; fi
"#,
    )
    .unwrap();
    forge.on_main("o/first", &[(".ci/lint-red", "")]);
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", "pub fn two() {}\n")]);
    let (code, out, err) = forge.test(&[&change]);
    assert_ne!(code, 0, "the change broke the build of first: {out}{err}");
}

/// Inside a check of ccid no `ccid` need be on the PATH: the one `CCID_BIN` names is used.
#[test]
fn the_ccid_named_by_the_environment_is_used() {
    let mut forge = Forge::new();
    forge.crate_("p", "pub fn one() {}\n", &[]);
    let bin = forge.dir.path().join("bin/ccid");
    std::fs::copy(&bin, forge.dir.path().join("named-ccid")).unwrap();
    std::fs::write(&bin, "#!/bin/sh\necho the wrong ccid >&2\nexit 2\n").unwrap();
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", "pub fn two() {}\n")]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 0, "{out}{err}");
}

const CHECKS: &str = "[jobs.verify]\nchecks = [\"lint\", \"build\", \"docs\"]\ncommand = [\"ccid:run-declared-checks\"]\n";

/// `ccid` stops at its first failing check: what stands behind a check which was red before has not run.
#[test]
fn a_check_which_was_red_before_and_leaves_others_unrun_is_red() {
    let forge = forge();
    forge.on_main(
        "o/first",
        &[(".ci/ccid.toml", CHECKS), (".ci/red-lint", "")],
    );
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", "pub fn two() {}\n")]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 1, "{out}{err}");
    let line =
        "RED o/first verify: fails with the change, cannot tell: no check after lint has run";
    assert!(has(&out, line), "{out}");
}

#[test]
fn the_last_check_red_before_and_after_is_already_red_and_named() {
    let forge = forge();
    forge.on_main(
        "o/second",
        &[(".ci/ccid.toml", CHECKS), (".ci/red-docs", "")],
    );
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        out.contains("ALREADY RED o/second verify check docs: "),
        "{out}"
    );
}

#[test]
fn a_failure_outside_any_check_is_red() {
    let forge = forge();
    forge.on_main("o/second", &[(".ci/no-runner", "")]);
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 1, "{out}{err}");
    let line =
        "RED o/second verify: fails with the change, cannot tell: no check is named as failed";
    assert!(has(&out, line), "{out}");
}

#[test]
fn a_user_with_a_manifest_and_no_lock_is_not_judged() {
    let mut forge = forge();
    forge.crate_("open", "pub fn go() {}\n", &[]);
    let manifest = std::fs::read_to_string(forge.work("o/open").join("Cargo.toml")).unwrap()
        + &format!(
            "p = {{ git = \"{}\", branch = \"main\" }}\n",
            forge.url("o/p")
        );
    std::fs::remove_file(forge.work("o/open").join("Cargo.lock")).unwrap();
    forge.on_main("o/open", &[("Cargo.toml", &manifest)]);
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 3, "{out}{err}");
    assert!(
        out.contains("NOT JUDGED o/open: Cargo.toml takes o/p"),
        "{out}"
    );
}

/// Only what this command made is removed.
#[test]
fn the_checkout_of_a_repository_which_takes_nothing_any_more_is_removed() {
    let forge = forge();
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", SAME)]);
    forge.test(&[&change]);
    let work = forge.store().join("work/o");
    assert!(work.join("second/.git/cidq-dependent").is_file());
    let gone = work.join("gone");
    let foreign = work.join("foreign");
    std::fs::create_dir_all(gone.join(".git")).unwrap();
    std::fs::write(gone.join(".git/cidq-dependent"), "").unwrap();
    std::fs::create_dir_all(&foreign).unwrap();
    forge.test(&[&change]);
    assert!(!gone.exists() && foreign.exists() && work.join("second").exists());
}

/// The user takes another package of the repository on the way: the change is in none of its locks, whatever they are
/// moved to.
#[test]
fn a_user_which_cannot_build_the_change_is_skipped() {
    let mut forge = Forge::new();
    forge.crate_("p", "pub fn one() {}\npub fn two() {}\n", &[]);
    forge.crate_("mid", "pub fn go() {}\n", &[]);
    forge.crate_("deep", "pub fn go() { mid::go() }\n", &["mid"]);
    // A second package of mid takes p; deep's package does not.
    let work = forge.work("o/mid");
    let manifest = std::fs::read_to_string(work.join("Cargo.toml")).unwrap()
        + "[workspace]\nmembers = [\"tool\"]\n";
    let tool = format!(
        "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\np = {{ git = \"{}\", branch = \"main\" }}\n",
        forge.url("o/p")
    );
    forge.write(
        "o/mid",
        &[
            ("Cargo.toml", &manifest),
            ("tool/Cargo.toml", &tool),
            ("tool/src/lib.rs", "pub fn go() { p::one() }\n"),
        ],
    );
    call(
        "cargo",
        &work,
        &["generate-lockfile", "--quiet"],
        &[
            ("CARGO_HOME", &forge.cargo_home()),
            ("CARGO_NET_GIT_FETCH_WITH_CLI", "true"),
        ],
    );
    forge.on_main("o/mid", &[]);
    let (change, _) = forge.candidate(
        "o/p",
        &[("src/lib.rs", "pub fn two() {}\npub fn one() {}\n")],
    );
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        has(
            &out,
            "skip o/deep: no lock of it holds a package of the change"
        ),
        "{out}"
    );
    assert!(out.contains("1 not reached"), "{out}");
}

/// A check which stops at the lock never compiled: it must not count as red before, which would hide a break.
#[test]
fn a_refused_lock_is_not_already_red() {
    let forge = forge();
    forge.on_main("o/first", &[(".ci/stale-lock", "")]);
    let (change, _) = forge.candidate("o/p", &[("src/lib.rs", "pub fn two() {}\n")]);
    let (code, out, err) = forge.test(&[&change]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("NOT JUDGED o/first: "), "{out}");
    assert!(!out.contains("ALREADY RED o/first"), "{out}");
}

#[test]
fn commits_file_tests_a_set_against_each_others_candidates() {
    let mut forge = Forge::new();
    forge.crate_("a", "pub fn one() {}\n", &[]);
    forge.crate_("b", "pub fn go() { a::one() }\n", &["a"]);
    let a_main = git(&forge.work("o/a"), &["rev-parse", "HEAD"]);
    let b_main = git(&forge.work("o/b"), &["rev-parse", "HEAD"]);
    // B's candidate calls `a::two()`, which exists only on A's candidate and not on A's main.
    let a_cand = forge.proposed(
        "o/a",
        "refs/queue/l/t",
        &[("src/lib.rs", "pub fn one() {}\npub fn two() {}\n")],
    );
    let b_cand = forge.proposed(
        "o/b",
        "refs/queue/l/t",
        &[("src/lib.rs", "pub fn go() { a::two() }\n")],
    );
    let (code, out, err) = forge.test_commits(&format!(
        "[commits]\n\"o/a\" = \"{a_cand}\"\n\"o/b\" = \"{b_cand}\"\n"
    ));
    assert_eq!(code, 0, "{out}{err}");
    assert!(has(&out, "ok o/a: passes with the change"), "{out}");
    assert!(has(&out, "ok o/b: passes with the change"), "{out}");
    // A second run with new commits against the same store (where mirror and work checkouts already exist).
    let a_cand2 = forge.proposed(
        "o/a",
        "refs/queue/l/t2",
        &[("src/lib.rs", "pub fn one() {}\npub fn three() {}\n")],
    );
    let b_cand2 = forge.proposed(
        "o/b",
        "refs/queue/l/t2",
        &[("src/lib.rs", "pub fn go() { a::three() }\n")],
    );
    let (code, out, err) = forge.test_commits(&format!(
        "[commits]\n\"o/a\" = \"{a_cand2}\"\n\"o/b\" = \"{b_cand2}\"\n"
    ));
    assert_eq!(code, 0, "{out}{err}");
    assert!(has(&out, "ok o/a: passes with the change"), "{out}");
    assert!(has(&out, "ok o/b: passes with the change"), "{out}");
    // Neither the forge nor the bare copies' refs moved to the candidates.
    assert_eq!(
        git(
            &forge.dir.path().join("forge/o/a.git"),
            &["rev-parse", "main"]
        ),
        a_main
    );
    assert_eq!(
        git(
            &forge.dir.path().join("forge/o/b.git"),
            &["rev-parse", "main"]
        ),
        b_main
    );
    assert_eq!(
        git(&forge.store().join("o/a.git"), &["for-each-ref"]),
        format!("{a_main} commit\trefs/heads/main")
    );
    assert_eq!(
        git(&forge.store().join("o/b.git"), &["for-each-ref"]),
        format!("{b_main} commit\trefs/heads/main")
    );
}

#[test]
fn commits_file_tests_every_repository_even_when_one_is_red() {
    let mut forge = Forge::new();
    forge.crate_("a", "pub fn one() {}\n", &[]);
    forge.crate_("b", "pub fn go() { a::one() }\n", &["a"]);
    forge.on_main(
        "o/a",
        &[(
            ".ci/ccid.toml",
            "[jobs.verify]\nchecks = [\"build\", \"lint\"]\ncommand = [\"ccid:run-declared-checks\"]\n",
        )],
    );
    let a_cand = forge.proposed(
        "o/a",
        "refs/heads/proposed",
        &[
            ("src/lib.rs", "pub fn one() {}\npub fn two() {}\n"),
            (".ci/red-lint", ""),
        ],
    );
    let b_cand = forge.proposed(
        "o/b",
        "refs/heads/proposed",
        &[("src/lib.rs", "pub fn go() { a::two() }\n")],
    );
    let (code, out, err) = forge.test_commits(&format!(
        "[commits]\n\"o/a\" = \"{a_cand}\"\n\"o/b\" = \"{b_cand}\"\n"
    ));
    assert_eq!(code, 1, "{out}{err}");
    assert!(
        has(
            &out,
            "RED o/a verify: fails with the change, passes without it"
        ),
        "{out}"
    );
    assert!(has(&out, "ok o/b: passes with the change"), "{out}");
}

#[test]
fn commits_file_with_missing_commit_is_not_judged() {
    let mut forge = Forge::new();
    forge.crate_("a", "pub fn one() {}\n", &[]);
    let missing = "0123456789abcdef0123456789abcdef01234567";
    let (code, out, err) = forge.test_commits(&format!("[commits]\n\"o/a\" = \"{missing}\"\n"));
    assert_eq!(code, 3, "{out}{err}");
    assert_eq!(err, "");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 1, "{out}");
    assert!(
        lines[0].starts_with("dependents: NOT JUDGED o/a: "),
        "{out}"
    );
    assert!(lines[0].contains(missing), "{out}");
}

#[test]
fn commits_file_refusals_exit_two_with_one_line() {
    let forge = Forge::new();
    let valid = "0123456789abcdef0123456789abcdef01234567";
    let upper = "0123456789ABCDEF0123456789abcdef01234567";
    let short = "0123456789abcdef0123456789abcdef0123456";
    let long = "0123456789abcdef0123456789abcdef012345678";
    let non_hex = "0123456789abcdef0123456789abcdef0123456g";

    // Unreadable file.
    let absent = forge.dir.path().join("no-such-file.toml");
    let (code, out, err) = forge.run_args(&[
        "test",
        "--commits",
        absent.to_str().unwrap(),
        forge.store().to_str().unwrap(),
    ]);
    assert_eq!(code, 2, "{out}{err}");
    assert_eq!(out, "");
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains("no-such-file.toml"), "{err}");

    let cases: &[(&str, &str, &str)] = &[
        ("unparseable", "[commits\n", "commits.toml"),
        (
            "duplicate key",
            &format!("[commits]\n\"o/a\" = \"{valid}\"\n\"o/a\" = \"{valid}\"\n"),
            "commits.toml",
        ),
        (
            "duplicate key by case",
            &format!("[commits]\n\"o/a\" = \"{valid}\"\n\"O/A\" = \"{valid}\"\n"),
            "o/a",
        ),
        ("no table", "", "commits"),
        ("commits not a table", "commits = \"x\"\n", "commits"),
        ("empty table", "[commits]\n", "commits"),
        (
            "unknown key",
            &format!("extra = 1\n[commits]\n\"o/a\" = \"{valid}\"\n"),
            "extra",
        ),
        (
            "unknown table",
            &format!("[other]\nx = 1\n[commits]\n\"o/a\" = \"{valid}\"\n"),
            "other",
        ),
        (
            "not owner/name",
            &format!("[commits]\n\"bad\" = \"{valid}\"\n"),
            "bad",
        ),
        (
            "traversal name",
            &format!("[commits]\n\"o/..\" = \"{valid}\"\n"),
            "o/..",
        ),
        (
            "short commit",
            &format!("[commits]\n\"o/a\" = \"{short}\"\n"),
            "o/a",
        ),
        (
            "long commit",
            &format!("[commits]\n\"o/a\" = \"{long}\"\n"),
            "o/a",
        ),
        (
            "uppercase commit",
            &format!("[commits]\n\"o/a\" = \"{upper}\"\n"),
            "o/a",
        ),
        (
            "non-hex commit",
            &format!("[commits]\n\"o/a\" = \"{non_hex}\"\n"),
            "o/a",
        ),
        ("non-string commit", "[commits]\n\"o/a\" = 123\n", "o/a"),
    ];
    for (label, content, needle) in cases {
        let (code, out, err) = forge.test_commits(content);
        assert_eq!(code, 2, "{label}: {out}{err}");
        assert_eq!(out, "", "{label}");
        assert_eq!(err.lines().count(), 1, "{label}: {err}");
        assert!(err.contains(needle), "{label}: {err}");
    }

    // Only `test --commits <file.toml> [<store>]` is accepted.
    let file = forge.dir.path().join("commits.toml");
    std::fs::write(&file, format!("[commits]\n\"o/a\" = \"{valid}\"\n")).unwrap();
    for bad_args in [
        vec![
            "plan",
            "--commits",
            file.to_str().unwrap(),
            forge.store().to_str().unwrap(),
        ],
        vec![
            "test",
            "--commits",
            file.to_str().unwrap(),
            forge.store().to_str().unwrap(),
            "extra",
        ],
        vec!["test", "--commits"],
    ] {
        let (code, out, err) = forge.run_args(&bad_args);
        assert_eq!(code, 2, "{bad_args:?}: {out}{err}");
        assert_eq!(out, "", "{bad_args:?}");
        assert!(err.contains("--commits <file.toml> [<store>]"), "{err}");
    }

    // Without a store the runner's cache folder is needed.
    let (code, out, err) = forge.run_args(&["test", "--commits", file.to_str().unwrap()]);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("CI_CACHE_ROOT"), "{err}");
}

/// Without a store a set has a folder of its own in the runner's build output. Its name has the shape the runner's
/// cleaner takes away when unused, and a run holds the lock by which that cleaner and a second run leave it alone.
#[test]
fn commits_file_without_a_store_uses_a_held_folder_of_the_runner() {
    let mut forge = Forge::new();
    forge.crate_("p", "pub fn one() {}\n", &[]);
    let base = git(&forge.work("o/p"), &["rev-parse", "HEAD"]);
    let targets = forge.dir.path().join("cache/targets");
    std::fs::create_dir_all(&targets).unwrap();
    let file = forge.dir.path().join("commits.toml");
    std::fs::write(&file, format!("[commits]\n\"o/p\" = \"{base}\"\n")).unwrap();
    let args = ["test", "--commits", file.to_str().unwrap()];
    let (code, out, err) = forge.run_args(&args);
    assert_eq!(code, 0, "{out}{err}");
    assert!(!err.contains("waiting"), "{err}");
    let folders: Vec<PathBuf> = std::fs::read_dir(&targets)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [folder] = folders.as_slice() else {
        panic!("one folder for one set: {folders:?}")
    };
    let name = folder.file_name().unwrap().to_str().unwrap();
    let digest = name.strip_prefix("commit-set-").unwrap();
    assert_eq!(digest.len(), 64, "{name}");
    assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()), "{name}");

    let held = std::fs::File::open(folder.join(".ccid/lock")).unwrap();
    held.lock().unwrap();
    std::thread::scope(|scope| {
        let second = scope.spawn(|| forge.run_args(&args));
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(!second.is_finished(), "the second run did not wait");
        held.unlock().unwrap();
        let (code, out, err) = second.join().unwrap();
        assert_eq!(code, 0, "{out}{err}");
        assert!(err.contains("waiting: another run uses"), "{err}");
    });
}

#[test]
fn commits_file_ignores_repositories_outside_the_set() {
    let mut forge = Forge::new();
    forge.crate_("a", "pub fn one() {}\n", &[]);
    forge.crate_("b", "pub fn go() { a::one() }\n", &["a"]);
    // Outside the set: follows A's main and would break on A's candidate.
    forge.crate_("outside", "pub fn go() { a::one() }\n", &["a"]);
    let a_cand = forge.proposed(
        "o/a",
        "refs/heads/proposed",
        &[("src/lib.rs", "pub fn two() {}\n")],
    );
    let b_cand = forge.proposed(
        "o/b",
        "refs/heads/proposed",
        &[("src/lib.rs", "pub fn go() { a::two() }\n")],
    );
    let (code, out, err) = forge.test_commits(&format!(
        "[commits]\n\"o/a\" = \"{a_cand}\"\n\"o/b\" = \"{b_cand}\"\n"
    ));
    assert_eq!(code, 0, "{out}{err}");
    assert!(has(&out, "ok o/a: passes with the change"), "{out}");
    assert!(has(&out, "ok o/b: passes with the change"), "{out}");
    assert!(!out.contains("outside"), "{out}");
    assert!(!forge.store().join("o/outside.git").exists());
    assert!(!forge.store().join("work/o/outside").exists());
}
