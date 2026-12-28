//! `cidq dependents test`: build the changed repositories and their dependents against the candidates.
//!
//! The candidates reach a build through git's own address override: a local mirror of each changed repository whose
//! main is the candidate, and `url.<mirror>.insteadOf` for every spelling the locks use. In a checkout of the
//! repository the lock entries of the changed repositories are moved to it, and the jobs that give the repository's
//! verdict are run as its CI runs them (`ccid job-run --local`). A job that fails is run a second time without the
//! candidates. It is already red only when the same named check fails both times and no other check is left unrun;
//! every other failure counts against the change. A call that gives no answer judges nothing.
//!
//! Everything is written below the store: `mirrors/`, `work/<owner>/<name>` (kept, with its build output, for the
//! next run; removed when the repository takes nothing any more), `logs/` and, for a passing repository, the lock files it was tested with in `tested/<owner>/<name>/`.
use super::graph::{dir_of, git_source, Spec};
use super::store::{self, git, Repo, Store, GIT_PLACE};
use super::{Change, Fleet, Plan, PREFIX};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use toml::{Table, Value};

/// How many lines of a failed job's errors are printed.
const ERROR_LINES: usize = 3;

/// In the `.git` of a checkout this command made and may remove.
const MARK: &str = "cidq-dependent";

/// The command of a job which runs its declared checks, one after another, up to the first that fails.
const DECLARED: &str = "ccid:run-declared-checks";

/// One changed repository's mirror and the addresses that are rewritten to it.
struct Override {
    mirror: PathBuf,
    /// The candidate.
    commit: String,
    spellings: BTreeSet<String>,
    /// The names of the packages the candidate holds.
    packages: BTreeSet<String>,
}

struct Trial<'a> {
    store: &'a Store,
    env: &'a dyn Fn(&str) -> Option<String>,
    overrides: BTreeMap<Repo, Override>,
    /// The addresses of the dependents: an entry of one is moved too, so a user which takes a changed repository only
    /// through it, and locked it before it did, is built with the change.
    path: BTreeSet<String>,
    /// Addresses of other repositories which a rewritten one is a prefix of; each is rewritten onto itself.
    kept: BTreeSet<String>,
}

/// A lock entry of a changed repository.
struct Entry<'a> {
    /// The package in cargo's spelling: the source's address and the name.
    spec: String,
    /// The commit the lock names.
    at: String,
    candidate: &'a str,
}

/// A job which gives the repository's verdict.
struct Job {
    name: String,
    /// The declared checks in the order they run; empty for a job with a command of its own.
    checks: Vec<String>,
}

/// One run of a job.
enum Run {
    Passed,
    /// It failed, with the checks `ccid` names; none when it failed outside any check.
    Failed(BTreeSet<String>),
    /// No answer: it did not start, `ccid` refused the call, or it was killed again.
    NoAnswer(String),
}

/// How one repository came out against the change.
enum Outcome {
    Passed,
    /// Fails with the change, and nothing shows that it did so before.
    Broken {
        how: String,
        job: String,
        errors: Vec<String>,
    },
    /// The same check fails with the change and without it, and none is left unrun.
    AlreadyRed {
        job: String,
    },
    NotJudged(String),
    /// No lock of it holds a package of the change: there is nothing to run.
    Unreached,
}

/// The names of the checks `ccid` says ran and failed.
fn failed_checks(log: &str) -> BTreeSet<String> {
    log.lines()
        .filter_map(|line| line.strip_prefix("ccid: check "))
        .filter_map(|rest| rest.split_once(" failed").map(|(name, _)| name.to_owned()))
        .collect()
}

fn utf8(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("{}: the path is not UTF-8", path.display()))
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

fn commit_of(git_dir: &Path, revision: &str) -> Result<String, String> {
    let object = format!("{revision}^{{commit}}");
    git(
        Some(git_dir),
        &["rev-parse", "--verify", "-q", "--end-of-options", &object],
    )
    .map(text)
    .map_err(|_| format!("{revision} names no commit in {}", git_dir.display()))
}

