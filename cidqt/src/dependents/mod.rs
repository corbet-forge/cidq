//! `cidq dependents`: which repositories a change to a producer reaches.
//!
//! Reads the committed `Cargo.lock` files at main of every listed repository and prints, for the changed ones, the
//! dependents to test, the dependents that read none of the changed files, and the users that do not follow main.
//! It writes nothing but its own copies of the listed repositories.
//!
//! `cidq dependents test` then builds them against the candidates: see [`trial`].
//!
//! Exit `0` when every listed repository was read, `1` when one was not (it could be a dependent), `2` for a wrong
//! call or configuration. `test`: `0` every dependent was judged and none is broken by the change, `1` the change
//! breaks one or does not pass itself, `3` not judged.
mod graph;
mod reads;
mod store;
mod trial;

pub use graph::{Graph, Spec, Use};
pub use store::{Repo, Store};

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::SystemTime;

const PREFIX: &str = "dependents";
const USAGE: &str = "usage: cidq dependents plan|test <repositories.json> <store> <owner/name>[=<git dir>@<revision>]... | cidq dependents test --commits <file.toml> [<store>]";

/// One changed repository. Without a candidate the question is only who uses it. With one, the candidate is what
/// stands in the place of that repository's main: the whole override of a run is a list of these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub repo: Repo,
    pub candidate: Option<Revision>,
}

/// A commit of a local git directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    pub git_dir: PathBuf,
    pub revision: String,
}

impl Change {
    /// `owner/name` or `owner/name=<git dir>@<revision>`.
    pub fn parse(text: &str) -> Option<Self> {
        let Some((repo, candidate)) = text.split_once('=') else {
            return Some(Self {
                repo: Repo::parse(text)?,
                candidate: None,
            });
        };
        let (git_dir, revision) = candidate.rsplit_once('@')?;
        if git_dir.is_empty() || revision.is_empty() || revision.starts_with('-') {
            return None;
        }
        Some(Self {
            repo: Repo::parse(repo)?,
            candidate: Some(Revision {
                git_dir: PathBuf::from(git_dir),
                revision: revision.to_owned(),
            }),
        })
    }
}

/// The repositories of a declaration: the keys of its object `repositories`.
fn listed(path: &Path) -> Result<BTreeSet<Repo>, String> {
    let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| error.to_string())?;
    let repositories = value
        .get("repositories")
        .and_then(serde_json::Value::as_object)
        .ok_or("no object `repositories`")?;
    repositories
        .keys()
        .map(|key| Repo::parse(key).ok_or_else(|| format!("`{key}` is not owner/name")))
        .collect()
}

