//! Planning of reviewed chains into queue entries: candidate loading and h/m/g classification,
//! the pure half of the queue batching of reviewed changes (the stopgap's classification side).
//! Slice 02 replays the plan onto the queue and proves the same lines; slice 03 groups and writes.
//! This module only reads until it replays: replay never advances HEAD on failure.
//!
//! Thresholds are data, never literals in logic:
//!
//! * [`Config::chains_dir`] (`QUEUE_QBATCH_CHAINS`, required in slice 03): where the chains and
//!   their `SUMMARY.tsv` live.
//! * [`Config::source_dir_name`] (`QUEUE_QBATCH_SOURCE_DIR`, default `infra-corbet-ch`): the name
//!   of a chain's source checkout inside its directory.
//! * [`Config::group`] (`QUEUE_QBATCH_GROUP`, default 6): how many entries one batch takes.
//! * [`Config::hot_suffixes`] (`QUEUE_QBATCH_HOT`, space-separated, default `release-permit.toml`
//!   and `forge-state.json`): the shared list files whose presence classifies a chain.
//! * [`Config::sign`] (`QUEUE_QBATCH_SIGN`, default true unless `0`): whether slice 02 signs the
//!   entries it builds.
//! * [`ReplayConfig::repo`] (`QUEUE_QBATCH_REPO`, default `corbet-infra/infra-corbet-ch`): the
//!   repository named in every verdict line of slice 02.
//! * [`ReplayConfig::ipmi_trailer`] (`QUEUE_QBATCH_IPMI_TRAILER`, default
//!   `Srv-Allow-Units: ^ipmi\-metrics\.service$`): the trailer an `ipmi` candidate's tip gains.
//!
//! A chain is [`Kind::H`] when every changed file is a shared list file, [`Kind::M`] when some
//! are, [`Kind::G`] when none are. [`Candidate::lines`] is the same-lines fingerprint of the
//! chain's diff: every `+`/`-` line but the `+++`/`---` headers, sorted; slice 02 proves the
//! replay still carries exactly these lines. Names already sent or skipped are excluded, so
//! anything not pushed is reconsidered next round: nothing waits unowned.
//!
//! Slice 02 divergences from the stopgap replay, deliberately: none beyond the injected clock
//! (`now_label` is the caller's preformatted UTC label, so this module needs no date library).
//! The stopgap cherry-picks `<base>..<tip>` signed (`-S`) when signing is on, proves the same
//! added/removed lines before any trailer amendment, parses every hot list file, amends the
//! gate trailer onto an `ipmi` tip, then checks every replayed commit is good-signed; on any
//! failure it aborts the cherry-pick and resets hard to the pre-replay HEAD, so a bad chain sheds
//! one entry at a time and HEAD never advances on failure. [`prepare_union`] follows the stopgap:
//! `.git/info/attributes` gains `merge=union` for every hot file present in the work checkout, so
//! shared list files cannot conflict.

use crate::gitproc::Git;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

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
    /// `QUEUE_QBATCH_SOURCE_DIR`: the name of a chain's source checkout inside its directory
    /// (default `infra-corbet-ch`).
    pub source_dir_name: String,
    /// `QUEUE_QBATCH_GROUP`: how many entries one batch takes (default 6; used by slice 03).
    pub group: usize,
    /// `QUEUE_QBATCH_HOT`: the shared list files, space-separated, matched as path suffixes
    /// (default `release-permit.toml` and `forge-state.json`).
    pub hot_suffixes: Vec<String>,
    /// `QUEUE_QBATCH_SIGN` != `0` (default true; used by slice 02).
    pub sign: bool,
}

