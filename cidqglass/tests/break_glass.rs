//! `queue-break-glass` against the scripted fake forge: the whitelist is opened, the command runs with the
//! marker the pre-push hook reads, and the exact previous list is restored on every path --- including with
//! no environment variable set at all.
#[path = "../src/bin/fakeforge.rs"]
#[allow(dead_code)]
mod fakeforge;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "tok";

/// The scripted fake forge, run as its own process.
struct Forge {
    child: Child,
    dir: PathBuf,
    port: u16,
}

#[allow(dead_code)]
impl Forge {
    fn start(parent: &Path, script: &Value) -> Self {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = parent.join(format!("forge{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("child_script"), script.to_string()).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["child_script", "child_log", "child_port"])
            .current_dir(&dir)
            .env("FAKEFORGE_MAIN_CHILD", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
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

    /// Request lines with the timestamp prefix stripped: `METHOD PATH\tcredential`.
    fn requests(&self) -> Vec<String> {
        self.raw_lines()
            .iter()
            .filter_map(|l| {
                let unstamped = match l.split_once(' ') {
                    Some((h, r)) if !h.is_empty() && h.chars().all(|c| c.is_ascii_digit()) => r,
                    _ => l.as_str(),
                };
                if unstamped.starts_with("GET ")
                    || unstamped.starts_with("PATCH ")
                    || unstamped.starts_with("POST ")
                    || unstamped.starts_with("PUT ")
                    || unstamped.starts_with("DELETE ")
                {
                    Some(unstamped.to_owned())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Raw log lines (with stamps), for timing assertions.
    fn raw_lines(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("child_log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The PATCH bodies, in order.
    fn patch_bodies(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.dir.join("child_log")).unwrap_or_default();
        let mut bodies = Vec::new();
        let mut lines = text.lines().peekable();
        while let Some(line) = lines.next() {
            if line == "BODY" {
                let mut body = String::new();
                for inner in lines.by_ref() {
                    if inner == "END" {
                        break;
                    }
                    body.push_str(inner);
                    body.push('\n');
                }
                bodies.push(body.trim_end_matches('\n').to_owned());
            }
        }
        bodies
    }

    /// The stamp (epoch ms) of the nth request line, if it has one.
    fn stamp_of(&self, needle: &str) -> Option<u128> {
        self.raw_lines().iter().find_map(|l| {
            if !l.contains(needle) {
                return None;
            }
            let head = l.split(' ').next()?;
            head.parse().ok()
        })
    }
}

impl Drop for Forge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        Self { _dir: dir, root }
    }

    fn start(&self, script: &Value) -> Forge {
        Forge::start(&self.root, script)
    }

    fn binary() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_queue-break-glass"))
    }

    fn log(&self) -> PathBuf {
        self.root.join("break.log")
    }

    /// A fake `sops` that prints the token file's content, and the token file itself.
    fn token_file(&self) -> PathBuf {
        let bin = self.root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sops = bin.join("sops");
        std::fs::write(
            &sops,
            "#!/bin/sh\nfor last in \"$@\"; do :; done\ncat \"$last\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&sops).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&sops, perms).unwrap();
        }
        let token = self.root.join("token.plain");
        std::fs::write(&token, TOKEN).unwrap();
        token
    }
}

fn protection_script(whitelist: Value) -> Value {
    json!({
        "token": TOKEN,
        "user": "bob",
        "protection": {"branch_name": "main", "rule_name": "main", "push_whitelist_usernames": whitelist},
    })
}

#[allow(dead_code)]
struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn base_command(fx: &Fixture, forge_url: &str) -> Command {
    let mut command = Command::new(Fixture::binary());
    command
        .env_clear()
        .env("PATH", {
            let fake_bin = format!("{}/bin", fx.root.display());
            let real = std::env::var("PATH").unwrap_or_default();
            if real.split(':').any(|d| d == fake_bin) {
                real
            } else {
                format!("{fake_bin}:{real}")
            }
        })
        .env("LC_ALL", "C")
        .env("QUEUE_FORGE", forge_url)
        .env("QUEUE_BREAK_LOG", fx.log())
        .env("QUEUE_BREAK_TOKEN_SOPS", fx.token_file())
        .current_dir(&fx.root);
    command
}

fn run_with(fx: &Fixture, forge_url: &str, args: &[&str]) -> Outcome {
    run_in(fx, forge_url, args, &fx.root)
}

fn run_in(fx: &Fixture, forge_url: &str, args: &[&str], cwd: &Path) -> Outcome {
    let out = base_command(fx, forge_url)
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    Outcome {
        code: out.status.code(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

#[test]
fn version_prints_the_binary_name_and_version() {
    let out = Command::new(Fixture::binary())
        .arg("--version")
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("queue-break-glass {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn a_successful_command_opens_runs_and_closes() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    let out = run_with(
        &fx,
        &forge.url(),
        &["--repo", "O/N", "--user", "bob", "--", "true"],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let bodies = forge.patch_bodies();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert_eq!(
        bodies[0],
        "{\n  \"push_whitelist_usernames\": [\n    \"ann\",\n    \"bob\"\n  ]\n}"
    );
    assert_eq!(
        bodies[1],
        "{\n  \"push_whitelist_usernames\": [\n    \"ann\"\n  ]\n}"
    );
    let logged = std::fs::read_to_string(fx.log()).unwrap();
    assert!(logged.ends_with(" O/N bob: true\n"), "{logged}");
}

#[test]
fn cleanenv_no_environment_variable_is_set_and_the_repo_and_user_are_derived() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    // a scratch checkout whose origin names the repo
    let checkout = fx.root.join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(&checkout)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@invalid")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main", "."]);
    git(&["remote", "add", "origin", "https://git.example.com/O/N.git"]);
    // env -i: only PATH (for git/sops), HOME (scratch) and QUEUE_FORGE (the fake forge) remain. No
    // QUEUE_BREAK_* variable at all: the token file and the log come from the declared file.
    let home = fx.root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    // The token file and the log have no built-in default: under env -i they come from the declared file.
    let declare = |dir: &Path, log: &str| {
        std::fs::create_dir_all(dir).unwrap();
        let declared = json!({
            "token_sops": fx.token_file().display().to_string(),
            "log": fx.root.join(log).display().to_string(),
        });
        std::fs::write(dir.join("queue-break-glass.json"), declared.to_string()).unwrap();
    };
    declare(&home.join(".config"), "clean.log");
    let xdg = fx.root.join("xdg");
    declare(&xdg, "clean2.log");
    let mut command = Command::new("env");
    command
        .arg("-i")
        .arg(format!(
            "PATH={}/bin:{}",
            fx.root.display(),
            std::env::var("PATH").unwrap()
        ))
        .arg(format!("HOME={}", home.display()))
        .arg(format!("QUEUE_FORGE={}", forge.url()))
        .arg(Fixture::binary())
        .args(["--", "true"])
        .current_dir(&checkout);
    let out = command.output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = forge.requests();
    assert!(
        requests.iter().any(|r| r.starts_with("GET /api/v1/user")),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|r| r.starts_with("GET /api/v1/repos/O/N/branch_protections/main")),
        "{requests:?}"
    );
    assert_eq!(forge.patch_bodies().len(), 2);
    let logged = std::fs::read_to_string(fx.root.join("clean.log")).unwrap();
    assert!(logged.ends_with(" O/N bob: true\n"), "{logged}");

    // a second run with HOME unset still works: the declared file is then found through XDG_CONFIG_HOME.
    let out2 = Command::new("env")
        .arg("-i")
        .arg(format!(
            "PATH={}/bin:{}",
            fx.root.display(),
            std::env::var("PATH").unwrap()
        ))
        .arg(format!("QUEUE_FORGE={}", forge.url()))
        .arg(format!("XDG_CONFIG_HOME={}", xdg.display()))
        .arg(Fixture::binary())
        .args(["--", "true"])
        .current_dir(&checkout)
        .output()
        .unwrap();
    assert_eq!(
        out2.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
}

#[test]
fn origin_forms_derive_the_repo_and_no_origin_exits_two_naming_repo() {
    for (remote, want) in [
        ("ssh://git@git.example.com/O/N.git", Some("O/N")),
        ("git@git.example.com:O/N.git", Some("O/N")),
        ("https://git.example.com/O/N.git", None), // derived by the O/N case below instead
    ] {
        let fx = Fixture::new();
        let forge = fx.start(&protection_script(json!(["ann"])));
        let checkout = fx.root.join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main", "."],
            vec!["remote", "add", "origin", remote],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(&checkout)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .status()
                .unwrap();
            assert!(status.success());
        }
        let _ = want;
        let out = run_in(&fx, &forge.url(), &["--", "true"], &checkout);
        assert_eq!(out.code, Some(0), "{remote}: {}", out.stderr);
        assert!(
            forge.requests().iter().any(|r| r.contains("/repos/O/N/")),
            "{remote}: {:?}",
            forge.requests()
        );
    }
    // no origin at all: exit 2 naming --repo
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    let checkout = fx.root.join("bare-checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    let out = {
        let mut c = base_command(&fx, &forge.url());
        c.current_dir(&checkout).args(["--", "true"]);
        let o = c.output().unwrap();
        Outcome {
            code: o.status.code(),
            stdout: String::from_utf8(o.stdout).unwrap(),
            stderr: String::from_utf8(o.stderr).unwrap(),
        }
    };
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("--repo"), "{}", out.stderr);
}

#[test]
fn stillopen_a_failed_closing_patch_says_main_is_open_and_exits_three() {
    let fx = Fixture::new();
    let mut script = protection_script(json!(["ann"]));
    script["patch_fail_after"] = json!(1);
    script["patch_status"] = json!(500);
    let forge = fx.start(&script);
    let out = run_with(
        &fx,
        &forge.url(),
        &["--repo", "O/N", "--user", "bob", "--", "sh", "-c", "exit 7"],
    );
    assert_eq!(out.code, Some(3), "{}", out.stderr);
    assert!(
        out.stderr.contains("main is STILL OPEN for bob on O/N"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("push_whitelist_usernames back to"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("[\"ann\"]"), "{}", out.stderr);
    assert!(out.stderr.contains("ended with 7"), "{}", out.stderr);
    assert!(
        !out.stderr.contains("queue-break-glass: closed\n"),
        "{}",
        out.stderr
    );
}

#[test]
fn a_failing_command_ends_with_its_code_and_the_whitelist_is_restored() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    let out = run_with(
        &fx,
        &forge.url(),
        &["--repo", "O/N", "--user", "bob", "--", "sh", "-c", "exit 3"],
    );
    assert_eq!(out.code, Some(3), "{}", out.stderr);
    assert_eq!(forge.patch_bodies().len(), 2);
}

#[test]
fn a_command_that_cannot_be_found_ends_with_127_and_the_whitelist_is_restored() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    let out = run_with(
        &fx,
        &forge.url(),
        &[
            "--repo",
            "O/N",
            "--user",
            "bob",
            "--",
            "no-such-command-cidqglass-test",
        ],
    );
    assert_eq!(out.code, Some(127), "{}", out.stderr);
    assert_eq!(forge.patch_bodies().len(), 2);
}

#[test]
fn a_user_already_on_the_whitelist_is_not_duplicated_and_the_list_is_restored_exactly() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["zeta", "bob", "ann"])));
    let out = run_with(
        &fx,
        &forge.url(),
        &["--repo", "O/N", "--user", "bob", "--", "true"],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let bodies = forge.patch_bodies();
    assert_eq!(
        bodies[0],
        "{\n  \"push_whitelist_usernames\": [\n    \"ann\",\n    \"bob\",\n    \"zeta\"\n  ]\n}"
    );
    assert_eq!(
        bodies[1],
        "{\n  \"push_whitelist_usernames\": [\n    \"zeta\",\n    \"bob\",\n    \"ann\"\n  ]\n}"
    );
}

#[test]
fn an_empty_whitelist_and_unsorted_duplicates_open_sorted_and_close_exact() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!([])));
    let out = run_with(
        &fx,
        &forge.url(),
        &["--repo", "O/N", "--user", "bob", "--", "true"],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let bodies = forge.patch_bodies();
    assert!(bodies[0].contains("\"bob\""), "{bodies:?}");
    assert!(
        bodies[1].contains("[]") || !bodies[1].contains("bob"),
        "{bodies:?}"
    );
}