fn is_sha40(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The commits of a `--commits` file: one table `[commits]` mapping `owner/name` to a 40-character lowercase hex
/// commit id, and nothing else.
fn commits(path: &Path) -> Result<BTreeMap<Repo, String>, String> {
    let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let mut table: toml::Table =
        toml::from_str(&text).map_err(|error| error.message().to_owned())?;
    if let Some(unknown) = table.keys().find(|key| key.as_str() != "commits") {
        return Err(format!("unknown key `{unknown}`"));
    }
    let Some(value) = table.remove("commits") else {
        return Err("no table `commits`".to_owned());
    };
    let toml::Value::Table(entries) = value else {
        return Err("`commits` is not a table".to_owned());
    };
    if entries.is_empty() {
        return Err("`commits` has no entry".to_owned());
    }
    let mut found = BTreeMap::new();
    for (key, value) in entries {
        let Some(repo) = Repo::parse(&key) else {
            return Err(format!("`{key}` is not owner/name"));
        };
        let Some(sha) = value.as_str().filter(|sha| is_sha40(sha)) else {
            return Err(format!(
                "`{key}`: commit is not 40 lowercase hex characters"
            ));
        };
        if found.insert(repo, sha.to_owned()).is_some() {
            return Err(format!("`{key}` is named twice"));
        }
    }
    Ok(found)
}

/// What was read of the forge.
struct Fleet {
    mains: BTreeMap<Repo, String>,
    graph: Graph,
    unread: BTreeMap<Repo, String>,
    /// How many listed repositories have no branch `main`: nothing of theirs is read.
    without_main: usize,
}

/// How many repositories are asked at once.
const READS: usize = 16;

/// What one repository's main holds.
struct Read {
    main: String,
    /// `(path, text)` of each `Cargo.lock`.
    locks: Vec<(String, String)>,
    /// `(path, text)` of each `Cargo.toml` with no lock at or above it.
    loose: Vec<(String, String)>,
}

fn read_one(store: &Store, repo: &Repo) -> Result<Option<Read>, String> {
    let Some(head) = store.head(repo)? else {
        return Ok(None);
    };
    read_copy(store, repo, &head).map(Some).or_else(|error| {
        // A damaged copy is made anew, once: it never stands for "nothing there".
        let _ = std::fs::remove_dir_all(store.dir(repo));
        read_copy(store, repo, &head).map(Some).map_err(|again| {
            if again.is_empty() {
                error
            } else {
                again
            }
        })
    })
}

/// What the copy of `repo` holds at `head`; the forge is asked only for what the copy lacks.
fn read_copy(store: &Store, repo: &Repo, head: &str) -> Result<Read, String> {
    let main = store.take(repo, head)?;
    let dir = store.dir(repo);
    let files = store::files(&dir, &main)?;
    let named = |name: &'static str| {
        files
            .iter()
            .filter(move |path| path.rsplit('/').next() == Some(name))
    };
    let locked: BTreeSet<&str> = named("Cargo.lock")
        .map(|path| graph::dir_of(path))
        .collect();
    let mut locks = Vec::new();
    for path in named("Cargo.lock") {
        locks.push((path.clone(), store::show(&dir, &main, path)?));
    }
    let mut loose = Vec::new();
    for path in named("Cargo.toml") {
        let mut above = Some(graph::dir_of(path));
        while let Some(home) = above {
            if locked.contains(home) {
                break;
            }
            above = (!home.is_empty()).then(|| graph::dir_of(home));
        }
        if above.is_none() {
            loose.push((path.clone(), store::show(&dir, &main, path)?));
        }
    }
    Ok(Read { main, locks, loose })
}

/// How many calls may run: halved when the forge has said "too often" since the last look, raised by one after as
/// many calls without that as may run.
#[derive(Debug)]
struct Pace {
    limit: usize,
    running: usize,
    quiet: usize,
    seen: usize,
}

impl Pace {
    fn done(&mut self, throttled: usize) {
        self.running -= 1;
        if throttled > self.seen {
            self.seen = throttled;
            self.limit = (self.limit / 2).max(1);
            self.quiet = 0;
            return;
        }
        self.quiet += 1;
        if self.quiet >= self.limit && self.limit < READS {
            self.limit += 1;
            self.quiet = 0;
        }
    }
}

/// Call `work` for every item, at most `READS` at a time; the results in the order of the items.
fn at_once<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::with_capacity(items.len()));
    let pace = Mutex::new(Pace {
        limit: READS,
        running: 0,
        quiet: 0,
        seen: store::throttled(),
    });
    let free = Condvar::new();
    std::thread::scope(|scope| {
        for _ in 0..READS.min(items.len()) {
            scope.spawn(|| loop {
                let number = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(number) else {
                    break;
                };
                let mut now = pace.lock().unwrap_or_else(PoisonError::into_inner);
                while now.running >= now.limit {
                    now = free.wait(now).unwrap_or_else(PoisonError::into_inner);
                }
                now.running += 1;
                drop(now);
                let result = work(item);
                pace.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .done(store::throttled());
                free.notify_all();
                done.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((number, result));
            });
        }
    });
    let mut done = done.into_inner().unwrap_or_else(PoisonError::into_inner);
    done.sort_by_key(|(number, _)| *number);
    done.into_iter().map(|(_, result)| result).collect()
}

