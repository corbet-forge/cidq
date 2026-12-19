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

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new("git");
        c.args(args);
        if let Some(d) = &self.dir {
            c.current_dir(d);
        }
        for (k, v) in &self.env {
            c.env(k, v);
        }
        c
    }

    /// Run git with the caller's standard output and error; the shell's exit code of it (127 when git cannot start).
    pub fn run(&self, args: &[&str]) -> i32 {
        self.command(args).status().map(code_of).unwrap_or(127)
    }

    /// Run git with its standard error thrown away (`2>/dev/null`).
    pub fn run_quiet(&self, args: &[&str]) -> i32 {
        self.command(args)
            .stderr(Stdio::null())
            .status()
            .map(code_of)
            .unwrap_or(127)
    }

    /// Run git and capture its standard output; its error goes through. The exit code is the shell's.
    pub fn capture(&self, args: &[&str]) -> (i32, String) {
        match self.command(args).stderr(Stdio::inherit()).output() {
            Ok(out) => (
                code_of(out.status),
                String::from_utf8_lossy(&out.stdout).into_owned(),
            ),
            Err(_) => (127, String::new()),
        }
    }

    /// Whether git succeeds (exit 0): every other answer, an error included, is "no", as in a shell's `if`.
    pub fn succeeds(&self, args: &[&str]) -> bool {
        self.run(args) == 0
    }
}