/// The `Cargo.lock` files of a checkout.
fn lock_files(dir: &Path) -> Result<Vec<String>, String> {
    let out = git(Some(dir), &["ls-files", "-z"])?;
    Ok(out
        .split(|byte| *byte == 0)
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .filter(|path| path.rsplit('/').next() == Some("Cargo.lock"))
        .collect())
}

/// The jobs which give the verdict of the repository in `dir`.
fn verdict_jobs(dir: &Path) -> Result<Vec<Job>, String> {
    let text = std::fs::read_to_string(dir.join(".ci/ccid.toml"))
        .map_err(|error| format!(".ci/ccid.toml: {error}"))?;
    let table: Table =
        toml::from_str(&text).map_err(|error| format!(".ci/ccid.toml: {}", error.message()))?;
    let strings = |value: Option<&Value>| -> Vec<String> {
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()
    };
    let mut names = strings(table.get("verdict").and_then(|verdict| verdict.get("jobs")));
    if names.is_empty() {
        names.push("verify".to_owned());
    }
    let declared = table.get("jobs").and_then(Value::as_table);
    let mut jobs: Vec<Job> = Vec::new();
    for name in names {
        let Some(found) = declared.and_then(|declared| declared.get(&name)) else {
            return Err(format!(".ci/ccid.toml declares no job `{name}`"));
        };
        let checks = if strings(found.get("command")) == [DECLARED] {
            strings(found.get("checks"))
        } else {
            Vec::new()
        };
        if jobs.iter().all(|job| job.name != name) {
            jobs.push(Job { name, checks });
        }
    }
    Ok(jobs)
}

/// Why a job which fails with the change (`with`) and without it (`without`) counts against the change; `None` when it
/// was already red: each check named with the change is named without it too, and none was left unrun after it.
fn against(job: &Job, with: &BTreeSet<String>, without: &BTreeSet<String>) -> Option<String> {
    if without.is_empty() {
        return Some("cannot tell: without it no check is named as failed".to_owned());
    }
    if !with.is_subset(without) {
        return Some("another check fails without it".to_owned());
    }
    let last = job.checks.last();
    with.iter()
        .find(|name| last != Some(*name))
        .map(|name| format!("cannot tell: no check after {name} has run"))
}

/// Remove the checkouts of repositories which take nothing from another one any more. Only what lies below `work/`
/// and carries this command's mark.
fn prune(store: &Store, kept: &BTreeSet<Repo>) -> Result<(), String> {
    let folders = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            // A link is not followed.
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect()
    };
    let work = store.root().join("work");
    for dir in folders(&work).iter().flat_map(|owner| folders(owner)) {
        let repo = dir
            .strip_prefix(&work)
            .ok()
            .and_then(Path::to_str)
            .and_then(Repo::parse);
        let Some(repo) = repo else { continue };
        if !kept.contains(&repo) && dir.join(".git").join(MARK).is_file() {
            std::fs::remove_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
            let _ = std::fs::remove_dir_all(build(store, &repo));
        }
    }
    Ok(())
}

/// Where the jobs of `repo` build.
fn build(store: &Store, repo: &Repo) -> PathBuf {
    store.root().join("build").join(repo.to_string())
}

/// The first lines of a log that name an error, else its last lines.
fn errors(log: &Path) -> Vec<String> {
    let text = String::from_utf8_lossy(&std::fs::read(log).unwrap_or_default()).into_owned();
    let found: Vec<String> = text
        .lines()
        .filter(|line| line.starts_with("error"))
        .take(ERROR_LINES)
        .map(str::to_owned)
        .collect();
    if !found.is_empty() {
        return found;
    }
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let from = lines.len().saturating_sub(ERROR_LINES);
    lines
        .iter()
        .skip(from)
        .map(|line| (*line).to_owned())
        .collect()
}