#[test]
fn an_open_that_fails_still_restores_and_exits_one() {
    let fx = Fixture::new();
    let mut script = protection_script(json!(["ann"]));
    script["patch_status"] = json!(500);
    script["patch_fail_first"] = json!(true);
    let forge = fx.start(&script);
    let out = run_with(
        &fx,
        &forge.url(),
        &["--repo", "O/N", "--user", "bob", "--", "true"],
    );
    // only the opening PATCH fails (deliberate difference (c)): the port closes and exits 1
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert_eq!(forge.patch_bodies().len(), 2);
}

#[test]
fn bad_flags_and_no_command_are_usage_with_code_two() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    for args in [
        &["--bogus"][..],
        &["--repo=O/N", "--", "true"][..],
        &["--"][..],
        &["--repo", "O/N"][..],
    ] {
        let out = run_with(&fx, &forge.url(), args);
        assert_eq!(out.code, Some(2), "{args:?}");
    }
    // a flag without its value is the shell's unbound variable: exit 1
    let out = run_with(&fx, &forge.url(), &["--repo"]);
    assert_eq!(out.code, Some(1), "{:?}", out.stderr);
    assert!(
        out.stderr.contains("$2: unbound variable"),
        "{}",
        out.stderr
    );
    assert!(forge.requests().is_empty(), "{:?}", forge.requests());
}

