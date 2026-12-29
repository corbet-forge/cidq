//! The rules of `cidq adopt`: a file of the infra repository, deployed with the unit, never read from the proposal or from
//! the repository it changes.
use super::state::SIGNS;
use regex::Regex;
use std::collections::BTreeMap;

/// One backup job: where it writes the time of its last success, and when it is due each day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// A regular file (a link is no stamp) holding the epoch of the last success. A `failed` or `arrived` file of the same name one directory up and
    /// over (`<dir>/failed/<name>`, `<dir>/arrived/<name>`) is a failure and a run whose verdict is still to come.
    pub stamp: String,
    /// `HH:MM`, the job's own schedule.
    pub due: String,
    /// The time zone of `due`.
    pub zone: String,
    /// The systemd unit that makes this backup. Named, it is started right before the push and must have written a new stamp;
    /// `due` is not looked at then.
    pub unit: Option<String>,
}

/// What an app holds that wants a backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backup {
    /// No backup by decision, with the reason: the app keeps no data, and an update of it that ends red is taken back.
    None(String),
    /// The names of its backup jobs.
    Jobs(Vec<String>),
}

/// One major version the owner lets through, by the image and the exact new tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Major {
    pub image: String,
    pub tag: String,
}

/// The update bot: the account of the forge that opens its proposals and the address its commits carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bot {
    pub login: String,
    pub email: String,
}

#[derive(Debug, Clone)]
pub struct Rules {
    /// Only its own proposals are adopted.
    pub bot: Bot,
    /// Only files below this directory of the repository may change (with a trailing `/`).
    pub root: String,
    /// Statuses the head of a proposal must hold as `success`.
    pub proposal_contexts: Vec<String>,
    /// Statuses of a proposal that are not judged: the signature check of an unsigned bot commit is red by design.
    pub ignored_contexts: Vec<String>,
    /// Statuses the head of main must hold as `success` before anything is put on it.
    pub main_contexts: Vec<String>,
    /// The backup jobs by name.
    pub jobs: BTreeMap<String, Job>,
    /// Every directory below `root` whose images may move by themselves. A directory that is not listed never does.
    pub apps: BTreeMap<String, Backup>,
    /// By app, the signs of [`SIGNS`] that do not hold it, beside those its backups answer.
    pub accepts: BTreeMap<String, Vec<String>>,
    /// By app, the status of a check that tries the update itself (the old program and the new one on the same data). It must
    /// be `success`, and about the app as it is on main.
    pub proofs: BTreeMap<String, String>,
    pub majors: Vec<Major>,
}

