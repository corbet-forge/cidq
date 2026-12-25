//! What the queue has to know of a workflow file. The file is read line by line, not as YAML: only the few keys below
//! matter, and what cannot be made out counts as not there.
use crate::gitproc::Git;
use regex::Regex;

/// The folders the forge reads workflows from, in its order.
pub const DIRS: [&str; 3] = [
    ".forgejo/workflows",
    ".gitea/workflows",
    ".github/workflows",
];

/// Words in a commit's message for which the forge starts nothing on a push (its default `SKIP_WORKFLOW_STRINGS`).
const SKIP: [&str; 5] = [
    "[skip ci]",
    "[ci skip]",
    "[no ci]",
    "[skip actions]",
    "[actions skip]",
];

/// The workflow file `name` at the commit `rev`.
pub fn read(git: &Git, rev: &str, name: &str) -> Option<String> {
    DIRS.iter().find_map(|dir| {
        let (code, text) = git.capture(&["show", &format!("{rev}:{dir}/{name}")]);
        (code == 0).then_some(text)
    })
}

/// Whether the push which made `rev` main starts the workflow `name`, by what the file declares: only then can main
/// ever show a run of it.
pub fn main_starts(git: &Git, rev: &str, name: &str) -> bool {
    let (_, message) = git.capture(&["log", "-1", "--format=%B", rev]);
    !SKIP.iter().any(|word| message.contains(word))
        && read(git, rev, name).is_some_and(|text| starts_on_push_to_main(&text))
}

/// The lines which say something, with their indentation and without comments.
type Lines<'a> = Vec<(usize, &'a str)>;

fn lines(text: &str) -> Lines<'_> {
    text.lines()
        .map(|l| l.split(" #").next().unwrap_or(l).trim_end())
        .map(|l| (l.len() - l.trim_start().len(), l.trim_start()))
        .filter(|(_, l)| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// What stands at `key` in the outermost level of `lines`: beside it, and below it.
fn child<'a>(lines: &[(usize, &'a str)], key: &str) -> Option<(&'a str, Lines<'a>)> {
    let level = lines.first()?.0;
    let at = lines.iter().position(|(indent, l)| {
        *indent == level
            && l.split_once(':')
                .is_some_and(|(k, _)| k.trim_matches(['"', '\'']) == key)
    })?;
    let beside = lines[at].1.split_once(':')?.1.trim();
    let below = lines[at + 1..]
        .iter()
        .take_while(|(indent, l)| *indent > level || (*indent == level && l.starts_with("- ")))
        .copied()
        .collect();
    Some((beside, below))
}

/// The words of a list, written beside its key or below it.
fn words((beside, below): (&str, Lines)) -> Vec<String> {
    let mut found: Vec<String> = beside
        .split(['[', ']', '{', '}', ',', ' ', ':'])
        .chain(below.iter().filter_map(|(_, l)| l.strip_prefix("- ")))
        .map(|w| w.trim().trim_matches(['"', '\'']).to_owned())
        .collect();
    found.retain(|w| !w.is_empty());
    found
}

/// Whether the last of the branch patterns which fits `main` lets it in.
fn takes_main(patterns: &[String]) -> bool {
    patterns.iter().fold(false, |taken, pattern| {
        let (wanted, glob) = match pattern.strip_prefix('!') {
            Some(rest) => (false, rest),
            None => (true, pattern.as_str()),
        };
        let expression = regex::escape(glob)
            .replace(r"\*\*", ".*")
            .replace(r"\*", "[^/]*");
        match Regex::new(&format!("^{expression}$")) {
            Ok(fits) if fits.is_match("main") => wanted,
            _ => taken,
        }
    })
}

fn starts_on_push_to_main(text: &str) -> bool {
    let Some(on) = child(&lines(text), "on") else {
        return false;
    };
    let Some((beside, push)) = child(&on.1, "push") else {
        return words(on).iter().any(|w| w == "push");
    };
    if !beside.is_empty() {
        // `push: {branches: [main]}`: no patterns are read out of it, only whether main is named
        return words((beside, Vec::new())).iter().any(|w| w == "main") || beside == "{}";
    }
    // With a filter on paths a push may start nothing.
    if ["paths", "paths-ignore"]
        .iter()
        .any(|k| child(&push, k).is_some())
    {
        return false;
    }
    if let Some(branches) = child(&push, "branches") {
        return takes_main(&words(branches));
    }
    if let Some(ignored) = child(&push, "branches-ignore") {
        return !takes_main(&words(ignored));
    }
    // With tags alone no branch starts it.
    !["tags", "tags-ignore"]
        .iter()
        .any(|k| child(&push, k).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workflow_says_whether_a_push_to_main_starts_it() {
        for on in [
            "on: push",
            "'on': [push, pull_request]",
            "on:\n  - pull_request\n  - push",
            "on:\n- push",
            "on:\n  pull_request:\n  push:\n",
            "on:\n  push:\n    branches: [main] # the one\n  workflow_dispatch:",
            "on:\n  push:\n    branches:\n    - 'v*'\n    - 'm*'",
            "on:\n  push:\n    branches:\n      - '**'\n",
            "on:\n  push:\n    branches-ignore: ['queue-batch/**']",
            "on:\n  push: {branches: [main]}",
        ] {
            assert!(
                starts_on_push_to_main(&format!("name: x\n{on}\njobs:\n  a:\n")),
                "{on}"
            );
        }
        for on in [
            "on: workflow_dispatch",
            "on: [pull_request]",
            "on:\n  workflow_dispatch:\n    inputs:\n      push:\n",
            "on:\n  push:\n    branches: ['queue-batch/**']",
            "on:\n  push:\n    branches: ['**', '!main']",
            "on:\n  push:\n    branches-ignore: [main]",
            "on:\n  push:\n    tags: ['v*']",
            "on:\n  push:\n    paths: ['docs/**']",
            "# on: push",
            "",
        ] {
            assert!(
                !starts_on_push_to_main(&format!("name: x\n{on}\njobs:\n  push:\n")),
                "{on}"
            );
        }
    }
}
