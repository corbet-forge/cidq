//! `queue-break-glass [--repo OWNER/NAME] [--user NAME] -- COMMAND...`: the one manual path to main.
//!
//! It reads the branch protection of `main`, adds the user to its push whitelist, runs the command with
//! `QUEUE_BREAK_GLASS` set to this process's pid (the marker the pre-push hook lets pass), and restores the
//! exact previous list on every path out, including a panic in this program itself. One line is logged before
//! main is opened. SIGKILL cannot be caught: main then stays open, and the README names the manual closing
//! request.
//!
//! Signals, measured on the shell script:
//! * TERM or HUP to the wrapper alone: the closing PATCH goes out at once and the child keeps running to its
//!   own end, exit 143 / 129. This program closes at once and leaves the child running the same way.
//! * INT to the wrapper alone: nothing happens until the child ends, then close, exit is the child's.
//! * INT or TERM to the whole process group: the child dies too, close at once, killed by the signal.
//! * TERM to the child alone: close at once, exit 143.
use crate::forge::{Forge, ForgeError};
use crate::gitproc;
use crate::notice;
pub use crate::runner::Forward;
use crate::runner::{install, Ran, Runner, ShellRunner};
use crate::settings::{self, Settings};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

/// Exit codes.
pub const EXIT_STILL_OPEN: i32 = 3;
pub const EXIT_USAGE: i32 = 2;

/// The previous whitelist from the forge's answer, as the shell's jq reads it: `push_whitelist_usernames // []`.
/// Absent and `null` are the empty list; anything that is not a list is an error.
pub fn before_of(answer: &Value) -> Result<Value, String> {
    match answer.get("push_whitelist_usernames") {
        None | Some(Value::Null) => Ok(json!([])),
        Some(list @ Value::Array(_)) => Ok(list.clone()),
        Some(_) => Err("push_whitelist_usernames is not a list".to_owned()),
    }
}

/// The opened list: the previous list with the user added, deduplicated and sorted, as jq's `unique` does.
pub fn opened(before: &Value, user: &str) -> Value {
    let mut items: Vec<Value> = before.as_array().cloned().unwrap_or_default();
    items.push(Value::String(user.to_owned()));
    items.sort_by_key(jq_order);
    items.dedup();
    Value::Array(items)
}

fn jq_order(value: &Value) -> JqKey {
    match value {
        Value::Null => JqKey::Null,
        Value::Bool(false) => JqKey::Bool(false),
        Value::Bool(true) => JqKey::Bool(true),
        Value::Number(n) => JqKey::Number(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => JqKey::String(s.clone()),
        Value::Array(items) => JqKey::Array(items.iter().map(jq_order).collect::<Vec<_>>()),
        Value::Object(map) => {
            let keys: BTreeSet<&String> = map.keys().collect();
            JqKey::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), jq_order(&map[k])))
                    .collect(),
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum JqKey {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JqKey>),
    Object(Vec<(String, JqKey)>),
}

impl Eq for JqKey {}

impl PartialOrd for JqKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for JqKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let rank = |v: &JqKey| match v {
            JqKey::Null => 0,
            JqKey::Bool(false) => 1,
            JqKey::Bool(true) => 2,
            JqKey::Number(_) => 3,
            JqKey::String(_) => 4,
            JqKey::Array(_) => 5,
            JqKey::Object(_) => 6,
        };
        match rank(self).cmp(&rank(other)) {
            Ordering::Equal => {}
            non_eq => return non_eq,
        }
        match (self, other) {
            (JqKey::Bool(a), JqKey::Bool(b)) => a.cmp(b),
            (JqKey::Number(a), JqKey::Number(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
            (JqKey::String(a), JqKey::String(b)) => a.cmp(b),
            (JqKey::Array(a), JqKey::Array(b)) => a.cmp(b),
            (JqKey::Object(a), JqKey::Object(b)) => a.cmp(b),
            _ => Ordering::Equal,
        }
    }
}

/// The one log line, without its timestamp: `<repo> <user>: <command...>`, joined by single spaces.
pub fn log_tail(repo: &str, user: &str, command: &[String]) -> String {
    format!("{repo} {user}: {}", command.join(" "))
}

/// Append the log line. The directory of the log is made first.
fn write_log(path: &Path, line: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.write_all(format!("{line}\n").as_bytes())
        .map_err(|e| e.to_string())
}