fn read_fleet(store: &Store, all: &BTreeSet<Repo>) -> Fleet {
    let mut fleet = Fleet {
        mains: BTreeMap::new(),
        graph: Graph::default(),
        unread: BTreeMap::new(),
        without_main: 0,
    };
    let repos: Vec<&Repo> = all.iter().collect();
    let reads = at_once(&repos, |repo| read_one(store, repo));
    for (repo, read) in repos.iter().zip(reads) {
        let added = read.and_then(|read| {
            let Some(read) = read else {
                fleet.without_main += 1;
                return Ok(());
            };
            for (path, text) in &read.locks {
                fleet
                    .graph
                    .add_lock(repo, all, text)
                    .map_err(|error| format!("{path}: {error}"))?;
            }
            for (path, text) in &read.loose {
                // A manifest that cannot be read and has no lock is not a consumer anyone can build.
                let _ = fleet.graph.add_unlocked_manifest(repo, all, path, text);
            }
            fleet.mains.insert((*repo).clone(), read.main);
            Ok(())
        });
        if let Err(error) = added {
            fleet.unread.insert((*repo).clone(), error);
        }
    }
    fleet
}

fn short(commit: &str) -> &str {
    commit.get(..10).unwrap_or(commit)
}

fn join(repos: &BTreeSet<&Repo>) -> String {
    let names: Vec<String> = repos.iter().map(ToString::to_string).collect();
    names.join(", ")
}

/// Run `cidq dependents` with the arguments after the subcommand.
pub fn run(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let wrong = |stderr: &mut dyn Write, line: String| {
        let _ = writeln!(stderr, "{line}");
        2
    };
    if args.get(1).map(String::as_str) == Some("--commits") {
        let (commits_file, root) = match args {
            [word, _, file, root] if word == "test" => (file, Some(Path::new(root))),
            [word, _, file] if word == "test" => (file, None),
            _ => return wrong(stderr, USAGE.to_owned()),
        };
        return run_commits(Path::new(commits_file), root, env, stdout, stderr);
    }
    let [word, declaration, root, changed @ ..] = args else {
        return wrong(stderr, USAGE.to_owned());
    };
    let test = word == "test";
    if (!test && word != "plan") || changed.is_empty() {
        return wrong(stderr, USAGE.to_owned());
    }
    let Some(forge) = env("QUEUE_FORGE").filter(|value| !value.is_empty()) else {
        return wrong(
            stderr,
            format!("{PREFIX}: QUEUE_FORGE: parameter null or not set"),
        );
    };
    let all = match listed(Path::new(declaration)) {
        Ok(all) => all,
        Err(error) => return wrong(stderr, format!("{PREFIX}: {declaration}: {error}")),
    };
    let mut changes = Vec::new();
    for text in changed {
        let Some(change) = Change::parse(text) else {
            return wrong(stderr, USAGE.to_owned());
        };
        if !all.contains(&change.repo) {
            return wrong(
                stderr,
                format!("{PREFIX}: {} is not a listed repository", change.repo),
            );
        }
        if changes.iter().any(|c: &Change| c.repo == change.repo) {
            return wrong(stderr, format!("{PREFIX}: {} is named twice", change.repo));
        }
        if test && change.candidate.is_none() {
            return wrong(
                stderr,
                format!(
                    "{PREFIX}: {}: a test needs =<git dir>@<revision>",
                    change.repo
                ),
            );
        }
        changes.push(change);
    }
    let store = Store::new(Path::new(root), &forge);
    let fleet = read_fleet(&store, &all);
    run_survey(&store, &fleet, &changes, &forge, test, env, stdout, stderr)
}

/// The store of a set nobody named one for: a folder of the runner's build output, one for each set of repositories.
/// The name has the shape of ccid's own target folders, so the runner's cleaner takes it away once no run has used it
/// for as long as it keeps those.
fn store_of(repos: &BTreeSet<Repo>, cache_root: &str) -> PathBuf {
    let mut names = Sha256::new();
    for repo in repos {
        names.update(repo.to_string());
        names.update("\n");
    }
    let digest = names.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Path::new(cache_root)
        .join("targets")
        .join(format!("commit-set-{hex}"))
}

