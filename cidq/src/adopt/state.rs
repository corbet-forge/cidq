//! Which apps never move by themselves, read from the app's own manifests on main and not from a list of names: an app that
//! keeps data, holds a credential, or has a hand on the node or the cluster. An update of such an app can change what cannot
//! be changed back (a database schema, a mail store, a repository), so it waits for a person. Databases behind a password,
//! the forge's writers, backup and storage programs, operators and CRDs all show one of these signs; an app that grows one is
//! held from then on without anybody remembering to say so.
//!
//! An app whose backups the rules name may keep data and hold credentials: the way back is the backup made right before its
//! update. Every other sign holds it all the same, no backup brings that back, unless the rules accept that one sign for that
//! one app by name: somebody has looked at what it is there (a helper job with rights to scale the app, for example).
//!
//! The manifests are read line by line, like the image lines ([`super::check`]). Whatever cannot be read holds.
use crate::gitproc::Git;
use regex::Regex;

/// The signs, by the name the rules accept them by, and what each says about an app.
pub const SIGNS: [(&str, &str); 7] = [
    ("volume", "keeps data on a volume"),
    ("credential", "holds a credential"),
    ("outside-storage", "reaches storage outside its pod"),
    ("account", "has an account in the cluster"),
    ("rights", "has rights in the cluster"),
    ("node", "reaches into its node"),
    ("cluster", "changes what the cluster itself does"),
];

/// What the backup made right before the update answers.
pub const ANSWERED_BY_BACKUP: [&str; 2] = ["volume", "credential"];

/// Not in [`SIGNS`]: what cannot be read cannot be accepted.
const UNREADABLE: &str = "has parts that cannot be read here";

/// The sign a key of a manifest is, if it is one, by its name in [`SIGNS`].
fn sign(key: &str, value: &str) -> Option<&'static str> {
    Some(match key {
        "persistentVolumeClaim" | "volumeClaimTemplates" => "volume",
        "hostPath" | "nfs" | "csi" | "iscsi" => "outside-storage",
        "secretKeyRef" | "secretRef" | "secretProviderClass" => "credential",
        // A certificate's own secret says so in its name; anything else may be the password of a database or a key to a forge.
        "secretName" if !value.ends_with("-tls") => "credential",
        "serviceAccountName" => "account",
        // YAML has many ways to say yes, and the value can be on the next line: only a plain no is one.
        "privileged" | "hostPID" | "hostIPC" | "hostNetwork" if value != "false" => "node",
        "helmCharts" | "secretGenerator" => UNREADABLE,
        "kind" => match value {
            "PersistentVolumeClaim" | "StatefulSet" => "volume",
            // A disk of the node or a store of its own, whatever kind it names.
            "PersistentVolume" => "outside-storage",
            "Secret" | "ExternalSecret" | "SealedSecret" | "SecretProviderClass" => "credential",
            "Role" | "ClusterRole" | "RoleBinding" | "ClusterRoleBinding" => "rights",
            "CustomResourceDefinition"
            | "MutatingWebhookConfiguration"
            | "ValidatingWebhookConfiguration"
            | "APIService" => "cluster",
            _ => return None,
        },
        _ => return None,
    })
}

/// A line without its comment. A `#` starts one at the start or after a space, and not inside quotes; a quote opens where a
/// key or a value begins (the one in `it's` does not).
fn uncommented(line: &str) -> &str {
    let (mut quote, mut before, mut escaped) = (None, ' ', false);
    for (at, c) in line.char_indices() {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '#' && before.is_whitespace() => return &line[..at],
            // `''` inside single quotes is one of them: closed and opened again.
            None if matches!(c, '"' | '\'')
                && (before.is_whitespace() || ":,{[".contains(before) || before == c) =>
            {
                quote = Some(c);
            }
            None => {}
        }
        before = c;
    }
    line
}

fn documents(text: &str) -> Vec<Vec<&str>> {
    let mut docs = vec![Vec::new()];
    for line in text.lines() {
        if line.trim_end() == "---" {
            docs.push(Vec::new());
        } else {
            docs.last_mut().expect("non-empty").push(line);
        }
    }
    docs
}