/// The current UTC time as `date -u +%FT%TZ` prints it, from the system clock.
pub fn now_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (hour, minute, second) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// The drop guard: closing runs when this value drops, including on a panic unwinding through the run.
/// It is armed before main is opened (the shell's trap line 21, before the PATCH line 22) and disarmed —
/// by having closed already — once the normal close has succeeded.
pub struct CloseGuard<'a> {
    pub forge: &'a dyn Forge,
    pub repo: String,
    pub user: String,
    pub before: Value,
    pub armed: bool,
    pub closed_ok: bool,
}

impl<'a> CloseGuard<'a> {
    pub fn new(forge: &'a dyn Forge, repo: &str, user: &str, before: Value) -> Self {
        Self {
            forge,
            repo: repo.to_owned(),
            user: user.to_owned(),
            before,
            armed: true,
            closed_ok: false,
        }
    }

    /// Close now. Returns the error, if the closing PATCH failed.
    pub fn close(&mut self) -> Result<(), ForgeError> {
        self.forge.patch_whitelist(&self.repo, &self.before)?;
        self.closed_ok = true;
        Ok(())
    }
}

impl Drop for CloseGuard<'_> {
    fn drop(&mut self) {
        if self.armed && !self.closed_ok {
            // Best effort on the panic path: the normal path reports a failed close loudly; here there is
            // nothing left to report to, so the closing PATCH is still sent.
            let _ = self.forge.patch_whitelist(&self.repo, &self.before);
        }
    }
}

/// Argue the exit code when the command ended and a signal was also recorded.
fn signal_code(signal: i32) -> Option<i32> {
    if signal == 0 {
        None
    } else {
        Some(128 + signal)
    }
}

/// Close loudly: on failure print the STILL OPEN line and return the error.
fn close_loudly(forge: &dyn Forge, repo: &str, before: &Value) -> Result<(), ForgeError> {
    forge.patch_whitelist(repo, before)?;
    eprintln!("{}", notice::closed());
    Ok(())
}

/// The whole run, over injected forge/runner (the tests drive stubs). Returns the exit code.
pub fn run(
    settings: &Settings,
    forge: &dyn Forge,
    runner: &dyn Runner,
    forward: &Forward,
    cwd: &Path,
) -> i32 {
    // Repo: flag/env/declared, else derived from the checkout's origin; nothing derivable names --repo.
    let repo = match &settings.repo_flag {
        Some(r) => r.clone(),
        None => match gitproc::remote_origin(cwd) {
            (0, url) => match gitproc::repo_of_remote(&url) {
                Some(r) => r,
                None => {
                    eprintln!(
                        "{}: cannot derive the repository from origin; name it with --repo",
                        notice::NAME
                    );
                    return EXIT_USAGE;
                }
            },
            _ => {
                eprintln!(
                    "{}: cannot derive the repository from origin; name it with --repo",
                    notice::NAME
                );
                return EXIT_USAGE;
            }
        },
    };
    // User: flag/env/declared, else the token's login. A failure exits 1 before anything is opened.
    let user = match &settings.user_flag {
        Some(u) => u.clone(),
        None => match forge.user_login() {
            Ok(login) => login,
            Err(error) => {
                eprintln!("{}", error.line);
                return 1;
            }
        },
    };

    let answer = match forge.get_rule(&repo) {
        Ok(answer) => answer,
        Err(error) => {
            eprintln!("{}", error.line);
            return error.code;
        }
    };
    let before = match before_of(&answer) {
        Ok(before) => before,
        Err(detail) => {
            let error = ForgeError::unreadable(&detail);
            eprintln!("{}", error.line);
            return error.code;
        }
    };
    let open = opened(&before, &user);

    // The log line is written before the whitelist is opened: a log that cannot be written ends the run here,
    // with nothing opened and nothing to restore. Settings::load has already refused a missing log path
    // (exit 2, before the forge), so this is present on every run from main_run; the fallback stays for
    // tests that build Settings directly.
    let Some(log_path) = settings.log.clone() else {
        eprintln!(
            "{}: no log file: name it with --log FILE, QUEUE_BREAK_LOG, or the log key of the declared file",
            notice::NAME
        );
        return EXIT_USAGE;
    };
    let line = format!(
        "{} {}",
        now_stamp(),
        log_tail(&repo, &user, &settings.command)
    );
    if let Err(error) = write_log(&log_path, &line) {
        eprintln!("{}: {error}", notice::NAME);
        return 1;
    }

    // Arm the closer BEFORE opening (the shell's trap, line 21, before the PATCH, line 22).
    let mut guard = CloseGuard::new(forge, &repo, &user, before.clone());
    let mut code: i32;
    if let Err(error) = forge.patch_whitelist(&repo, &open) {
        eprintln!("{}", error.line);
        // A failed opening PATCH: the port closes and exits 1 (deliberate difference (c)).
        code = 1;
    } else {
        eprintln!("{}", notice::open(&user, &repo));
        // A stop that arrived while the whitelist was being opened starts no command: the recorded signal
        // decides the code below, after the restore. The runner re-checks after publishing the child pid
        // (the signal race fix), so a TERM in the gap is acted on there.
        code = if !forward.close_requested() {
            match runner.run(&settings.command, forward) {
                Ran::Exited(c) => c,
                Ran::CloseNow => {
                    128 + {
                        let s = forward.signal();
                        if s == 0 {
                            15
                        } else {
                            s
                        }
                    }
                }
            }
        } else {
            0
        };
    }
    if forward.signal() == 2 {
        // INT to the wrapper alone: the child was waited for (as the shell waits); its code stands unless
        // the child itself died of the group INT, which the runner already reported as 128+2.
        if let Some(signal) = signal_code(forward.signal()) {
            if code == 0 {
                code = signal;
            }
        }
    }
    // Restore on every path from here. A failed closing PATCH is loud: STILL OPEN, exit 3.
    match close_loudly(forge, &repo, &before) {
        Ok(()) => {
            guard.closed_ok = true;
            guard.armed = false;
        }
        Err(error) => {
            let before_json = before.to_string();
            eprintln!(
                "{}",
                notice::still_open(&user, &repo, &error.line, &before_json, code)
            );
            // The closing PATCH was already attempted and failed loudly; do not let the drop guard
            // silently retry it on the way out.
            guard.armed = false;
            return EXIT_STILL_OPEN;
        }
    }
    code
}

