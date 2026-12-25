//! `cidq qbatch`: reviewed chains become queue entries, for any repository.
//!
//! A chain is a reviewed commit range in a source checkout of its own. A round takes every
//! chain that waits, replays them onto the main branch into a few entries, checks each entry
//! with the repository's own check and hands the green ones to the landing queue; `cidq run`
//! owns landing. [`settle`] then takes in the queue's verdicts on the round.
//!
//! What keeps a round from being refused, each rule bought with a refused one:
//!
//! * **No entry stands on another.** Every entry starts on the main branch, and no file is in
//!   two entries of a round (a chain that would be is deferred to the next round), so the
//!   queue can merge them all and one red entry rejects only itself.
//! * **List files are not merged by `union`.** A conflict that is two appends to a declared
//!   list file is resolved by taking the reviewed block whole ([`append`]); anything else
//!   stays a conflict.
//! * **The repository's check runs here**, on every entry tip, before the queue sees it. A red
//!   entry's chains go alone next time; a tip that is red again is set aside ([`ledger`]).
//! * **What main already holds is said, not refused**, and judged against the main branch
//!   alone, never against a sibling that has not landed.
//! * **A network fault is not a verdict**: clone, fetch and hand-over are tried again, and a
//!   hand-over that still fails leaves its chains for the next round.
//!
//! Configuration is data (`QUEUE_QBATCH_*`); nothing about one repository is built in. The
//! chains are named by `<chains>/SUMMARY.tsv` (name, a note, `tip <sha40> READY for the queue
//! LAND by <reviewer>`); `<chains>/<name>/ctx/BASE` holds a chain's base and
//! `<chains>/<name>/<source dir>` its checkout. See the README for every variable.

mod append;
mod ledger;

pub use ledger::settle;

/// `cidq qbatch --retry <name>…`: lift the hold on the named chains at their tips (their
/// `fails` weight and any `skip` record), so the next round takes the same tip again —
/// the way a person or a caller retries a chain the queue could not judge, instead of
/// editing the state files by hand. Needs only the state directory; a name that is not
/// held is said so and blocks nobody.
pub fn retry(get: &dyn Fn(&str) -> Option<String>, names: &[String]) -> i32 {
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let non_empty = |name: &str| get(name).filter(|v| !v.trim().is_empty());
    let Some(state) = non_empty("QUEUE_QBATCH_STATE").map(PathBuf::from) else {
        eprintln!(
            "{}",
            crate::notice::missing_variable("queue-qbatch", "QUEUE_QBATCH_STATE")
        );
        return 2;
    };
    if names.is_empty() {
        eprintln!("queue-qbatch: --retry names at least one chain");
        return 2;
    }
    match ledger::lift_hold(&state, &names) {
        Some(line) => {
            println!("{line}");
            append_text(&state.join("log"), &format!("{line}\n"));
            0
        }
        None => {
            eprintln!(
                "queue-qbatch: cannot write the retry in {}",
                state.display()
            );
            1
        }
    }
}

use crate::gitproc::Git;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// How often a network step is tried, and how long between tries.
#[derive(Debug, Clone, Copy)]
struct Retry {
    tries: u32,
    wait: Duration,
}

impl Retry {
    /// Three tries, `QUEUE_QBATCH_RETRY_WAIT` seconds apart (default 5).
    fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Self {
        let secs = get("QUEUE_QBATCH_RETRY_WAIT")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(5);
        Self {
            tries: 3,
            wait: Duration::from_secs(secs),
        }
    }
}

/// Run `step` until it answers `0`, at most `retry.tries` times; the last exit code.
fn retry_step(retry: &Retry, mut step: impl FnMut() -> i32) -> i32 {
    let mut code = step();
    for _ in 1..retry.tries {
        if code == 0 {
            break;
        }
        std::thread::sleep(retry.wait);
        code = step();
    }
    code
}

/// How much of a chain's diff is shared list files: list-only, mixed, or other files only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Every changed file is a shared list file.
    H,
    /// Some, but not all, changed files are shared list files.
    M,
    /// No changed file is a shared list file.
    G,
}

impl Kind {
    /// The stopgap's one-letter tag.
    pub fn tag(self) -> &'static str {
        match self {
            Kind::H => "h",
            Kind::M => "m",
            Kind::G => "g",
        }
    }
}

/// The environment of the qbatch planning (`QUEUE_QBATCH_*`), read through a `get` closure.
#[derive(Debug, Clone)]
pub struct Config {
    /// `QUEUE_QBATCH_CHAINS`: the directory holding the chains and their `SUMMARY.tsv`.
    pub chains_dir: PathBuf,
    /// `QUEUE_QBATCH_REPO`, else `QUEUE_REPO`: the repository, as `owner/name`.
    pub repo: String,
    /// `QUEUE_QBATCH_SOURCE_DIR`: the name of a chain's source checkout inside its directory
    /// (default: the repository's name).
    pub source_dir_name: String,
    /// `QUEUE_QBATCH_GROUP`: how many chains that change more than list files one entry
    /// takes (default 6).
    pub group: usize,
    /// `QUEUE_QBATCH_HOT`: the list files, space-separated, matched as path suffixes
    /// (default none). A list file only grows by whole blocks at its end, so two such
    /// appends to it are not a conflict.
    pub hot_suffixes: Vec<String>,
    /// `QUEUE_QBATCH_SIGN` != `0` (default true).
    pub sign: bool,
    /// `QUEUE_QBATCH_STATE`: the one state directory. Empty when unset; [`run`] refuses it.
    pub state_dir: PathBuf,
    /// `QUEUE_QBATCH_WORK` (default `<state>/work`): the checkout this program owns by
    /// construction — cloned when missing, never a checkout somebody else owns.
    pub work_dir: PathBuf,
    /// `QUEUE_QBATCH_PUSH_CMD` (required unless `--dry-classify`): the opaque hand-over
    /// command, run as `sh -c '<cmd> "$1" "$2"' -- <tag> <tip>` in the work checkout.
    pub push_cmd: String,
    /// `QUEUE_QBATCH_VERDICTS_FILE` (required): where verdict lines of accepted chains are
    /// appended; the caller commits this file.
    pub verdicts_file: PathBuf,
    /// `QUEUE_QBATCH_CHECK_CMD` (required unless `--dry-classify`): the repository's check of
    /// one entry, run as `sh -c '<cmd> "$1" "$2"' -- <work checkout> <tip>`; exit `0` passes.
    pub check_cmd: String,
    /// `QUEUE_QBATCH_CLONE_URL`: the clone source for a missing work checkout; empty derives
    /// `https://<QUEUE_FORGE>/<repo>.git` in [`run`].
    pub clone_url: String,
    /// `QUEUE_FORGE`: the forge's web address, only used to derive the clone URL.
    pub forge: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            chains_dir: PathBuf::new(),
            repo: String::new(),
            source_dir_name: String::new(),
            group: 6,
            hot_suffixes: Vec::new(),
            sign: true,
            state_dir: PathBuf::new(),
            work_dir: PathBuf::new(),
            push_cmd: String::new(),
            verdicts_file: PathBuf::new(),
            check_cmd: String::new(),
            clone_url: String::new(),
            forge: String::new(),
        }
    }
}

