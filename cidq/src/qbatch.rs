//! Planning and running of reviewed chains into queue entries: candidate loading and h/m/g
//! classification (slice 01), same-lines replay onto a work checkout (slice 02), and the
//! `cidq qbatch <round>` driver that groups, locally checks, pushes and records (slice 03).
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
//! * [`Config::state_dir`] (`QUEUE_QBATCH_STATE`, required for the slice-03 driver): the one
//!   state directory (`log`, `out`, `refs`, `sent` live under it).
//! * [`Config::work_dir`] (`QUEUE_QBATCH_WORK`, default `<state>/infra`): the checkout the
//!   program clones when it is missing and owns by construction — the program never touches a
//!   checkout it did not clone itself.
//! * [`Config::push_cmd`] (`QUEUE_QBATCH_PUSH_CMD`, required unless `--dry-classify`): the
//!   opaque hand-over command run as `sh -c` with `<cmd> "$1" "$2"` (tag, tip) in the work
//!   checkout, the same idiom as `QUEUE_LAND_CMD` in `run.rs`.
//! * [`Config::verdicts_file`] (`QUEUE_QBATCH_VERDICTS_FILE`, required): where verdict lines
//!   for accepted chains are appended; the caller commits that file.
//! * [`Config::runner_suite`] (`QUEUE_QBATCH_RUNNER_SUITE`, required unless `--dry-classify`):
//!   the runner-suite binary (by path, never imported) whose `render` job must pass an entry.
//! * [`Config::no_home_attr`] (`QUEUE_QBATCH_NO_HOME_ATTR`, default
//!   `.#checks.x86_64-linux.no-home-in-names`): the nix attribute of the no-home-names check.
//! * [`Config::clone_url`] (`QUEUE_QBATCH_CLONE_URL`): the clone source when the work checkout
//!   is missing; unset derives `https://<QUEUE_FORGE>/<repo>.git` (tests name a local bare repo).
//! * [`Config::forge`] (`QUEUE_FORGE`) and [`ReplayConfig::repo`] together derive that clone
//!   URL; neither is ever a literal private host in this module.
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
//! shared list files cannot conflict. Hot entries are suffixes matched over `git ls-files`
//! (the bare defaults resolve the nested tracked paths), in the union list and in the parse
//! check alike.
//!
//! The slice-03 driver ([`run`]) groups the candidates ([`group_entries`]): `h<round>` holds
//! every list-only chain union-merged onto `origin/main`; `m<round>x<k>` holds `group` mixed
//! chains per entry, stacked cumulatively on top of `h` (`x1`, `x2`, …); `g<round>x<k>` holds
//! `group` other chains per entry, each entry independent on `origin/main`. An entry therefore
//! holds at most `group` chains (default 6), so one red change rejects alone. Every candidate
//! either lands in an entry, is excluded by `sent`/`skip`, or is logged in `out` with its
//! reason — nothing waits unowned. The local check per entry (before hand-over) is the runner
//! suite of the entry tip: its `render` job must pass and no other job may fail except
//! `history`/`verify`, and the no-home-names check must pass. A failed entry logs every
//! accepted name with `local check failed in <tag>` and its chains get no verdict lines and no
//! `sent` lines. On success the verdict lines are appended to the caller's verdicts file, the
//! entry is pushed with the opaque push command, the refs file records `tag<TAB>tip<TAB>rc`
//! plus the names, and only `rc == 0` appends `name<TAB>tag` lines to the sent file. Exit `0`
//! when the round completed (entries may individually fail, as in the stopgap), `1` on a fatal
//! setup error, `2` on missing configuration.