/// Run `command` with both outputs added to `log`; how it ended, `None` for a signal.
fn logged(mut command: Command, log: &File) -> Result<ExitStatus, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let copy = || log.try_clone().map_err(|error| error.to_string());
    command
        .stdin(Stdio::null())
        .stdout(copy()?)
        .stderr(copy()?)
        .status()
        .map_err(|error| format!("{program}: {error}"))
}

/// As [`logged`], without the standard output.
fn quiet(mut command: Command, log: &File) -> Result<ExitStatus, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let errors = log.try_clone().map_err(|error| error.to_string())?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(errors)
        .status()
        .map_err(|error| format!("{program}: {error}"))
}

/// Whether the call was killed by signal 9, as the memory watcher kills: itself, or a program it reports.
fn killed(status: ExitStatus, output: &str) -> bool {
    status.signal() == Some(9) || status.code() == Some(137) || output.contains("signal: 9")
}

/// `(address, package in cargo's spelling, commit)` of each entry of a lock file which takes a `main`.
fn entries(dir: &Path, lock: &str) -> Result<Vec<(String, String, String)>, String> {
    let content =
        std::fs::read_to_string(dir.join(lock)).map_err(|error| format!("{lock}: {error}"))?;
    let table: Table =
        toml::from_str(&content).map_err(|error| format!("{lock}: {}", error.message()))?;
    let packages = table.get("package").and_then(Value::as_array);
    let mut found = Vec::new();
    for package in packages.into_iter().flatten() {
        let field = |key: &str| package.get(key).and_then(Value::as_str);
        let (Some(name), Some(source)) = (field("name"), field("source")) else {
            continue;
        };
        let Some((url, Spec::Main)) = git_source(source) else {
            continue;
        };
        let (address, commit) = source.split_once('#').unwrap_or((source, ""));
        found.push((
            url.to_owned(),
            format!("{address}#{name}"),
            commit.to_owned(),
        ));
    }
    Ok(found)
}

impl<'a> Trial<'a> {
    fn new(
        store: &'a Store,
        fleet: &Fleet,
        changes: &[Change],
        dependents: &BTreeSet<Repo>,
        env: &'a dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let mut overrides = BTreeMap::new();
        for change in changes {
            let repo = &change.repo;
            let Some(revision) = &change.candidate else {
                return Err(format!("{repo} has no candidate"));
            };
            let url = store.url(repo);
            let mirror = store.root().join("mirrors").join(format!("{repo}.git"));
            if mirror.join("HEAD").is_file() {
                git(
                    Some(&mirror),
                    &[
                        "fetch",
                        "-q",
                        "--end-of-options",
                        &url,
                        "+refs/heads/main:refs/heads/main",
                    ],
                )?;
            } else {
                git(
                    None,
                    &[
                        "clone",
                        "-q",
                        "--bare",
                        "--end-of-options",
                        &url,
                        utf8(&mirror)?,
                    ],
                )?;
            }
            let commit = commit_of(&revision.git_dir, &revision.revision)?;
            let from = std::fs::canonicalize(&revision.git_dir).map_err(|e| e.to_string())?;
            git(
                Some(&mirror),
                &[
                    "fetch",
                    "-q",
                    "--no-tags",
                    "--end-of-options",
                    utf8(&from)?,
                    &commit,
                ],
            )?;
            git(Some(&mirror), &["update-ref", "refs/heads/main", &commit])?;
            let mut spellings: BTreeSet<String> =
                [url.clone(), url.trim_end_matches(".git").to_owned()].into();
            spellings.extend(
                fleet
                    .graph
                    .uses
                    .iter()
                    .filter(|used| used.producer == *repo)
                    .map(|used| used.url.clone()),
            );
            let mut packages = BTreeSet::new();
            for path in store::files(&mirror, &commit)? {
                if path.rsplit('/').next() != Some("Cargo.toml") {
                    continue;
                }
                // A manifest which does not parse is no package anybody can take.
                let manifest = toml::from_str::<Table>(&store::show(&mirror, &commit, &path)?);
                packages.extend(manifest.ok().and_then(|manifest| {
                    let name = manifest.get("package")?.get("name")?.as_str()?;
                    Some(name.to_owned())
                }));
            }
            overrides.insert(
                repo.clone(),
                Override {
                    packages,
                    mirror,
                    commit,
                    spellings,
                },
            );
        }
        let kept = fleet
            .graph
            .uses
            .iter()
            .filter(|used| !overrides.contains_key(&used.producer))
            .map(|used| used.url.clone())
            .filter(|url| {
                overrides
                    .values()
                    .flat_map(|over: &Override| &over.spellings)
                    .any(|spelling| url.starts_with(spelling.as_str()))
            })
            .collect();
        let path = fleet
            .graph
            .uses
            .iter()
            .filter(|used| dependents.contains(&used.producer))
            .map(|used| used.url.clone())
            .chain(dependents.iter().flat_map(|repo| {
                let url = store.url(repo);
                [url.trim_end_matches(".git").to_owned(), url]
            }))
            .collect();
        Ok(Self {
            store,
            env,
            path,
            overrides,
            kept,
        })
    }

