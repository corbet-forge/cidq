use cidqt::regen::run;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

/// Serializes the scenarios in this file: they share the process working
/// directory, and stub scripts must not be executed while another test is
/// rewriting one (which the kernel answers with ETXTBSY). The lock is held
/// for a whole scenario, from fixture setup to the last invocation.
static GATE: OnceLock<Mutex<()>> = OnceLock::new();

fn gate() -> &'static Mutex<()> {
    GATE.get_or_init(|| Mutex::new(()))
}

struct Fixture {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    state: PathBuf,
    out: PathBuf,
    config: PathBuf,
}

impl Fixture {
    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.repo.join(rel)).unwrap()
    }

    fn set_mode(&self, mode: &str) {
        std::fs::write(self.state.join("mode"), format!("{mode}\n")).unwrap();
    }

    fn set_ccid_present(&self, present: bool) {
        std::fs::write(
            self.state.join("ccid_present"),
            if present { "1\n" } else { "0\n" },
        )
        .unwrap();
    }

    fn refusing(&self, refusing: bool) {
        std::fs::write(
            self.state.join("refusing"),
            if refusing { "1\n" } else { "0\n" },
        )
        .unwrap();
    }

    fn invoke(&self, args: &[&str]) -> (i32, String, String) {
        let mut all = vec![
            "--config".to_owned(),
            self.config.to_string_lossy().into_owned(),
        ];
        all.extend(args.iter().map(|arg| (*arg).to_owned()));
        let envmap: HashMap<String, String> = HashMap::new();
        let env = |name: &str| envmap.get(name).cloned();
        let old_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&self.repo).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run(&all, &env, &mut stdout, &mut stderr);
        std::env::set_current_dir(&old_dir).unwrap();
        (
            code,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }
}

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// A repository with stub `list`, `build` and `ccid` commands in `bin/`, a
/// config naming them, and a git history whose `origin/main` the stubs see.
/// Stub scripts carry their state paths baked in, so parallel fixtures
/// cannot cross-talk through the environment.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("repo");
    let bin = root.join("bin");
    let state = root.join("state");
    let out = root.join("out");
    for sub in [&repo, &bin, &state, &out] {
        std::fs::create_dir_all(sub).unwrap();
    }
    for sub in ["lib", "hosts/nodes", "jobs"] {
        std::fs::create_dir_all(repo.join(sub)).unwrap();
        std::fs::create_dir_all(out.join(sub)).unwrap();
    }
    for (name, text) in [
        ("mode", "fresh\n"),
        ("ccid_present", "1\n"),
        ("refusing", "0\n"),
        ("forever", "0\n"),
        ("tworound", "0\n"),
    ] {
        std::fs::write(state.join(name), text).unwrap();
    }
    std::fs::write(out.join("lib/model.json"), "{\"v\":\"1\"}\n").unwrap();
    std::fs::write(out.join("hosts/nodes/boot.network"), "routes 1\n").unwrap();
    std::fs::write(out.join("jobs/plan.json"), "{\"jobs\":1}\n").unwrap();
    std::fs::write(state.join("ccid-out"), "{\"jobs\":1}\n").unwrap();

    let baked = |body: &str| {
        body.replace("__STATE__", &state.to_string_lossy())
            .replace("__OUT__", &out.to_string_lossy())
            .replace("__BIN__", &bin.to_string_lossy())
    };
    write_script(
        &bin.join("list"),
        &baked(
            "#!/bin/sh\nprintf '[\"lib/model.json\",\"hosts/nodes/boot.network\",\"jobs/plan.json\"]\\n'\n",
        ),
    );
    write_script(
        &bin.join("build"),
        &baked(
            "#!/bin/sh\n\
             mode=$(cat __STATE__/mode)\n\
             if [ \"$mode\" = still-changing ]; then\n\
             n=$(cat __STATE__/forever); n=$((n + 1)); printf '%s\\n' \"$n\" > __STATE__/forever\n\
             printf 'routes %s\\n' \"$n\" > __OUT__/hosts/nodes/boot.network\n\
             elif [ \"$mode\" = two-rounds ]; then\n\
             n=$(cat __STATE__/tworound); n=$((n + 1)); printf '%s\\n' \"$n\" > __STATE__/tworound\n\
             if [ \"$n\" = 1 ]; then printf 'round one\\n' > __OUT__/hosts/nodes/boot.network; fi\n\
             if [ \"$n\" = 2 ]; then printf 'model two\\n' > __OUT__/lib/model.json; fi\n\
             fi\n\
             printf '%s\\n' __OUT__\n",
        ),
    );
    write_script(
        &bin.join("ccid"),
        &baked(
            "#!/bin/sh\n\
             [ \"$1\" = render ] || exit 2\n\
             if [ \"$(cat __STATE__/refusing)\" = 1 ]; then echo refused >&2; exit 2; fi\n\
             repo=$3; check=0; [ \"${4:-}\" = --check ] && check=1\n\
             if [ \"$check\" = 1 ]; then cmp -s __STATE__/ccid-out \"$repo/.ci/jobs.json\" || exit 1; exit 0; fi\n\
             mkdir -p \"$repo/.ci\" && cp __STATE__/ccid-out \"$repo/.ci/jobs.json\"\n\
             printf '{\"files\":[\".ci/jobs.json\"]}\\n'\n",
        ),
    );
    write_script(
        &bin.join("finder"),
        &baked(
            "#!/bin/sh\n\
             if [ \"$(cat __STATE__/ccid_present)\" = 1 ]; then printf '%s\\n' __BIN__/ccid; else echo no ccid >&2; exit 1; fi\n",
        ),
    );

    let config = serde_json::json!({
        "list_cmd": [bin.join("list").to_string_lossy(), "{rev}"],
        "build_cmd": [bin.join("build").to_string_lossy()],
        "ccid_finder_cmd": [bin.join("finder").to_string_lossy()],
    });
    let config_path = repo.join("regen.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    for (rel, text) in [
        ("lib/model.json", "{\"v\":\"1\"}\n"),
        ("hosts/nodes/boot.network", "routes 1\n"),
        ("jobs/plan.json", "{\"jobs\":1}\n"),
        (".ci/ccid.toml", "schema = 1\n"),
        (".ci/jobs.json", "{\"jobs\":1}\n"),
    ] {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    let fixture = Fixture {
        _dir: dir,
        repo,
        state,
        out,
        config: config_path,
    };
    git(&fixture, &["init", "-q", "-b", "main", "."]);
    git(&fixture, &["add", "-A"]);
    git(&fixture, &["commit", "-q", "-m", "base"]);
    git(
        &fixture,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    fixture
}

fn git(fixture: &Fixture, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(&fixture.repo)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@invalid")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn bump(fixture: &Fixture, tag: &str) {
    std::fs::write(
        fixture.out.join("lib/model.json"),
        format!("{{\"v\":\"{tag}\"}}\n"),
    )
    .unwrap();
    std::fs::write(
        fixture.out.join("hosts/nodes/boot.network"),
        format!("routes {tag}\n"),
    )
    .unwrap();
    std::fs::write(
        fixture.out.join("jobs/plan.json"),
        format!("{{\"jobs\":{tag}}}\n"),
    )
    .unwrap();
    std::fs::write(
        fixture.state.join("ccid-out"),
        format!("{{\"jobs\":{tag}}}\n"),
    )
    .unwrap();
}

/// One sequential run through every scenario, as in the shell test this
/// ports: fresh, stale, adapter-only stale, refusing renderer, missing
/// renderer, `--list`, then two-round convergence and the three-round
/// failure.
#[test]
fn regen_generated_scenarios() {
    let _lock = gate().lock().unwrap();
    let fixture = fixture();

    // Fresh tree: --check passes, a plain run changes nothing and names
    // every generated path, the configured list and the renderer's alike.
    let (code, out, err) = fixture.invoke(&["--check"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "regen-generated: the generated files are fresh\n");
    assert_eq!(err, "");
    let (code, out, err) = fixture.invoke(&[]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(err, "");
    for path in [
        "lib/model.json",
        "hosts/nodes/boot.network",
        "jobs/plan.json",
        ".ci/jobs.json",
    ] {
        assert!(out.lines().any(|line| line == path), "{path} in {out}");
    }
    assert_eq!(fixture.read("hosts/nodes/boot.network"), "routes 1\n");

    // Stale tree: --check names each file and the adapters, one plain run
    // rewrites them all, and --check is fresh at once.
    bump(&fixture, "2");
    let (code, out, err) = fixture.invoke(&["--check"]);
    assert_eq!(code, 1);
    assert_eq!(out, "");
    assert!(
        err.starts_with("regen-generated: stale generated file(s):\n"),
        "{err}"
    );
    for path in [
        "lib/model.json",
        "hosts/nodes/boot.network",
        "jobs/plan.json",
        "the ccid adapters",
        "run cidq regen and commit",
    ] {
        assert!(err.contains(path), "{path} in {err}");
    }
    let (code, _out, err) = fixture.invoke(&[]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(fixture.read("lib/model.json"), "{\"v\":\"2\"}\n");
    assert_eq!(fixture.read("hosts/nodes/boot.network"), "routes 2\n");
    assert_eq!(fixture.read("jobs/plan.json"), "{\"jobs\":2}\n");
    assert_eq!(fixture.read(".ci/jobs.json"), "{\"jobs\":2}\n");
    let (code, out, err) = fixture.invoke(&["--check"]);
    assert_eq!(code, 0, "{err} {out}");

    // Only the adapter is stale: --check still fails, one run fixes it.
    std::fs::write(fixture.state.join("ccid-out"), "{\"jobs\":3}\n").unwrap();
    let (code, _out, err) = fixture.invoke(&["--check"]);
    assert_eq!(code, 1);
    assert!(err.contains("the ccid adapters"), "{err}");
    assert!(!err.contains("lib/model.json"), "{err}");
    let (code, _out, err) = fixture.invoke(&[]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(fixture.read(".ci/jobs.json"), "{\"jobs\":3}\n");

    // The renderer refuses: the run fails and says so.
    fixture.refusing(true);
    let (code, _out, err) = fixture.invoke(&[]);
    assert_eq!(code, 1);
    assert!(err.contains("ccid render failed"), "{err}");
    fixture.refusing(false);

    // No released renderer: a warning, the configured files are still
    // written and checked, and the adapters are skipped.
    fixture.set_ccid_present(false);
    bump(&fixture, "4");
    let (code, _out, err) = fixture.invoke(&[]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("no released ccid"), "{err}");
    assert_eq!(fixture.read("hosts/nodes/boot.network"), "routes 4\n");
    bump(&fixture, "5");
    let (code, _out, err) = fixture.invoke(&["--check"]);
    assert_eq!(code, 1);
    assert!(err.contains("no released ccid"), "{err}");
    assert!(err.contains("hosts/nodes/boot.network"), "{err}");
    assert!(
        !err.contains("the ccid adapters (ccid render --check names them)"),
        "{err}"
    );
    fixture.set_ccid_present(true);

    // --list: the configured paths of origin/main and the renderer's own.
    let (code, out, err) = fixture.invoke(&["--list"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "lib/model.json\nhosts/nodes/boot.network\njobs/plan.json\n.ci/jobs.json\n"
    );

    // Two rounds to converge: each round changes one more file.
    fixture.set_mode("two-rounds");
    let (code, _out, err) = fixture.invoke(&[]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(fixture.read("hosts/nodes/boot.network"), "round one\n");
    assert_eq!(fixture.read("lib/model.json"), "model two\n");

    // Still changing after three rounds: exit 1 with the named message.
    fixture.set_mode("still-changing");
    let (code, _out, err) = fixture.invoke(&[]);
    assert_eq!(code, 1);
    assert_eq!(
        err,
        "regen-generated: the generated files still change after three rounds\n"
    );
}

#[test]
fn bad_config_and_bad_flags_exit_two() {
    let _lock = gate().lock().unwrap();
    let fixture = fixture();
    let invoke_args = |args: &[String], envmap: &HashMap<String, String>| {
        let env = |name: &str| envmap.get(name).cloned();
        let old_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&fixture.repo).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run(args, &env, &mut stdout, &mut stderr);
        std::env::set_current_dir(&old_dir).unwrap();
        (
            code,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    };
    let empty: HashMap<String, String> = HashMap::new();

    let (code, out, err) = invoke_args(&[], &empty);
    assert_eq!(code, 2);
    assert_eq!(out, "");
    assert!(err.contains("--config"), "{err}");

    for args in [
        vec!["--list".to_owned(), "--check".to_owned()],
        vec!["--bogus".to_owned()],
        vec!["--config".to_owned()],
        vec!["extra".to_owned()],
    ] {
        let (code, _out, err) = invoke_args(&args, &empty);
        assert_eq!(code, 2, "{args:?}: {err}");
        assert!(err.contains("usage:"), "{err}");
    }

    let missing = fixture.repo.join("missing.json");
    let (code, _out, err) = invoke_args(
        &[
            "--config".to_owned(),
            missing.to_string_lossy().into_owned(),
        ],
        &empty,
    );
    assert_eq!(code, 2);
    assert!(err.contains("--config"), "{err}");

    let bad = fixture.repo.join("bad.json");
    std::fs::write(&bad, "not json").unwrap();
    let (code, _out, err) = invoke_args(
        &["--config".to_owned(), bad.to_string_lossy().into_owned()],
        &empty,
    );
    assert_eq!(code, 2);
    assert!(err.contains("--config"), "{err}");

    let empty_cmds = fixture.repo.join("empty.json");
    std::fs::write(&empty_cmds, "{\"list_cmd\":[],\"build_cmd\":[]}\n").unwrap();
    let (code, _out, err) = invoke_args(
        &[
            "--config".to_owned(),
            empty_cmds.to_string_lossy().into_owned(),
        ],
        &empty,
    );
    assert_eq!(code, 2);
    assert!(err.contains("--config"), "{err}");

    // The configuration may also arrive through the environment.
    let mut envmap = HashMap::new();
    envmap.insert(
        "QUEUE_REGEN_CONFIG".to_owned(),
        fixture
            .repo
            .join("nope.json")
            .to_string_lossy()
            .into_owned(),
    );
    let (code, _out, err) = invoke_args(&[], &envmap);
    assert_eq!(code, 2);
    assert!(err.contains("--config"), "{err}");
}