impl Config {
    /// Read the environment through `get`. `QUEUE_QBATCH_CHAINS` is required; an unparseable
    /// `QUEUE_QBATCH_GROUP` falls back to the default, as [`crate::run::Config::from_env`]
    /// does for its numbers.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, &'static str> {
        let chains = get("QUEUE_QBATCH_CHAINS").filter(|v| !v.is_empty());
        let chains_dir = PathBuf::from(chains.ok_or("QUEUE_QBATCH_CHAINS")?);
        let source_dir_name = get("QUEUE_QBATCH_SOURCE_DIR")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "infra-corbet-ch".to_owned());
        let group = get("QUEUE_QBATCH_GROUP")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(6);
        let hot_suffixes = match get("QUEUE_QBATCH_HOT")
            .map(|v| v.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
            .filter(|v: &Vec<String>| !v.is_empty())
        {
            Some(v) => v,
            None => vec![
                "release-permit.toml".to_owned(),
                "forge-state.json".to_owned(),
            ],
        };
        let sign = get("QUEUE_QBATCH_SIGN").is_none_or(|v| v.trim() != "0");
        Ok(Self {
            chains_dir,
            source_dir_name,
            group,
            hot_suffixes,
            sign,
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
    /// Whether the diff text contains `ipmi` (slice 02 then adds the gate trailer).
    pub ipmi: bool,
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

/// The same-lines fingerprint of a diff: every line starting with `+` or `-`, excluding the
/// `+++`/`---` headers, sorted. Byte order is part of the proof slice 02 makes against it.
pub fn same_lines(diff: &str) -> Vec<String> {
    let mut lines: Vec<String> = diff
        .lines()
        .filter(|l| {
            (l.starts_with('+') || l.starts_with('-'))
                && !l.starts_with("+++")
                && !l.starts_with("---")
        })
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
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
/// empty diff. Git runs in each chain's source checkout through [`Git`].
pub fn load_candidates(
    cfg: &Config,
    sent: &HashSet<String>,
    skip: &HashSet<String>,
) -> Vec<Candidate> {
    let summary = match std::fs::read_to_string(cfg.chains_dir.join("SUMMARY.tsv")) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for line in summary.lines() {
        let Some((name, tip, reviewer)) = parse_summary_line(line) else {
            continue;
        };
        if sent.contains(&name) || skip.contains(&name) {
            continue;
        }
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
            ipmi: diff.contains("ipmi"),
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

/// The names of slice 02's replay: the repository a verdict names and the trailer an `ipmi`
/// tip gains. Both are data (`QUEUE_QBATCH_REPO`, `QUEUE_QBATCH_IPMI_TRAILER`), never literals
/// in the replay logic.
#[derive(Debug, Clone)]
pub struct ReplayConfig {
    /// `QUEUE_QBATCH_REPO` (default `corbet-infra/infra-corbet-ch`): the repository named in
    /// every verdict line.
    pub repo: String,
    /// `QUEUE_QBATCH_IPMI_TRAILER` (default `Srv-Allow-Units: ^ipmi\-metrics\.service$`):
    /// the trailer amended onto an [`Candidate::ipmi`] candidate's tip.
    pub ipmi_trailer: String,
}

impl ReplayConfig {
    /// Read the environment through `get`, with the defaults above. An empty or unset value
    /// falls back to the default, as [`Config::from_env`] does for its strings.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Self {
        let non_empty = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        Self {
            repo: non_empty("QUEUE_QBATCH_REPO")
                .unwrap_or_else(|| "corbet-infra/infra-corbet-ch".to_owned()),
            ipmi_trailer: non_empty("QUEUE_QBATCH_IPMI_TRAILER")
                .unwrap_or_else(|| "Srv-Allow-Units: ^ipmi\\-metrics\\.service$".to_owned()),
        }
    }

    /// The defaults, without reading any environment.
    pub fn defaults() -> Self {
        Self {
            repo: "corbet-infra/infra-corbet-ch".to_owned(),
            ipmi_trailer: "Srv-Allow-Units: ^ipmi\\-metrics\\.service$".to_owned(),
        }
    }
}

/// What a successful replay left behind: the replayed commit SHAs, oldest first, and one
/// verdict line per commit. Slice 03 writes the verdict lines; slice 02 only collects them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replayed {
    pub commits: Vec<String>,
    pub verdicts: Vec<String>,
}

/// Why a replay was refused. In every case the work checkout is back at its pre-replay HEAD
/// with a clean tree and no cherry-pick left in progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    /// The cherry-pick conflicted with the start ref (or an earlier replay).
    Conflict,
    /// The replay succeeded as commits but carries different added/removed lines than the
    /// reviewed chain — an already-applied hunk reduces the replay to nothing, which lands
    /// here too: the empty diff is a different fingerprint.
    LinesChanged,
    /// A hot list file does not parse after the replay (the named path).
    ListBroken(String),
    /// Signing was on but a replayed commit is not good-signed (in a checkout where signing
    /// cannot run, the cherry-pick itself fails to sign and lands here: no signer, no replay).
    Unsigned,
    /// The `ipmi` trailer amendment failed (the tip SHA is only ever amended once, signed).
    AmendFailed,
    /// The candidate tip could not be fetched from its source checkout.
    FetchFailed,
}

/// Ensure `.git/info/attributes` in the checkout `git` runs in gains `<hot path> merge=union`
/// for every hot path present in `git ls-files`, written once per replay root. Returns the
/// exit code of the `ls-files` call (0 when the union file was written, or when there was
/// nothing to write). A hot path already listed there is not listed twice.
pub fn prepare_union(git: &Git, hot: &[String]) -> i32 {
    let (code, listed) = git.capture(&["ls-files"]);
    if code != 0 {
        return code;
    }
    let present: Vec<&String> = hot
        .iter()
        .filter(|h| listed.lines().any(|l| l.trim() == h.as_str()))
        .collect();
    if present.is_empty() {
        return 0;
    }
    // `.git/info/attributes` is a file of the work checkout, never of the tree; find the git
    // dir through git itself so a linked worktree lands in the same place.
    let (code, git_dir) = git.capture(&["rev-parse", "--absolute-git-dir"]);
    if code != 0 {
        return code;
    }
    let git_dir = PathBuf::from(git_dir.trim());
    let info = git_dir.join("info");
    if std::fs::create_dir_all(&info).is_err() {
        return 1;
    }
    let attributes = info.join("attributes");
    let existing = std::fs::read_to_string(&attributes).unwrap_or_default();
    let have: HashSet<String> = existing.lines().map(|l| l.trim().to_owned()).collect();
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    for h in &present {
        let line = format!("{h} merge=union");
        if !have.contains(line.as_str()) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    match std::fs::write(&attributes, out) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// Abort any cherry-pick in progress and reset hard to `before`, so a failed replay leaves
/// HEAD, the index and the tree exactly as they were. Best effort throughout: the caller
/// already holds the refusal.
fn abort_and_reset(git: &Git, before: &str) {
    let _ = git.run_quiet(&["cherry-pick", "--abort"]);
    let _ = git.run_quiet(&["reset", "-q", "--hard", before]);
}

/// Parse every hot file in the work checkout named by `hot`: `.json` with `serde_json`,
/// `.toml` with `toml`. A file that cannot be read or does not parse is [`ReplayError::ListBroken`]
/// with its path. Paths are read under the checkout `git` runs in; the caller passes the
/// checkout directory through `work_dir` (an empty path reads relative to the process cwd,
/// which is where `Git::here` runs).
fn check_hot_files(work_dir: &Path, hot: &[String]) -> Result<(), ReplayError> {
    for path in hot {
        let full = work_dir.join(path);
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
/// checkout `git` runs in, proving the replay carries the same lines, and refusing — abort and
/// reset to the pre-replay HEAD — anything else.
///
/// Sequence, the stopgap's order: fetch the tip, cherry-pick it (`-S` when `cfg.sign`),
/// prove [`same_lines`] of `before..HEAD` equals `cand.lines` (before any trailer amendment),
/// parse every hot list file, amend the gate trailer onto an `ipmi` tip, then require every
/// replayed commit good-signed when signing is on, and finally collect one verdict line per
/// replayed commit. `now_label` is the caller's preformatted UTC label for those verdicts,
/// so this module needs no date library. On any failure HEAD is back at the pre-replay SHA,
/// the tree is clean and no cherry-pick remains in progress; a signing failure shows as
/// [`ReplayError::Unsigned`] (no signer can mean no signed replay), an empty already-applied
/// pick as [`ReplayError::LinesChanged`], and any other pick failure as [`ReplayError::Conflict`].
pub fn replay_one(
    git: &Git,
    cand: &Candidate,
    cfg: &Config,
    rcfg: &ReplayConfig,
    now_label: &str,
) -> Result<Replayed, ReplayError> {
    // The checkout `git` runs in, for reading the hot files and `.git/info/attributes`
    // anchoring: `Git` names its directory only to the child process, so the path is recovered
    // from the checkout itself (`rev-parse --show-toplevel`).
    let (code, top) = git.capture(&["rev-parse", "--show-toplevel"]);
    if code != 0 {
        return Err(ReplayError::FetchFailed);
    }
    let work_dir = PathBuf::from(top.trim());
    let (code, before_out) = git.capture(&["rev-parse", "HEAD"]);
    if code != 0 || before_out.trim().is_empty() {
        return Err(ReplayError::FetchFailed);
    }
    let before = before_out.trim().to_owned();

    let refuse = |git: &Git, err: ReplayError| -> ReplayError {
        abort_and_reset(git, &before);
        err
    };

    let source = cand.source_dir.to_string_lossy().into_owned();
    if git.run_quiet(&["fetch", "-q", &source, &cand.tip]) != 0 {
        return Err(refuse(git, ReplayError::FetchFailed));
    }
    let range = format!("{}..{}", cand.base, cand.tip);
    let mut pick: Vec<&str> = vec!["cherry-pick"];
    if cfg.sign {
        pick.push("-S");
    }
    pick.push(&range);
    if git.run(&pick) != 0 {
        // A signing failure stages the pick (no unmerged paths, something staged); an
        // already-applied pick stages nothing (the empty diff is a different fingerprint);
        // anything else that stopped the pick is a conflict.
        let (c1, staged) = git.capture(&["diff", "--name-only", "--cached"]);
        let (c2, unmerged) = git.capture(&["diff", "--name-only", "--diff-filter=U"]);
        let staged = c1 == 0 && !staged.trim().is_empty();
        let unmerged = c2 == 0 && !unmerged.trim().is_empty();
        let err = if cfg.sign && staged && !unmerged {
            ReplayError::Unsigned
        } else if unmerged || staged {
            ReplayError::Conflict
        } else {
            ReplayError::LinesChanged
        };
        return Err(refuse(git, err));
    }

    // Same-lines proof, before any trailer amendment touches the tip.
    let span = format!("{before}..HEAD");
    let (code, diff) = git.capture(&["diff", &span]);
    if code != 0 {
        return Err(refuse(git, ReplayError::FetchFailed));
    }
    if same_lines(&diff) != cand.lines {
        return Err(refuse(git, ReplayError::LinesChanged));
    }

    if let Err(err) = check_hot_files(&work_dir, &cfg.hot_suffixes) {
        return Err(refuse(git, err));
    }

    if cand.ipmi {
        let mut amend: Vec<&str> = vec!["commit", "-q", "--amend"];
        if cfg.sign {
            amend.push("-S");
        }
        amend.push("--no-edit");
        amend.push("--trailer");
        amend.push(&rcfg.ipmi_trailer);
        if git.run(&amend) != 0 {
            return Err(refuse(git, ReplayError::AmendFailed));
        }
    }

    if cfg.sign {
        let (code, sigs) = git.capture(&["log", "--format=%G?", &span]);
        if code != 0 {
            return Err(refuse(git, ReplayError::FetchFailed));
        }
        let marks: Vec<&str> = sigs.lines().filter(|l| !l.is_empty()).collect();
        if marks.is_empty() || !marks.iter().all(|m| *m == "G") {
            return Err(refuse(git, ReplayError::Unsigned));
        }
    }

    let (code, shas) = git.capture(&["rev-list", "--reverse", &span]);
    if code != 0 {
        return Err(refuse(git, ReplayError::FetchFailed));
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
