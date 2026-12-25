//! What the rounds remember, and what the queue's verdict on a round does to it.
//!
//! All of it lies in the state directory, one line per fact:
//!
//! * `sent` — `name<TAB>tag`: handed to the queue (or `already-in-main`); not taken again.
//! * `refs` — `tag<TAB>tip<TAB>rc<TAB>names…`: every entry handed over, and the push's answer.
//! * `members` — `tag<TAB>name<TAB>chain tip`: which reviewed tip each entry carried.
//! * `fails` — `name<TAB>chain tip<TAB>weight<TAB>origin`: an entry holding this tip was red.
//!   A rejection counts only when the queue wrote that the entry itself is red
//!   ([`crate::batch::reason_word`]).
//!   A tip with weight 1 goes alone in the next round; with weight 2 it is set aside until
//!   it has a new tip.
//! * `red` — `name<TAB>chain tip<TAB>main tip`: the check was red on an entry of this chain alone on
//!   that main. The same two tips are not checked again: it would be the same sources.
//! * `held` — `name<TAB>chain tip<TAB>queue ref<TAB>tip<TAB>files…`: the chain's entry was
//!   refused for no fault of its own and conflicts with that queued entry; the chain waits
//!   until it landed or left.
//! * `settled` — the rounds whose verdicts are taken in.
//!
//! [`settle`] reads the forge: an entry is landed when its tip is on the main branch,
//! rejected when `queue-rejected/<lane>/<tag>` names its tip, and still waiting when
//! `queue/<lane>/<tag>` does. A push that failed was never queued and is nobody's failure.

use super::{append_text, retry_step, Retry};
use crate::batch::{REASONS, REASON_NO_VERDICT, REASON_RED, REASON_SIGNATURE, REASON_TIME_LIMIT};

/// Words which hold their chains until an explicit retry or a changed tip: what the queue
/// could not judge (or would not land for its own rules) must not be resubmitted for ever.
const HELD_WORDS: [&str; 3] = [REASON_SIGNATURE, REASON_TIME_LIMIT, REASON_NO_VERDICT];
use crate::gitproc::Git;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The weight at which a tip is set aside.
const SET_ASIDE: u32 = 2;

/// Lift the hold on `names`: clear their recorded weight in `fails` and take them out
/// of `skip`, so the next round takes the same tip again. One bad name never blocks the
/// others: each is named in the answer, and a name with nothing recorded is said so.
/// Returns the line to print, or `None` when a write fails.
pub(crate) fn lift_hold(state: &Path, names: &[&str]) -> Option<String> {
    let fails_before = read(&state.join("fails"));
    let skip_before = read(&state.join("skip"));
    let fails: String = fails_before
        .lines()
        .filter(|line| {
            let name = line.split('\t').next().unwrap_or("");
            !names.contains(&name)
        })
        .map(|line| format!("{line}\n"))
        .collect();
    // A skip line may name several chains: retry removes only the chain
    // that is named, never the line (the others stay skipped).
    let skip: String = skip_before
        .lines()
        .filter_map(|line| {
            let kept_words: Vec<&str> = line
                .split_whitespace()
                .filter(|w| !names.contains(w))
                .collect();
            (!kept_words.is_empty()).then(|| format!("{}\n", kept_words.join(" ")))
        })
        .collect();
    if fails != fails_before && !replace(&state.join("fails"), &fails) {
        return None;
    }
    if skip != skip_before && !replace(&state.join("skip"), &skip) {
        return None;
    }
    let held = |name: &str| {
        fails_before
            .lines()
            .any(|l| l.split('\t').next() == Some(name))
            || skip_before
                .lines()
                .any(|l| l.split_whitespace().any(|w| w == name))
    };
    let lifted: Vec<&str> = names.iter().filter(|n| held(n)).copied().collect();
    let mut unheld: Vec<&str> = names.iter().filter(|n| !held(n)).copied().collect();
    unheld.sort_unstable();
    unheld.dedup();
    let lifted_text = if lifted.is_empty() {
        "nothing (no chain held)".to_owned()
    } else {
        lifted.join(" ")
    };
    let mut line = format!("queue-qbatch: retry lifted for {lifted_text}");
    if !unheld.is_empty() {
        line.push_str(&format!("; not held: {}", unheld.join(" ")));
    }
    Some(line)
}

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