/// The files the kustomizations of `files` (path, text) name as patches and nowhere as resources, by full path. Such a file
/// changes a StatefulSet the app has and creates none.
fn patch_files(files: &[(String, String)]) -> Vec<String> {
    let patch =
        Regex::new(r#"(?:^|[\s{,])path:[ \t]*["']?([^\s"',{}]+)"#).expect("a fixed expression");
    let item = Regex::new(r#"^\s*-\s+["']?([^\s"',{}:]+)["']?\s*$"#).expect("a fixed expression");
    let mut found = Vec::new();
    for (path, text) in files {
        let (base, name) = path.rsplit_once('/').unwrap_or(("", path));
        if !matches!(name, "kustomization.yaml" | "kustomization.yml") {
            continue;
        }
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .map(uncommented)
            .collect();
        let resources: Vec<&str> = lines
            .iter()
            .filter_map(|l| {
                item.captures(l)
                    .map(|c| c.get(1).map_or("", |m| m.as_str()))
            })
            .collect();
        for file in lines
            .iter()
            .flat_map(|l| patch.captures_iter(l))
            .map(|c| c.get(1).map_or("", |m| m.as_str()))
        {
            // A plain name in the same folder only: any other spelling is judged as what it says it is.
            if !file.contains('/') && !resources.iter().any(|r| r.ends_with(file)) {
                found.push(format!("{base}/{file}"));
            }
        }
    }
    found
}

/// Why one manifest holds its app; `accepted`: the signs that do not; `patch`: a kustomization names it as a patch only.
fn manifest(text: &str, accepted: &[&str], patch: bool) -> Option<&'static str> {
    let held = |name: &'static str| {
        (!accepted.contains(&name)).then(|| {
            SIGNS
                .iter()
                .find(|(n, _)| *n == name)
                .map_or(name, |(_, says)| says)
        })
    };
    // `key: value` at the start of a line or inside a `{ }` mapping; a quoted key or value is the same one, and JSON needs no
    // space after the colon.
    let pair = Regex::new(
        r#"(?:^\s*(?:-\s+)*|[{,]\s*)["']?([A-Za-z]+)["']?[ \t]*:[ \t]*["']?([^,{}\[\]\s"']*)"#,
    )
    .expect("a fixed expression");
    for doc in documents(text) {
        let lines: Vec<&str> = doc
            .into_iter()
            .filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty())
            .map(uncommented)
            .collect();
        // In YAML a sequence item at column 0 continues the current mapping key.
        let continues =
            |l: &str| l.starts_with([' ', '\t']) || l.starts_with("- ") || l.trim_end() == "-";
        let kustomize = !lines.iter().filter(|l| !continues(l)).any(|l| {
            pair.captures_iter(l).any(|c| {
                &c[1] == "kind"
                    && !matches!(
                        c.get(2).map_or("", |v| v.as_str()),
                        "Kustomization" | "Component"
                    )
            })
        });
        let mut in_patches = false;
        for (n, line) in lines.iter().enumerate() {
            if !continues(line) {
                in_patches = pair.captures(line).is_some_and(|c| {
                    matches!(
                        &c[1],
                        "patches" | "patchesJson6902" | "patchesStrategicMerge" | "replacements"
                    )
                });
            }
            for c in pair.captures_iter(line) {
                let (key, value) = (&c[1], c.get(2).map_or("", |v| v.as_str()));
                // A kustomize patch or replacement targeting StatefulSet does not create one; a real StatefulSet is caught in its own
                // manifest.
                if (patch || kustomize && in_patches) && key == "kind" && value == "StatefulSet" {
                    continue;
                }
                if let Some(why) = sign(key, value).and_then(held) {
                    return Some(why);
                }
                // A volume from a secret names it here or on the next line.
                if key == "secret" {
                    let named =
                        |l: &str| l.contains("secretName") || l.trim_end().ends_with("-tls");
                    if !named(line) && !lines.get(n + 1).is_some_and(|l| named(l)) {
                        if let Some(why) = held("credential") {
                            return Some(why);
                        }
                    }
                }
            }
        }
    }
    None
}

/// The folder of the repository's shared parts (classes, priorities): an app that takes them is judged with them.
pub const SHARED: &str = "components/";

/// The paths a manifest names that lead out of its folder, resolved from the folder `base`. `None`: one leaves the repository.
fn outside(base: &str, text: &str) -> Option<Vec<String>> {
    let named = Regex::new(r#"[^\s"'\[\],]*\.\./[^\s"'\[\],]*"#).expect("a fixed expression");
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .flat_map(|l| named.find_iter(uncommented(l)))
        .map(|found| {
            let mut at: Vec<&str> = base.split('/').collect();
            for part in found.as_str().split('/') {
                match part {
                    ".." => {
                        at.pop()?;
                    }
                    "." | "" => {}
                    part => at.push(part),
                }
            }
            Some(at.join("/"))
        })
        .collect()
}

/// Why the app in `directory` of `tree` waits for a person, if it does.
pub fn held(
    git: &Git,
    tree: &str,
    directory: &str,
    accepted: &[&str],
) -> Result<Option<String>, String> {
    let mut folders = vec![directory.to_owned()];
    let mut next = 0;
    while let Some(folder) = folders.get(next).cloned() {
        next += 1;
        let (rc, list) = git.capture(&["ls-tree", "-r", "-z", tree, "--", &format!("{folder}/")]);
        if rc != 0 || list.trim_matches('\0').is_empty() {
            return Err(format!("{folder}: cannot be listed"));
        }
        let mut files = Vec::new();
        for entry in list.split('\0').filter(|e| !e.is_empty()) {
            let (meta, path) = entry
                .split_once('\t')
                .ok_or_else(|| format!("{folder}: cannot be listed"))?;
            if !(meta.starts_with("100644 ") || meta.starts_with("100755 ")) {
                return Ok(Some(format!("{path}: a link or another repository")));
            }
            let lower = path.to_ascii_lowercase();
            if ![".yaml", ".yml", ".json"]
                .iter()
                .any(|end| lower.ends_with(end))
            {
                continue;
            }
            let (rc, text) = git.capture(&["cat-file", "blob", &format!("{tree}:{path}")]);
            if rc != 0 {
                return Err(format!("{path}: cannot be read"));
            }
            files.push((path.to_owned(), text));
        }
        let patches = patch_files(&files);
        for (path, text) in &files {
            if let Some(why) = manifest(text, accepted, patches.contains(path)) {
                return Ok(Some(format!("{path}: the app {why}")));
            }
            let base = path.rsplit_once('/').map_or("", |(dir, _)| dir);
            let away = format!("{path}: the app takes manifests from outside its folder");
            let Some(named) = outside(base, text) else {
                return Ok(Some(away));
            };
            for other in named {
                if other.starts_with(SHARED) {
                    if !folders.contains(&other) {
                        folders.push(other);
                    }
                } else if !other.starts_with(&format!("{directory}/")) {
                    return Ok(Some(away));
                }
            }
        }
    }
    Ok(None)
}