impl Config {
    /// Read the environment through `get`. `QUEUE_QBATCH_CHAINS` and the repository are
    /// required; an unparseable `QUEUE_QBATCH_GROUP` falls back to the default. The commands
    /// are read with their empty defaults; [`run`] is the one that refuses a missing one, so
    /// that `--dry-classify` can run without them.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, &'static str> {
        let non_empty = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        let chains_dir =
            PathBuf::from(non_empty("QUEUE_QBATCH_CHAINS").ok_or("QUEUE_QBATCH_CHAINS")?);
        let repo = non_empty("QUEUE_QBATCH_REPO")
            .or_else(|| non_empty("QUEUE_REPO"))
            .ok_or("QUEUE_REPO")?;
        let source_dir_name = non_empty("QUEUE_QBATCH_SOURCE_DIR")
            .unwrap_or_else(|| repo.rsplit('/').next().unwrap_or(&repo).to_owned());
        let group = get("QUEUE_QBATCH_GROUP")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|g| *g > 0)
            .unwrap_or(6);
        let hot_suffixes = get("QUEUE_QBATCH_HOT")
            .map(|v| v.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default();
        let sign = get("QUEUE_QBATCH_SIGN").is_none_or(|v| v.trim() != "0");
        let state_dir = PathBuf::from(non_empty("QUEUE_QBATCH_STATE").unwrap_or_default());
        let work_dir = match non_empty("QUEUE_QBATCH_WORK") {
            Some(w) => PathBuf::from(w),
            None if !state_dir.as_os_str().is_empty() => state_dir.join("work"),
            None => PathBuf::new(),
        };
        Ok(Self {
            chains_dir,
            repo,
            source_dir_name,
            group,
            hot_suffixes,
            sign,
            state_dir,
            work_dir,
            push_cmd: non_empty("QUEUE_QBATCH_PUSH_CMD").unwrap_or_default(),
            verdicts_file: PathBuf::from(
                non_empty("QUEUE_QBATCH_VERDICTS_FILE").unwrap_or_default(),
            ),
            check_cmd: non_empty("QUEUE_QBATCH_CHECK_CMD").unwrap_or_default(),
            clone_url: non_empty("QUEUE_QBATCH_CLONE_URL").unwrap_or_default(),
            forge: non_empty("QUEUE_FORGE").unwrap_or_default(),
        })
    }
}

/// One reviewed chain ready to be planned into queue entries.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The chain's name (the first field of its `SUMMARY.tsv` line).
    pub name: String,
    /// The reviewed tip, as named by the summary line.
    pub tip: String,
    /// Who landed it reviewed (`LAND by <reviewer>`, else the word `reviewer`).
    pub reviewer: String,
    /// The chain's base commit, the content of `<chains>/<name>/ctx/BASE`.
    pub base: String,
    /// The chain's source checkout, `<chains>/<name>/<source_dir_name>`.
    pub source_dir: PathBuf,
    /// The files changed between base and tip.
    pub files: Vec<String>,
    /// How much of the change is shared list files ([`classify`]).
    pub kind: Kind,
    /// The same-lines fingerprint of the diff ([`same_lines`]).
    pub lines: Vec<String>,
}

/// Classify `files` against the hot suffixes: [`Kind::H`] when every file ends in a suffix,
/// [`Kind::M`] when some do, [`Kind::G`] when none do. An empty list classifies `G` here;
/// [`load_candidates`] never lets an empty diff reach it.
pub fn classify(files: &[String], hot: &[String]) -> Kind {
    let mut hot_seen = false;
    let mut other_seen = false;
    for f in files {
        if hot.iter().any(|s| f.ends_with(s.as_str())) {
            hot_seen = true;
        } else {
            other_seen = true;
        }
    }
    match (hot_seen, other_seen) {
        (true, false) => Kind::H,
        (true, true) => Kind::M,
        _ => Kind::G,
    }
}

/// The same-lines fingerprint of a diff: every added and removed line, sorted. Inside a hunk
/// every `+` and `-` line counts, a removed `-- comment` (which reads `--- comment`) as much
/// as any; outside one only the file headers stand, and they are not counted.
pub fn same_lines(diff: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let (mut old, mut new) = (0usize, 0usize);
    for l in diff.lines() {
        if old > 0 || new > 0 {
            match l.bytes().next() {
                Some(b'-') => {
                    old = old.saturating_sub(1);
                    lines.push(l.to_owned());
                }
                Some(b'+') => {
                    new = new.saturating_sub(1);
                    lines.push(l.to_owned());
                }
                Some(b'\\') => {}
                _ => {
                    old = old.saturating_sub(1);
                    new = new.saturating_sub(1);
                }
            }
            continue;
        }
        if let Some(counts) = hunk_counts(l) {
            (old, new) = counts;
        } else if (l.starts_with('+') && !l.starts_with("+++"))
            || (l.starts_with('-') && !l.starts_with("---"))
        {
            lines.push(l.to_owned());
        }
    }
    lines.sort();
    lines
}

/// The old and new line counts of a `@@ -a[,b] +c[,d] @@` line.
fn hunk_counts(line: &str) -> Option<(usize, usize)> {
    let mut fields = line.strip_prefix("@@ ")?.split(' ');
    let count = |field: &str| -> Option<usize> {
        field
            .split_once(',')
            .map_or(Some(1), |(_, n)| n.parse().ok())
    };
    let old = count(fields.next()?.strip_prefix('-')?)?;
    let new = count(fields.next()?.strip_prefix('+')?)?;
    Some((old, new))
}

/// Parse one `SUMMARY.tsv` line into (name, tip, reviewer). Only a line whose third field
/// contains `READY for the queue` parses; `tip` is the 40-hex after `tip ` and `reviewer` the
/// word after `LAND by ` (fallback `reviewer`).
pub fn parse_summary_line(line: &str) -> Option<(String, String, String)> {
    let mut fields = line.split('\t');
    let name = fields.next()?.to_owned();
    let _second = fields.next()?;
    let third = fields.next()?;
    if !third.contains("READY for the queue") {
        return None;
    }
    let tip = third
        .split("tip ")
        .nth(1)?
        .split_whitespace()
        .next()
        .filter(|t| t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit()))?
        .to_owned();
    let reviewer = third
        .split("LAND by ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or("reviewer")
        .to_owned();
    Some((name, tip, reviewer))
}

