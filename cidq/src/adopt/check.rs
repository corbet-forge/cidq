//! The strict look at what a proposal would put on main: the difference between main and the merged tree, which is exactly
//! what gets committed.
use super::rules::{step, Backup, Image, Rules};
use super::state;
use crate::gitproc::Git;
use regex::Regex;
use std::collections::BTreeSet;

/// What a proposal changes, once it passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The tree to commit.
    pub tree: String,
    pub files: Vec<String>,
    /// What moved, as (app, old image, new image).
    pub moved: BTreeSet<(String, Image, Image)>,
    /// The changed files that hold a CronJob: accepted is all that can be seen of it now.
    pub cronjobs: Vec<String>,
}

/// The app of a path: the directory below the root.
pub fn app_of<'a>(root: &str, path: &'a str) -> Option<&'a str> {
    let (app, rest) = path.strip_prefix(root)?.split_once('/')?;
    (!rest.is_empty()).then_some(app)
}

fn blob(git: &Git, tree: &str, path: &str) -> Result<String, String> {
    let (rc, text) = git.capture(&["cat-file", "blob", &format!("{tree}:{path}")]);
    if rc != 0 {
        return Err(format!("{path}: cannot be read"));
    }
    // The capture replaces bytes that are not UTF-8, and two different ones would compare equal.
    if text.contains('\u{FFFD}') {
        return Err(format!("{path}: not plain text"));
    }
    Ok(text)
}

/// A file below a directory of secrets, or one whose name says it holds a secret or a key. A name that only mentions
/// secrets (the manifests of a secrets operator) is judged by its content and its lines like any other.
fn secret_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let (dirs, file) = lower.rsplit_once('/').unwrap_or(("", &lower));
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    dirs.split('/').any(|d| d == "secret" || d == "secrets")
        || file.contains("sops")
        || file.contains("signers")
        || ["secret", "secrets", "key", "keys"].contains(&stem)
        || [".enc", ".secret", ".secrets", "-secret", ".key", "-key"]
            .iter()
            .any(|end| stem.ends_with(end))
}

/// The pairs of images of one file whose every changed line is an image line with nothing else changed on it.
fn image_lines(path: &str, old: &str, new: &str) -> Result<Vec<(Image, Image)>, String> {
    let line =
        Regex::new(r"^(\s*(?:-\s+)?image:\s+)([^\s#]+)(\s*(?:#.*)?)$").expect("a fixed expression");
    let old: Vec<&str> = old.split('\n').collect();
    let new: Vec<&str> = new.split('\n').collect();
    if old.len() != new.len() {
        return Err(format!("{path}: lines were added or removed"));
    }
    let mut pairs = Vec::new();
    for (n, (a, b)) in old.iter().zip(&new).enumerate() {
        if a == b {
            continue;
        }
        let refuse = || format!("{path}:{}: a change outside an image line", n + 1);
        let (ca, cb) = (
            line.captures(a).ok_or_else(refuse)?,
            line.captures(b).ok_or_else(refuse)?,
        );
        if ca[1] != cb[1] || ca[3] != cb[3] {
            return Err(refuse());
        }
        let parse = |t: &str| {
            Image::parse(t)
                .ok_or_else(|| format!("{path}:{}: not an image with tag and digest", n + 1))
        };
        pairs.push((parse(&ca[2])?, parse(&cb[2])?));
    }
    Ok(pairs)
}

/// What a cluster can be asked about once applied: Flux waits for the rollout of these.
const KINDS: [&str; 5] = ["Deployment", "StatefulSet", "DaemonSet", "CronJob", "Job"];

/// The kinds of the documents of `new` that hold a changed line.
fn changed_kinds(path: &str, old: &str, new: &str) -> Result<BTreeSet<String>, String> {
    let mut kinds = BTreeSet::new();
    let (mut kind, mut changed) = (String::new(), false);
    let mut end = |kind: &mut String, changed: &mut bool| {
        let found = std::mem::take(kind);
        if std::mem::take(changed) {
            if !KINDS.contains(&found.as_str()) {
                return Err(format!(
                    "{path}: an image of a {}: Flux cannot tell whether it runs",
                    if found.is_empty() {
                        "document without a kind"
                    } else {
                        &found
                    }
                ));
            }
            kinds.insert(found);
        }
        Ok(())
    };
    for (a, b) in old.split('\n').zip(new.split('\n')) {
        if b.trim_end() == "---" {
            end(&mut kind, &mut changed)?;
        }
        if let Some(k) = b.strip_prefix("kind:") {
            kind = k.trim().to_owned();
        }
        changed |= a != b;
    }
    end(&mut kind, &mut changed)?;
    Ok(kinds)
}