/// Hold a store for one run; another run with the same store waits here. The file is the one ccid holds in a target
/// folder it builds in: the runner's cleaner leaves a folder alone while it is held, and reads its age as the last use.
fn hold(root: &Path, stderr: &mut dyn Write) -> std::io::Result<File> {
    let folder = root.join(".ccid");
    std::fs::create_dir_all(&folder)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(folder.join("lock"))?;
    if file.try_lock().is_err() {
        let _ = writeln!(
            stderr,
            "{PREFIX}: waiting: another run uses {}",
            root.display()
        );
        file.lock()?;
    }
    file.set_modified(SystemTime::now())?;
    Ok(file)
}

fn run_commits(
    commits_file: &Path,
    root: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let wrong = |stderr: &mut dyn Write, line: String| {
        let _ = writeln!(stderr, "{line}");
        2
    };
    let Some(forge) = env("QUEUE_FORGE").filter(|value| !value.is_empty()) else {
        return wrong(
            stderr,
            format!("{PREFIX}: QUEUE_FORGE: parameter null or not set"),
        );
    };
    let entries = match commits(commits_file) {
        Ok(entries) => entries,
        Err(error) => {
            let line = format!("{PREFIX}: {}: {error}", commits_file.display())
                .replace(char::is_control, "?");
            return wrong(stderr, line);
        }
    };
    let all: BTreeSet<Repo> = entries.keys().cloned().collect();
    let root = match (root, env("CI_CACHE_ROOT").filter(|value| !value.is_empty())) {
        (Some(root), _) => root.to_owned(),
        (None, Some(cache_root)) => store_of(&all, &cache_root),
        (None, None) => {
            return wrong(
                stderr,
                format!("{PREFIX}: no <store> is given and CI_CACHE_ROOT is not set"),
            );
        }
    };
    let _held = match hold(&root, stderr) {
        Ok(file) => file,
        Err(error) => {
            let _ = writeln!(stderr, "{PREFIX}: {}: {error}", root.display());
            return NOT_JUDGED;
        }
    };
    let store = Store::new(&root, &forge);
    let fleet = read_fleet(&store, &all);
    let wanted: Vec<(&Repo, &String)> = entries.iter().collect();
    let fetched = at_once(&wanted, |(repo, commit)| {
        if let Some(error) = fleet.unread.get(*repo) {
            return Err(error.clone());
        }
        store.fetch_commit(repo, commit)
    });
    let mut changes = Vec::with_capacity(wanted.len());
    let mut failed = Vec::new();
    for ((repo, commit), result) in wanted.into_iter().zip(fetched) {
        match result {
            Ok(git_dir) => changes.push(Change {
                repo: repo.clone(),
                candidate: Some(Revision {
                    git_dir,
                    revision: commit.clone(),
                }),
            }),
            Err(error) => failed.push(format!("NOT JUDGED {repo}: {commit}: {error}")),
        }
    }
    if !failed.is_empty() {
        if let Err(error) = print(stdout, &failed) {
            let _ = writeln!(stderr, "{PREFIX}: {error}");
        }
        return NOT_JUDGED;
    }
    run_survey(&store, &fleet, &changes, &forge, true, env, stdout, stderr)
}

#[allow(clippy::too_many_arguments)]
fn run_survey(
    store: &Store,
    fleet: &Fleet,
    changes: &[Change],
    forge: &str,
    test: bool,
    env: &dyn Fn(&str) -> Option<String>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let done = survey(store, fleet, changes, &graph::host(forge)).and_then(|plan| {
        print(stdout, &plan.lines)?;
        if test {
            Ok(
                match trial::run(store, fleet, changes, &plan, env, stdout)? {
                    trial::Verdict::Passed => 0,
                    trial::Verdict::Broken => 1,
                    trial::Verdict::NotJudged => NOT_JUDGED,
                },
            )
        } else {
            Ok(i32::from(!fleet.unread.is_empty()))
        }
    });
    done.unwrap_or_else(|error| {
        let _ = writeln!(stderr, "{PREFIX}: {error}");
        // Whatever stops a test says nothing about the change.
        if test {
            NOT_JUDGED
        } else {
            1
        }
    })
}