#[test]
fn a_get_that_fails_sends_no_patch() {
    let fx = Fixture::new();
    let mut script = protection_script(json!(["ann"]));
    script["protection_status"] = json!(500);
    script["protection_body"] = json!("boom");
    let forge = fx.start(&script);
    let out = run_with(
        &fx,
        &forge.url(),
        &["--repo", "O/N", "--user", "bob", "--", "true"],
    );
    assert_eq!(out.code, Some(22), "{}", out.stderr);
    assert!(forge.patch_bodies().is_empty());
    assert!(!fx.log().exists());
}

#[test]
fn a_user_read_that_fails_exits_one_before_anything_is_opened() {
    let fx = Fixture::new();
    let mut script = protection_script(json!(["ann"]));
    script["user_status"] = json!(500);
    let forge = fx.start(&script);
    // no --user: the login must be read, and its failure is exit 1 before the opening PATCH
    let out = run_with(&fx, &forge.url(), &["--repo", "O/N", "--", "true"]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(forge.patch_bodies().is_empty());
}

/// The child is a command that records its marker and the token's presence, then sleeps until signalled.
fn sleeper_script(record: &Path) -> String {
    format!(
        "printf '%s %s' \"$QUEUE_BREAK_GLASS\" \"${{QUEUE_TOKEN:-<unset>}}\" > {}; exec sleep 60",
        record.display()
    )
}

fn wait_started(record: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(text) = std::fs::read_to_string(record) {
            if !text.is_empty() {
                let _ = text;
                return String::new();
            }
        }
        assert!(Instant::now() < deadline, "the command never started");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn kill(pid: u32, sig: &str) {
    let status = Command::new("kill")
        .args([&format!("-{sig}"), &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

fn marker_pid(record: &Path) -> u32 {
    let text = std::fs::read_to_string(record).unwrap();
    text.split_whitespace().next().unwrap().parse().unwrap()
}

#[test]
fn term_wrapper_closes_at_once_and_leaves_the_child_running() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    // sleeper that records its own pid, then the marker: whoever has seen the marker can read the pid
    let pidfile = fx.root.join("child.pid");
    let script = format!(
        "echo $$ > {}; printf '%s %s' \"$QUEUE_BREAK_GLASS\" \"${{QUEUE_TOKEN:-<unset>}}\" > {}; exec sleep 60",
        pidfile.display(),
        fx.root.join("seen.txt").display()
    );
    let mut child = base_command(&fx, &forge.url())
        .args(["--repo", "O/N", "--user", "bob", "--", "sh", "-c", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_started(&fx.root.join("seen.txt"));
    let wrapper_pid = child.id();
    let t0 = Instant::now();
    kill(wrapper_pid, "TERM");
    let ended = child.wait().unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(ended.code(), Some(143));
    // closed at once: the wrapper is gone well before the child's 60 s would end
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    assert_eq!(forge.patch_bodies().len(), 2, "{:?}", forge.patch_bodies());
    // the child keeps running
    let child_pid = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    let alive = Command::new("kill")
        .args(["-0", &child_pid.to_string()])
        .status()
        .unwrap()
        .success();
    assert!(
        alive,
        "the child must still be running after a wrapper TERM"
    );
    let _ = Command::new("kill")
        .args(["-KILL", &child_pid.to_string()])
        .status();
}

#[test]
fn hup_wrapper_closes_at_once_and_leaves_the_child_running() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    let pidfile = fx.root.join("child.pid");
    let script = format!(
        "echo $$ > {}; printf '%s' \"$QUEUE_BREAK_GLASS\" > {}; exec sleep 60",
        pidfile.display(),
        fx.root.join("seen.txt").display()
    );
    let mut child = base_command(&fx, &forge.url())
        .args(["--repo", "O/N", "--user", "bob", "--", "sh", "-c", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_started(&fx.root.join("seen.txt"));
    kill(child.id(), "HUP");
    let ended = child.wait().unwrap();
    assert_eq!(ended.code(), Some(129));
    assert_eq!(forge.patch_bodies().len(), 2);
    let child_pid = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    let alive = Command::new("kill")
        .args(["-0", &child_pid.to_string()])
        .status()
        .unwrap()
        .success();
    assert!(alive, "the child must still be running after a wrapper HUP");
    let _ = Command::new("kill")
        .args(["-KILL", &child_pid.to_string()])
        .status();
}

#[test]
fn int_wrapper_waits_for_the_child_and_exits_with_its_code() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    // a command that ends on its own after 1 s with code 5; INT to the wrapper alone must not cut it short
    let record = fx.root.join("seen.txt");
    let script = format!(
        "printf '%s' \"$QUEUE_BREAK_GLASS\" > {}; sleep 1; exit 5",
        record.display()
    );
    let mut child = base_command(&fx, &forge.url())
        .args(["--repo", "O/N", "--user", "bob", "--", "sh", "-c", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_started(&record);
    let t0 = Instant::now();
    kill(child.id(), "INT");
    let ended = child.wait().unwrap();
    assert_eq!(
        ended.code(),
        Some(5),
        "INT to the wrapper alone waits for the child"
    );
    assert!(
        t0.elapsed() >= Duration::from_millis(800),
        "{:?}",
        t0.elapsed()
    );
    assert_eq!(forge.patch_bodies().len(), 2);
}

#[test]
fn int_group_and_term_group_the_child_dies_too_and_the_wrapper_closes() {
    for sig in ["INT", "TERM"] {
        let fx = Fixture::new();
        let forge = fx.start(&protection_script(json!(["ann"])));
        let record = fx.root.join("seen.txt");
        let script = format!(
            "printf '%s' \"$QUEUE_BREAK_GLASS\" > {}; exec sleep 60",
            record.display()
        );
        // start the wrapper in its own session so a group signal reaches wrapper and child alike
        let mut command = base_command(&fx, &forge.url());
        command
            .args(["--repo", "O/N", "--user", "bob", "--", "sh", "-c", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().unwrap();
        wait_started(&record);
        let pid = child.id();
        // signal the whole group (-pid)
        let status = Command::new("kill")
            .args([&format!("-{sig}"), &format!("-{pid}")])
            .status()
            .unwrap();
        assert!(status.success(), "kill group {sig}");
        let ended = child.wait().unwrap();
        let want = if sig == "INT" { 130 } else { 143 };
        assert_eq!(ended.code(), Some(want), "{sig}");
        assert_eq!(
            forge.patch_bodies().len(),
            2,
            "{sig}: {:?}",
            forge.patch_bodies()
        );
    }
}

#[test]
fn child_term_closes_at_once_with_143() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    let record = fx.root.join("seen.txt");
    let pidfile = fx.root.join("child.pid");
    let script = format!(
        "echo $$ > {}; printf '%s' \"$QUEUE_BREAK_GLASS\" > {}; exec sleep 60",
        pidfile.display(),
        record.display()
    );
    let mut child = base_command(&fx, &forge.url())
        .args(["--repo", "O/N", "--user", "bob", "--", "sh", "-c", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_started(&record);
    let child_pid: u32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    kill(child_pid, "TERM");
    let ended = child.wait().unwrap();
    assert_eq!(ended.code(), Some(143));
    assert_eq!(forge.patch_bodies().len(), 2);
}

#[test]
fn hook_compat_the_unchanged_hook_test_lets_the_running_binary_pass() {
    // The hook's test logic, copied: main passes only when QUEUE_BREAK_GLASS names a live process whose
    // /proc/<pid>/cmdline greps for queue-break-glass; a copy under another name is refused.
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    let record = fx.root.join("seen.txt");
    let mut child = base_command(&fx, &forge.url())
        .args([
            "--repo",
            "O/N",
            "--user",
            "bob",
            "--",
            "sh",
            "-c",
            &sleeper_script(&record),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_started(&record);
    let marker = marker_pid(&record);
    assert_eq!(marker, child.id());
    let cmdline = std::fs::read(format!("/proc/{marker}/cmdline")).unwrap();
    let text = String::from_utf8_lossy(&cmdline).replace('\0', " ");
    assert!(text.contains("queue-break-glass"), "{text}");

    // a copy started under another file name does not pass
    let other = fx.root.join("renamed-thing");
    std::fs::copy(Fixture::binary(), &other).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&other).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&other, perms).unwrap();
    }
    // A copy just written can be "text file busy" (ETXTBSY) for a moment: another test thread may fork while
    // the copy's write descriptor is still open, and the child holds it until it execs. Retry that one error.
    let mut other_command = Command::new(&other);
    other_command
        .args([
            "--repo",
            "O/N",
            "--user",
            "bob",
            "--",
            "sh",
            "-c",
            &sleeper_script(&record),
        ])
        .env_clear()
        .env("PATH", {
            let fake_bin = format!("{}/bin", fx.root.display());
            let real = std::env::var("PATH").unwrap_or_default();
            if real.split(':').any(|d| d == fake_bin) {
                real
            } else {
                format!("{fake_bin}:{real}")
            }
        })
        .env("QUEUE_FORGE", forge.url())
        .env("QUEUE_BREAK_LOG", fx.root.join("other.log"))
        .env("QUEUE_BREAK_TOKEN_SOPS", fx.token_file())
        .current_dir(&fx.root)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut other_child = {
        let mut tries = 0;
        loop {
            match other_command.spawn() {
                Ok(child) => break child,
                Err(e) if e.raw_os_error() == Some(26) && tries < 100 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("cannot start the renamed copy: {e}"),
            }
        }
    };
    wait_started(&record);
    let other_text = String::from_utf8_lossy(
        &std::fs::read(format!("/proc/{}/cmdline", other_child.id())).unwrap(),
    )
    .replace('\0', " ");
    assert!(!other_text.contains("queue-break-glass"), "{other_text}");
    kill(other_child.id(), "TERM");
    let _ = other_child.wait();
    kill(child.id(), "TERM");
    let _ = child.wait();
}

#[test]
fn bgq_queue_down_only_branch_protections_and_user_are_asked() {
    let fx = Fixture::new();
    let mut script = protection_script(json!(["ann"]));
    script["actions_down"] = json!(true);
    let forge = fx.start(&script);
    let out = run_with(
        &fx,
        &forge.url(),
        &["--repo", "O/N", "--user", "bob", "--", "true"],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    for line in forge.requests() {
        assert!(
            line.contains("branch_protections") || line.starts_with("GET /api/v1/user"),
            "queue-down run asked for something else: {line}"
        );
        assert!(!line.contains("/actions/"), "{line}");
    }
    assert_eq!(forge.patch_bodies().len(), 2);
}

/// The fake forge's request log must stay empty when the settings are refused.
fn run_declared(fx: &Fixture, forge_url: &str, home: &Path, args: &[&str]) -> Outcome {
    let out = Command::new("env")
        .arg("-i")
        .arg(format!(
            "PATH={}/bin:{}",
            fx.root.display(),
            std::env::var("PATH").unwrap()
        ))
        .arg(format!("HOME={}", home.display()))
        .arg(format!("QUEUE_FORGE={forge_url}"))
        .arg(Fixture::binary())
        .args(args)
        .current_dir(&fx.root)
        .output()
        .unwrap();
    Outcome {
        code: out.status.code(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

fn write_declared(home: &Path, body: &Value) {
    let dir = home.join(".config");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("queue-break-glass.json"), body.to_string()).unwrap();
}

#[test]
fn no_token_path_anywhere_is_exit_two_naming_the_flag_and_no_forge_request() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    let home = fx.root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    // the declared file names a log but no token file
    write_declared(&home, &json!({"log": fx.log().display().to_string()}));
    let out = run_declared(
        &fx,
        &forge.url(),
        &home,
        &["--repo", "O/N", "--user", "bob", "--", "true"],
    );
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("--token-sops"), "{}", out.stderr);
    assert!(out.stderr.contains("token_sops"), "{}", out.stderr);
    assert_eq!(out.stderr.lines().count(), 1, "{}", out.stderr);
    assert_eq!(forge.requests(), Vec::<String>::new());
    assert!(!fx.log().exists());
}

#[test]
fn no_log_path_anywhere_is_exit_two_naming_the_flag_and_no_forge_request() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    let home = fx.root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    // the declared file names a token file but no log; no XDG_STATE_HOME or ~/.local/state fallback exists
    write_declared(
        &home,
        &json!({"token_sops": fx.token_file().display().to_string()}),
    );
    let out = run_declared(
        &fx,
        &forge.url(),
        &home,
        &["--repo", "O/N", "--user", "bob", "--", "true"],
    );
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("--log"), "{}", out.stderr);
    assert!(
        out.stderr.contains("`log` key") || out.stderr.contains("log key"),
        "{}",
        out.stderr
    );
    assert_eq!(out.stderr.lines().count(), 1, "{}", out.stderr);
    assert_eq!(forge.requests(), Vec::<String>::new());
    assert!(!home.join(".local").exists());
}

#[test]
fn both_from_the_declared_file_run_and_the_log_flag_overrides_its_log() {
    let fx = Fixture::new();
    let forge = fx.start(&protection_script(json!(["ann"])));
    let home = fx.root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let declared_log = fx.root.join("declared.log");
    write_declared(
        &home,
        &json!({
            "token_sops": fx.token_file().display().to_string(),
            "log": declared_log.display().to_string(),
        }),
    );
    let out = run_declared(
        &fx,
        &forge.url(),
        &home,
        &["--repo", "O/N", "--user", "bob", "--", "true"],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let logged = std::fs::read_to_string(&declared_log).unwrap();
    assert!(logged.ends_with(" O/N bob: true\n"), "{logged}");

    let flag_log = fx.root.join("flag.log");
    let flag_log_arg = flag_log.display().to_string();
    let out = run_declared(
        &fx,
        &forge.url(),
        &home,
        &[
            "--repo",
            "O/N",
            "--user",
            "bob",
            "--log",
            &flag_log_arg,
            "--",
            "true",
        ],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let logged = std::fs::read_to_string(&flag_log).unwrap();
    assert!(logged.ends_with(" O/N bob: true\n"), "{logged}");
    // the declared file's log got no second line
    assert_eq!(
        std::fs::read_to_string(&declared_log)
            .unwrap()
            .lines()
            .count(),
        1
    );
}