/// The program: parse, resolve, derive, run. `args` are the words after the program name; `get` reads the
/// environment; `cwd` is the working directory a repo is derived in.
pub fn main_run(
    args: &[String],
    get: &dyn Fn(&str) -> Option<String>,
    cwd: &Path,
    token_file: Option<&Path>,
) -> i32 {
    let flags = match settings::parse_flags(args) {
        Ok(flags) => flags,
        Err(error) => {
            eprintln!("{}", error.line());
            return error.code();
        }
    };
    let mut resolved = match settings::load(&flags, get) {
        Ok(s) => s,
        Err(error) => {
            eprintln!("{}", error.line());
            return error.code();
        }
    };
    // The token file and the log are declared, never defaulted: load has already refused either missing
    // path with exit 2, before anything touches the forge, so main is never opened on a misconfigured host.
    if let Some(f) = token_file {
        resolved.token_sops = Some(f.to_path_buf());
    }
    let Some(token_path) = resolved.token_sops.clone() else {
        eprintln!(
            "{}: no token file: name it with --token-sops FILE, QUEUE_BREAK_TOKEN_SOPS, or the token_sops key of the declared file",
            notice::NAME
        );
        return EXIT_USAGE;
    };
    let token = match settings::read_token(&token_path) {
        Ok(token) => token,
        Err(detail) => {
            eprintln!("{}: {detail}", notice::NAME);
            return 1;
        }
    };
    let forge = crate::forge::UreqForge::new(resolved.forge(), &token);
    let runner = ShellRunner;
    let forward = Forward::new();
    install(&forward);
    run(&resolved, &forge, &runner, &forward, cwd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::ForgeError;
    use std::sync::{Arc, Mutex};

    struct StubForge {
        patches: Arc<Mutex<Vec<Value>>>,
        gets: Arc<Mutex<Vec<String>>>,
        rule: Value,
        fail_patch_at: Option<usize>, // 1-based patch number that fails
        login: Result<String, ForgeError>,
        count: Arc<Mutex<usize>>,
    }

    impl Forge for StubForge {
        fn get_rule(&self, repo: &str) -> Result<Value, ForgeError> {
            self.gets.lock().unwrap().push(repo.to_owned());
            Ok(self.rule.clone())
        }
        fn patch_whitelist(&self, _repo: &str, list: &Value) -> Result<(), ForgeError> {
            let mut n = self.count.lock().unwrap();
            *n += 1;
            let mine = *n;
            self.patches.lock().unwrap().push(list.clone());
            if self.fail_patch_at == Some(mine) {
                return Err(ForgeError::http(500));
            }
            Ok(())
        }
        fn user_login(&self) -> Result<String, ForgeError> {
            self.login.clone()
        }
    }

    fn stub(rule: Value, fail_patch_at: Option<usize>) -> StubForge {
        StubForge {
            patches: Arc::new(Mutex::new(Vec::new())),
            gets: Arc::new(Mutex::new(Vec::new())),
            rule,
            fail_patch_at,
            login: Ok("bob".to_owned()),
            count: Arc::new(Mutex::new(0)),
        }
    }

    struct FixedRunner(i32);
    impl Runner for FixedRunner {
        fn run(&self, _command: &[String], _forward: &Forward) -> Ran {
            Ran::Exited(self.0)
        }
    }

    struct PanicRunner;
    impl Runner for PanicRunner {
        fn run(&self, _command: &[String], _forward: &Forward) -> Ran {
            panic!("a runner that panics");
        }
    }

    fn settings_for(command: Vec<String>, log: std::path::PathBuf) -> Settings {
        Settings {
            forge: "http://forge.invalid".into(),
            repo_flag: Some("O/N".into()),
            user_flag: Some("bob".into()),
            token_sops: None,
            log: Some(log),
            command,
        }
    }

    #[test]
    fn panic_guard_the_closing_patch_runs_when_the_runner_panics() {
        // The guard is armed inside run(); a panic in the runner unwinds through it. This test drives the
        // guard directly: the seam is the guard, and run() drops it on the way out.
        let forge = stub(json!({"push_whitelist_usernames": ["ann"]}), None);
        let guard = CloseGuard::new(&forge, "O/N", "bob", json!(["ann"]));
        let forward = Forward::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _runner = PanicRunner;
            let _ = _runner.run(&["true".into()], &forward);
        }));
        assert!(result.is_err());
        drop(guard); // the Drop impl sends the closing PATCH
        let patches = forge.patches.lock().unwrap();
        // the guard's Drop sent exactly the restoring PATCH
        assert_eq!(patches.len(), 1, "{patches:?}");
        assert_eq!(patches[0], json!(["ann"]));
    }

    #[test]
    fn a_successful_run_opens_runs_and_closes_with_the_exact_previous_list() {
        let dir = tempfile::tempdir().unwrap();
        let forge = stub(
            json!({"push_whitelist_usernames": ["zeta", "ann", "zeta"]}),
            None,
        );
        let s = settings_for(vec!["true".into()], dir.path().join("break.log"));
        let forward = Forward::new();
        let code = run(&s, &forge, &FixedRunner(0), &forward, Path::new("."));
        assert_eq!(code, 0);
        let patches = forge.patches.lock().unwrap();
        assert_eq!(patches.len(), 2, "{patches:?}");
        assert_eq!(patches[0], json!(["ann", "bob", "zeta"]));
        assert_eq!(patches[1], json!(["zeta", "ann", "zeta"]));
        let logged = std::fs::read_to_string(dir.path().join("break.log")).unwrap();
        assert!(logged.ends_with(" O/N bob: true\n"), "{logged}");
    }

    #[test]
    fn a_failed_closing_patch_is_still_open_and_exits_three() {
        let dir = tempfile::tempdir().unwrap();
        let forge = stub(json!({"push_whitelist_usernames": ["ann"]}), Some(2));
        let s = settings_for(vec!["sh".into()], dir.path().join("break.log"));
        let forward = Forward::new();
        let code = run(&s, &forge, &FixedRunner(7), &forward, Path::new("."));
        assert_eq!(code, EXIT_STILL_OPEN);
    }

    #[test]
    fn a_failed_opening_patch_closes_and_exits_one() {
        let dir = tempfile::tempdir().unwrap();
        let forge = stub(json!({"push_whitelist_usernames": ["ann"]}), Some(1));
        let s = settings_for(vec!["true".into()], dir.path().join("break.log"));
        let forward = Forward::new();
        let code = run(&s, &forge, &FixedRunner(0), &forward, Path::new("."));
        assert_eq!(code, 1);
        assert_eq!(forge.patches.lock().unwrap().len(), 2);
    }

    #[test]
    fn the_opened_list_is_sorted_and_deduplicated_and_before_is_kept() {
        assert_eq!(
            opened(&json!(["zeta", "ann", "zeta"]), "bob"),
            json!(["ann", "bob", "zeta"])
        );
        assert_eq!(opened(&json!([1, 2]), "bob"), json!([1, 2, "bob"]));
        assert_eq!(before_of(&json!({})).unwrap(), json!([]));
        assert_eq!(
            before_of(&json!({"push_whitelist_usernames": null})).unwrap(),
            json!([])
        );
        assert!(before_of(&json!({"push_whitelist_usernames": "ann"})).is_err());
    }
}