/// Load the candidates: the `READY for the queue` chains of `<chains_dir>/SUMMARY.tsv`, minus
/// the names in `sent` and `skip`, minus any chain with no `ctx/BASE`, a failed git call or an
/// empty diff. Git runs in each chain's source checkout through [`Git`]. A chain named twice
/// is kept once — the last `READY` line wins, as in the stopgap — and the result is sorted by
/// chain name, so a duplicate can never replay twice into one entry.
pub fn load_candidates(
    cfg: &Config,
    sent: &HashSet<String>,
    skip: &HashSet<String>,
) -> Vec<Candidate> {
    let summary = match std::fs::read_to_string(cfg.chains_dir.join("SUMMARY.tsv")) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    // Deduplicate by chain name first, keeping the last READY line.
    let mut rows: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    for line in summary.lines() {
        let Some((name, tip, reviewer)) = parse_summary_line(line) else {
            continue;
        };
        rows.insert(name, (tip, reviewer));
    }
    let mut names: Vec<String> = rows.keys().cloned().collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if sent.contains(&name) || skip.contains(&name) {
            continue;
        }
        let (tip, reviewer) = rows.remove(&name).unwrap();
        let chain_dir = cfg.chains_dir.join(&name);
        let base = match std::fs::read_to_string(chain_dir.join("ctx/BASE")) {
            Ok(b) => b.trim().to_owned(),
            Err(_) => continue,
        };
        if base.is_empty() {
            continue;
        }
        let source_dir = chain_dir.join(&cfg.source_dir_name);
        let git = Git::in_dir(&source_dir);
        let range = format!("{base}..{tip}");
        let (code, names) = git.capture(&["diff", "--name-only", &range]);
        if code != 0 {
            continue;
        }
        let files: Vec<String> = names
            .lines()
            .map(str::to_owned)
            .filter(|l| !l.is_empty())
            .collect();
        if files.is_empty() {
            continue;
        }
        let (code, diff) = git.capture(&["diff", &range]);
        if code != 0 {
            continue;
        }
        out.push(Candidate {
            kind: classify(&files, &cfg.hot_suffixes),
            lines: same_lines(&diff),
            name,
            tip,
            reviewer,
            base,
            source_dir,
            files,
        });
    }
    out
}

/// What a replay needs beyond the chain: the repository a verdict names and, when the
/// repository declares one, the trailer a tip gains when its diff holds a given text.
#[derive(Debug, Clone)]
pub struct ReplayConfig {
    /// `QUEUE_QBATCH_REPO`, else `QUEUE_REPO`.
    pub repo: String,
    /// `QUEUE_QBATCH_TRAILER_WHEN` and `QUEUE_QBATCH_TRAILER`, both or neither.
    pub trailer: Option<Trailer>,
}

/// A trailer amended onto a replayed tip whose diff holds `when`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trailer {
    pub when: String,
    pub line: String,
}

impl ReplayConfig {
    /// Read the environment through `get`; the error names the missing variable.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, &'static str> {
        let non_empty = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        let repo = non_empty("QUEUE_QBATCH_REPO")
            .or_else(|| non_empty("QUEUE_REPO"))
            .ok_or("QUEUE_REPO")?;
        let trailer = match (
            non_empty("QUEUE_QBATCH_TRAILER_WHEN"),
            non_empty("QUEUE_QBATCH_TRAILER"),
        ) {
            (Some(when), Some(line)) => Some(Trailer { when, line }),
            (None, None) => None,
            (Some(_), None) => return Err("QUEUE_QBATCH_TRAILER"),
            (None, Some(_)) => return Err("QUEUE_QBATCH_TRAILER_WHEN"),
        };
        Ok(Self { repo, trailer })
    }
}

/// What a successful replay left behind: the replayed commit SHAs, oldest first, and one
/// verdict line per commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replayed {
    pub commits: Vec<String>,
    pub verdicts: Vec<String>,
}

/// Why a replay was refused. In every case the work checkout is back at its pre-replay HEAD
/// with a clean tree and no cherry-pick left in progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    /// The cherry-pick conflicted with the main branch or an earlier chain of the entry; the
    /// conflicted paths.
    Conflict(Vec<String>),
    /// The replay succeeded as commits but carries different added/removed lines than the
    /// reviewed chain.
    LinesChanged,
    /// Every change of the chain is on the main branch already.
    AlreadyInMain,
    /// A change of the chain is in the entry but not on the main branch: an earlier chain of
    /// the entry made it, and it is known only when that one has landed or not.
    EmptyInEntry,
    /// A list file does not parse after the replay (the named path).
    ListBroken(String),
    /// Signing was on but a replayed commit is not good-signed (in a checkout where signing
    /// cannot run, the cherry-pick itself fails to sign and lands here: no signer, no replay).
    Unsigned,
    /// The trailer amendment failed (the tip is only ever amended once, signed).
    AmendFailed,
    /// The candidate tip could not be fetched from its source checkout.
    FetchFailed,
}

/// Abort any cherry-pick in progress and reset hard to `before`, so a failed replay leaves
/// HEAD, the index and the tree exactly as they were. Best effort throughout: the caller
/// already holds the refusal.
fn abort_and_reset(git: &Git, before: &str) {
    let _ = git.run_silent(&["cherry-pick", "--abort"]);
    let _ = git.run_quiet(&["reset", "-q", "--hard", before]);
}

fn head(git: &Git) -> Result<String, ReplayError> {
    let (code, out) = git.capture(&["rev-parse", "HEAD"]);
    let sha = out.trim().to_owned();
    if code != 0 || sha.is_empty() {
        return Err(ReplayError::FetchFailed);
    }
    Ok(sha)
}

