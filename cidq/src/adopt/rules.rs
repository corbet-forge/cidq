//! The rules of `cidq adopt`: a file of the infra repository, deployed with the unit, never read from the proposal or from
//! the repository it changes.
use regex::Regex;
use std::collections::BTreeMap;

/// One major version the owner lets through, by the image and the exact new tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Major {
    pub image: String,
    pub tag: String,
}

#[derive(Debug, Clone)]
pub struct Rules {
    /// Only files below this directory of the repository may change (with a trailing `/`).
    pub root: String,
    /// Statuses the head of a proposal must hold as `success`.
    pub proposal_contexts: Vec<String>,
    /// Statuses of a proposal that are not judged: the signature check of an unsigned bot commit is red by design.
    pub ignored_contexts: Vec<String>,
    /// Statuses the head of main must hold as `success` before anything is put on it.
    pub main_contexts: Vec<String>,
    /// The most files one proposal may change.
    pub max_files: usize,
    /// The age up to which a backup stamp counts.
    pub max_backup_age_hours: u64,
    /// Every directory below `root` whose images may move by themselves, with the stamp files of its backups (none: the
    /// app holds nothing that needs one). A directory that is not listed never moves by itself.
    pub apps: BTreeMap<String, Vec<String>>,
    pub majors: Vec<Major>,
}

impl Rules {
    /// Parse the file; every key is required except `major`, and an unknown key is an error.
    pub fn parse(text: &str) -> Result<Self, String> {
        let table: toml::Table = text.parse().map_err(|e| format!("rules: {e}"))?;
        const KEYS: [&str; 8] = [
            "root",
            "proposal_contexts",
            "ignored_contexts",
            "main_contexts",
            "max_files",
            "max_backup_age_hours",
            "apps",
            "major",
        ];
        if let Some(k) = table.keys().find(|k| !KEYS.contains(&k.as_str())) {
            return Err(format!("rules: unknown key {k}"));
        }
        let strings = |v: Option<&toml::Value>, what: &str| -> Result<Vec<String>, String> {
            v.and_then(toml::Value::as_array)
                .and_then(|a| a.iter().map(|x| x.as_str().map(str::to_owned)).collect())
                .ok_or_else(|| format!("rules: {what} must be a list of strings"))
        };
        let number = |key: &str| -> Result<u64, String> {
            table
                .get(key)
                .and_then(toml::Value::as_integer)
                .and_then(|n| u64::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("rules: {key} must be a positive number"))
        };
        let root = table
            .get("root")
            .and_then(toml::Value::as_str)
            .filter(|r| r.ends_with('/') && r.len() > 1)
            .ok_or("rules: root must be a directory ending in /")?
            .to_owned();
        let mut apps = BTreeMap::new();
        let listed = table
            .get("apps")
            .and_then(toml::Value::as_table)
            .ok_or("rules: apps must be a table")?;
        for (name, stamps) in listed {
            apps.insert(name.clone(), strings(Some(stamps), name)?);
        }
        let mut majors = Vec::new();
        for m in table
            .get("major")
            .and_then(toml::Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let get = |k: &str| {
                m.get(k)
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| format!("rules: major needs {k}"))
            };
            majors.push(Major {
                image: get("image")?,
                tag: get("tag")?,
            });
        }
        let proposal_contexts = strings(table.get("proposal_contexts"), "proposal_contexts")?;
        let main_contexts = strings(table.get("main_contexts"), "main_contexts")?;
        if proposal_contexts.is_empty() || main_contexts.is_empty() {
            return Err(
                "rules: an empty list of required statuses would let anything through".into(),
            );
        }
        Ok(Self {
            root,
            proposal_contexts,
            ignored_contexts: strings(table.get("ignored_contexts"), "ignored_contexts")?,
            main_contexts,
            max_files: usize::try_from(number("max_files")?).map_err(|e| e.to_string())?,
            max_backup_age_hours: number("max_backup_age_hours")?,
            apps,
            majors,
        })
    }
}

/// One image reference with a tag and a digest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Image {
    pub name: String,
    pub tag: String,
    pub digest: String,
}

impl Image {
    /// `name:tag@sha256:<64 hex>`; anything else (no tag, no digest, quotes) is `None`.
    pub fn parse(text: &str) -> Option<Self> {
        let re = Regex::new(
            r"^([a-z0-9][a-z0-9._-]*(?::[0-9]+)?(?:/[a-z0-9][a-z0-9._-]*)*):([A-Za-z0-9_][A-Za-z0-9._-]*)@(sha256:[0-9a-f]{64})$",
        )
        .expect("a fixed expression");
        let c = re.captures(text)?;
        Some(Self {
            name: c[1].to_owned(),
            tag: c[2].to_owned(),
            digest: c[3].to_owned(),
        })
    }
}

/// A tag as its version numbers and its shape: `v1.2.3-alpine3.24` is `[1, 2, 3]` and `v-alpine#.#`.
fn version(tag: &str) -> Option<(Vec<u64>, String)> {
    let re = Regex::new(r"^(v?)([0-9]+(?:\.[0-9]+)*)([-_.+].*)?$").expect("a fixed expression");
    let c = re.captures(tag)?;
    let numbers = c[2]
        .split('.')
        .map(|n| n.parse().ok())
        .collect::<Option<Vec<u64>>>()?;
    let digits = Regex::new(r"[0-9]+").expect("a fixed expression");
    let suffix = c.get(3).map_or("", |m| m.as_str());
    Some((
        numbers,
        format!("{}{}", &c[1], digits.replace_all(suffix, "#")),
    ))
}

/// Whether the step from `old` to `new` is one that may happen by itself.
pub fn step(old: &Image, new: &Image, majors: &[Major]) -> Result<(), String> {
    let at = |what: &str| Err(format!("{}: {} to {}: {what}", new.name, old.tag, new.tag));
    if old.name != new.name {
        return Err(format!("another image: {} to {}", old.name, new.name));
    }
    if old.tag == new.tag {
        return if old.digest == new.digest {
            at("nothing changed")
        } else {
            Ok(())
        };
    }
    let (Some((a, shape_a)), Some((b, shape_b))) = (version(&old.tag), version(&new.tag)) else {
        return at("the tag is not a version");
    };
    if shape_a != shape_b {
        return at("another kind of tag");
    }
    // A change of the suffix's numbers alone (a base image step) keeps the version.
    if b < a {
        return at("a step back");
    }
    let let_through = majors
        .iter()
        .any(|m| m.image == new.name && m.tag == new.tag);
    if a[0] != b[0] && !let_through {
        return at("a major version waits for the owner");
    }
    Ok(())
}