    /// The variables of a cargo or ccid call in the checkout of `own`, with the address override when `candidates`. The
    /// checkout's own address is never rewritten: `ccid` takes the repository's identity from it.
    fn configure(&self, command: &mut Command, own: &Repo, candidates: bool) -> Result<(), String> {
        for name in GIT_PLACE {
            command.env_remove(name);
        }
        command
            .env("CARGO_NET_GIT_FETCH_WITH_CLI", "true")
            .env("GIT_TERMINAL_PROMPT", "0");
        for name in ["PATH", "CARGO_HOME"] {
            if let Some(value) = (self.env)(name) {
                command.env(name, value);
            }
        }
        if !candidates {
            return Ok(());
        }
        let mut rules = Vec::new();
        for over in self
            .overrides
            .iter()
            .filter_map(|(repo, over)| (repo != own).then_some(over))
        {
            let target = format!("url.file://{}.insteadOf", utf8(&over.mirror)?);
            rules.extend(
                over.spellings
                    .iter()
                    .map(|from| (target.clone(), from.clone())),
            );
        }
        rules.extend(
            self.kept
                .iter()
                .map(|url| (format!("url.{url}.insteadOf"), url.clone())),
        );
        // The longest rule wins, so another repository's address which is the start of this one does not take it.
        let origin = self.store.url(own);
        rules.push((format!("url.{origin}.insteadOf"), origin));
        // After the rules the caller already passes this way.
        let first: usize = (self.env)("GIT_CONFIG_COUNT")
            .and_then(|count| count.parse().ok())
            .unwrap_or(0);
        command.env("GIT_CONFIG_COUNT", (first + rules.len()).to_string());
        for (number, (key, value)) in rules.iter().enumerate() {
            command
                .env(format!("GIT_CONFIG_KEY_{}", first + number), key)
                .env(format!("GIT_CONFIG_VALUE_{}", first + number), value);
        }
        Ok(())
    }