/// The reason word recorded for `(name, chain tip)` in `fails` (the origin's word after
/// `settle:<round>:`, empty when there is none): what the queue actually said, kept so a
/// chain set aside for no verdict is not reported as red.
pub(crate) fn failure_word(state: &Path, name: &str, tip: &str) -> String {
    let mut word = String::new();
    for line in read(&state.join("fails")).lines() {
        let mut fields = line.split('\t');
        let (Some(n), Some(t), _, Some(origin)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if n == name && t == tip {
            if let Some(w) = origin
                .strip_prefix("settle:")
                .and_then(|rest| rest.rsplit_once(':'))
                .map(|(_, w)| w)
                .filter(|w| !w.is_empty() && *w != "red")
            {
                word = w.to_owned();
            }
        }
    }
    word
}

/// The `(name, chain tip)` whose own entry was red on the main tip `main`.
pub(crate) fn red_on(state: &Path, main: &str) -> HashSet<(String, String)> {
    read(&state.join("red"))
        .lines()
        .filter_map(|line| {
            let mut f = line.split('\t');
            let chain = (f.next()?.to_owned(), f.next()?.to_owned());
            (f.next() == Some(main)).then_some(chain)
        })
        .collect()
}

/// Record that the check was red on an entry of `chain` alone on the main tip `main`.
pub(crate) fn record_red(state: &Path, chain: &(String, String), main: &str) -> bool {
    let (name, tip) = chain;
    append_text(&state.join("red"), &format!("{name}\t{tip}\t{main}\n"))
}

/// Whether a tip with this weight is set aside.
pub(crate) fn set_aside(weight: u32) -> bool {
    weight >= SET_ASIDE
}

/// Record that a red entry held each of `chains` (`(name, tip)`). A chain that was alone in
/// it is surely the cause when the queue says so (`sure`), and is set aside at once. A held
/// entry (`held`) is set aside at its tip however many chains it carried.
pub(crate) fn record_failure(
    state: &Path,
    chains: &[(String, String)],
    sure: bool,
    origin: &str,
) -> bool {
    record_failure_held(state, chains, sure, false, origin)
}

/// [`record_failure`] with the held weight: `held` records weight two for every chain.
pub(crate) fn record_failure_held(
    state: &Path,
    chains: &[(String, String)],
    sure: bool,
    held: bool,
    origin: &str,
) -> bool {
    let weight = if held || (sure && chains.len() == 1) {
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
    if let Some(line) = crate::notice::generator_without_lane("queue-qbatch", get) {
        eprintln!("{line}");
    }
    let Some(state) = non_empty("QUEUE_QBATCH_STATE").map(PathBuf::from) else {
        return missing("QUEUE_QBATCH_STATE");
    };
    let Some(lane) = non_empty("QUEUE_QBATCH_LANE") else {
        return missing("QUEUE_QBATCH_LANE");
    };
    // A rejection over a failed generator counts against nobody (below): a batch lane which is also the
    // generator lane would go round without end, so the two may not be the same.
    if let Some(why) = super::lane_clash(&lane, get) {
        eprintln!("queue-qbatch: {why}");
        return 2;
    }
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
    if retry_step(&cfg.retry, || {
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
    let reasons = format!("{REASONS}/*");
    if retry_step(&cfg.retry, || {
        let (code, out) =
            git.capture(&["ls-remote", "origin", &queued, QUEUED, &refused, &reasons]);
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
    // Only a reason which lies in the change itself counts against its chains: the queue also
    // refuses an entry because main or another entry moved under it. Asked before anything is
    // written.
    let mut at_fault = Vec::new();
    let mut held_words = Vec::new();
    let mut spared = Vec::new();
    for row in rows.iter().filter(|r| rejected.contains(&r.tag)) {
        let prefix = format!("{REASONS}/{}/", row.tip);
        let mut words: Vec<&str> = refs
            .keys()
            .filter_map(|name| name.strip_prefix(prefix.as_str()))
            .collect();
        words.sort_unstable();
        if words.contains(&REASON_RED) {
            at_fault.push(&row.tag);
        } else if words.iter().any(|w| HELD_WORDS.contains(w)) {
            let why = words.join("+");
            held_words.push((&row.tag, why.clone()));
            spared.push((row, why));
        } else {
            let why = if words.is_empty() {
                NO_REASON.to_owned()
            } else {
                words.join("+")
            };
            spared.push((row, why));
        }
    }
    // A spared entry which conflicts with one still queued would only be refused again: its
    // chains wait for that one. Asked before anything is written, like the reasons.
    let held = if spared.is_empty() {
        String::new()
    } else {
        blocked_by(&git, cfg, &refs, &spared, &read(&state.join("members")))?
    };
    // A queue which writes no reasons must not get a red change for ever: without a word an
    // entry which conflicts with nothing counts once, and never as surely its chains' fault.
    let mut unsure = Vec::new();
    for (row, _) in spared.iter().filter(|(_, why)| why == NO_REASON) {
        let waits = read(&state.join("members")).lines().any(|line| {
            let mut f = line.split('\t');
            f.next() == Some(row.tag.as_str())
                && f.next()
                    .is_some_and(|name| held.lines().any(|h| h.split('\t').next() == Some(name)))
        });
        if waits {
            continue;
        }
        if git.run_silent(&["cat-file", "-e", &format!("{}^{{commit}}", row.tip)]) != 0 {
            let spec = format!("refs/heads/queue-rejected/{}/{}", cfg.lane, row.tag);
            if retry_step(&cfg.retry, || git.run(&["fetch", "-q", "origin", &spec])) != 0 {
                return Err((1, format!("cannot fetch {spec}")));
            }
        }
        let main = "refs/remotes/origin/main";
        if git.run_silent(&["merge-tree", "--write-tree", main, &row.tip]) == 0 {
            unsure.push(&row.tag);
        }
    }
    // Settling a round again after a half-written one must not count its failures twice.
    let origin = format!("settle:{round}");
    let fails: String = read(&state.join("fails"))
        .lines()
        .filter(|line| {
            let o = line.split('\t').nth(3).unwrap_or("");
            o != origin && !o.starts_with(&format!("{origin}:"))
        })
        .map(|line| format!("{line}\n"))
        .collect();
    write(replace(&state.join("fails"), &fails))?;
    let members = read(&state.join("members"));
    let once: Vec<&str> = unsure.iter().map(|tag| tag.as_str()).collect();
    let sure = at_fault.into_iter().map(|tag| (tag, true));
    for (tag, sure) in sure.chain(unsure.into_iter().map(|tag| (tag, false))) {
        let chains: Vec<(String, String)> = members
            .lines()
            .filter_map(|line| {
                let mut f = line.split('\t');
                (f.next() == Some(tag.as_str()))
                    .then(|| Some((f.next()?.to_owned(), f.next()?.to_owned())))
                    .flatten()
            })
            .collect();
        write(record_failure(state, &chains, sure, &origin))?;
    }
    // Held by word: weight two whatever the bundle, so the tip is set aside until it
    // changes. The word the queue wrote rides in the origin, so the reason is kept
    // and printed as itself, never as "red twice". The explicit retry for a held tip
    // is `cidq qbatch --retry <name>…`: it clears the chain's `fails` lines and takes
    // it out of `skip`; pushing the same tip again never lifts the hold.
    for (tag, word) in held_words {
        let chains: Vec<(String, String)> = members
            .lines()
            .filter_map(|line| {
                let mut f = line.split('\t');
                (f.next() == Some(tag.as_str()))
                    .then(|| Some((f.next()?.to_owned(), f.next()?.to_owned())))
                    .flatten()
            })
            .collect();
        let at = format!("{origin}:{word}");
        write(record_failure_held(state, &chains, true, true, &at))?;
    }
    if !held.is_empty() {
        write(append_text(&state.join("held"), &held))?;
    }
    write(replace(&state.join("sent"), &sent))?;
    write(append_text(&state.join("settled"), &format!("{round}\n")))?;
    let mut line = format!(
        "round {round}: {} entries landed, {} rejected",
        landed.len(),
        rejected.len()
    );
    let each: Vec<String> = spared
        .iter()
        .filter(|(row, _)| !once.contains(&row.tag.as_str()))
        .map(|(row, why)| format!("{} ({why})", row.tag))
        .collect();
    if !each.is_empty() {
        line.push_str(&format!(", counted against nobody: {}", each.join(" ")));
    }
    if !once.is_empty() {
        line.push_str(&format!(", counted once ({NO_REASON}): {}", once.join(" ")));
    }
    Ok(line)
}

/// Said of a rejection whose reason the queue did not write.
const NO_REASON: &str = "no reason written";

/// Every queued entry, of every lane.
const QUEUED: &str = "refs/heads/queue/*";

/// The `held` lines of the spared entries: for every queued entry one of them conflicts with,
/// in a file that entry itself changes, a line for each chain of the spared one.
fn blocked_by(
    git: &Git,
    cfg: &SettleConfig,
    refs: &HashMap<&str, &str>,
    spared: &[(&Row, String)],
    members: &str,
) -> Result<String, (i32, String)> {
    let mut others: Vec<(&str, &str)> = refs
        .iter()
        .filter(|(name, _)| name.starts_with("refs/heads/queue/"))
        .map(|(name, sha)| (*name, *sha))
        .collect();
    others.sort_unstable();
    let mut held = String::new();
    if others.is_empty() {
        return Ok(held);
    }
    let fetch = |spec: &str| -> Result<(), (i32, String)> {
        if retry_step(&cfg.retry, || git.run(&["fetch", "-q", "origin", spec])) != 0 {
            return Err((1, format!("cannot fetch {spec}")));
        }
        Ok(())
    };
    fetch("+refs/heads/queue/*:refs/remotes/origin/queue/*")?;
    for (row, _) in spared {
        // The work checkout may have been made anew since the round.
        if git.run_silent(&["cat-file", "-e", &format!("{}^{{commit}}", row.tip)]) != 0 {
            fetch(&format!(
                "refs/heads/queue-rejected/{}/{}",
                cfg.lane, row.tag
            ))?;
        }
        for (name, sha) in others.iter().filter(|(_, sha)| *sha != row.tip) {
            // Exit 1 is a conflict: the tree, then one line for each conflicted file.
            let (code, merged) = git.capture(&[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                &row.tip,
                sha,
            ]);
            if code != 1 {
                continue;
            }
            let range = format!("refs/remotes/origin/main...{sha}");
            let (code, changed) = git.capture(&["diff", "--name-only", &range]);
            if code != 0 {
                return Err((1, format!("cannot read what {name} changes")));
            }
            let changed: HashSet<&str> = changed.lines().collect();
            let files: Vec<&str> = merged
                .lines()
                .skip(1)
                .filter(|file| changed.contains(file))
                .collect();
            if files.is_empty() {
                continue;
            }
            let chains = members.lines().filter_map(|line| {
                let mut f = line.split('\t');
                (f.next() == Some(row.tag.as_str()))
                    .then(|| Some((f.next()?, f.next()?)))
                    .flatten()
            });
            for (chain, tip) in chains {
                held.push_str(&format!(
                    "{chain}\t{tip}\t{name}\t{sha}\t{}\n",
                    files.join("\t")
                ));
            }
        }
    }
    Ok(held)
}

/// A chain which waits for a queued entry.
pub(crate) struct Held {
    pub(crate) name: String,
    pub(crate) tip: String,
    pub(crate) entry: String,
    pub(crate) files: Vec<String>,
}

/// The chains still waiting: the entry each waits for is queued as it was. What has landed or
/// left is dropped from the record. `Err` when the queue cannot be listed or the record written.
pub(crate) fn still_held(git: &Git, state: &Path, retries: &Retry) -> Result<Vec<Held>, String> {
    let path = state.join("held");
    let record = read(&path);
    if record.is_empty() {
        return Ok(Vec::new());
    }
    let mut listing = String::new();
    if retry_step(retries, || {
        let (code, out) = git.capture(&["ls-remote", "origin", QUEUED]);
        listing = out;
        code
    }) != 0
    {
        return Err("cannot list the queue's refs".to_owned());
    }
    let queued: HashSet<(&str, &str)> = listing
        .lines()
        .filter_map(|l| l.split_once('\t').map(|(sha, name)| (name, sha)))
        .collect();
    let (mut kept, mut held) = (String::new(), Vec::new());
    for line in record.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let [name, tip, entry, sha, files @ ..] = fields.as_slice() else {
            continue;
        };
        if queued.contains(&(*entry, *sha)) {
            kept.push_str(line);
            kept.push('\n');
            held.push(Held {
                name: (*name).to_owned(),
                tip: (*tip).to_owned(),
                entry: (*entry).to_owned(),
                files: files.iter().map(|f| (*f).to_owned()).collect(),
            });
        }
    }
    if !replace(&path, &kept) {
        return Err(format!("cannot write {}", path.display()));
    }
    Ok(held)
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