/// The paths `git diff --name-only <args>` names.
fn paths(git: &Git, args: &[&str]) -> Vec<String> {
    let mut argv = vec!["diff", "--name-only"];
    argv.extend_from_slice(args);
    let (code, out) = git.capture(&argv);
    if code != 0 {
        return Vec::new();
    }
    out.lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The lines `rev` changes against its parent.
fn commit_lines(git: &Git, rev: &str) -> Option<Vec<String>> {
    let (code, diff) = git.capture(&["diff", &format!("{rev}^"), rev]);
    (code == 0).then(|| same_lines(&diff))
}

/// Whether `main` already holds what `commit` changes.
fn holds(git: &Git, main: &str, commit: &str) -> bool {
    let base = format!("--merge-base={commit}^");
    let (code, merged) = git.capture(&["merge-tree", "--write-tree", &base, main, commit]);
    let (tree_code, tree) = git.capture(&["rev-parse", &format!("{main}^{{tree}}")]);
    code == 0 && tree_code == 0 && merged.trim() == tree.trim()
}

/// What picking one commit did.
enum Picked {
    Commit,
    /// Nothing was left of it; whether main holds it.
    Dropped {
        in_main: bool,
    },
}

/// Cherry-pick one commit onto HEAD, resolving a conflict that is only appends to list files.
fn pick(
    git: &Git,
    work_dir: &Path,
    commit: &str,
    main: Option<&str>,
    cfg: &Config,
) -> Result<Picked, ReplayError> {
    let before = head(git)?;
    let mut argv: Vec<&str> = vec!["cherry-pick", "--empty=drop"];
    if cfg.sign {
        argv.push("-S");
    }
    argv.push(commit);
    if git.run(&argv) == 0 {
        return Ok(if head(git)? == before {
            Picked::Dropped {
                in_main: main.is_some_and(|m| holds(git, m, commit)),
            }
        } else {
            Picked::Commit
        });
    }
    let conflicted = paths(git, &["--diff-filter=U"]);
    if conflicted.is_empty() {
        // A signing failure stages the pick; anything else that stopped it with nothing
        // staged and nothing unmerged is not a replay of these lines.
        let staged = !paths(git, &["--cached"]).is_empty();
        return Err(match (staged, cfg.sign) {
            (true, true) => ReplayError::Unsigned,
            (true, false) => ReplayError::Conflict(Vec::new()),
            (false, _) => ReplayError::LinesChanged,
        });
    }
    if !append::resolve(git, work_dir, commit, main, &conflicted, &cfg.hot_suffixes) {
        return Err(ReplayError::Conflict(conflicted));
    }
    if git.run_quiet(&["diff", "--cached", "--quiet", "HEAD"]) == 0 {
        // Only a block main already holds resolves to nothing.
        let _ = git.run_silent(&["cherry-pick", "--abort"]);
        return Ok(Picked::Dropped { in_main: true });
    }
    let mut commit_argv: Vec<&str> = vec!["commit", "-q"];
    if cfg.sign {
        commit_argv.push("-S");
    }
    commit_argv.extend(["-C", commit]);
    if git.run(&commit_argv) != 0 {
        return Err(if cfg.sign {
            ReplayError::Unsigned
        } else {
            ReplayError::Conflict(conflicted)
        });
    }
    Ok(Picked::Commit)
}

/// The tracked paths of the checkout `git` runs in whose path ends in one of `hot`'s
/// suffixes, in `git ls-files` order: a bare suffix such as `list.toml` resolves to the
/// tracked `configs/list.toml`.
fn tracked_hot_paths(git: &Git, hot: &[String]) -> Vec<String> {
    let (code, listed) = git.capture(&["ls-files"]);
    if code != 0 {
        return Vec::new();
    }
    listed
        .lines()
        .map(str::trim)
        .filter(|path| hot.iter().any(|h| path.ends_with(h.as_str())))
        .map(str::to_owned)
        .collect()
}

/// Parse every list file in the work checkout: `.json` with `serde_json`, `.toml` with
/// `toml`. A file that cannot be read or does not parse is [`ReplayError::ListBroken`].
fn check_hot_files(git: &Git, work_dir: &Path, hot: &[String]) -> Result<(), ReplayError> {
    for path in tracked_hot_paths(git, hot) {
        let full = work_dir.join(&path);
        let text =
            std::fs::read_to_string(&full).map_err(|_| ReplayError::ListBroken(path.clone()))?;
        if path.ends_with(".json") {
            serde_json::from_str::<serde_json::Value>(&text)
                .map_err(|_| ReplayError::ListBroken(path.clone()))?;
        } else if path.ends_with(".toml") {
            text.parse::<toml::Table>()
                .map_err(|_| ReplayError::ListBroken(path.clone()))?;
        }
    }
    Ok(())
}

/// Replay one reviewed chain (`<base>..<tip>` of `cand`) onto the current HEAD of the work
/// checkout `git` runs in, commit by commit, proving that each replayed commit carries the
/// lines the reviewed one did, and refusing — abort and reset to the pre-replay HEAD —
/// anything else. A commit of which nothing is left is dropped. `now_label` is the caller's
/// preformatted UTC label for the verdict lines.
pub fn replay_one(
    git: &Git,
    cand: &Candidate,
    cfg: &Config,
    rcfg: &ReplayConfig,
    now_label: &str,
) -> Result<Replayed, ReplayError> {
    let (code, top) = git.capture(&["rev-parse", "--show-toplevel"]);
    if code != 0 {
        return Err(ReplayError::FetchFailed);
    }
    let work_dir = PathBuf::from(top.trim());
    let before = head(git)?;
    replay(git, &work_dir, &before, cand, cfg, rcfg, now_label).inspect_err(|_| {
        abort_and_reset(git, &before);
    })
}

fn replay(
    git: &Git,
    work_dir: &Path,
    before: &str,
    cand: &Candidate,
    cfg: &Config,
    rcfg: &ReplayConfig,
    now_label: &str,
) -> Result<Replayed, ReplayError> {
    let source = cand.source_dir.to_string_lossy().into_owned();
    if git.run_quiet(&["fetch", "-q", &source, &cand.tip]) != 0 {
        return Err(ReplayError::FetchFailed);
    }
    let range = format!("{}..{}", cand.base, cand.tip);
    let (code, listed) = git.capture(&["rev-list", "--reverse", "--topo-order", &range]);
    if code != 0 {
        return Err(ReplayError::FetchFailed);
    }
    let main = git
        .succeeds_quietly("refs/remotes/origin/main")
        .then_some("refs/remotes/origin/main");

    let (mut picked, mut only_in_entry) = (0usize, false);
    for commit in listed.lines() {
        match pick(git, work_dir, commit, main, cfg)? {
            Picked::Commit => {
                picked += 1;
                let reviewed = commit_lines(git, commit);
                if reviewed.is_none() || commit_lines(git, "HEAD") != reviewed {
                    return Err(ReplayError::LinesChanged);
                }
            }
            Picked::Dropped { in_main } => only_in_entry |= !in_main,
        }
    }
    if only_in_entry {
        return Err(ReplayError::EmptyInEntry);
    }
    if picked == 0 {
        return Err(ReplayError::AlreadyInMain);
    }

    check_hot_files(git, work_dir, &cfg.hot_suffixes)?;

    let span = format!("{before}..HEAD");
    let mut trailers: Vec<&str> = Vec::new();
    // Replayed onto another commit than the reviewed base, the queue must regenerate.
    let (code, base) = git.capture(&["rev-parse", &format!("{}^{{commit}}", cand.base)]);
    if code != 0 {
        return Err(ReplayError::FetchFailed);
    }
    if base.trim() != before {
        trailers.push(crate::batch::REPLAYED_TRAILER);
    }
    if let Some(trailer) = &rcfg.trailer {
        let (code, diff) = git.capture(&["diff", &span]);
        if code != 0 {
            return Err(ReplayError::FetchFailed);
        }
        if diff.contains(&trailer.when) {
            trailers.push(&trailer.line);
        }
    }
    if !trailers.is_empty() {
        let mut amend: Vec<&str> = vec!["commit", "-q", "--amend"];
        if cfg.sign {
            amend.push("-S");
        }
        amend.push("--no-edit");
        for line in trailers {
            amend.extend(["--trailer", line]);
        }
        if git.run(&amend) != 0 {
            return Err(ReplayError::AmendFailed);
        }
    }

    if cfg.sign {
        let (code, sigs) = git.capture(&["log", "--format=%G?", &span]);
        if code != 0 {
            return Err(ReplayError::FetchFailed);
        }
        let marks: Vec<&str> = sigs.lines().filter(|l| !l.is_empty()).collect();
        if marks.is_empty() || !marks.iter().all(|m| *m == "G") {
            return Err(ReplayError::Unsigned);
        }
    }

    let (code, shas) = git.capture(&["rev-list", "--reverse", &span]);
    if code != 0 {
        return Err(ReplayError::FetchFailed);
    }
    let commits: Vec<String> = shas
        .lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect();
    let tip8: String = cand.tip.chars().take(8).collect();
    let verdicts: Vec<String> = commits
        .iter()
        .map(|sha| {
            format!(
                "LAND {} {} {}-samelines-{} {}",
                rcfg.repo, sha, cand.reviewer, tip8, now_label
            )
        })
        .collect();
    Ok(Replayed { commits, verdicts })
}

/// The entries of one round, each a tag and the chain names it carries, and the chains left
/// for a later round with the files they share with an entry.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Plan {
    pub entries: Vec<(String, Vec<String>)>,
    pub deferred: Vec<(String, Vec<String>)>,
}

