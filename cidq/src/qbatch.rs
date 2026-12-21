//! Planning of reviewed chains into queue entries: candidate loading and h/m/g classification,
//! the pure half of the queue batching of reviewed changes (the stopgap's classification side).
//! Later slices replay the plan onto the queue and write the sent names; this module only reads.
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
//!
//! A chain is [`Kind::H`] when every changed file is a shared list file, [`Kind::M`] when some
//! are, [`Kind::G`] when none are. [`Candidate::lines`] is the same-lines fingerprint of the
//! chain's diff: every `+`/`-` line but the `+++`/`---` headers, sorted; slice 02 proves the
//! replay still carries exactly these lines. Names already sent or skipped are excluded, so
//! anything not pushed is reconsidered next round: nothing waits unowned.

use crate::gitproc::Git;
use std::collections::HashSet;
use std::path::PathBuf;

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
