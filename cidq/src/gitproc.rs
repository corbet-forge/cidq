//! Git as a process: git is the transport of the queue, never a library inside it. Every call names its directory and
//! its environment; standard error is git's own and goes through unchanged.
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

/// A directory git runs in, and what is added to its environment.
#[derive(Debug, Clone)]
pub struct Git {
    dir: Option<PathBuf>,
    env: Vec<(String, String)>,
}

/// The exit code a shell would report for a status: the code, or 128 plus the signal.
pub fn code_of(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// What git reads so that a transfer over http which moves no byte for 60 seconds ends; a slow one which moves goes on.
pub(crate) const STALL_ENDS: [(&str, &str); 2] = [
    ("GIT_HTTP_LOW_SPEED_LIMIT", "1"),
    ("GIT_HTTP_LOW_SPEED_TIME", "60"),
];

/// Whether git's words say that nothing of the forge was reached, or that it failed on its side. Every other failure
/// is an answer (not found, not allowed) or a fault of this machine, and waiting would not change it.
fn unreached(stderr: &str) -> bool {
    // "SSL certificate problem", "server certificate verification failed": waiting does not change a certificate
    if stderr.contains("certificate") {
        return false;
    }
    [
        "Could not resolve",
        "Failed to connect",
        "Couldn't connect",
        "Connection refused",
        "Connection reset",
        "Connection was reset",
        "timed out",
        "Operation too slow",
        "No route to host",
        "Network is unreachable",
        "returned error: 5",
        "Empty reply from server",
        "SSL_ERROR_SYSCALL",
        "SSL connection timeout",
        "gnutls_handshake() failed",
        "TLS connection was non-properly terminated",
        "unexpected eof while reading",
        "RPC failed",
        "early EOF",
        "hung up unexpectedly",
    ]
    .iter()
    .any(|words| stderr.contains(words))
}

impl Git {
    /// Git in the current directory.
    pub fn here() -> Self {
        Self {
            dir: None,
            env: Vec::new(),
        }
    }

    /// Git in `dir`.
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            dir: Some(dir.to_owned()),
            env: Vec::new(),
        }
    }

    pub fn env(mut self, name: &str, value: &str) -> Self {
        self.env.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Git which sends `token` to the forge and reads no configuration of the machine (the runner's routes a plain fetch
    /// to a local copy which lags). The header goes in git's environment, never on its command line: every process of the
    /// machine can read a command line. An empty token sends no header (a local remote needs none).
    pub fn with_token(self, token: &str) -> Self {
        let git = self.env("GIT_CONFIG_SYSTEM", "/dev/null");
        if token.is_empty() {
            return git.env("GIT_CONFIG_COUNT", "0");
        }
        git.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env(
                "GIT_CONFIG_VALUE_0",
                &format!("Authorization: token {token}"),
            )
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new("git");
        c.args(args);
        c.envs(STALL_ENDS);
        if let Some(d) = &self.dir {
            c.current_dir(d);
        }
        for (k, v) in &self.env {
            c.env(k, v);
        }
        c
    }

    /// `ask` again while it fails and `origin` cannot be read for want of an answer ([`crate::reach::patiently`]).
    /// Only what talks to `origin`; a failure which `origin` does not share is the command's own and is handed on.
    fn patiently<T>(&self, args: &[&str], code: fn(&T) -> i32, ask: impl FnMut() -> T) -> T {
        let talks = args
            .iter()
            .any(|a| matches!(*a, "fetch" | "push" | "ls-remote"))
            && args.contains(&"origin");
        if !talks || !crate::reach::waits() {
            let mut ask = ask;
            return ask();
        }
        // Some(true): origin cannot be read for want of an answer; Some(false): it said no, or this machine cannot.
        let origin = || {
            let out = self
                .command(&["ls-remote", "origin", "refs/heads/main"])
                .env("LC_ALL", "C")
                .stdout(Stdio::null())
                .output();
            match out {
                Ok(out) if out.status.success() => None,
                Ok(out) => Some(unreached(&String::from_utf8_lossy(&out.stderr))),
                Err(_) => Some(false),
            }
        };
        let last = std::cell::Cell::new(None);
        let answer = crate::reach::patiently(ask, |answer| {
            last.set(if code(answer) == 0 { None } else { origin() });
            last.get() == Some(true)
        });
        if last.get().is_some() {
            crate::reach::note_failed();
        }
        answer
    }

    /// Run git with the caller's standard output and error; the shell's exit code of it (127 when git cannot start).
    pub fn run(&self, args: &[&str]) -> i32 {
        self.patiently(
            args,
            |c| *c,
            || self.command(args).status().map(code_of).unwrap_or(127),
        )
    }

    /// Run git with its standard error thrown away (`2>/dev/null`).
    pub fn run_quiet(&self, args: &[&str]) -> i32 {
        self.patiently(
            args,
            |c| *c,
            || {
                self.command(args)
                    .stderr(Stdio::null())
                    .status()
                    .map(code_of)
                    .unwrap_or(127)
            },
        )
    }

    /// Run git with both streams thrown away (`>/dev/null 2>&1`, as the shell's merges run).
    pub fn run_silent(&self, args: &[&str]) -> i32 {
        self.patiently(
            args,
            |c| *c,
            || {
                self.command(args)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(code_of)
                    .unwrap_or(127)
            },
        )
    }

    /// Run git and capture its standard output; its error goes through. The exit code is the shell's.
    pub fn capture(&self, args: &[&str]) -> (i32, String) {
        self.patiently(
            args,
            |a: &(i32, String)| a.0,
            || match self.command(args).stderr(Stdio::inherit()).output() {
                Ok(out) => (
                    code_of(out.status),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                ),
                Err(_) => (127, String::new()),
            },
        )
    }

    /// Whether `rev` names an object here; says nothing either way.
    pub fn succeeds_quietly(&self, rev: &str) -> bool {
        self.run_silent(&["rev-parse", "--verify", "-q", rev]) == 0
    }

    /// Whether git succeeds (exit 0): every other answer, an error included, is "no", as in a shell's `if`.
    pub fn succeeds(&self, args: &[&str]) -> bool {
        self.run(args) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn a_refusal_is_an_answer_and_a_lost_line_is_none() {
        for said in [
            "fatal: Authentication failed for 'https://forge.invalid/o/r.git/'",
            "fatal: repository 'https://forge.invalid/o/r.git/' not found",
            "fatal: unable to access 'x': The requested URL returned error: 403",
            "fatal: 'origin' does not appear to be a git repository",
            "fatal: not a git repository (or any of the parent directories): .git",
            "fatal: unable to access 'x': SSL certificate problem: certificate has expired",
            "fatal: unable to access 'x': SSL: no alternative certificate subject name matches target host name",
        ] {
            assert!(!unreached(said), "{said}");
        }
        for said in [
            "fatal: unable to access 'x': The requested URL returned error: 502",
            "fatal: unable to access 'x': Failed to connect to h port 443",
            "fatal: unable to access 'x': Could not resolve host: h",
            "fatal: unable to access 'x': TLS connection was non-properly terminated.",
            "fatal: unable to access 'x': OpenSSL SSL_connect: SSL_ERROR_SYSCALL in connection to h:443",
        ] {
            assert!(unreached(said), "{said}");
        }
    }

    /// A clone of nothing whose `origin` is a helper: refused as long as the file `away` is there.
    fn gated(dir: &Path) -> (Git, PathBuf) {
        let init = |args: &[&str]| assert_eq!(Git::in_dir(dir).run_silent(args), 0);
        init(&["init", "-q", "--bare", "origin.git"]);
        init(&["init", "-q", "work"]);
        let away = dir.join("away");
        let gate = dir.join("gate.sh");
        std::fs::write(
            &gate,
            format!(
                "[ -e {} ] && {{ echo 'fatal: Connection refused' >&2; exit 1; }}\nexec \"$1\" \"$2\"\n",
                away.display()
            ),
        )
        .unwrap();
        let git = Git::in_dir(&dir.join("work"));
        assert_eq!(git.run(&["config", "protocol.ext.allow", "always"]), 0);
        let url = format!(
            "ext::sh {} %S {}",
            gate.display(),
            dir.join("origin.git").display()
        );
        assert_eq!(git.run(&["remote", "add", "origin", &url]), 0);
        (git, away)
    }

    #[test]
    fn git_waits_while_nothing_answers_and_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let (git, away) = gated(dir.path());
        std::fs::write(&away, "").unwrap();
        assert_ne!(
            git.run_silent(&["fetch", "-q", "origin"]),
            0,
            "no waiting unless on"
        );
        let flag = away.clone();
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = asked.clone();
        crate::reach::wait_for_the_forge_asking(std::time::Duration::ZERO, move || {
            count.set(count.get() + 1);
            if count.get() == 10 {
                std::fs::remove_file(&flag).unwrap();
            }
            !flag.exists()
        });
        assert_eq!(git.run_silent(&["fetch", "-q", "origin"]), 0);
        assert!(asked.get() >= 10);
    }

    #[test]
    fn what_origin_answers_or_this_machine_lacks_ends_at_once() {
        crate::reach::wait_for_the_forge_asking(std::time::Duration::ZERO, || {
            panic!("the forge is not asked about")
        });
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Git::in_dir(dir.path()).run_silent(&["init", "-q", "w"]), 0);
        let git = Git::in_dir(&dir.path().join("w"));
        // no origin at all
        assert_ne!(git.run_silent(&["fetch", "-q", "origin"]), 0);
        // a repository which is not there: an answer
        let gate = dir.path().join("gone.sh");
        std::fs::write(
            &gate,
            "echo \"fatal: repository 'x' not found\" >&2\nexit 1\n",
        )
        .unwrap();
        assert_eq!(git.run(&["config", "protocol.ext.allow", "always"]), 0);
        let url = format!("ext::sh {} %S", gate.display());
        assert_eq!(git.run(&["remote", "add", "origin", &url]), 0);
        assert_ne!(git.run_silent(&["fetch", "-q", "origin"]), 0);
        // no checkout, and no git to start
        let nowhere = Git::in_dir(&dir.path().join("nowhere"));
        assert_ne!(nowhere.run_silent(&["ls-remote", "origin"]), 0);
    }

    #[test]
    fn git_ends_a_transfer_which_moves_no_byte() {
        // a forge which takes the connection and never answers
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/r.git", silent.local_addr().unwrap());
        let git = Git::here();
        let set = |name: &str| {
            git.command(&["version"])
                .get_envs()
                .any(|(k, v)| k == name && v.is_some())
        };
        assert!(set("GIT_HTTP_LOW_SPEED_LIMIT") && set("GIT_HTTP_LOW_SPEED_TIME"));
        let started = std::time::Instant::now();
        let quick = git.env("GIT_HTTP_LOW_SPEED_TIME", "1").env("no_proxy", "*");
        assert_ne!(quick.run_silent(&["ls-remote", &url]), 0);
        assert!(started.elapsed().as_secs() < 30);
    }
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn code_of_is_the_code_or_128_plus_the_signal() {
        assert_eq!(code_of(ExitStatus::from_raw(0)), 0);
        assert_eq!(code_of(ExitStatus::from_raw(1 << 8)), 1);
        assert_eq!(code_of(ExitStatus::from_raw(3 << 8)), 3);
        assert_eq!(code_of(ExitStatus::from_raw(9)), 128 + 9);
        assert_eq!(code_of(ExitStatus::from_raw(15)), 128 + 15);
    }

    #[test]
    fn git_in_dir_names_its_directory_and_env_keeps_its_environment() {
        let git = Git::in_dir(Path::new("/some/dir"))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C");
        assert_eq!(git.dir.as_deref(), Some(Path::new("/some/dir")));
        assert_eq!(
            git.env,
            vec![
                ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
                ("LC_ALL".to_owned(), "C".to_owned()),
            ]
        );
    }

    #[test]
    fn a_command_runs_git_in_its_directory_with_its_environment() {
        let git = Git::in_dir(Path::new("/some/dir")).env("GIT_TERMINAL_PROMPT", "0");
        let command = git.command(&["status", "--short"]);
        assert_eq!(command.get_program(), OsStr::new("git"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![OsStr::new("status"), OsStr::new("--short")]
        );
        assert_eq!(command.get_current_dir(), Some(Path::new("/some/dir")));
        assert!(command
            .get_envs()
            .any(|(name, value)| name == OsStr::new("GIT_TERMINAL_PROMPT")
                && value == Some(OsStr::new("0"))));
    }

    fn scratch() -> (tempfile::TempDir, Git) {
        let dir = tempfile::tempdir().unwrap();
        let ceiling = dir.path().parent().unwrap().to_owned();
        let git = Git::in_dir(dir.path()).env("GIT_CEILING_DIRECTORIES", ceiling.to_str().unwrap());
        (dir, git)
    }

    #[test]
    fn run_and_run_quiet_report_gits_own_exit_code() {
        let (_dir, git) = scratch();
        assert_eq!(git.run(&["--version"]), 0);
        assert_eq!(git.run_quiet(&["--version"]), 0);
        assert_eq!(git.run_quiet(&["rev-parse", "--git-dir"]), 128);
        assert_eq!(git.run(&["no-such-subcommand-of-git"]), 1);
        assert_eq!(git.run_quiet(&["no-such-subcommand-of-git"]), 1);
    }

    #[test]
    fn a_directory_that_cannot_be_entered_is_exit_code_127() {
        let git = Git::in_dir(Path::new("/nonexistent/cidq/test/dir"));
        assert_eq!(git.run(&["--version"]), 127);
        assert_eq!(git.run_quiet(&["--version"]), 127);
        assert_eq!(git.capture(&["--version"]), (127, String::new()));
        assert!(!git.succeeds(&["--version"]));
    }

    #[test]
    fn capture_returns_the_code_and_the_standard_output() {
        let (dir, git) = scratch();
        let (code, out) = git.capture(&["--version"]);
        assert_eq!(code, 0);
        assert!(out.starts_with("git version "), "{out}");
        assert_eq!(
            git.capture(&["rev-parse", "--git-dir"]),
            (128, String::new())
        );
        assert_eq!(git.run_quiet(&["init", "--quiet"]), 0);
        assert_eq!(
            git.capture(&["rev-parse", "--git-dir"]),
            (0, ".git\n".to_owned())
        );
        assert!(dir.path().join(".git").is_dir());
    }

    #[test]
    fn succeeds_is_true_only_for_exit_code_zero() {
        let (_dir, git) = scratch();
        assert!(git.succeeds(&["--version"]));
        assert!(!git.succeeds(&["rev-parse", "--git-dir"]));
        assert!(!git.succeeds(&["no-such-subcommand-of-git"]));
    }
}
