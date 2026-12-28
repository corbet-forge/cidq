//! Local copies of the listed repositories' main branches: one bare git repository each under one directory,
//! `<root>/<owner>/<name>.git`. A copy holds the newest commit of main and its trees, not its history; a file's
//! content is fetched when it is first read. It is fetched again only when the forge's main is another commit.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// A repository of the forge, `owner/name` in lower case.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Repo(String);

impl Repo {
    /// Both parts are letters, digits, `.`, `_` or `-`; neither is `.` or `..` or starts with `-`, and the owner does
    /// not start with `.` (a name may: `.github`). They become a path and an argument of git.
    pub fn parse(text: &str) -> Option<Self> {
        let (owner, name) = text.split_once('/')?;
        let plain = |part: &str| {
            !matches!(part, "" | "." | "..")
                && !part.starts_with('-')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        (plain(owner) && !owner.starts_with('.') && plain(name))
            .then(|| Self(text.to_ascii_lowercase()))
    }

    /// The part before the slash.
    pub fn owner(&self) -> &str {
        self.0.split_once('/').map_or("", |(owner, _)| owner)
    }

    /// The part after the slash.
    pub fn name(&self) -> &str {
        self.0.split_once('/').map_or("", |(_, name)| name)
    }
}

impl std::fmt::Display for Repo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The variables by which a caller, a git hook for one, names another repository than the one a command is given.
pub(super) const GIT_PLACE: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
];

/// git as the store calls it.
fn git_command() -> Command {
    let mut command = Command::new("git");
    for name in GIT_PLACE {
        command.env_remove(name);
    }
    // A git which knows the setting then names the seconds of a 429's `Retry-After` in its message.
    command.args(["-c", "http.maxRetries=1"]);
    command
}

fn run(dir: Option<&Path>, args: &[&str]) -> Result<Output, String> {
    let mut command = git_command();
    if let Some(dir) = dir {
        // A bare copy is named as such: git does not then look in the folders above a broken one.
        if dir.join("HEAD").is_file() && !dir.join(".git").exists() {
            command.arg("--git-dir").arg(dir);
        } else {
            command.arg("-C").arg(dir);
        }
    }
    command
        .args(args)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0");
    patient(&mut command, &WAITS)
}

/// The seconds to wait, one after the other, when the forge says it is asked too often and names no time itself.
const WAITS: [u64; 4] = [5, 10, 20, 40];

/// How often the forge has answered "asked too often" in this process.
static THROTTLED: AtomicUsize = AtomicUsize::new(0);

pub(super) fn throttled() -> usize {
    THROTTLED.load(Ordering::Relaxed)
}

/// `None` when the call was not answered 429; else the seconds the answer's `Retry-After` named, if git says them.
fn refusal(out: &Output) -> Option<Option<u64>> {
    if out.status.success() {
        return None;
    }
    let error = String::from_utf8_lossy(&out.stderr);
    if !error.contains("error: 429") && !error.contains("fatal: rate limited by ") {
        return None;
    }
    let asked = error
        .split_once("please try again in ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|seconds| seconds.parse().ok());
    Some(asked)
}

/// Run `command`, a git call. While it is answered 429 it is made again, once for each of `waits`, after the time the
/// answer's `Retry-After` names, else after that step.
fn patient(command: &mut Command, waits: &[u64]) -> Result<Output, String> {
    let mut waits = waits.iter();
    loop {
        let out = command.output().map_err(|error| format!("git: {error}"))?;
        let Some(asked) = refusal(&out) else {
            return Ok(out);
        };
        THROTTLED.fetch_add(1, Ordering::Relaxed);
        let Some(step) = waits.next() else {
            return Ok(out);
        };
        let seconds = asked.filter(|seconds| *seconds > 0).unwrap_or(*step);
        std::thread::sleep(Duration::from_secs(seconds));
    }
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("git failed")
        .to_owned()
}

/// One git call: its standard output, or the first line of its standard error.
pub(super) fn git(dir: Option<&Path>, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = run(dir, args)?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(first_line(&out.stderr))
    }
}