impl Rules {
    /// Parse the file; every key is required except `major`, and an unknown key is an error.
    pub fn parse(text: &str) -> Result<Self, String> {
        let table: toml::Table = text.parse().map_err(|e| format!("rules: {e}"))?;
        const KEYS: [&str; 8] = [
            "bot",
            "root",
            "proposal_contexts",
            "ignored_contexts",
            "main_contexts",
            "backup",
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
        let root = table
            .get("root")
            .and_then(toml::Value::as_str)
            .filter(|r| r.ends_with('/') && r.len() > 1)
            .ok_or("rules: root must be a directory ending in /")?
            .to_owned();
        // A key at the wrong place would switch off what it says without a word.
        let only = |what: &str, v: Option<&toml::Value>, keys: &[&str]| {
            let known = |k: &&String| !keys.contains(&k.as_str());
            match v
                .and_then(toml::Value::as_table)
                .and_then(|t| t.keys().find(known))
            {
                Some(k) => Err(format!("rules: {what}: unknown key {k}")),
                None => Ok(()),
            }
        };
        only("bot", table.get("bot"), &["login", "email"])?;
        let bot = |k: &str| {
            table
                .get("bot")
                .and_then(|b| b.get(k))
                .and_then(toml::Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("rules: bot needs {k}"))
        };
        let bot = Bot {
            login: bot("login")?,
            email: bot("email")?,
        };
        let mut jobs = BTreeMap::new();
        let clock = Regex::new(r"^([01][0-9]|2[0-3]):[0-5][0-9]$").expect("a fixed expression");
        for (name, job) in table
            .get("backup")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
        {
            const KEYS: [&str; 4] = ["stamp", "due", "zone", "unit"];
            let unknown = |t: &toml::Table| t.keys().find(|k| !KEYS.contains(&k.as_str())).cloned();
            if let Some(k) = job.as_table().and_then(unknown) {
                return Err(format!("rules: backup {name}: unknown key {k}"));
            }
            let get = |k: &str| {
                job.get(k)
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| format!("rules: backup {name} needs {k}"))
            };
            let job = Job {
                stamp: get("stamp")?,
                due: get("due")?,
                zone: get("zone")?,
                unit: match job.get("unit") {
                    None => None,
                    Some(u) => Some(
                        u.as_str()
                            .filter(|u| u.ends_with(".service") && !u.starts_with('-'))
                            .map(str::to_owned)
                            .ok_or_else(|| {
                                format!("rules: backup {name}: unit must name a service")
                            })?,
                    ),
                },
            };
            if !clock.is_match(&job.due) {
                return Err(format!("rules: backup {name}: due must be HH:MM"));
            }
            jobs.insert(name.clone(), job);
        }
        let mut apps = BTreeMap::new();
        let mut accepts = BTreeMap::new();
        let mut proofs = BTreeMap::new();
        let listed = table
            .get("apps")
            .and_then(toml::Value::as_table)
            .ok_or("rules: apps must be a table")?;
        for (name, value) in listed {
            if let Some(table) = value.as_table() {
                if let Some(k) = table
                    .keys()
                    .find(|k| !["none", "backups", "accepts", "proof"].contains(&k.as_str()))
                {
                    return Err(format!("rules: {name}: unknown key {k}"));
                }
                if table.contains_key("none") && table.contains_key("backups") {
                    return Err(format!("rules: {name}: none, or its backups, not both"));
                }
                if let Some(signs) = table.get("accepts") {
                    let signs = strings(Some(signs), &format!("{name}: accepts"))?;
                    if let Some(s) = signs.iter().find(|s| SIGNS.iter().all(|(n, _)| n != s)) {
                        return Err(format!("rules: {name}: there is no sign {s}"));
                    }
                    accepts.insert(name.clone(), signs);
                }
                if let Some(proof) = table.get("proof") {
                    let context = proof
                        .as_str()
                        .filter(|c| !c.trim().is_empty())
                        .ok_or_else(|| format!("rules: {name}: proof must name a status"))?;
                    proofs.insert(name.clone(), context.to_owned());
                }
            }
            let backup = if let Some(reason) = value.get("none").and_then(toml::Value::as_str) {
                if reason.trim().is_empty() {
                    return Err(format!("rules: {name}: no backup needs its reason"));
                }
                Backup::None(reason.to_owned())
            } else {
                let names = strings(Some(value.get("backups").unwrap_or(value)), name)?;
                if names.is_empty() {
                    return Err(format!(
                        "rules: {name}: say none with a reason, or name its backups"
                    ));
                }
                if let Some(unknown) = names.iter().find(|n| !jobs.contains_key(*n)) {
                    return Err(format!("rules: {name}: no backup {unknown}"));
                }
                Backup::Jobs(names)
            };
            apps.insert(name.clone(), backup);
        }
        let mut majors = Vec::new();
        for m in table
            .get("major")
            .and_then(toml::Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            only("major", Some(m), &["image", "tag"])?;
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
            bot,
            root,
            proposal_contexts,
            ignored_contexts: strings(table.get("ignored_contexts"), "ignored_contexts")?,
            main_contexts,
            jobs,
            apps,
            accepts,
            proofs,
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

/// A tag as its version numbers, the version numbers inside its suffix and its shape: `v1.2.3-alpine3.24` is `[1, 2, 3]`,
/// `[[3, 24]]` and `v-alpine#.#`.
type Version = (Vec<u64>, Vec<Vec<u64>>, String);

fn version(tag: &str) -> Option<Version> {
    let re = Regex::new(r"^(v?)([0-9]+(?:\.[0-9]+)*)([-_.+].*)?$").expect("a fixed expression");
    let c = re.captures(tag)?;
    let numbers = |t: &str| {
        t.split('.')
            .map(|n| n.parse().ok())
            .collect::<Option<Vec<u64>>>()
    };
    let dotted = Regex::new(r"[0-9]+(?:\.[0-9]+)*").expect("a fixed expression");
    let suffix = c.get(3).map_or("", |m| m.as_str());
    let inner = dotted
        .find_iter(suffix)
        .map(|m| numbers(m.as_str()))
        .collect::<Option<Vec<_>>>()?;
    let digits = Regex::new(r"[0-9]+").expect("a fixed expression");
    Some((
        numbers(&c[2])?,
        inner,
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
        // A rebuild under the same tag, mostly a security repair.
        return if old.digest == new.digest {
            at("nothing changed")
        } else {
            Ok(())
        };
    }
    let (Some((a, inner_a, shape_a)), Some((b, inner_b, shape_b))) =
        (version(&old.tag), version(&new.tag))
    else {
        return at("the tag is not a version");
    };
    if shape_a != shape_b {
        return at("another kind of tag");
    }
    if (&b, &inner_b) < (&a, &inner_a) {
        return at("a step back");
    }
    // Every number in a suffix is a version of its own: `pg16` to `pg17` is a major.
    let major = a[0] != b[0] || inner_a.iter().zip(&inner_b).any(|(x, y)| x[0] != y[0]);
    let let_through = majors
        .iter()
        .any(|m| m.image == new.name && m.tag == new.tag);
    if major && !let_through {
        return at("a major version waits for the owner");
    }
    Ok(())
}