use crate::gitproc::Git;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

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
    /// `QUEUE_QBATCH_STATE` (required for the slice-03 driver): the one state directory the
    /// `log`, `out`, `refs` and `sent` files live under. Empty when unset; [`run`] refuses
    /// an empty state directory with exit 2 naming the variable.
    pub state_dir: PathBuf,
    /// `QUEUE_QBATCH_WORK` (default `<state>/infra`): the work checkout this program owns by
    /// construction — cloned when missing, never a checkout somebody else owns.
    pub work_dir: PathBuf,
    /// `QUEUE_QBATCH_PUSH_CMD` (required unless `--dry-classify`): the opaque hand-over
    /// command, run as `sh -c '<cmd> "$1" "$2"' -- <tag> <tip>` in the work checkout.
    pub push_cmd: String,
    /// `QUEUE_QBATCH_VERDICTS_FILE` (required): where verdict lines of accepted chains are
    /// appended; the caller commits this file.
    pub verdicts_file: PathBuf,
    /// `QUEUE_QBATCH_RUNNER_SUITE` (required unless `--dry-classify`): the runner-suite
    /// binary, invoked by path, whose `render` job must pass every entry tip.
    pub runner_suite: PathBuf,
    /// `QUEUE_QBATCH_NO_HOME_ATTR` (default `.#checks.x86_64-linux.no-home-in-names`): the
    /// attribute whose `nix build` is the no-home-names check of the local gate.
    pub no_home_attr: String,
    /// `QUEUE_QBATCH_CLONE_URL`: the clone source for a missing work checkout; empty derives
    /// `https://<QUEUE_FORGE>/<repo>.git` in [`run`].
    pub clone_url: String,
    /// `QUEUE_FORGE`: the forge's web address, only used to derive the clone URL.
    pub forge: String,
}

impl Default for Config {
    /// The slice 01–02 tests build `Config` literals for the planning and replay halves; the
    /// driver fields default to empty (no state directory, no push command) so those literals
    /// keep reading only what they set. [`run`] still refuses the empty ones with exit 2.
    fn default() -> Self {
        Self {
            chains_dir: PathBuf::new(),
            source_dir_name: "infra-corbet-ch".to_owned(),
            group: 6,
            hot_suffixes: vec![
                "release-permit.toml".to_owned(),
                "forge-state.json".to_owned(),
            ],
            sign: true,
            state_dir: PathBuf::new(),
            work_dir: PathBuf::new(),
            push_cmd: String::new(),
            verdicts_file: PathBuf::new(),
            runner_suite: PathBuf::new(),
            no_home_attr: ".#checks.x86_64-linux.no-home-in-names".to_owned(),
            clone_url: String::new(),
            forge: String::new(),
        }
    }
}