/// `git grep`, whose exit code 1 says "nothing matched".
pub(super) fn grep(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = run(Some(dir), args)?;
    match out.status.code() {
        Some(0 | 1) => Ok(out.stdout),
        _ => Err(first_line(&out.stderr)),
    }
}

fn line(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

/// The paths of the `-z` output of `ls-tree --name-only` or `diff --name-only`.
fn paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

/// Every file of `rev`.
pub(super) fn files(dir: &Path, rev: &str) -> Result<Vec<String>, String> {
    git(Some(dir), &["ls-tree", "-r", "-z", "--name-only", rev]).map(|out| paths(&out))
}

/// The text of one file of `rev`.
pub(super) fn show(dir: &Path, rev: &str, path: &str) -> Result<String, String> {
    let object = format!("{rev}:{path}");
    git(Some(dir), &["cat-file", "blob", &object])
        .map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// The copies and where they come from.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    forge: String,
}

impl Store {
    pub fn new(root: &Path, forge: &str) -> Self {
        Self {
            // Absolute: the builds run inside the checkouts, so a relative path would point into them.
            root: std::path::absolute(root).unwrap_or_else(|_| root.to_owned()),
            forge: forge.trim_end_matches('/').to_owned(),
        }
    }

    /// The directory everything is written below.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The forge's address.
    pub fn forge(&self) -> &str {
        &self.forge
    }

    /// The address of `repo` on the forge.
    pub fn url(&self, repo: &Repo) -> String {
        format!("{}/{repo}.git", self.forge)
    }

    /// The bare repository of `repo`.
    pub fn dir(&self, repo: &Repo) -> PathBuf {
        self.root.join(format!("{repo}.git"))
    }

    /// Bring the copy of `repo` to the forge's main and return that commit; `None` when the repository has no
    /// main branch.
    pub fn refresh(&self, repo: &Repo) -> Result<Option<String>, String> {
        match self.head(repo)? {
            Some(head) => self.take(repo, &head).map(Some),
            None => Ok(None),
        }
    }

    /// The commit of `main` on the forge: one request, since an old protocol lists the refs in its first answer.
    pub fn head(&self, repo: &Repo) -> Result<Option<String>, String> {
        let url = self.url(repo);
        let listed = line(git(
            None,
            &[
                "-c",
                "protocol.version=0",
                "ls-remote",
                "--end-of-options",
                &url,
                "refs/heads/main",
            ],
        )?);
        Ok(listed.split_whitespace().next().map(ToOwned::to_owned))
    }

    /// Have the copy of `repo` hold `remote` as its `main`; asks the forge only when it does not yet.
    pub fn take(&self, repo: &Repo, remote: &str) -> Result<String, String> {
        let url = self.url(repo);
        let dir = self.dir(repo);
        if !dir.join("HEAD").is_file() {
            let path = dir.to_str().ok_or("the store's path is not UTF-8")?;
            git(None, &["init", "-q", "--bare", "--end-of-options", path])?;
        }
        let local = || {
            git(
                Some(&dir),
                &["rev-parse", "--verify", "-q", "refs/heads/main"],
            )
            .map(line)
        };
        // A file's content is asked of the remote `origin` when it is first read, so the remote is named.
        let named = git(Some(&dir), &["config", "--get", "remote.origin.url"]).map(line);
        if named.ok().as_deref() != Some(url.as_str()) {
            git(Some(&dir), &["config", "remote.origin.url", &url])?;
        }
        if local().ok().as_deref() != Some(remote) {
            git(
                Some(&dir),
                &[
                    "fetch",
                    "-q",
                    "--no-tags",
                    "--depth=1",
                    "--filter=blob:none",
                    "--end-of-options",
                    "origin",
                    "+refs/heads/main:refs/heads/main",
                ],
            )?;
        }
        local()
    }

    /// Fetch `commit` by its id from the forge and return a git directory that holds it whole. That is a copy of its own
    /// below `commits/`: the copy of [`Self::take`] holds a file only once it was read, and a build needs them all.
    pub fn fetch_commit(&self, repo: &Repo, commit: &str) -> Result<PathBuf, String> {
        let dir = self.root().join("commits").join(repo.to_string());
        if !dir.join("HEAD").is_file() {
            let path = dir.to_str().ok_or("the store's path is not UTF-8")?;
            git(None, &["init", "-q", "--bare", "--end-of-options", path])?;
        }
        // The ref is no branch; it lets the next run fetch only what is new.
        git(
            Some(&dir),
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--end-of-options",
                &self.url(repo),
                &format!("+{commit}:refs/cidq/commit"),
            ],
        )?;
        Ok(dir)
    }

    /// Fetch `revision` of the local git directory `from` into the copy of `repo` and return the commit, main's
    /// commit and the files that differ between the two. That difference is what a fast-forward to the revision
    /// changes for whoever builds main; a revision that is no fast-forward shows more files, never fewer.
    pub fn candidate(
        &self,
        repo: &Repo,
        from: &Path,
        revision: &str,
    ) -> Result<(String, String, Vec<String>), String> {
        let commit = line(
            git(
                Some(from),
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    "--end-of-options",
                    &format!("{revision}^{{commit}}"),
                ],
            )
            .map_err(|_| format!("{revision} names no commit in {}", from.display()))?,
        );
        let dir = self.dir(repo);
        let from = std::fs::canonicalize(from).map_err(|error| error.to_string())?;
        let from = from
            .to_str()
            .ok_or("the git directory's path is not UTF-8")?;
        git(
            Some(&dir),
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--end-of-options",
                from,
                &commit,
            ],
        )?;
        let main = line(git(
            Some(&dir),
            &["rev-parse", "--verify", "refs/heads/main"],
        )?);
        let changed = git(
            Some(&dir),
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                &main,
                &commit,
                "--",
            ],
        )?;
        Ok((commit, main, paths(&changed)))
    }
}

