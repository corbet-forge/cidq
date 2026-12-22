//! What the rounds remember, and what the queue's verdict on a round does to it.
//!
//! All of it lies in the state directory, one line per fact:
//!
//! * `sent` — `name<TAB>tag`: handed to the queue (or `already-in-main`); not taken again.
//! * `refs` — `tag<TAB>tip<TAB>rc<TAB>names…`: every entry handed over, and the push's answer.
//! * `members` — `tag<TAB>name<TAB>chain tip`: which reviewed tip each entry carried.
//! * `fails` — `name<TAB>chain tip<TAB>weight<TAB>origin`: an entry holding this tip was red.
//!   A rejection of an entry which no longer merges with main is not counted.
//!   A tip with weight 1 goes alone in the next round; with weight 2 it is set aside until
//!   it has a new tip.
//! * `settled` — the rounds whose verdicts are taken in.
//!
//! [`settle`] reads the forge: an entry is landed when its tip is on the main branch,
//! rejected when `queue-rejected/<lane>/<tag>` names its tip, and still waiting when
//! `queue/<lane>/<tag>` does. A push that failed was never queued and is nobody's failure.

use super::{append_text, retry, Retry};
use crate::gitproc::Git;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The weight at which a tip is set aside.
const SET_ASIDE: u32 = 2;

/// Whether `tag` is one of `round`'s entries.
pub(crate) fn tag_of_round(tag: &str, round: &str) -> bool {
    ['h', 'm', 'g'].iter().any(|kind| {
        tag.strip_prefix(*kind)
            .and_then(|rest| rest.strip_prefix(round))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('x'))
    })
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// The summed weight of every `(name, chain tip)` in `fails`.
pub(crate) fn failures(state: &Path) -> HashMap<(String, String), u32> {
    let mut out = HashMap::new();
    for line in read(&state.join("fails")).lines() {
        let mut fields = line.split('\t');
        if let (Some(name), Some(tip), Some(weight)) = (fields.next(), fields.next(), fields.next())
        {
            *out.entry((name.to_owned(), tip.to_owned())).or_insert(0) +=
                weight.parse::<u32>().unwrap_or(0);
        }
    }
    out
}

/// Whether a tip with this weight is set aside.
pub(crate) fn set_aside(weight: u32) -> bool {
    weight >= SET_ASIDE
}

/// Record that a red entry held each of `chains` (`(name, tip)`). A chain that was alone in
/// it is surely the cause when the queue says so (`sure`), and is set aside at once.
pub(crate) fn record_failure(
    state: &Path,
    chains: &[(String, String)],
    sure: bool,
    origin: &str,
) -> bool {
    let weight = if sure && chains.len() == 1 {
        SET_ASIDE
    } else {
        1
    };
    let text: String = chains
        .iter()
        .map(|(name, tip)| format!("{name}\t{tip}\t{weight}\t{origin}\n"))
        .collect();
    append_text(&state.join("fails"), &text)
}

/// Replace `path` whole, never leaving half a file.
fn replace(path: &Path, text: &str) -> bool {
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, path).is_ok()
}

struct Row {
    tag: String,
    tip: String,
}

/// The environment of `cidq qbatch <round> --settle`.
struct SettleConfig {
    state: PathBuf,
    work: PathBuf,
    lane: String,
    retry: Retry,
}

/// Take in the queue's verdicts on `round`. Exit `0` when the round is settled (now or
/// before), `3` while an entry still waits in the queue (nothing is changed), `1` when the
/// forge or the state cannot be read or written, `2` on a missing variable.
pub fn settle(get: &dyn Fn(&str) -> Option<String>, round: &str) -> i32 {
    let non_empty = |name: &str| get(name).filter(|v| !v.trim().is_empty());
    let missing = |name: &str| -> i32 {
        eprintln!("{}", crate::notice::missing_variable("queue-qbatch", name));
        2
    };
    let Some(state) = non_empty("QUEUE_QBATCH_STATE").map(PathBuf::from) else {
        return missing("QUEUE_QBATCH_STATE");
    };
    let Some(lane) = non_empty("QUEUE_QBATCH_LANE") else {
        return missing("QUEUE_QBATCH_LANE");
    };
    let work = non_empty("QUEUE_QBATCH_WORK")
        .map(PathBuf::from)
        .unwrap_or_else(|| state.join("work"));
    let cfg = SettleConfig {
        state,
        work,
        lane,
        retry: Retry::from_env(get),
    };
    match settle_round(&cfg, round) {
        Ok(line) => {
            println!("{line}");
            append_text(&cfg.state.join("log"), &format!("{line}\n"));
            0
        }
        Err((code, line)) => {
            eprintln!("queue-qbatch: {line}");
            code
        }
    }
}