/// The exit code of a `test` which found no break and cannot say there is none.
const NOT_JUDGED: i32 = 3;

fn print(out: &mut dyn Write, lines: &[String]) -> Result<(), String> {
    for line in lines {
        // A path or an address read from a repository must not make a line of its own.
        let line = line.replace(char::is_control, "?");
        writeln!(out, "{PREFIX}: {line}").map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// What a change reaches: the lines to print and the repositories to test.
struct Plan {
    lines: Vec<String>,
    /// How many repositories follow or pin a changed one, directly or through another.
    users: usize,
    /// The users with a manifest which has no lock, and are not tested otherwise; with what to say of each.
    unlocked: BTreeMap<Repo, String>,
    dependents: BTreeSet<Repo>,
}

fn survey(store: &Store, fleet: &Fleet, changes: &[Change], forge: &str) -> Result<Plan, String> {
    let mut lines = Vec::new();
    // The candidates of the changed repositories; a repository without one is changed in an unknown way.
    let mut candidates = BTreeMap::new();
    for change in changes {
        let repo = &change.repo;
        if !fleet.mains.contains_key(repo) {
            let why = fleet
                .unread
                .get(repo)
                .map_or("it has no main branch", String::as_str);
            return Err(format!("{repo}, a changed repository, was not read: {why}"));
        }
        let Some(revision) = &change.candidate else {
            continue;
        };
        let (commit, main, files) = store.candidate(repo, &revision.git_dir, &revision.revision)?;
        lines.push(format!(
            "change {repo} {}..{}, {} files",
            short(&main),
            short(&commit),
            files.len()
        ));
        // The caller's directory holds every file of the candidate; nothing is written there.
        let tree = store::files(&revision.git_dir, &commit)?;
        let candidate = reads::Candidate::read(&revision.git_dir, &commit, files, &tree)?;
        candidates.insert(repo, candidate);
    }
    let members: BTreeSet<&Repo> = changes.iter().map(|change| &change.repo).collect();
    for repo in &members {
        lines.push(format!("test {repo}: the change"));
    }

    // consumer -> producer -> packages, for the users of a changed repository that are not changed themselves
    let mut follows: BTreeMap<&Repo, BTreeMap<&Repo, BTreeSet<&str>>> = BTreeMap::new();
    let mut pinned = BTreeSet::new();
    for used in &fleet.graph.uses {
        if !members.contains(&used.producer) || members.contains(&used.consumer) {
            continue;
        }
        match &used.spec {
            Spec::Main => {
                follows
                    .entry(&used.consumer)
                    .or_default()
                    .entry(&used.producer)
                    .or_default()
                    .insert(&used.package);
            }
            Spec::Other(reference) => {
                pinned.insert((&used.consumer, &used.producer, reference));
            }
        }
    }
    let mut tested = BTreeMap::new();
    let mut skipped = BTreeMap::new();
    for (consumer, producers) in &follows {
        let mut unread = true;
        for (producer, packages) in producers {
            unread = match candidates.get(producer) {
                Some(candidate) => candidate.unread_by(packages)?,
                None => false,
            };
            if !unread {
                break;
            }
        }
        let names: BTreeSet<&Repo> = producers.keys().copied().collect();
        if unread {
            skipped.insert(*consumer, join(&names));
        } else {
            tested.insert(*consumer, join(&names));
        }
    }
    // Whoever follows the main of a dependent builds what that dependent takes today, though its own older lock may
    // not name the changed repository.
    // A changed repository of the set is such a dependent too when the change of another member reaches it: being
    // part of the set never takes a user from the list.
    let mut reached: BTreeSet<&Repo> = BTreeSet::new();
    loop {
        let before = reached.len();
        for used in &fleet.graph.uses {
            let (consumer, producer) = (&used.consumer, &used.producer);
            if consumer == producer
                || used.spec != Spec::Main
                || !members.contains(consumer)
                || !members.contains(producer)
                || reached.contains(consumer)
            {
                continue;
            }
            let package = BTreeSet::from([used.package.as_str()]);
            let unread = match candidates.get(producer) {
                Some(candidate) => candidate.unread_by(&package)?,
                None => false,
            };
            if !unread || reached.contains(producer) {
                reached.insert(consumer);
            }
        }
        if reached.len() == before {
            break;
        }
    }
    let mut through: Vec<&Repo> = tested.keys().chain(&reached).copied().collect();
    while let Some(dependent) = through.pop() {
        for used in &fleet.graph.uses {
            let consumer = &used.consumer;
            if used.producer != *dependent
                || used.spec != Spec::Main
                || members.contains(consumer)
                || tested.contains_key(consumer)
            {
                continue;
            }
            skipped.remove(consumer);
            tested.insert(consumer, dependent.to_string());
            through.push(consumer);
        }
    }
    for (consumer, producers) in &tested {
        let main = fleet.mains.get(*consumer).map_or("", |main| short(main));
        lines.push(format!("test {consumer}@{main}: follows {producers}"));
    }
    for (consumer, producers) in &skipped {
        lines.push(format!(
            "skip {consumer}: reads none of the changed files of {producers}"
        ));
    }
    for (consumer, producer, reference) in &pinned {
        lines.push(format!(
            "pinned {consumer}: {producer} at {reference}, not tested"
        ));
    }
    for (consumer, path, producer) in &fleet.graph.unseen {
        if members.contains(producer) {
            lines.push(format!(
                "unseen {consumer}: {path} takes {producer} and has no Cargo.lock"
            ));
        }
    }
    for (consumer, url, name) in &fleet.graph.spellings {
        if members.iter().any(|member| member.name() == name) {
            lines.push(format!(
                "spelling {consumer}: {url} counts as the listed {name}"
            ));
        }
    }
    // A source which is nothing listed may be a repository under an older name: one of this forge, or of an owner
    // who has listed repositories. Anybody else's repository is not said.
    let owners: BTreeSet<&str> = fleet.mains.keys().map(Repo::owner).collect();
    for (consumer, url) in &fleet.graph.unlisted {
        if graph::host(url) == forge
            || graph::owner_name(url).is_some_and(|repo| owners.contains(repo.owner()))
        {
            lines.push(format!(
                "unlisted {consumer}: {url} is not a listed repository"
            ));
        }
    }
    for (repo, error) in &fleet.unread {
        lines.push(format!("unread {repo}: {error}"));
    }
    let users: BTreeSet<&Repo> = tested
        .keys()
        .chain(skipped.keys())
        .copied()
        .chain(pinned.iter().map(|(consumer, ..)| *consumer))
        .collect();
    lines.push(format!(
        "{} changed, {} users found, {} to test, {} skipped, {} pinned uses, {} without main, {} not read",
        members.len(),
        users.len(),
        tested.len(),
        skipped.len(),
        pinned.len(),
        fleet.without_main,
        fleet.unread.len()
    ));
    let unlocked = fleet
        .graph
        .unseen
        .iter()
        .filter(|(consumer, _, producer)| {
            !members.contains(consumer)
                && !tested.contains_key(consumer)
                && (members.contains(producer) || tested.contains_key(producer))
        })
        .map(|(consumer, path, producer)| {
            let why = format!("{path} takes {producer} and has no Cargo.lock");
            (consumer.clone(), why)
        })
        .collect();
    Ok(Plan {
        lines,
        users: users.len(),
        unlocked,
        dependents: tested.keys().map(|repo| (*repo).clone()).collect(),
    })
}

#[cfg(test)]
mod pace {
    use super::*;

    #[test]
    fn the_pace_halves_on_a_refusal_and_comes_back_slowly() {
        let mut pace = Pace {
            limit: READS,
            running: 40,
            quiet: 0,
            seen: 0,
        };
        pace.done(1);
        assert_eq!(pace.limit, READS / 2);
        pace.done(2);
        assert_eq!(pace.limit, READS / 4);
        for _ in 0..3 {
            pace.done(2);
        }
        assert_eq!(pace.limit, 4);
        pace.done(2);
        assert_eq!(pace.limit, 5);
    }
}