    /// Put the checkout of `repo` on a candidate, or on the forge's main. Ignored files, the build output among them,
    /// stay.
    fn checkout(&self, repo: &Repo, candidate: Option<(&Path, &str)>) -> Result<PathBuf, String> {
        let dir = self.store.root().join("work").join(repo.to_string());
        let url = self.store.url(repo);
        if !dir.join(".git").exists() {
            git(
                None,
                &[
                    "clone",
                    "-q",
                    "--no-checkout",
                    "--end-of-options",
                    &url,
                    utf8(&dir)?,
                ],
            )?;
            std::fs::write(dir.join(".git").join(MARK), "")
                .map_err(|error| format!("{}: {error}", dir.display()))?;
        }
        let (source, revision) = match candidate {
            Some((git_dir, revision)) => {
                let commit = commit_of(git_dir, revision)?;
                let path = std::fs::canonicalize(git_dir).map_err(|e| e.to_string())?;
                (utf8(&path)?.to_owned(), commit)
            }
            None => (url, "refs/heads/main".to_owned()),
        };
        git(
            Some(&dir),
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--end-of-options",
                &source,
                &revision,
            ],
        )?;
        git(
            Some(&dir),
            &["checkout", "-q", "--force", "--detach", "FETCH_HEAD"],
        )?;
        git(Some(&dir), &["clean", "-q", "-f", "-d"])?;
        Ok(dir)
    }

    /// Move every lock entry of a changed repository, and of one on the way to it, to what its main is under the
    /// variables in force.
    fn relock(&self, repo: &Repo, dir: &Path, candidates: bool, log: &File) -> Result<(), String> {
        for lock in lock_files(dir)? {
            let mut specs: BTreeSet<String> = self
                .taken(dir, &lock)?
                .into_iter()
                .map(|entry| entry.spec)
                .collect();
            specs.extend(
                entries(dir, &lock)?
                    .into_iter()
                    .filter(|(url, ..)| self.path.contains(url))
                    .map(|(_, spec, _)| spec),
            );
            if specs.is_empty() {
                continue;
            }
            let mut command = Command::new("cargo");
            command
                .current_dir(dir)
                .args(["update", "--manifest-path"])
                .arg(dir.join(dir_of(&lock)).join("Cargo.toml"));
            for spec in &specs {
                command.args(["-p", spec]);
            }
            self.configure(&mut command, repo, candidates)?;
            if !logged(command, log)?.success() {
                return Err(format!("{lock}: cargo update failed"));
            }
            // What `update` wrote need not be what a build resolves; a check with `--locked` would then stop before
            // it compiled anything. One unlocked resolution settles it.
            let mut command = Command::new("cargo");
            command
                .current_dir(dir)
                .args(["metadata", "--format-version", "1", "--manifest-path"])
                .arg(dir.join(dir_of(&lock)).join("Cargo.toml"));
            self.configure(&mut command, repo, candidates)?;
            if !quiet(command, log)?.success() {
                return Err(format!("{lock}: cargo metadata failed"));
            }
            if candidates {
                self.holds(dir, &lock)?;
            }
        }
        Ok(())
    }

    /// `None` when a lock of the checkout takes a changed repository from where the change is put, else how it came
    /// out: a lock lists every package any feature or target could build, so one which names no package of the change
    /// cannot build it.
    fn missed(&self, dir: &Path) -> Result<Option<Outcome>, String> {
        let mut named = None;
        for lock in lock_files(dir)? {
            if !self.taken(dir, &lock)?.is_empty() {
                return Ok(None);
            }
            let content = std::fs::read_to_string(dir.join(&lock))
                .map_err(|error| format!("{lock}: {error}"))?;
            let table: Table =
                toml::from_str(&content).map_err(|error| format!("{lock}: {}", error.message()))?;
            let packages = table.get("package").and_then(Value::as_array);
            named = named.or_else(|| {
                packages
                    .into_iter()
                    .flatten()
                    .filter_map(|package| package.get("name").and_then(Value::as_str))
                    .find(|name| {
                        self.overrides
                            .values()
                            .any(|over| over.packages.contains(*name))
                    })
                    .map(str::to_owned)
            });
        }
        Ok(Some(match named {
            Some(name) => Outcome::NotJudged(format!(
                "it takes a package {name}, but not from where the change is put"
            )),
            None => Outcome::Unreached,
        }))
    }

    /// The entries of one lock file which take a changed repository's main.
    fn taken(&self, dir: &Path, lock: &str) -> Result<Vec<Entry<'_>>, String> {
        Ok(entries(dir, lock)?
            .into_iter()
            .filter_map(|(url, spec, at)| {
                let over = self
                    .overrides
                    .values()
                    .find(|over| over.spellings.contains(&url))?;
                Some(Entry {
                    spec,
                    at,
                    candidate: &over.commit,
                })
            })
            .collect())
    }

    /// A build is a test of the candidates only when its lock names them: an address the override missed would
    /// otherwise pass on the old code.
    fn holds(&self, dir: &Path, lock: &str) -> Result<(), String> {
        match self
            .taken(dir, lock)?
            .into_iter()
            .find(|entry| entry.at != entry.candidate)
        {
            Some(entry) => Err(format!(
                "{lock}: {} stayed at {}, not the candidate",
                entry.spec, entry.at
            )),
            None => Ok(()),
        }
    }

    /// The `ccid` to call: the one `CCID_BIN` names, else the one of the `PATH`, else the one which runs this program as
    /// a check. A runner fetches `ccid` by digest to a path of its own, so inside a job the `PATH` holds none, and ccid
    /// 0.1.14 names itself (`CCID_BIN`) only to a few of its checks.
    fn ccid(&self) -> PathBuf {
        if let Some(named) = (self.env)("CCID_BIN").filter(|path| !path.is_empty()) {
            return named.into();
        }
        let on_path = (self.env)("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|folder| folder.join("ccid").is_file())
        });
        if !on_path {
            let parent = format!("/proc/{}/exe", std::os::unix::process::parent_id());
            if let Ok(running) = std::fs::read_link(parent) {
                if running.file_name().is_some_and(|name| name == "ccid") {
                    return running;
                }
            }
        }
        "ccid".into()
    }

    /// Run one job in the checkout as CI runs it; a run killed by signal 9 is made once more. The output of each call
    /// is added to `log`, which lies at `path`.
    fn job(
        &self,
        repo: &Repo,
        dir: &Path,
        job: &str,
        candidates: bool,
        (log, path): (&File, &Path),
    ) -> Result<Run, String> {
        let sha = git(Some(dir), &["rev-parse", "HEAD"]).map(text)?;
        let slug = repo.to_string();
        let owner = slug.split_once('/').map_or("", |(owner, _)| owner);
        let mut again = true;
        loop {
            let mut command = Command::new(self.ccid());
            command.current_dir(dir);
            self.configure(&mut command, repo, candidates)?;
            command
                .args(["job-run", "--local", "--source"])
                .arg(dir)
                .args(["--job", job, "--repository", &slug, "--sha", &sha])
                .args(["--server-url", self.store.forge(), "--owner", owner])
                .env("CI_COMMIT_SHA", &sha)
                // Kept for the next run, and beside the checkout: ccid refuses a build folder inside its source
                // (repositories with a stable source path), so nothing of them would be tested.
                .env("CARGO_TARGET_DIR", build(self.store, repo));
            let before = std::fs::metadata(path).map_or(0, |found| found.len());
            let status = logged(command, log)?;
            if status.success() {
                return Ok(Run::Passed);
            }
            let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
            let from = usize::try_from(before).unwrap_or(0).min(bytes.len());
            let output = String::from_utf8_lossy(bytes.get(from..).unwrap_or_default());
            if killed(status, &output) {
                if again {
                    again = false;
                    continue;
                }
                return Ok(Run::NoAnswer(format!("job {job} was killed twice")));
            }
            let mut checks = failed_checks(&output);
            // cargo refusing the lock compiled nothing: that check says nothing, with or without the change.
            if output.contains("because --locked was passed") {
                checks.clear();
            }
            // A check which `ccid` names as failed ran, whatever the exit code; 2 is also a refused call.
            return Ok(match status.code() {
                None => Run::NoAnswer(format!("job {job} was ended by a signal")),
                Some(2) if checks.is_empty() => {
                    Run::NoAnswer(format!("job {job}: ccid ended with 2"))
                }
                Some(_) => Run::Failed(checks),
            });
        }
    }

    /// Test `repo`, whose candidate is `change` when it is one of the changed ones.
    fn test(&self, repo: &Repo, change: Option<&Change>) -> Result<Outcome, String> {
        let logs = self.store.root().join("logs");
        std::fs::create_dir_all(&logs).map_err(|error| error.to_string())?;
        let name = repo.to_string().replace('/', "-");
        let path = |kind: &str| logs.join(format!("{name}.{kind}.log"));
        let create = |path: &Path| {
            File::create(path).map_err(|error| format!("{}: {error}", path.display()))
        };

        let candidate = change
            .and_then(|change| change.candidate.as_ref())
            .map(|revision| (revision.git_dir.as_path(), revision.revision.as_str()));
        let dir = self.checkout(repo, candidate)?;
        let jobs = verdict_jobs(&dir)?;
        let with = path("candidate");
        let log = create(&with)?;
        self.relock(repo, &dir, true, &log)?;
        if change.is_none() {
            if let Some(outcome) = self.missed(&dir)? {
                return Ok(outcome);
            }
        }
        // Every job is run: one which was red before must not hide another that the change breaks.
        let mut failed = Vec::new();
        let mut unanswered = None;
        for job in &jobs {
            match self.job(repo, &dir, &job.name, true, (&log, &with))? {
                Run::Passed => {}
                Run::Failed(checks) => failed.push((job, checks)),
                Run::NoAnswer(reason) => unanswered = unanswered.or(Some(reason)),
            }
        }
        if failed.is_empty() {
            if let Some(reason) = unanswered {
                return Ok(Outcome::NotJudged(reason));
            }
            // A job may move locks of its own accord.
            for lock in lock_files(&dir)? {
                self.holds(&dir, &lock)?;
            }
            self.keep_locks(repo, &dir)?;
            return Ok(Outcome::Passed);
        }
        let errors = errors(&with);
        let broken = |job: &Job, how: String| Outcome::Broken {
            how,
            job: job.name.clone(),
            errors: errors.clone(),
        };
        if let Some((job, _)) = failed.iter().find(|(_, checks)| checks.is_empty()) {
            let how = "cannot tell: no check is named as failed".to_owned();
            return Ok(broken(job, how));
        }
        // The same without any candidate: the repository's own main against the producers' mains.
        let dir = self.checkout(repo, None)?;
        let without = path("main");
        let log = create(&without)?;
        self.relock(repo, &dir, false, &log)?;
        let mut already = Vec::new();
        for (job, checks) in failed {
            match self.job(repo, &dir, &job.name, false, (&log, &without))? {
                Run::Passed => return Ok(broken(job, "passes without it".to_owned())),
                Run::Failed(before) => match against(job, &checks, &before) {
                    Some(how) => return Ok(broken(job, how)),
                    None => {
                        let checks: Vec<String> = checks.into_iter().collect();
                        already.push(format!("{} check {}", job.name, checks.join(", ")));
                    }
                },
                Run::NoAnswer(reason) => {
                    unanswered =
                        unanswered.or_else(|| Some(format!("without the change, {reason}")));
                }
            }
        }
        Ok(match unanswered {
            Some(reason) => Outcome::NotJudged(reason),
            None => Outcome::AlreadyRed {
                job: already.join("; "),
            },
        })
    }

    fn keep_locks(&self, repo: &Repo, dir: &Path) -> Result<(), String> {
        let kept = self.store.root().join("tested").join(repo.to_string());
        for lock in lock_files(dir)? {
            let to = kept.join(&lock);
            let parent = to.parent().ok_or("a lock file has no directory")?;
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            // Read and written, not copied: a copy would share the file's blocks.
            let content = std::fs::read(dir.join(&lock)).map_err(|error| error.to_string())?;
            std::fs::write(&to, content).map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

/// How a run of `test` ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Every declared dependent was judged and none is broken by the change.
    Passed,
    /// The change breaks a dependent, or does not pass itself.
    Broken,
    /// No break was found and the run does not say there is none.
    NotJudged,
}

/// How many came out which way.
#[derive(Default)]
struct Count {
    fine: usize,
    already: usize,
    broken: usize,
    not_judged: usize,
    unreached: usize,
}

impl Count {
    fn add(
        &mut self,
        repo: &Repo,
        outcome: Result<Outcome, String>,
        logs: &Path,
        say: &mut dyn FnMut(String) -> Result<(), String>,
    ) -> Result<(), String> {
        let log = |kind: &str| {
            let name = repo.to_string().replace('/', "-");
            format!("{}/{name}.{kind}.log", logs.display())
        };
        match outcome.unwrap_or_else(Outcome::NotJudged) {
            Outcome::Passed => {
                self.fine += 1;
                say(format!("ok {repo}: passes with the change"))
            }
            Outcome::Broken { how, job, errors } => {
                self.broken += 1;
                say(format!("RED {repo} {job}: fails with the change, {how}"))?;
                for error in errors {
                    say(format!("RED {repo}: {error}"))?;
                }
                say(format!("RED {repo}: log {}", log("candidate")))
            }
            Outcome::AlreadyRed { job } => {
                self.already += 1;
                say(format!(
                    "ALREADY RED {repo} {job}: not judged fine: red with and without the change, so a new break would not be seen; log {}",
                    log("main")
                ))
            }
            Outcome::Unreached => {
                self.unreached += 1;
                say(format!(
                    "skip {repo}: no lock of it holds a package of the change"
                ))
            }
            Outcome::NotJudged(reason) => {
                self.not_judged += 1;
                say(format!("NOT JUDGED {repo}: {reason}"))
            }
        }
    }
}

/// Test the changed repositories and then the dependents of the plan, one after another. No dependent is tested
/// unless every changed repository passes itself.
pub(super) fn run(
    store: &Store,
    fleet: &Fleet,
    changes: &[Change],
    plan: &Plan,
    env: &dyn Fn(&str) -> Option<String>,
    out: &mut dyn Write,
) -> Result<Verdict, String> {
    let mut say = |line: String| {
        let line = line.replace(char::is_control, "?");
        writeln!(out, "{PREFIX}: {line}").map_err(|error| error.to_string())
    };
    let trial = Trial::new(store, fleet, changes, &plan.dependents, env)?;
    let kept = fleet
        .graph
        .uses
        .iter()
        .map(|used| used.consumer.clone())
        .chain(changes.iter().map(|change| change.repo.clone()))
        .chain(fleet.unread.keys().cloned())
        .collect();
    prune(store, &kept)?;
    let logs = store.root().join("logs");
    let mut count = Count::default();
    for change in changes {
        let outcome = trial.test(&change.repo, Some(change));
        count.add(&change.repo, outcome, &logs, &mut say)?;
    }
    if count.fine < changes.len() {
        let (why, verdict) = if count.broken > 0 {
            ("the change does not pass itself", Verdict::Broken)
        } else {
            (
                "the changed repository cannot be judged, which says nothing about the change",
                Verdict::NotJudged,
            )
        };
        say(format!("refused: {why}; no dependent was tested"))?;
        return Ok(verdict);
    }
    for repo in &plan.dependents {
        let outcome = trial.test(repo, None);
        count.add(repo, outcome, &logs, &mut say)?;
    }
    // A manifest with no lock cannot be moved to the change: nobody has judged it.
    for (repo, why) in &plan.unlocked {
        count.add(repo, Ok(Outcome::NotJudged(why.clone())), &logs, &mut say)?;
    }
    let Count {
        fine,
        already,
        broken,
        not_judged,
        unreached,
    } = count;
    say(format!(
        "{} users found, {} to test, {} not read; {fine} fine, {already} already red (not shown to be fine), {broken} broken by the change, \
         {not_judged} not judged, {unreached} not reached; logs in {}",
        plan.users,
        plan.dependents.len(),
        fleet.unread.len(),
        logs.display()
    ))?;
    // A declared repository which could not be read may be a dependent nobody judged.
    Ok(if broken > 0 {
        Verdict::Broken
    } else if not_judged > 0 || !fleet.unread.is_empty() {
        Verdict::NotJudged
    } else {
        Verdict::Passed
    })
}