struct Bin<'a> {
    tag: String,
    kind: Kind,
    alone: bool,
    /// Members that change more than list files: the group limit counts these.
    counted: usize,
    files: HashSet<&'a str>,
    names: Vec<String>,
}

/// Group the candidates of one round into entries that can each land without the others: no
/// file is in two entries. `h<round>` holds the chains that only change list files,
/// `m<round>x<k>` those that change list files and others, `g<round>x<k>` the rest, `group`
/// at most of the latter two kinds per entry. A chain named in `alone` gets an entry to
/// itself. A chain that shares a file with an entry joins it only when all it shares are list
/// files and the entry has room; otherwise it waits.
pub fn group_entries(
    cands: &[Candidate],
    round: &str,
    group: usize,
    hot: &[String],
    alone: &HashSet<String>,
) -> Plan {
    let group = group.max(1);
    let is_list = |file: &str| hot.iter().any(|s| file.ends_with(s.as_str()));
    let rank = |k: Kind| match k {
        Kind::H => 0,
        Kind::M => 1,
        Kind::G => 2,
    };
    // Those that must go alone first: they are the ones waiting for a verdict of their own.
    let mut ordered: Vec<&Candidate> = cands.iter().collect();
    ordered.sort_by_key(|c| (!alone.contains(&c.name), rank(c.kind)));

    let mut bins: Vec<Bin> = Vec::new();
    let mut plan = Plan::default();
    for c in ordered {
        let solo = alone.contains(&c.name);
        let room = |b: &Bin| !b.alone && (c.kind == Kind::H || b.counted < group);
        let sharing: Vec<usize> = (0..bins.len())
            .filter(|&i| c.files.iter().any(|f| bins[i].files.contains(f.as_str())))
            .collect();
        let target = match sharing[..] {
            [] => (!solo)
                .then(|| bins.iter().position(|b| b.kind == c.kind && room(b)))
                .flatten(),
            [i] if !solo
                && room(&bins[i])
                && c.files
                    .iter()
                    .filter(|f| bins[i].files.contains(f.as_str()))
                    .all(|f| is_list(f)) =>
            {
                Some(i)
            }
            _ => {
                let shared = c
                    .files
                    .iter()
                    .filter(|f| sharing.iter().any(|&i| bins[i].files.contains(f.as_str())))
                    .cloned()
                    .collect();
                plan.deferred.push((c.name.clone(), shared));
                continue;
            }
        };
        let i = target.unwrap_or_else(|| {
            let tag = if c.kind == Kind::H && !solo {
                format!("h{round}")
            } else {
                let k = 1 + bins
                    .iter()
                    .filter(|b| b.tag.starts_with(&format!("{}{round}x", c.kind.tag())))
                    .count();
                format!("{}{round}x{k}", c.kind.tag())
            };
            bins.push(Bin {
                tag,
                kind: c.kind,
                alone: solo,
                counted: 0,
                files: HashSet::new(),
                names: Vec::new(),
            });
            bins.len() - 1
        });
        let bin = &mut bins[i];
        bin.counted += usize::from(c.kind != Kind::H);
        bin.files.extend(c.files.iter().map(String::as_str));
        bin.names.push(c.name.clone());
    }
    plan.entries = bins.into_iter().map(|b| (b.tag, b.names)).collect();
    plan
}

/// One queue entry the driver built: its tag, its tip commit and the chain names it carries.
/// The tag is what the push command, the refs file and the sent file all name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub tag: String,
    pub tip: String,
    pub names: Vec<String>,
}

/// The UTC label (`YYYY-MM-DDTHH:MM:SSZ`) for the epoch second `ts`, by days-from-civil —
/// the caller's preformatted label [`replay_one`] and [`run`] stamp into verdict lines, so
/// this module needs no date library.
pub fn utc_label(ts: i64) -> String {
    let days = ts.div_euclid(86400);
    let secs = ts.rem_euclid(86400);
    let (h, mi, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// [`utc_label`] of the current time: the label `cidq qbatch` stamps into its verdicts.
pub fn utc_now_label() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    utc_label(secs)
}

/// The names recorded in a state file (`sent`/`skip`): the first whitespace-separated word
/// of every line, so a space-separated skip line names every chain it lists, not only its
/// first (a tab-separated `sent` line still yields its first field).
fn read_names(path: &Path) -> HashSet<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .flat_map(|l| l.split_whitespace())
            .map(str::to_owned)
            .collect(),
        Err(_) => HashSet::new(),
    }
}

