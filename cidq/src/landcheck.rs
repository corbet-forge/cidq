//! The lander's own look at what it is about to push. The batch's checks run from the batch's own tree, so a ref may edit the
//! check that judges it; this look takes its rules from MAIN's version, never from the batch, and is made by the lander.
//!
//! Three rules over `main..<sha>`:
//! 1. `verifysig present` with main's rules file: every commit that is no merge is signed or exempt;
//! 2. a commit without a signature, merges included, changes by itself only the paths main's list allows it. A merge's own
//!    changes are what differs from the automatic merge of its parents, and the paths that merge leaves conflicted.
//!
//! 3. every signature verifies against the public keys the forge holds for the signer, fetched by [`signers`] from the address
//!    of the program's own settings. Only SSH signatures are accepted.
use crate::gitproc::{code_of, Git};
use cidf::http::{Http, Method, Request};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where main keeps the two rule files, as paths in its tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    /// `QUEUE_LAND_SIGNATURE_RULES`: the rules file of `verifysig present`.
    pub signatures: String,
    /// `QUEUE_LAND_UNSIGNED_PATHS`: what a commit without a signature may change.
    pub unsigned_paths: String,
    /// `QUEUE_LAND_SIGNER_KEYS_URL`: where the signer's public keys are read from (the forge's `<user>.keys`).
    pub signer_keys_url: String,
    /// The `verifysig` to run; the program found on the `PATH` but for the tests.
    pub program: String,
}

/// Read the public keys at `url` and write them into `work` as an allowed-signers file. Anything but a list of at
/// least one key, one per line, is an error: then nothing is known about any signature.
pub fn signers(http: &dyn Http, url: &str, work: &Path) -> Result<PathBuf, String> {
    let answer = http
        .send(&Request {
            method: Method::Get,
            url: url.to_owned(),
            headers: Vec::new(),
            body: None,
        })
        .map_err(|e| format!("the signer's keys cannot be read from {url}: {e}"))?;
    if answer.status != 200 {
        return Err(format!(
            "the signer's keys cannot be read from {url}: the answer is {}",
            answer.status
        ));
    }
    let text = String::from_utf8(answer.body)
        .map_err(|_| format!("{url} does not hold a list of keys"))?;
    let (mut keys, mut allowed) = (String::new(), String::new());
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut words = line.split_whitespace();
        let (Some(kind), Some(key)) = (words.next(), words.next()) else {
            return Err(format!("{url} does not hold a list of keys"));
        };
        if !["ssh-", "ecdsa-", "sk-"]
            .iter()
            .any(|p| kind.starts_with(p))
        {
            return Err(format!("{url} does not hold a list of keys"));
        }
        keys.push_str(&format!("{kind} {key}\n"));
        allowed.push_str(&format!("signer {kind} {key}\n"));
    }
    if keys.is_empty() {
        return Err(format!("the list of keys at {url} is empty"));
    }
    let listed = work.join("signer-keys");
    let file = work.join("allowed-signers");
    std::fs::write(&listed, keys)
        .and_then(|()| std::fs::write(&file, allowed))
        .map_err(|e| format!("cannot write the signer's keys: {e}"))?;
    // the keys parse, and the program which verifies with them is there: else no signature could be judged
    match Command::new("ssh-keygen")
        .arg("-lf")
        .arg(&listed)
        .stdout(std::process::Stdio::null())
        .status()
    {
        Ok(status) if status.success() => Ok(file),
        _ => Err(format!(
            "ssh-keygen cannot be run or does not take the keys of {url}"
        )),
    }
}

/// Why the signature of `commit` does not count, or `None`. Git is asked without the machine's and the account's
/// configuration.
fn bad_signature(
    git: &Git,
    commit: &str,
    object: &str,
    allowed_signers: &Path,
) -> Result<Option<String>, String> {
    let header = object
        .lines()
        .take_while(|l| !l.is_empty())
        .find_map(|l| l.strip_prefix("gpgsig "));
    match header {
        Some("-----BEGIN SSH SIGNATURE-----") => {}
        Some("-----BEGIN PGP SIGNATURE-----") => {
            return Ok(Some(format!(
                "{commit} is signed with OpenPGP, which is not accepted"
            )))
        }
        _ => {
            return Ok(Some(format!(
                "{commit} carries a signature which cannot be verified"
            )))
        }
    }
    let git = git
        .clone()
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    let allowed = format!("gpg.ssh.allowedSignersFile={}", allowed_signers.display());
    let (code, out) = git.capture(&[
        "--no-replace-objects",
        "-c",
        &allowed,
        "-c",
        "gpg.ssh.program=ssh-keygen",
        "-c",
        "gpg.ssh.revocationFile=/dev/null",
        "log",
        "-1",
        "--no-show-signature",
        "--format=%G?",
        commit,
    ]);
    // git which fails says nothing about the signature
    if code != 0 {
        return Err(format!("git log ended with {code} on the signature"));
    }
    Ok((out.trim() != "G")
        .then(|| format!("{commit} is signed, but not verifiably with a key of the signer")))
}