impl Config {
    /// Read the environment through `get`. `QUEUE_QBATCH_CHAINS` is required; an unparseable
    /// `QUEUE_QBATCH_GROUP` falls back to the default, as [`crate::run::Config::from_env`]
    /// does for its numbers — a group of 0 is raised to 1 in [`group_entries`], where the
    /// chunk size matters. The slice-03 driver variables are read with their defaults here
    /// (empty when unset, `<state>/infra` for the work dir, the declared attribute default);
    /// [`run`] is the one that refuses a missing required variable with exit 2, so that
    /// `--dry-classify` can run without a push command or a runner suite.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, &'static str> {
        let chains = get("QUEUE_QBATCH_CHAINS").filter(|v| !v.is_empty());
        let chains_dir = PathBuf::from(chains.ok_or("QUEUE_QBATCH_CHAINS")?);
        let source_dir_name = get("QUEUE_QBATCH_SOURCE_DIR")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "infra-corbet-ch".to_owned());
        let group = get("QUEUE_QBATCH_GROUP")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|g| *g > 0)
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
        let non_empty = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        let state_dir = PathBuf::from(non_empty("QUEUE_QBATCH_STATE").unwrap_or_default());
        let work_dir = match non_empty("QUEUE_QBATCH_WORK") {
            Some(w) => PathBuf::from(w),
            None if !state_dir.as_os_str().is_empty() => state_dir.join("infra"),
            None => PathBuf::new(),
        };
        let push_cmd = non_empty("QUEUE_QBATCH_PUSH_CMD").unwrap_or_default();
        let verdicts_file =
            PathBuf::from(non_empty("QUEUE_QBATCH_VERDICTS_FILE").unwrap_or_default());
        let runner_suite =
            PathBuf::from(non_empty("QUEUE_QBATCH_RUNNER_SUITE").unwrap_or_default());
        let no_home_attr = non_empty("QUEUE_QBATCH_NO_HOME_ATTR")
            .unwrap_or_else(|| ".#checks.x86_64-linux.no-home-in-names".to_owned());
        let clone_url = non_empty("QUEUE_QBATCH_CLONE_URL").unwrap_or_default();
        let forge = non_empty("QUEUE_FORGE").unwrap_or_default();
        Ok(Self {
            chains_dir,
            source_dir_name,
            group,
            hot_suffixes,
            sign,
            state_dir,
            work_dir,
            push_cmd,
            verdicts_file,
            runner_suite,
            no_home_attr,
            clone_url,
            forge,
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
    // Suffix match over the tracked paths, as the stopgap does: a default suffix such as
    // `release-permit.toml` names the tracked `configs/forge/release-permit.toml`, which is
    // the path the union attribute must carry.
    let tracked: Vec<String> = listed.lines().map(|l| l.trim().to_owned()).collect();
    let mut present: Vec<String> = Vec::new();
    for h in hot {
        for t in &tracked {
            if t.ends_with(h.as_str()) && !present.contains(t) {
                present.push(t.clone());
            }
        }
    }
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
        let line = format!("{} merge=union", h.trim());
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

/// The tracked paths of the checkout `git` runs in whose path ends in one of `hot`'s
/// suffixes, in `git ls-files` order and without duplicates: a bare default suffix such as
/// `release-permit.toml` resolves to the tracked `configs/forge/release-permit.toml`. A
/// `ls-files` failure yields no paths (the caller keeps its other failure). This resolution
/// is shared by [`prepare_union`] and the parse check, so the two never drift apart.
fn tracked_hot_paths(git: &Git, hot: &[String]) -> Vec<String> {
    let (code, listed) = git.capture(&["ls-files"]);
    if code != 0 {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for line in listed.lines() {
        let path = line.trim();
        if hot.iter().any(|h| path.ends_with(h.as_str())) && !out.iter().any(|p| p == path) {
            out.push(path.to_owned());
        }
    }
    out
}

/// Parse every hot file in the work checkout named by `hot`: `.json` with `serde_json`,
/// `.toml` with `toml`. A file that cannot be read or does not parse is [`ReplayError::ListBroken`]
/// with its path. `hot` entries are suffixes matched over the tracked paths
/// ([`tracked_hot_paths`]), never read literally under `work_dir`, so the bare defaults
/// resolve nested list files. Paths are read under the checkout directory the caller passes
/// through `work_dir` (an empty path reads relative to the process cwd, which is where
/// `Git::here` runs).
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

    if let Err(err) = check_hot_files(git, &work_dir, &cfg.hot_suffixes) {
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

/// One queue entry the driver built: its tag, its tip commit and the chain names it carries.
/// The tag is what the push command, the refs file and the sent file all name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub tag: String,
    pub tip: String,
    pub names: Vec<String>,
}

/// Group the candidates of one round into entries, in driver order: the `h<round>` entry of
/// every list-only chain, then the `m<round>x<k>` entries of the mixed chains (`group` per
/// entry, stacked by the driver cumulatively on top of `h`), then the `g<round>x<k>` entries
/// of the other chains (`group` per entry, independent on the main branch). Each result is
/// `(tag, start_kind, names)` where `start_kind` is `"main"` for `h` and `g` (start on
/// `origin/main`) and `"h"` for `m` (start on the previous entry's tip). An empty kind
/// produces no entry; a `group` of 0 is taken as 1 so the chunking never stalls.
pub fn group_entries(
    cands: &[Candidate],
    round: &str,
    group: usize,
) -> Vec<(String, String, Vec<String>)> {
    let group = group.max(1);
    let names_of = |kind: Kind| -> Vec<String> {
        cands
            .iter()
            .filter(|c| c.kind == kind)
            .map(|c| c.name.clone())
            .collect()
    };
    let mut out: Vec<(String, String, Vec<String>)> = Vec::new();
    let hot = names_of(Kind::H);
    if !hot.is_empty() {
        out.push((format!("h{round}"), "main".to_owned(), hot));
    }
    for (i, chunk) in names_of(Kind::M).chunks(group).enumerate() {
        out.push((
            format!("m{round}x{}", i + 1),
            "h".to_owned(),
            chunk.to_vec(),
        ));
    }
    for (i, chunk) in names_of(Kind::G).chunks(group).enumerate() {
        out.push((
            format!("g{round}x{}", i + 1),
            "main".to_owned(),
            chunk.to_vec(),
        ));
    }
    out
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
/// first (the stopgap split on whitespace; a tab-separated `sent` line still yields its
/// first field).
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

/// The `out` reason of a [`ReplayError`]: the short word the stopgap logged next to the name.
fn replay_reason(err: &ReplayError) -> String {
    match err {
        ReplayError::Conflict => "conflict".to_owned(),
        ReplayError::LinesChanged => "lines changed".to_owned(),
        ReplayError::ListBroken(path) => format!("broken list file {path}"),
        ReplayError::Unsigned => "unsigned".to_owned(),
        ReplayError::AmendFailed => "amend failed".to_owned(),
        ReplayError::FetchFailed => "fetch failed".to_owned(),
    }
}

/// Whether the runner-suite `output` fails an entry, by the stopgap's rule: a
/// `runner-suite: job <name> exit [1-9]` line whose name is not `history`/`verify` is a
/// failure, and `render exit 0` must be present.
fn suite_failed(output: &str) -> bool {
    let mut render_ok = false;
    let mut bad = false;
    for line in output.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        if w.len() >= 5 && w[0] == "runner-suite:" && w[1] == "job" && w[3] == "exit" {
            if let Ok(n) = w[4].parse::<i32>() {
                if w[2] == "render" && n == 0 {
                    render_ok = true;
                }
                if n != 0 && w[2] != "history" && w[2] != "verify" {
                    bad = true;
                }
            }
        }
    }
    bad || !render_ok
}

/// `sh -c '<cmd> "$1" "$2"' -- <a> <b>` in `dir`, the exit code as the shell reports it
/// (127 when `sh` cannot start) — the hand-over idiom of `QUEUE_LAND_CMD` in `run.rs`. The
/// child's environment carries `env` (the driver's `get` values for the names it reads, so a
/// caller-declared `PATH` reaches the injected commands); a name `env` does not report keeps
/// the process environment.
fn sh_two(cmd: &str, a: &str, b: &str, dir: &Path, env: &dyn Fn(&str) -> Option<String>) -> i32 {
    let mut command = Command::new("sh");
    command
        .args(["-c", &format!("{cmd} \"$1\" \"$2\""), "--", a, b])
        .current_dir(dir);
    if let Some(path) = env("PATH") {
        command.env("PATH", path);
    }
    match command.status() {
        Ok(s) => crate::gitproc::code_of(s),
        Err(_) => 127,
    }
}

/// One whole `cidq qbatch <round>`: load the candidates, print and log the counts, group
/// them into `h`/`m`/`g` entries, replay each entry in the work checkout it owns, run the
/// local check (runner suite + no-home-names) on each entry tip, and hand the green entries
/// to the landing queue through the push command, recording verdicts, refs and sent lines.
///
/// Configuration is read through `get` in a fixed order; the first missing required variable
/// is named on standard error and is exit `2`: `QUEUE_QBATCH_STATE`, then
/// `QUEUE_QBATCH_VERDICTS_FILE`, then whatever [`Config::from_env`] requires, then (unless
/// `dry`) `QUEUE_QBATCH_PUSH_CMD` and `QUEUE_QBATCH_RUNNER_SUITE`. A fatal setup error
/// (state directory, clone, fetch, main branch) is exit `1`. Otherwise the round completed
/// and the exit is `0`, even when individual entries failed. With `dry` (`--dry-classify`)
/// only the candidates load and the counts line prints and logs; no checkout is created and
/// nothing is pushed.
pub fn run(get: &dyn Fn(&str) -> Option<String>, round: &str, dry: bool, now_label: &str) -> i32 {
    let non_empty = |name: &str| get(name).filter(|v| !v.trim().is_empty());
    let missing = |name: &str| -> i32 {
        eprintln!("{}", crate::notice::missing_variable("queue-qbatch", name));
        2
    };
    if non_empty("QUEUE_QBATCH_STATE").is_none() {
        return missing("QUEUE_QBATCH_STATE");
    }
    if non_empty("QUEUE_QBATCH_VERDICTS_FILE").is_none() {
        return missing("QUEUE_QBATCH_VERDICTS_FILE");
    }
    let cfg = match Config::from_env(get) {
        Ok(c) => c,
        Err(name) => return missing(name),
    };
    if !dry {
        if cfg.push_cmd.is_empty() {
            return missing("QUEUE_QBATCH_PUSH_CMD");
        }
        if cfg.runner_suite.as_os_str().is_empty() {
            return missing("QUEUE_QBATCH_RUNNER_SUITE");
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

    let sent = read_names(&sent_path);
    let skip = read_names(&cfg.state_dir.join("skip"));
    let candidates = load_candidates(&cfg, &sent, &skip);
    let (mut nh, mut nm, mut ng) = (0usize, 0usize, 0usize);
    for c in &candidates {
        match c.kind {
            Kind::H => nh += 1,
            Kind::M => nm += 1,
            Kind::G => ng += 1,
        }
    }
    say(&format!(
        "round {round}: h={nh} m={nm} g={ng} candidates={}",
        candidates.len()
    ));
    if dry {
        return 0;
    }

    // The work checkout: this program owns it by construction — cloned when its `.git` is
    // missing, fetched hereafter. It never touches a checkout it did not clone itself.
    let rcfg = ReplayConfig::from_env(get);
    if !cfg.work_dir.join(".git").exists() {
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
            format!("{base}/{}.git", rcfg.repo)
        } else {
            eprintln!(
                "{}",
                crate::notice::missing_variable("queue-qbatch", "QUEUE_QBATCH_CLONE_URL")
            );
            return 1;
        };
        if let Some(parent) = cfg.work_dir.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let url_s = url.clone();
        let work_s = cfg.work_dir.to_string_lossy().into_owned();
        if Git::here().run(&["clone", "-q", &url_s, &work_s]) != 0 {
            eprintln!(
                "queue-qbatch: cannot clone {url} into {}",
                cfg.work_dir.display()
            );
            return 1;
        }
    }
    let git = Git::in_dir(&cfg.work_dir);
    // The committer identity of the work checkout, when the caller declares one; otherwise
    // the checkout's own (or the operator's) configuration stands.
    if let Some(name) = non_empty("QUEUE_GIT_NAME") {
        let _ = git.run_quiet(&["config", "user.name", &name]);
    }
    if let Some(email) = non_empty("QUEUE_GIT_EMAIL") {
        let _ = git.run_quiet(&["config", "user.email", &email]);
    }
    if git.run_quiet(&["fetch", "-q", "origin"]) != 0 {
        eprintln!("queue-qbatch: cannot fetch in {}", cfg.work_dir.display());
        return 1;
    }
    let (code, main_out) = git.capture(&["rev-parse", "origin/main"]);
    let main_tip = main_out.trim().to_owned();
    if code != 0 || main_tip.is_empty() {
        eprintln!(
            "queue-qbatch: origin/main does not resolve in {}",
            cfg.work_dir.display()
        );
        return 1;
    }

    let by_name: std::collections::HashMap<&str, &Candidate> =
        candidates.iter().map(|c| (c.name.as_str(), c)).collect();
    let h_tag = format!("h{round}");
    let mut h_tip: Option<String> = None;
    let mut m_base: Option<String> = None;
    for (tag, start_kind, names) in group_entries(&candidates, round, cfg.group) {
        let start = if start_kind == "h" {
            m_base
                .clone()
                .or_else(|| h_tip.clone())
                .unwrap_or_else(|| main_tip.clone())
        } else {
            main_tip.clone()
        };
        let is_h = tag == h_tag;
        let is_m = start_kind == "h";
        if git.run_quiet(&["checkout", "-q", "-B", "work", &start]) != 0 {
            for name in &names {
                append_text(&out_path, &format!("{name}\tcheckout failed\n"));
            }
            say(&format!("{tag}: checkout failed"));
            continue;
        }
        let _ = prepare_union(&git, &cfg.hot_suffixes);
        let mut verdicts: Vec<String> = Vec::new();
        let mut failed: Option<(String, String)> = None;
        for name in &names {
            let Some(cand) = by_name.get(name.as_str()) else {
                continue;
            };
            match replay_one(&git, cand, &cfg, &rcfg, now_label) {
                Ok(played) => verdicts.extend(played.verdicts),
                Err(err) => {
                    failed = Some((name.clone(), replay_reason(&err)));
                    break;
                }
            }
        }
        if let Some((name, reason)) = &failed {
            // The whole entry is abandoned (the slice-03 contract), but every one of its
            // chains is logged with the reason — nothing of an abandoned entry waits unowned.
            for n in &names {
                append_text(&out_path, &format!("{n}\t{reason}\n"));
            }
            let _ = git.run_quiet(&["reset", "-q", "--hard", &start]);
            say(&format!("{tag}: abandoned ({name}: {reason})"));
            continue;
        }
        let (code, head_out) = git.capture(&["rev-parse", "HEAD"]);
        let tip = head_out.trim().to_owned();
        if code != 0 || tip.is_empty() {
            for name in &names {
                append_text(&out_path, &format!("{name}\tlocal check failed in {tag}\n"));
            }
            say(&format!("{tag}: local check failed"));
            continue;
        }
        let entry = Entry {
            tag: tag.clone(),
            tip: tip.clone(),
            names: names.clone(),
        };

        // The local check: the runner suite of the entry tip (its `render` job green, no
        // other job red but `history`/`verify`) and the no-home-names build. Both children
        // carry the caller's `PATH` when `get` reports one, over the process environment.
        let mut suite_cmd = Command::new(&cfg.runner_suite);
        suite_cmd
            .args([cfg.work_dir.to_string_lossy().into_owned(), tip.clone()])
            .current_dir(&cfg.work_dir);
        if let Some(path) = get("PATH") {
            suite_cmd.env("PATH", path);
        }
        let suite_ok = match suite_cmd.output() {
            Ok(out) => {
                let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                text.push_str(&String::from_utf8_lossy(&out.stderr));
                !suite_failed(&text)
            }
            Err(_) => false,
        };
        let mut nix_cmd = Command::new("nix");
        nix_cmd
            .args([
                "build",
                "--no-link",
                "--no-write-lock-file",
                cfg.no_home_attr.as_str(),
            ])
            .current_dir(&cfg.work_dir);
        if let Some(path) = get("PATH") {
            nix_cmd.env("PATH", path);
        }
        let nix_ok = nix_cmd.status().map(|s| s.success()).unwrap_or(false);
        if !suite_ok || !nix_ok {
            for name in &entry.names {
                append_text(&out_path, &format!("{name}\tlocal check failed in {tag}\n"));
            }
            let _ = git.run_quiet(&["reset", "-q", "--hard", &start]);
            say(&format!("{tag}: local check failed"));
            continue;
        }

        // Hand-over and recording: verdicts first (the caller commits that file), then the
        // opaque push, then the refs row; only a green push marks the names sent. Every
        // append is checked: a verdicts append that fails abandons the entry before any
        // push (an entry is never pushed unrecorded), and a refs/sent append that fails
        // after a push is a fatal setup error (exit 1) — the push happened, but the names
        // must not be silently re-queued next round.
        let mut verdict_text = String::new();
        for v in &verdicts {
            verdict_text.push_str(v);
            verdict_text.push('\n');
        }
        if !append_text(&cfg.verdicts_file, &verdict_text) {
            eprintln!(
                "queue-qbatch: cannot append the verdicts of {tag} to {}",
                cfg.verdicts_file.display()
            );
            return 1;
        }
        let rc = sh_two(&cfg.push_cmd, &entry.tag, &entry.tip, &cfg.work_dir, get);
        let mut refs_line = format!("{}\t{}\t{rc}", entry.tag, entry.tip);
        for name in &entry.names {
            refs_line.push('\t');
            refs_line.push_str(name);
        }
        refs_line.push('\n');
        if !append_text(&refs_path, &refs_line) {
            eprintln!(
                "queue-qbatch: cannot record the refs row of {tag} in {}",
                refs_path.display()
            );
            return 1;
        }
        if rc == 0 {
            let mut sent_text = String::new();
            for name in &entry.names {
                sent_text.push_str(&format!("{name}\t{}\n", entry.tag));
            }
            if !append_text(&sent_path, &sent_text) {
                eprintln!(
                    "queue-qbatch: cannot record the sent names of {tag} in {}",
                    sent_path.display()
                );
                return 1;
            }
        }
        say(&format!("{}: pushed {} rc={rc}", entry.tag, entry.tip));
        if is_h {
            h_tip = Some(entry.tip.clone());
        } else if is_m {
            m_base = Some(entry.tip.clone());
        }
        // `work` stays at this entry's tip, as the stopgap left it; the next entry starts
        // from its own resolved start.
    }
    0
}