/// Whether this file on main held `reference` more often before than now: it was taken back. Counted, because the same image
/// can stand in a file twice, at two versions. The update bot's merge step
/// (merge-green) holds circles by the whole blob, because it sees any file; here every changed line is an image line, so the
/// image reference is compared, which also holds when other lines changed since.
fn taken_back(
    git: &Git,
    main: &str,
    path: &str,
    now: &str,
    reference: &str,
) -> Result<bool, String> {
    let pick = format!("-S{reference}");
    let (rc, found) = git.capture(&["log", "--format=%H", &pick, main, "--", path]);
    if rc != 0 {
        return Err(format!("{path}: cannot read the history"));
    }
    let count = |text: &str| text.matches(reference).count();
    for sha in found.lines() {
        // The file may not be there after the commit that removed it.
        let (rc, then) = git.capture(&["cat-file", "blob", &format!("{sha}:{path}")]);
        if rc == 0 && count(&then) > count(now) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Merge `head` into `main` without a working tree and judge the result against `main`.
pub fn check(git: &Git, rules: &Rules, main: &str, head: &str) -> Result<Change, String> {
    let (rc, merged) = git.capture(&["merge-tree", "--write-tree", "--no-messages", main, head]);
    if rc != 0 {
        return Err("does not merge into main".into());
    }
    let tree = merged.trim().to_owned();
    let (rc, raw) = git.capture(&[
        "diff",
        "--raw",
        "-z",
        "--no-renames",
        "--no-abbrev",
        main,
        &tree,
    ]);
    if rc != 0 {
        return Err("cannot compare with main".into());
    }
    let mut fields = raw.split('\0');
    let mut files = Vec::new();
    let mut touched: Option<String> = None;
    // Every step is kept: two files may arrive at one image from different ones.
    let mut moved = BTreeSet::new();
    let mut cronjobs = Vec::new();
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        let m: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let plain = m.len() == 5 && m[0] == "100644" && m[1] == "100644" && m[4] == "M";
        if !plain {
            return Err(format!("{path}: a file added, removed or of another kind"));
        }
        if secret_path(path) {
            return Err(format!("{path}: a key or secret file"));
        }
        let lower = path.to_ascii_lowercase();
        if !(lower.ends_with(".yaml") || lower.ends_with(".yml"))
            || app_of(&rules.root, path).is_none()
        {
            return Err(format!("{path}: not a manifest below {}", rules.root));
        }
        let (old, new) = (blob(git, main, path)?, blob(git, &tree, path)?);
        if new.contains("ENC[") || new.lines().any(|l| l.starts_with("sops:")) {
            return Err(format!("{path}: a key or secret file"));
        }
        if new.starts_with("# GENERATED") {
            return Err(format!("{path}: a generated file"));
        }
        let app = app_of(&rules.root, path).unwrap_or_default().to_owned();
        if let Some(first) = &touched {
            if first != &app {
                return Err(format!(
                    "{path}: changes more than one app ({first} and {app})"
                ));
            }
        } else {
            touched = Some(app.clone());
        }
        let mut accepted: Vec<&str> = rules
            .accepts
            .get(&app)
            .map(|signs| signs.iter().map(String::as_str).collect())
            .unwrap_or_default();
        if matches!(rules.apps.get(&app), Some(Backup::Jobs(_))) {
            accepted.extend(state::ANSWERED_BY_BACKUP);
        }
        if let Some(why) = state::held(git, main, &format!("{}{app}", rules.root), &accepted)? {
            return Err(format!("{path}: it waits for a person: {why}"));
        }
        for (a, b) in image_lines(path, &old, &new)? {
            // A version a person took back stays out however often its tag is built again; with the tag unchanged it is
            // one build of it that was taken back.
            let reference = if a.tag == b.tag {
                format!("{}:{}@{}", b.name, b.tag, b.digest)
            } else {
                format!("{}:{}@", b.name, b.tag)
            };
            if taken_back(git, main, path, &old, &reference)? {
                return Err(format!(
                    "{path}: {}:{} was on main before and was taken back; it waits for a newer one",
                    b.name, b.tag
                ));
            }
            moved.insert((app.clone(), a, b));
        }
        let kinds = changed_kinds(path, &old, &new)?;
        let by_hand = new.lines().any(|l| l.trim() == "type: OnDelete");
        if by_hand && (kinds.contains("StatefulSet") || kinds.contains("DaemonSet")) {
            return Err(format!(
                "{path}: it rolls out only when a person deletes its pods"
            ));
        }
        if kinds.contains("CronJob") {
            cronjobs.push(path.to_owned());
        }
        files.push(path.to_owned());
    }
    if files.is_empty() {
        return Err("changes nothing on main".into());
    }
    for (_, old, new) in &moved {
        step(old, new, &rules.majors)?;
    }
    Ok(Change {
        tree,
        files,
        moved,
        cronjobs,
    })
}