fn append_text(path: &Path, text: &str) -> bool {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && std::fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    let mut file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        Ok(f) => f,
        Err(_) => return false,
    };
    file.write_all(text.as_bytes()).is_ok()
}

/// The `out` reason of a [`ReplayError`].
fn replay_reason(err: &ReplayError) -> String {
    match err {
        ReplayError::Conflict(files) if files.is_empty() => "conflict".to_owned(),
        ReplayError::Conflict(files) => format!("conflict [{}]", files.join(" ")),
        ReplayError::LinesChanged => "lines changed".to_owned(),
        ReplayError::AlreadyInMain => "already in main".to_owned(),
        ReplayError::EmptyInEntry => {
            "deferred: made by an earlier chain that has not landed".to_owned()
        }
        ReplayError::ListBroken(path) => format!("broken list file {path}"),
        ReplayError::Unsigned => "unsigned".to_owned(),
        ReplayError::AmendFailed => "amend failed".to_owned(),
        ReplayError::FetchFailed => "fetch failed".to_owned(),
    }
}

/// `sh -c '<cmd> "$1" "$2"' -- <a> <b>` in `dir`. The child's environment carries the `PATH`
/// the caller's `get` reports, when it reports one.
fn sh_two(
    cmd: &str,
    a: &str,
    b: &str,
    dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", &format!("{cmd} \"$1\" \"$2\""), "--", a, b])
        .current_dir(dir);
    if let Some(path) = env("PATH") {
        command.env("PATH", path);
    }
    command
}

/// Keep `merge=union` away from the list files: it lines two appended blocks up and loses
/// lines. The work checkout's own attributes lose what an earlier version of this program
/// wrote there, and take back the merge of each list file from the repository's attributes,
/// which they overrule.
fn drop_union(git: &Git, hot: &[String]) {
    let (code, dir) = git.capture(&["rev-parse", "--absolute-git-dir"]);
    if code != 0 {
        return;
    }
    let path = Path::new(dir.trim()).join("info/attributes");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let ours: Vec<String> = hot
        .iter()
        .map(|suffix| {
            let any = if suffix.contains('/') { "**/" } else { "*" };
            format!("{any}{suffix} !merge")
        })
        .collect();
    let mut kept: String = text
        .lines()
        .filter(|l| !l.split_whitespace().any(|a| a == "merge=union"))
        .filter(|l| !ours.iter().any(|o| o == l))
        .map(|l| format!("{l}\n"))
        .collect();
    for line in &ours {
        kept.push_str(line);
        kept.push('\n');
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, kept);
}

/// Clone the work checkout when its `.git` is missing, then fetch; the main branch's tip.
fn prepare_work(
    cfg: &Config,
    get: &dyn Fn(&str) -> Option<String>,
    retries: &Retry,
) -> Result<String, String> {
    let work = &cfg.work_dir;
    if !work.join(".git").exists() {
        let url = if !cfg.clone_url.is_empty() {
            cfg.clone_url.clone()
        } else if !cfg.forge.is_empty() {
            // `QUEUE_FORGE` names the forge's web address and may carry its scheme, as
            // `land`/`run`/`waiting` use it; only a scheme-less forge gains `https://`.
            let forge = cfg.forge.trim_end_matches('/');
            let base = if forge.contains("://") {
                forge.to_owned()
            } else {
                format!("https://{forge}")
            };
            format!("{base}/{}.git", cfg.repo)
        } else {
            return Err("QUEUE_QBATCH_CLONE_URL: parameter null or not set".to_owned());
        };
        if let Some(parent) = work.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let target = work.to_string_lossy().into_owned();
        if retry_step(retries, || Git::here().run(&["clone", "-q", &url, &target])) != 0 {
            return Err(format!("cannot clone {url} into {}", work.display()));
        }
    }
    let git = Git::in_dir(work);
    if let Some(name) = get("QUEUE_GIT_NAME").filter(|v| !v.trim().is_empty()) {
        let _ = git.run_quiet(&["config", "user.name", &name]);
    }
    if let Some(email) = get("QUEUE_GIT_EMAIL").filter(|v| !v.trim().is_empty()) {
        let _ = git.run_quiet(&["config", "user.email", &email]);
    }
    if retry_step(retries, || git.run_quiet(&["fetch", "-q", "origin"])) != 0 {
        return Err(format!("cannot fetch in {}", work.display()));
    }
    drop_union(&git, &cfg.hot_suffixes);
    let (code, main) = git.capture(&["rev-parse", "origin/main"]);
    let main = main.trim().to_owned();
    if code != 0 || main.is_empty() {
        return Err(format!(
            "origin/main does not resolve in {}",
            work.display()
        ));
    }
    Ok(main)
}

/// What one run of the repository's check says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Check {
    Pass,
    Red,
    /// The check did not judge: it could not be started, was ended by a signal, or exited
    /// above 125 (126 not executable, 127 not found, 128 and more a signal or an abort).
    CouldNotRun,
}

/// Why the batch queue may not use `lane`: it is the generator lane of the landing queue, or lies in it.
fn lane_clash(lane: &str, get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let generator = get("QUEUE_GENERATOR_LANE")?;
    crate::batch::in_lane(&format!("{lane}/"), &generator).then(|| {
        format!(
            "QUEUE_QBATCH_LANE ({lane}) is the generator lane (QUEUE_GENERATOR_LANE={generator}): a rejection over a failed generator counts against nobody, so an entry would go round without end; give the batch queue a lane of its own"
        )
    })
}

/// The repository's check of `tip`, checked out in the work checkout; its output goes to `log`.
fn run_check(cfg: &Config, tip: &str, log: &Path, get: &dyn Fn(&str) -> Option<String>) -> Check {
    let work = cfg.work_dir.to_string_lossy();
    let output = sh_two(&cfg.check_cmd, &work, tip, &cfg.work_dir, get).output();
    let (check, mut text) = match output {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            let check = match out.status.code() {
                Some(0) => Check::Pass,
                Some(1..=125) => Check::Red,
                _ => Check::CouldNotRun,
            };
            (check, text)
        }
        Err(err) => (Check::CouldNotRun, format!("cannot run the check: {err}\n")),
    };
    text.push_str(match check {
        Check::Pass => "check: pass\n",
        Check::Red => "check: fail\n",
        Check::CouldNotRun => "check: could not run\n",
    });
    append_text(log, &text);
    check
}

/// Check out `tip` as the branch `work`, clean.
fn start_on(git: &Git, tip: &str) -> bool {
    git.run_quiet(&["checkout", "-q", "-f", "-B", "work", tip]) == 0
        && git.run_quiet(&["clean", "-q", "-f", "-d"]) == 0
}