#[cfg(test)]
mod http {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::time::Instant;

    /// A stand-in for the forge which answers every request with `answer`; its address and the request count.
    fn forge(answer: String) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                seen.fetch_add(1, Ordering::SeqCst);
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });
        (address, count)
    }

    fn listing(address: &str) -> Command {
        let mut command = git_command();
        command
            .args(["-c", "protocol.version=0", "ls-remote"])
            .arg(format!("{address}/o/p.git"))
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("no_proxy", "127.0.0.1");
        command
    }

    #[test]
    fn a_429_is_waited_out_as_long_as_the_forge_says_and_then_given_up() {
        let answer = |header: &str| {
            format!("HTTP/1.1 429 Too Many Requests\r\n{header}Content-Length: 0\r\nConnection: close\r\n\r\n")
        };
        // With `Retry-After` the steps of thirty seconds are not used; without it the steps of one second are.
        for (header, steps) in [("Retry-After: 1\r\n", [30, 30]), ("", [1, 1])] {
            let (address, count) = forge(answer(header));
            let before = throttled();
            let started = Instant::now();
            let out = patient(&mut listing(&address), &steps).unwrap();
            assert!(refusal(&out).is_some(), "{out:?}");
            assert!(started.elapsed() >= Duration::from_secs(2), "{out:?}");
            assert!(started.elapsed() < Duration::from_secs(30), "{out:?}");
            assert!(count.load(Ordering::SeqCst) >= 3, "{out:?}");
            assert!(throttled() >= before + 3);
        }
    }

    #[test]
    fn a_listing_is_one_request() {
        let pkt = |text: &str| format!("{:04x}{text}", text.len() + 4);
        let sha = "1111111111111111111111111111111111111111";
        let body = format!(
            "{}0000{}0000",
            pkt("# service=git-upload-pack\n"),
            pkt(&format!("{sha} refs/heads/main\0\n"))
        );
        let (address, count) = forge(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        let out = patient(&mut listing(&address), &WAITS).unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).starts_with(sha),
            "{out:?}"
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_store_is_named_from_anywhere() {
        let store = Store::new(Path::new("store"), "https://forge.example");
        assert!(store.root().is_absolute());
    }
}