/// What a commit without a signature may change: a merge, or a commit carrying the trailer line.
#[derive(Debug, Default, PartialEq, Eq)]
struct Allowed {
    merge: Vec<String>,
    trailers: BTreeMap<String, Vec<String>>,
}

fn paths_of(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|p| p.as_str().filter(|p| !p.is_empty()).map(str::to_owned))
        .collect()
}

impl Allowed {
    /// `{"merge": [path...], "trailers": {"Key: value": [path...]}}`; a path ending in `/` allows everything below it.
    fn parse(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        let mut allowed = Self::default();
        for (key, entry) in value.as_object()? {
            match key.as_str() {
                "merge" => allowed.merge = paths_of(entry)?,
                "trailers" => {
                    for (line, paths) in entry.as_object()? {
                        allowed.trailers.insert(line.clone(), paths_of(paths)?);
                    }
                }
                _ => return None,
            }
        }
        Some(allowed)
    }
}

fn covers(entries: &[&String], path: &str) -> bool {
    entries
        .iter()
        .any(|e| *e == path || (e.ends_with('/') && path.starts_with(e.as_str())))
}

/// Git's answer, or the words of what could not be asked.
fn ask(git: &Git, args: &[&str]) -> Result<String, String> {
    match git.capture(args) {
        (0, out) => Ok(out),
        (code, _) => Err(format!("git {} ended with {code}", args[0])),
    }
}

/// The paths a commit changes by itself.
fn own_changes(git: &Git, commit: &str, parents: &[&str]) -> Result<BTreeSet<String>, String> {
    let mut paths = BTreeSet::new();
    let mut base = parents[0].to_owned();
    if let [first, second] = parents {
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            first,
            second,
        ];
        let (code, out) = git.capture(&args);
        // 1 is a merge with conflicts: the tree comes first, the conflicted paths after it.
        if code > 1 {
            return Err(format!("git merge-tree ended with {code}"));
        }
        let mut fields = out.split('\0').filter(|f| !f.is_empty());
        base = fields
            .next()
            .ok_or("git merge-tree said nothing")?
            .to_owned();
        paths.extend(fields.map(str::to_owned));
    }
    let diff = ask(
        git,
        &["diff", "--name-only", "--no-renames", "-z", &base, commit],
    )?;
    paths.extend(
        diff.split('\0')
            .filter(|f| !f.is_empty())
            .map(str::to_owned),
    );
    Ok(paths)
}

/// Whether the commit object carries a signature header.
fn signed(object: &str) -> bool {
    object
        .lines()
        .take_while(|l| !l.is_empty())
        .any(|l| l.starts_with("gpgsig"))
}

/// Why `commit` may not land as it is, or `None`.
fn refusal(
    git: &Git,
    commit: &str,
    allowed: &Allowed,
    list: &str,
    allowed_signers: &Path,
) -> Result<Option<String>, String> {
    let object = ask(git, &["cat-file", "commit", commit])?;
    if signed(&object) {
        return bad_signature(git, commit, &object, allowed_signers);
    }
    let parents: Vec<&str> = object
        .lines()
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.strip_prefix("parent "))
        .collect();
    if parents.is_empty() || parents.len() > 2 {
        return Ok(Some(format!(
            "{commit} is unsigned and has {} parents",
            parents.len()
        )));
    }
    let may: Vec<&String> = if parents.len() == 2 {
        allowed.merge.iter().collect()
    } else {
        let trailers = ask(
            git,
            &[
                "log",
                "-1",
                "--format=%(trailers:only=true,unfold=true)",
                commit,
            ],
        )?;
        trailers
            .lines()
            .filter_map(|line| allowed.trailers.get(line.trim_end()))
            .flatten()
            .collect()
    };
    let outside: Vec<String> = own_changes(git, commit, &parents)?
        .into_iter()
        .filter(|p| !covers(&may, p))
        .collect();
    if outside.is_empty() {
        return Ok(None);
    }
    let shown = outside
        .iter()
        .take(5)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Some(format!(
        "{commit} is unsigned and changes {} path(s) nobody may change unsigned (not in {list}): {shown}",
        outside.len()
    )))
}