/// One whole `cidq qbatch <round>`: load the candidates, print and log the counts, group them
/// into entries ([`group_entries`]), replay each entry onto the main branch in the work
/// checkout it owns, run the repository's check on each entry tip, and hand the green entries
/// to the landing queue through the push command, recording verdicts, refs and sent lines.
/// Every candidate is handed over, set aside, or logged in `out` with its reason.
///
/// Configuration is read through `get`; the first missing required variable is named on
/// standard error and is exit `2`, as is a round name that was used before (its tags would
/// be pushed a second time). A fatal setup error (state directory, clone, fetch, main
/// branch, a record that cannot be written) is exit `1`, and so is a round in which the
/// check could not run on an entry. Otherwise the round completed and
/// the exit is `0`, even when individual entries failed. A red entry counts against its
/// chains only when the check passes on the main branch's own tip. With `dry` (`--dry-classify`) only
/// the candidates load and the counts line prints and logs.
pub fn run(get: &dyn Fn(&str) -> Option<String>, round: &str, dry: bool, now_label: &str) -> i32 {
    let non_empty = |name: &str| get(name).filter(|v| !v.trim().is_empty());
    let missing = |name: &str| -> i32 {
        eprintln!("{}", crate::notice::missing_variable("queue-qbatch", name));
        2
    };
    if let Some(line) = crate::notice::generator_without_lane("queue-qbatch", get) {
        eprintln!("{line}");
    }
    if non_empty("QUEUE_QBATCH_STATE").is_none() {
        return missing("QUEUE_QBATCH_STATE");
    }
    if non_empty("QUEUE_QBATCH_VERDICTS_FILE").is_none() {
        return missing("QUEUE_QBATCH_VERDICTS_FILE");
    }
    if let Some(why) = non_empty("QUEUE_QBATCH_LANE").and_then(|lane| lane_clash(&lane, get)) {
        eprintln!("queue-qbatch: {why}");
        return 2;
    }
    let cfg = match Config::from_env(get) {
        Ok(c) => c,
        Err(name) => return missing(name),
    };
    let rcfg = match ReplayConfig::from_env(get) {
        Ok(c) => c,
        Err(name) => return missing(name),
    };
    if !dry {
        if cfg.push_cmd.is_empty() {
            return missing("QUEUE_QBATCH_PUSH_CMD");
        }
        if cfg.check_cmd.is_empty() {
            return missing("QUEUE_QBATCH_CHECK_CMD");
        }
        // The replay commits, under an identity which has no default.
        if non_empty("QUEUE_GIT_NAME").is_none() || non_empty("QUEUE_GIT_EMAIL").is_none() {
            return missing(crate::run::IDENTITY);
        }
    }
    if std::fs::create_dir_all(&cfg.state_dir).is_err() {
        eprintln!(
            "queue-qbatch: cannot create the state directory {}",
            cfg.state_dir.display()
        );
        return 1;
    }
    let log_path = cfg.state_dir.join("log");
    let out_path = cfg.state_dir.join("out");
    let refs_path = cfg.state_dir.join("refs");
    let sent_path = cfg.state_dir.join("sent");
    let say = |line: &str| {
        println!("{line}");
        append_text(&log_path, &format!("{line}\n"));
    };
    let left = |name: &str, reason: &str| {
        append_text(&out_path, &format!("{name}\t{reason}\n"));
    };

    let sent = read_names(&sent_path);
    let skip = read_names(&cfg.state_dir.join("skip"));
    let failures = ledger::failures(&cfg.state_dir);
    let weight = |c: &Candidate| {
        failures
            .get(&(c.name.clone(), c.tip.clone()))
            .copied()
            .unwrap_or(0)
    };
    let (aside, candidates): (Vec<Candidate>, Vec<Candidate>) = load_candidates(&cfg, &sent, &skip)
        .into_iter()
        .partition(|c| ledger::set_aside(weight(c)));
    let count = |kind: Kind| candidates.iter().filter(|c| c.kind == kind).count();
    say(&format!(
        "round {round}: h={} m={} g={} candidates={}",
        count(Kind::H),
        count(Kind::M),
        count(Kind::G),
        candidates.len()
    ));
    if dry {
        return 0;
    }
    let used = std::fs::read_to_string(&refs_path)
        .unwrap_or_default()
        .lines()
        .any(|l| ledger::tag_of_round(l.split('\t').next().unwrap_or(""), round));
    if used {
        eprintln!("queue-qbatch: round {round} was used before: name a new one");
        return 2;
    }
    for c in &aside {
        let word = ledger::failure_word(&cfg.state_dir, &c.name, &c.tip);
        if word == crate::batch::REASON_NO_VERDICT {
            // The real reason, kept from the settle: no verdict. Pushing the same
            // tip to the queue never lifts this hold; the retry is the command's
            // own `--retry` form, which clears the recorded weight.
            left(
                &c.name,
                &format!(
                    "set aside: no verdict at this tip (retry it with cidq qbatch --retry {})",
                    c.name
                ),
            );
        } else if word.is_empty() {
            left(&c.name, "set aside: red twice at this tip");
        } else {
            left(
                &c.name,
                &format!(
                    "set aside: {word} at this tip (retry it with cidq qbatch --retry {})",
                    c.name
                ),
            );
        }
    }

    let retries = Retry::from_env(get);
    let main_tip = match prepare_work(&cfg, get, &retries) {
        Ok(tip) => tip,
        Err(why) => {
            eprintln!("queue-qbatch: {why}");
            return 1;
        }
    };
    let git = Git::in_dir(&cfg.work_dir);

    // A chain which conflicts with an entry still queued would only be refused again.
    let held = match ledger::still_held(&git, &cfg.state_dir, &retries) {
        Ok(held) => held,
        Err(why) => {
            eprintln!("queue-qbatch: {why}");
            return 1;
        }
    };
    let mut candidates = candidates;
    candidates.retain(|c| {
        let blocker = held.iter().find(|h| {
            h.name == c.name && h.tip == c.tip && h.files.iter().any(|f| c.files.contains(f))
        });
        if let Some(h) = blocker {
            left(
                &c.name,
                &format!("held: waits until {} landed or left", h.entry),
            );
            say(&format!("held {}: conflicts with {}", c.name, h.entry));
        }
        blocker.is_none()
    });

    let by_name: HashMap<&str, &Candidate> =
        candidates.iter().map(|c| (c.name.as_str(), c)).collect();
    let alone: HashSet<String> = candidates
        .iter()
        .filter(|c| weight(c) > 0)
        .map(|c| c.name.clone())
        .collect();
    let plan = group_entries(&candidates, round, cfg.group, &cfg.hot_suffixes, &alone);
    for (name, files) in &plan.deferred {
        left(
            name,
            &format!("deferred: shares [{}] with another entry", files.join(" ")),
        );
    }

    let red_here = ledger::red_on(&cfg.state_dir, &main_tip);
    // The check's verdict on main's own tip, asked once, when the first entry is red.
    let mut main_check: Option<Check> = None;
    let mut unjudged = false;
    for (tag, names) in plan.entries {
        // A check may have left the tree changed: every entry starts clean on main.
        if !start_on(&git, &main_tip) {
            for name in &names {
                left(name, "checkout failed");
            }
            say(&format!("{tag}: checkout failed"));
            continue;
        }
        let mut taken: Vec<&Candidate> = Vec::new();
        let mut verdicts = String::new();
        for name in &names {
            let Some(cand) = by_name.get(name.as_str()) else {
                continue;
            };
            match replay_one(&git, cand, &cfg, &rcfg, now_label) {
                Ok(played) => {
                    for v in played.verdicts {
                        verdicts.push_str(&v);
                        verdicts.push('\n');
                    }
                    taken.push(cand);
                }
                Err(err) => {
                    let reason = replay_reason(&err);
                    left(name, &reason);
                    say(&format!("{tag}: left out {name}: {reason}"));
                    if err == ReplayError::AlreadyInMain
                        && !append_text(&sent_path, &format!("{name}\talready-in-main\n"))
                    {
                        eprintln!(
                            "queue-qbatch: cannot record {name} in {}",
                            sent_path.display()
                        );
                        return 1;
                    }
                }
            }
        }
        if taken.is_empty() {
            continue;
        }
        let chains: Vec<(String, String)> = taken
            .iter()
            .map(|c| (c.name.clone(), c.tip.clone()))
            .collect();
        // A red on unchanged sources is not asked for again: a new main or a new tip is.
        if let [only] = chains.as_slice() {
            if red_here.contains(only) {
                left(
                    &only.0,
                    "red on this main: not checked again until main or the chain moves",
                );
                say(&format!(
                    "{tag}: red on this main already: not checked again"
                ));
                continue;
            }
        }
        let tip = match head(&git) {
            Ok(tip) => tip,
            Err(_) => {
                eprintln!("queue-qbatch: HEAD of {tag} does not resolve");
                return 1;
            }
        };
        let entry = Entry {
            tag,
            tip,
            names: taken.iter().map(|c| c.name.clone()).collect(),
        };
        let check_log = cfg.state_dir.join(format!("check.{}.log", entry.tag));
        let verdict = run_check(&cfg, &entry.tip, &check_log, get);
        if verdict != Check::Pass {
            unjudged |= verdict == Check::CouldNotRun;
            let failed = if verdict == Check::Red {
                "local check failed"
            } else {
                "the check could not run"
            };
            let on_main = *main_check.get_or_insert_with(|| {
                let log = cfg.state_dir.join(format!("check.main.{round}.log"));
                if start_on(&git, &main_tip) {
                    run_check(&cfg, &main_tip, &log, get)
                } else {
                    Check::CouldNotRun
                }
            });
            // The check judged the entry red and passes on main: only then is the chain at fault. With main red
            // too, or a machine on which everything is red, it is checked again once things are healthy, also on
            // the same main.
            if let [only] = chains.as_slice() {
                if verdict == Check::Red
                    && on_main == Check::Pass
                    && !ledger::record_red(&cfg.state_dir, only, &main_tip)
                {
                    eprintln!("queue-qbatch: cannot record the red of {}", entry.tag);
                    return 1;
                }
            }
            // Only a check which passes on main says that the entry is at fault.
            if on_main != Check::Pass {
                unjudged |= on_main == Check::CouldNotRun;
                let why = if on_main == Check::Red {
                    "main is red too"
                } else {
                    "the check could not run on main"
                };
                for name in &entry.names {
                    left(name, &format!("{failed} in {}, but {why}", entry.tag));
                }
                say(&format!(
                    "{}: {failed}, but {why}: counted against nobody",
                    entry.tag
                ));
                continue;
            }
            for name in &entry.names {
                left(name, &format!("{failed} in {}", entry.tag));
            }
            if !ledger::record_failure(&cfg.state_dir, &chains, false, &format!("local:{round}")) {
                eprintln!("queue-qbatch: cannot record the failure of {}", entry.tag);
                return 1;
            }
            say(&format!("{}: local check failed", entry.tag));
            continue;
        }

        // Hand-over and recording: verdicts first (the caller commits that file), then which
        // tips the entry carries, then the opaque push, then the refs row; only a green push
        // marks the names sent. An entry is never pushed unrecorded, and a record that cannot
        // be written after a push is fatal: the names must not be silently taken again.
        if !append_text(&cfg.verdicts_file, &verdicts) {
            eprintln!(
                "queue-qbatch: cannot append the verdicts of {} to {}",
                entry.tag,
                cfg.verdicts_file.display()
            );
            return 1;
        }
        let members: String = chains
            .iter()
            .map(|(name, tip)| format!("{}\t{name}\t{tip}\n", entry.tag))
            .collect();
        if !append_text(&cfg.state_dir.join("members"), &members) {
            eprintln!("queue-qbatch: cannot record the chains of {}", entry.tag);
            return 1;
        }
        let rc = retry_step(&retries, || {
            sh_two(&cfg.push_cmd, &entry.tag, &entry.tip, &cfg.work_dir, get)
                .status()
                .map(crate::gitproc::code_of)
                .unwrap_or(127)
        });
        let mut refs_line = format!("{}\t{}\t{rc}", entry.tag, entry.tip);
        for name in &entry.names {
            refs_line.push('\t');
            refs_line.push_str(name);
        }
        refs_line.push('\n');
        if !append_text(&refs_path, &refs_line) {
            eprintln!(
                "queue-qbatch: cannot record the refs row of {} in {}",
                entry.tag,
                refs_path.display()
            );
            return 1;
        }
        if rc == 0 {
            let sent_text: String = entry
                .names
                .iter()
                .map(|name| format!("{name}\t{}\n", entry.tag))
                .collect();
            if !append_text(&sent_path, &sent_text) {
                eprintln!(
                    "queue-qbatch: cannot record the sent names of {} in {}",
                    entry.tag,
                    sent_path.display()
                );
                return 1;
            }
        }
        say(&format!("{}: pushed {} rc={rc}", entry.tag, entry.tip));
    }
    if unjudged {
        eprintln!(
            "queue-qbatch: the check could not run; see the check logs in the state directory"
        );
        return 1;
    }
    0
}
