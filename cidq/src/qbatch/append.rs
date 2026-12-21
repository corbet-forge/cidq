//! A conflict in a declared list file that is only two appends to the same end.
//!
//! List files (a release permit, a catalogue) grow at their end, so two reviewed chains that
//! each add a block there conflict although neither changes the other's lines. Git's
//! `merge=union` cannot be used for this: it lines the two blocks up against each other and
//! drops or moves the lines they share (a blank line, a closing `channels = []`). Here the
//! reviewed block is taken whole, as the bytes the commit appended, and put after what the
//! file holds now. Anything that is not exactly that stays a conflict.

use crate::gitproc::Git;
use std::path::Path;

/// What landing the pure append `base -> theirs` on top of `ours` gives, or `None` when this
/// is not a case to resolve: the change is not an append of whole lines, the file kind has
/// no safe append (JSON), the block is not one that stands on its own at the end of a file,
/// or an earlier chain of the same entry already added it. `main` is the file on the main
/// branch; when the block is already there, the answer is `ours` unchanged.
pub(crate) fn result(
    path: &str,
    base: &str,
    theirs: &str,
    ours: &str,
    main: Option<&str>,
) -> Option<String> {
    let suffix = theirs.strip_prefix(base)?;
    let whole_lines = |text: &str| text.is_empty() || text.ends_with('\n');
    if !whole_lines(base) || !whole_lines(ours) || !whole_lines(theirs) {
        return None;
    }
    let block = suffix.trim_matches('\n');
    if block.is_empty() || path.ends_with(".json") {
        return None;
    }
    if path.ends_with(".toml") {
        // Only a block that opens its own table may move: a bare key would join whatever
        // table happens to be last.
        let first = suffix
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))?;
        if !first.starts_with('[') {
            return None;
        }
    } else if suffix
        .lines()
        .any(|l| !l.is_empty() && l.starts_with(char::is_whitespace))
    {
        // An indented line belongs to whatever stands above it.
        return None;
    }
    let had = occurrences(base, block);
    if main.is_some_and(|main| occurrences(main, block) > had) {
        return Some(ours.to_owned());
    }
    if occurrences(ours, block) > had {
        return None;
    }
    if path.ends_with(".toml") && names_clash(ours, suffix)? {
        return None;
    }
    Some(format!("{ours}{suffix}"))
}

/// How often `block`'s lines stand, in order and together, in `text`.
fn occurrences(text: &str, block: &str) -> usize {
    let lines: Vec<&str> = text.lines().collect();
    let want: Vec<&str> = block.lines().collect();
    if want.is_empty() {
        return 0;
    }
    lines.windows(want.len()).filter(|w| *w == want).count()
}

/// Whether a table of an array in `suffix` carries a `name` that a table of the same array
/// in `ours` already has: two chains describing one thing is a conflict, not two entries.
/// `None` when either side does not parse.
fn names_clash(ours: &str, suffix: &str) -> Option<bool> {
    let ours: toml::Table = ours.parse().ok()?;
    let added: toml::Table = suffix.parse().ok()?;
    let names = |value: Option<&toml::Value>| -> Vec<String> {
        value
            .and_then(toml::Value::as_array)
            .map(|array| {
                array
                    .iter()
                    .filter_map(|t| t.get("name")?.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    Some(added.iter().any(|(key, value)| {
        let have = names(ours.get(key));
        names(Some(value)).iter().any(|n| have.contains(n))
    }))
}

/// Resolve the conflicted pick of `commit` when every conflicted path is a list file and each
/// resolves by [`result`]; the resolved files are then staged. `false` changes nothing that
/// the caller's abort does not undo.
pub(crate) fn resolve(
    git: &Git,
    work_dir: &Path,
    commit: &str,
    main: Option<&str>,
    conflicted: &[String],
    lists: &[String],
) -> bool {
    let blob = |rev: &str, path: &str| -> Option<String> {
        let spec = format!("{rev}:{path}");
        if git.run_silent(&["cat-file", "-e", &spec]) != 0 {
            return None;
        }
        let (code, text) = git.capture(&["cat-file", "blob", &spec]);
        // A file that is not text would not come back byte for byte.
        (code == 0 && !text.contains('\u{fffd}')).then_some(text)
    };
    let mut resolved: Vec<(&str, String)> = Vec::new();
    for path in conflicted {
        if !lists.iter().any(|s| path.ends_with(s.as_str())) {
            return false;
        }
        let parent = format!("{commit}^");
        let (Some(base), Some(theirs), Some(ours)) =
            (blob(&parent, path), blob(commit, path), blob("HEAD", path))
        else {
            return false;
        };
        let main = main.and_then(|m| blob(m, path));
        let Some(text) = result(path, &base, &theirs, &ours, main.as_deref()) else {
            return false;
        };
        resolved.push((path, text));
    }
    resolved.iter().all(|(path, text)| {
        std::fs::write(work_dir.join(path), text).is_ok() && git.run(&["add", "--", path]) == 0
    })
}

#[cfg(test)]
mod tests {
    use super::result;

    const BASE: &str = "schema = 1\n\n[[repository]]\nname = \"a\"\nchannels = []\n";

    fn stanza(name: &str) -> String {
        format!("\n[[repository]]\nname = \"{name}\"\nchannels = []\n")
    }

    #[test]
    fn an_appended_stanza_goes_after_what_the_file_holds_now() {
        let theirs = format!("{BASE}{}", stanza("c"));
        let ours = format!("{BASE}{}", stanza("b"));
        assert_eq!(
            result("x.toml", BASE, &theirs, &ours, Some(BASE)),
            Some(format!("{BASE}{}{}", stanza("b"), stanza("c")))
        );
    }

    #[test]
    fn a_block_main_already_took_adds_nothing() {
        let theirs = format!("{BASE}{}", stanza("c"));
        let main = format!("{BASE}{}{}", stanza("c"), stanza("d"));
        assert_eq!(
            result("x.toml", BASE, &theirs, &main, Some(&main)),
            Some(main.clone())
        );
    }

    #[test]
    fn everything_else_stays_a_conflict() {
        let ours = format!("{BASE}{}", stanza("b"));
        let theirs = format!("{BASE}{}", stanza("c"));
        // Added by an earlier chain of the same entry, not by main.
        assert_eq!(result("x.toml", BASE, &theirs, &theirs, Some(BASE)), None);
        // The same name, described differently.
        let other = format!("{BASE}\n[[repository]]\nname = \"b\"\nchannels = [\"x\"]\n");
        assert_eq!(result("x.toml", BASE, &other, &ours, Some(BASE)), None);
        // A key without a table of its own would join the last table.
        let key = format!("{BASE}extra = 1\n");
        assert_eq!(result("x.toml", BASE, &key, &ours, Some(BASE)), None);
        // A change in the middle is no append.
        let edit = BASE.replace("\"a\"", "\"z\"");
        assert_eq!(result("x.toml", BASE, &edit, &ours, Some(BASE)), None);
        // JSON has no end to append to, and an indented line has an owner above it.
        assert_eq!(result("x.json", "a\n", "a\nb\n", "a\nc\n", None), None);
        assert_eq!(
            result("x.yml", "a:\n", "a:\n  - b\n", "a:\nz:\n", None),
            None
        );
        assert_eq!(
            result("x.txt", "a\n", "a\nb\n", "a\nc\n", None),
            Some("a\nc\nb\n".to_owned())
        );
    }
}