fn settle_round(cfg: &SettleConfig, round: &str) -> Result<String, (i32, String)> {
    let state = &cfg.state;
    if read(&state.join("settled")).lines().any(|l| l == round) {
        return Ok(format!("round {round}: already settled"));
    }
    let rows: Vec<Row> = read(&state.join("refs"))
        .lines()
        .filter_map(|line| {
            let mut f = line.split('\t');
            let (tag, tip, rc) = (f.next()?, f.next()?, f.next()?);
            (rc == "0" && tag_of_round(tag, round)).then(|| Row {
                tag: tag.to_owned(),
                tip: tip.to_owned(),
            })
        })
        .collect();
    // A round that handed nothing over (or has not run yet) is not marked settled.
    if rows.is_empty() {
        return Ok(format!("round {round}: nothing was handed over"));
    }
    let git = Git::in_dir(&cfg.work);
    let (mut landed, mut rejected, mut waiting) = (HashSet::new(), Vec::new(), Vec::new());
    if retry(&cfg.retry, || {
        git.run(&[
            "fetch",
            "-q",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ])
    }) != 0
    {
        return Err((1, format!("cannot fetch in {}", cfg.work.display())));
    }
    let mut listing = String::new();
    let queued = format!("refs/heads/queue/{}/*", cfg.lane);
    let refused = format!("refs/heads/queue-rejected/{}/*", cfg.lane);
    if retry(&cfg.retry, || {
        let (code, out) = git.capture(&["ls-remote", "origin", &queued, &refused]);
        listing = out;
        code
    }) != 0
    {
        return Err((1, "cannot list the queue's refs".to_owned()));
    }
    let refs: HashMap<&str, &str> = listing
        .lines()
        .filter_map(|l| l.split_once('\t').map(|(sha, name)| (name, sha)))
        .collect();
    for row in &rows {
        let at = |kind: &str| {
            let name = format!("refs/heads/{kind}/{}/{}", cfg.lane, row.tag);
            refs.get(name.as_str()) == Some(&row.tip.as_str())
        };
        if git.run_silent(&[
            "merge-base",
            "--is-ancestor",
            &row.tip,
            "refs/remotes/origin/main",
        ]) == 0
        {
            landed.insert(row.tag.clone());
        } else if at("queue-rejected") {
            rejected.push(row.tag.clone());
        } else if at("queue") {
            waiting.push(row.tag.clone());
        }
    }
    if !waiting.is_empty() {
        return Err((
            3,
            format!("round {round}: still queued: {}", waiting.join(" ")),
        ));
    }
    // What did not land is free to be taken again (a tip set aside is kept out by `fails`).
    let tags: HashSet<&str> = rows.iter().map(|r| r.tag.as_str()).collect();
    let sent: String = read(&state.join("sent"))
        .lines()
        .filter(|line| {
            let tag = line.split('\t').nth(1).unwrap_or("");
            !tags.contains(tag) || landed.contains(tag)
        })
        .map(|line| format!("{line}\n"))
        .collect();
    let write = |ok: bool| -> Result<(), (i32, String)> {
        if ok {
            Ok(())
        } else {
            Err((1, format!("cannot write in {}", state.display())))
        }
    };
    // The queue also refuses an entry because main moved under it. A tip which no longer
    // merges with main says nothing about its chains: they leave `sent` and are replayed.
    // Asked before anything is written.
    let mut at_fault = Vec::new();
    for row in rows.iter().filter(|r| rejected.contains(&r.tag)) {
        if merges_with_main(&git, cfg, row)? {
            at_fault.push(&row.tag);
        }
    }
    // Settling a round again after a half-written one must not count its failures twice.
    let origin = format!("settle:{round}");
    let fails: String = read(&state.join("fails"))
        .lines()
        .filter(|line| line.split('\t').nth(3) != Some(origin.as_str()))
        .map(|line| format!("{line}\n"))
        .collect();
    write(replace(&state.join("fails"), &fails))?;
    let members = read(&state.join("members"));
    for tag in at_fault {
        let chains: Vec<(String, String)> = members
            .lines()
            .filter_map(|line| {
                let mut f = line.split('\t');
                (f.next() == Some(tag.as_str()))
                    .then(|| Some((f.next()?.to_owned(), f.next()?.to_owned())))
                    .flatten()
            })
            .collect();
        write(record_failure(state, &chains, true, &origin))?;
    }
    write(replace(&state.join("sent"), &sent))?;
    write(append_text(&state.join("settled"), &format!("{round}\n")))?;
    Ok(format!(
        "round {round}: {} entries landed, {} rejected",
        landed.len(),
        rejected.len()
    ))
}

/// Whether the refused tip of `row` still merges with main. The work checkout may have
/// been made anew since the round, so the tip is fetched when it is not there.
fn merges_with_main(git: &Git, cfg: &SettleConfig, row: &Row) -> Result<bool, (i32, String)> {
    let commit = format!("{}^{{commit}}", row.tip);
    let refused = format!("refs/heads/queue-rejected/{}/{}", cfg.lane, row.tag);
    if git.run_silent(&["cat-file", "-e", &commit]) != 0
        && retry(&cfg.retry, || git.run(&["fetch", "-q", "origin", &refused])) != 0
    {
        return Err((1, format!("cannot fetch the refused entry {}", row.tag)));
    }
    match git.run_silent(&[
        "merge-tree",
        "--write-tree",
        "refs/remotes/origin/main",
        &row.tip,
    ]) {
        0 => Ok(true),
        1 => Ok(false),
        code => Err((
            1,
            format!("cannot merge {} with main: git exit {code}", row.tag),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::tag_of_round;

    #[test]
    fn a_tag_belongs_to_exactly_its_round() {
        for tag in ["h1", "h1x2", "m1x1", "g1x3"] {
            assert!(tag_of_round(tag, "1"), "{tag}");
        }
        for tag in ["h11", "g11x1", "x1", "already-in-main", "h"] {
            assert!(!tag_of_round(tag, "1"), "{tag}");
        }
    }
}