/// Why a range may not be pushed.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The look could not be made: nothing is known about the commits.
    Cannot(String),
    /// The commits may not land; one reason each.
    Commits(Vec<String>),
}

/// Judge `base..sha` in the repository `repo`, with both rule files of `base`; `work` takes the rule file handed to
/// `verifysig`. `Ok` is the number of commits looked at. What cannot be asked refuses.
pub fn check(
    git: &Git,
    repo: &Path,
    work: &Path,
    base: &str,
    sha: &str,
    rules: &Rules,
    allowed_signers: &Path,
) -> Result<usize, Refused> {
    let show = |path: &str| {
        ask(git, &["show", &format!("{base}:{path}")])
            .map_err(|_| Refused::Cannot(format!("{path} cannot be read from main")))
    };
    let signatures = show(&rules.signatures)?;
    let allowed = Allowed::parse(&show(&rules.unsigned_paths)?).ok_or_else(|| {
        Refused::Cannot(format!(
            "{} of main is not a list of paths a commit may change unsigned",
            rules.unsigned_paths
        ))
    })?;
    let file = work.join("signature-rules.toml");
    std::fs::write(&file, signatures)
        .map_err(|e| Refused::Cannot(format!("cannot write the rules: {e}")))?;
    let verifysig = |range: &str| {
        Command::new(&rules.program)
            .arg("present")
            .arg("--repo")
            .arg(repo)
            .arg("--rules")
            .arg(&file)
            .arg(range)
            .status()
            .map(code_of)
    };
    // `verifysig` ends with 1 for rules it cannot read as for a commit it refuses: an empty range tells them apart
    match verifysig(&format!("{base}..{base}")) {
        Ok(0) => {}
        Ok(code) => {
            return Err(Refused::Cannot(format!(
                "verifysig present ended with {code} on an empty range: {} of main or the repository cannot be read",
                rules.signatures
            )))
        }
        Err(e) => return Err(Refused::Cannot(format!("verifysig cannot be run: {e}"))),
    }
    let range = format!("{base}..{sha}");
    let present = match verifysig(&range) {
        Ok(0) => None,
        Ok(1) => Some(format!("verifysig present refused {range}")),
        Ok(code) => {
            return Err(Refused::Cannot(format!(
                "verifysig present ended with {code} on {range}"
            )))
        }
        Err(e) => return Err(Refused::Cannot(format!("verifysig cannot be run: {e}"))),
    };
    let list = ask(git, &["rev-list", "--reverse", &range]).map_err(Refused::Cannot)?;
    let mut refused: Vec<String> = present.into_iter().collect();
    for commit in list.lines() {
        match refusal(
            git,
            commit,
            &allowed,
            &rules.unsigned_paths,
            allowed_signers,
        ) {
            Ok(None) => {}
            Ok(Some(why)) => refused.push(why),
            Err(why) => return Err(Refused::Cannot(format!("{commit}: {why}"))),
        }
    }
    if refused.is_empty() {
        Ok(list.lines().count())
    } else {
        Err(Refused::Commits(refused))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_takes_merge_and_trailer_paths_and_nothing_else() {
        let allowed = Allowed::parse(r#"{"merge":["a"],"trailers":{"K: v":["d/"]}}"#).unwrap();
        assert_eq!(allowed.merge, ["a"]);
        assert_eq!(allowed.trailers["K: v"], ["d/"]);
        for bad in [
            "",
            "[]",
            r#"{"merg":[]}"#,
            r#"{"merge":[""]}"#,
            r#"{"merge":"a"}"#,
        ] {
            assert_eq!(Allowed::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_path_is_covered_by_its_name_or_by_a_folder_above_it() {
        let (file, folder) = ("a/b".to_owned(), "g/".to_owned());
        let entries = [&file, &folder];
        assert!(covers(&entries, "a/b") && covers(&entries, "g/h/i"));
        assert!(!covers(&entries, "a/bc") && !covers(&entries, "a") && !covers(&entries, "gh"));
    }

    #[test]
    fn a_signature_is_a_header_not_a_word_of_the_message() {
        assert!(signed("tree t\ngpgsig -----BEGIN\n x\n\nmsg\n"));
        assert!(signed("tree t\ngpgsig-sha256 x\n\nmsg\n"));
        assert!(!signed("tree t\n\ngpgsig in the message\n"));
    }
}
