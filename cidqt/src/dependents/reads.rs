//! Which changed files of a producer a dependent can read while it builds. A dependent is skipped only when every
//! changed file is surely unread; whatever cannot be told counts as read.
use super::graph::dir_of;
use super::store::{grep, show};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use toml::{Table, Value};

/// A package of the producer's candidate.
#[derive(Debug)]
struct Package {
    dir: String,
    name: String,
    build_script: bool,
    /// The directories of the packages of this repository it depends on by path.
    path_deps: Vec<String>,
}

/// The candidate of one producer.
#[derive(Debug)]
pub struct Candidate {
    dir: std::path::PathBuf,
    commit: String,
    changed: Vec<String>,
    packages: Vec<Package>,
}

/// Where `file` of the directory `base` ends up after `relative`; `None` above the repository's root.
fn join(base: &str, relative: &str) -> Option<String> {
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn in_dir(path: &str, dir: &str) -> bool {
    dir.is_empty()
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The `path` of every entry of the normal and build dependency tables of a manifest, `[target.*]` ones included, and
/// for an entry taken from the workspace the path `shared` names it with.
fn path_deps(manifest: &Table, home: &str, shared: &BTreeMap<String, String>) -> Vec<String> {
    let targets = manifest
        .get("target")
        .and_then(Value::as_table)
        .into_iter()
        .flat_map(|targets| targets.values().filter_map(Value::as_table));
    let mut found = Vec::new();
    for table in std::iter::once(manifest).chain(targets) {
        for key in ["dependencies", "build-dependencies"] {
            let entries = table.get(key).and_then(Value::as_table);
            for (name, entry) in entries.into_iter().flatten() {
                let inherited = entry.get("workspace").and_then(Value::as_bool) == Some(true);
                if let Some(path) = entry.get("path").and_then(Value::as_str) {
                    found.extend(join(home, path));
                } else if inherited {
                    found.extend(shared.get(name).cloned());
                }
            }
        }
    }
    found
}

/// Files that no compiler reads unless a source includes them.
fn docs_or_ci(path: &str) -> bool {
    let top = path.split('/').next().unwrap_or("");
    let name = path.rsplit('/').next().unwrap_or("");
    matches!(top, ".ci" | ".forgejo" | ".github" | "LICENSES")
        || name.ends_with(".md")
        || (name.starts_with("LICENSE") && !name.ends_with(".rs"))
        || matches!(
            name,
            "REUSE.toml" | ".gitignore" | "renovate.json" | "deny.toml"
        )
}

impl Candidate {
    /// Read the packages of `commit` in the bare repository `dir`, whose files are `files`.
    pub fn read(
        dir: &Path,
        commit: &str,
        changed: Vec<String>,
        files: &[String],
    ) -> Result<Self, String> {
        let mut manifests = Vec::new();
        for path in files {
            if path.rsplit('/').next() != Some("Cargo.toml") {
                continue;
            }
            // A manifest that does not parse is no package: a lock that takes it then misses it, which means test.
            let Ok(manifest) = toml::from_str::<Table>(&show(dir, commit, path)?) else {
                continue;
            };
            manifests.push((path, manifest));
        }
        // `[workspace.dependencies]` entries with a path, by name, resolved from the workspace's directory.
        let mut shared = BTreeMap::new();
        for (path, manifest) in &manifests {
            let entries = manifest
                .get("workspace")
                .and_then(|workspace| workspace.get("dependencies"))
                .and_then(Value::as_table);
            for (name, entry) in entries.into_iter().flatten() {
                if let Some(to) = entry.get("path").and_then(Value::as_str) {
                    if let Some(to) = join(dir_of(path), to) {
                        shared.insert(name.clone(), to);
                    }
                }
            }
        }
        let mut packages = Vec::new();
        for (path, manifest) in &manifests {
            let Some(package) = manifest.get("package").and_then(Value::as_table) else {
                continue;
            };
            let Some(name) = package.get("name").and_then(Value::as_str) else {
                continue;
            };
            let home = dir_of(path).to_owned();
            let script = join(&home, "build.rs").unwrap_or_default();
            let build_script = match package.get("build") {
                Some(Value::Boolean(declared)) => *declared,
                Some(_) => true,
                None => files.contains(&script),
            };
            packages.push(Package {
                path_deps: path_deps(manifest, &home, &shared),
                dir: home,
                name: name.to_owned(),
                build_script,
            });
        }
        Ok(Self {
            dir: dir.to_owned(),
            commit: commit.to_owned(),
            changed,
            packages,
        })
    }

    /// The files the sources of the package in `home` name in `include!`, `#[path]`, through the manifest's directory
    /// or with a path that climbs (`"../`), and what the sources among them name in turn; `None` when such a line
    /// names no file that can be read off it, or a macro embeds a folder or a template. A relative path is taken both
    /// from the file's directory and from the package's: a macro may mean either.
    fn named_by(&self, home: &str) -> Result<Option<BTreeSet<String>>, String> {
        let mut pathspec = if home.is_empty() {
            "*.rs".to_owned()
        } else {
            format!("{home}/*.rs")
        };
        let mut named = BTreeSet::new();
        let mut read = BTreeSet::new();
        loop {
            let Some(found) = self.named_in(&pathspec, home)? else {
                return Ok(None);
            };
            named.extend(found);
            let Some(next) = named
                .iter()
                .find(|file| file.ends_with(".rs") && !in_dir(file, home) && !read.contains(*file))
                .cloned()
            else {
                return Ok(Some(named));
            };
            read.insert(next.clone());
            pathspec = next;
        }
    }

    /// The same for the files of one pathspec.
    fn named_in(&self, pathspec: &str, home: &str) -> Result<Option<BTreeSet<String>>, String> {
        let found = grep(
            &self.dir,
            &[
                "grep",
                "-z",
                "-n",
                "-I",
                "-E",
                r#"include(_str|_bytes|_dir)?!|\[(path|folder)[[:space:]]*=|\[template\(|CARGO_MANIFEST_DIR|"\.\./"#,
                &self.commit,
                "--",
                pathspec,
            ],
        )?;
        let literal = Regex::new(r#""([^"\\]*)""#).map_err(|error| error.to_string())?;
        let mut named = BTreeSet::new();
        for record in String::from_utf8_lossy(&found).lines() {
            // `<commit>:<path>\0<line number>\0<text>`
            let mut fields = record.splitn(3, '\0');
            let (Some(path), Some(_), Some(text)) = (fields.next(), fields.next(), fields.next())
            else {
                return Ok(None);
            };
            // Folders and templates are resolved by the macro's own rules, which are not followed here.
            if ["include_dir!", "[folder", "[template("]
                .iter()
                .any(|form| text.contains(form))
            {
                return Ok(None);
            }
            let path = path.split_once(':').map_or(path, |(_, path)| path);
            let from_manifest = text.contains("CARGO_MANIFEST_DIR");
            let mut literals = literal
                .captures_iter(text)
                .filter_map(|found| found.get(1).map(|m| m.as_str()))
                .filter(|value| *value != "CARGO_MANIFEST_DIR")
                .peekable();
            // What a build script wrote is that script's business: a package with one is never skipped.
            if text.contains("\"OUT_DIR\"") {
                continue;
            }
            if literals.peek().is_none() {
                return Ok(None);
            }
            for value in literals {
                let value = value
                    .strip_prefix('/')
                    .filter(|_| from_manifest)
                    .unwrap_or(value);
                for base in [dir_of(path), home] {
                    if let Some(file) = join(base, value) {
                        // A literal which names the package or all above it says nothing about a file.
                        if !file.is_empty() && !in_dir(home, &file) && file != home {
                            named.insert(file);
                        }
                    }
                }
            }
        }
        Ok(Some(named))
    }

    /// Whether a dependent whose lock takes the packages `reached` reads none of the changed files.
    pub fn unread_by(&self, reached: &BTreeSet<&str>) -> Result<bool, String> {
        // A package the lock takes and the candidate no longer has: renamed or removed.
        if reached
            .iter()
            .any(|name| !self.packages.iter().any(|package| package.name == *name))
        {
            return Ok(false);
        }
        // What the taken packages take from this repository by path today: an older lock does not name all of it.
        let mut taken: Vec<&Package> = self
            .packages
            .iter()
            .filter(|package| reached.contains(package.name.as_str()))
            .collect();
        let mut next = 0;
        while let Some(package) = taken.get(next).copied() {
            next += 1;
            for dir in &package.path_deps {
                if let Some(used) = self.packages.iter().find(|other| other.dir == *dir) {
                    if !taken.iter().any(|known| known.dir == used.dir) {
                        taken.push(used);
                    }
                }
            }
        }
        let mut named = BTreeSet::new();
        let mut opaque = false;
        for package in &taken {
            match self.named_by(&package.dir)? {
                Some(files) => named.extend(files),
                None => opaque = true,
            }
            opaque |= package.build_script;
        }
        Ok(self.changed.iter().all(|path| {
            let inside = named.iter().any(|file| path == file || in_dir(path, file));
            if inside {
                return false;
            }
            // A dependency's own lock is never read.
            if path.rsplit('/').next() == Some("Cargo.lock") {
                return true;
            }
            if opaque || path == "Cargo.toml" {
                return false;
            }
            if docs_or_ci(path) {
                return true;
            }
            self.packages
                .iter()
                .filter(|package| in_dir(path, &package.dir))
                .max_by_key(|package| package.dir.len())
                .is_some_and(|package| !taken.iter().any(|used| used.dir == package.dir))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_path_is_resolved_inside_the_repository() {
        assert_eq!(
            join("a/src", "../README.md").as_deref(),
            Some("a/README.md")
        );
        assert_eq!(join("a/src", "./x.rs").as_deref(), Some("a/src/x.rs"));
        assert_eq!(join("", "x.rs").as_deref(), Some("x.rs"));
        assert_eq!(join("src", "../../x"), None);
    }

    #[test]
    fn a_directory_holds_only_what_is_below_it() {
        assert!(in_dir("a/b", "a"));
        assert!(in_dir("a/b", ""));
        assert!(!in_dir("ab/c", "a"));
        assert!(!in_dir("a", "a"));
    }

    #[test]
    fn documents_and_ci_files_are_told_from_code() {
        for path in [
            "README.md",
            "a/docs/x.md",
            ".ci/ccid.toml",
            ".forgejo/workflows/ci.yml",
            "LICENSE",
            "LICENSES/x.txt",
            "deny.toml",
        ] {
            assert!(docs_or_ci(path), "{path}");
        }
        for path in [
            "src/lib.rs",
            "Cargo.toml",
            "schema/x.sql",
            "src/LICENSE.rs",
            "rust-toolchain.toml",
        ] {
            assert!(!docs_or_ci(path), "{path}");
        }
    }
}
