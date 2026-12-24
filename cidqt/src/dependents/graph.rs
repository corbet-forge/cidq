//! Who builds whose code, read from the committed `Cargo.lock` files. A lock names every package of the whole
//! dependency tree with its git source, so it holds the indirect users that no manifest names.
use super::store::Repo;
use std::collections::BTreeSet;
use toml::{Table, Value};

/// How a lock takes a producer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Spec {
    /// `branch=main`, or no reference at all: the producer's main.
    Main,
    /// A `rev=`, `tag=` or another branch: what lands on the producer's main does not reach it.
    Other(String),
}

/// One package of a producer in one consumer's lock.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Use {
    pub consumer: Repo,
    pub producer: Repo,
    pub spec: Spec,
    pub package: String,
    /// The source's address as the lock spells it, without reference and commit.
    pub url: String,
}

/// What the locks of the listed repositories say.
#[derive(Debug, Default)]
pub struct Graph {
    pub uses: BTreeSet<Use>,
    /// `(consumer, manifest, producer)`: the manifest takes the producer and has no lock at or above it, so
    /// that consumer is not seen.
    pub unseen: BTreeSet<(Repo, String, Repo)>,
    /// `(consumer, address, name)`: the source's name is a listed repository's and its owner is another one. A forge
    /// redirects such an address after a move, so it is counted as a use of each listed repository of that name.
    pub spellings: BTreeSet<(Repo, String, String)>,
    /// `(consumer, address)`: a git source which is no listed repository's address or name. It counts as one of the
    /// forge's when its host is one that listed sources use.
    pub unlisted: BTreeSet<(Repo, String)>,
}

/// The `owner/name` an address ends in.
pub(super) fn owner_name(url: &str) -> Option<Repo> {
    let path = url.split_once("://").map_or(url, |(_, rest)| rest);
    let mut parts = path.trim_end_matches('/').rsplit('/');
    let name = parts.next()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    let owner = parts.next()?.rsplit(':').next()?;
    Repo::parse(&format!("{owner}/{name}"))
}

/// The address and the reference of `git+<url>[?<key>=<value>]#<commit>`.
pub(super) fn git_source(source: &str) -> Option<(&str, Spec)> {
    let rest = source.strip_prefix("git+")?;
    let rest = rest.split_once('#').map_or(rest, |(url, _)| url);
    Some(match rest.split_once('?') {
        None => (rest, Spec::Main),
        Some((url, "branch=main")) => (url, Spec::Main),
        Some((url, other)) => (url, Spec::Other(other.to_owned())),
    })
}

/// The host of an address, in lower case.
pub(super) fn host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let rest = rest.split('/').next().unwrap_or("");
    let rest = rest.rsplit('@').next().unwrap_or("");
    rest.split(':').next().unwrap_or("").to_ascii_lowercase()
}

/// The directory of a path, empty for the root.
pub(super) fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The values of every key `git` of a manifest.
fn git_addresses<'a>(table: &'a Table, out: &mut Vec<&'a str>) {
    for (key, value) in table {
        match value {
            Value::String(url) if key == "git" => out.push(url),
            Value::Table(inner) => git_addresses(inner, out),
            _ => {}
        }
    }
}

impl Graph {
    /// Add the lock `text` of `consumer`.
    pub fn add_lock(
        &mut self,
        consumer: &Repo,
        listed: &BTreeSet<Repo>,
        text: &str,
    ) -> Result<(), String> {
        let table: Table = toml::from_str(text).map_err(|error| error.message().to_owned())?;
        let packages = table.get("package").and_then(Value::as_array);
        for package in packages.into_iter().flatten() {
            let field = |key: &str| package.get(key).and_then(Value::as_str);
            let (Some(name), Some((url, spec))) =
                (field("name"), field("source").and_then(git_source))
            else {
                continue;
            };
            let Some(producer) = owner_name(url) else {
                continue;
            };
            if producer == *consumer {
                continue;
            }
            let mut found: Vec<&Repo> = listed.get(&producer).into_iter().collect();
            if found.is_empty() {
                found = listed
                    .iter()
                    .filter(|repo| repo.name() == producer.name())
                    .collect();
                if found.is_empty() {
                    self.unlisted.insert((consumer.clone(), url.to_owned()));
                } else {
                    let name = producer.name().to_owned();
                    self.spellings
                        .insert((consumer.clone(), url.to_owned(), name));
                }
            }
            for producer in found {
                if producer != consumer {
                    self.uses.insert(Use {
                        consumer: consumer.clone(),
                        producer: producer.clone(),
                        spec: spec.clone(),
                        package: name.to_owned(),
                        url: url.to_owned(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Note a manifest at `path` that has no lock at or above it, when it takes a listed repository.
    pub fn add_unlocked_manifest(
        &mut self,
        consumer: &Repo,
        listed: &BTreeSet<Repo>,
        path: &str,
        text: &str,
    ) -> Result<(), String> {
        let table: Table = toml::from_str(text).map_err(|error| error.message().to_owned())?;
        let mut addresses = Vec::new();
        git_addresses(&table, &mut addresses);
        for producer in addresses.into_iter().filter_map(owner_name) {
            if producer != *consumer && listed.contains(&producer) {
                self.unseen
                    .insert((consumer.clone(), path.to_owned(), producer));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(text: &str) -> Repo {
        Repo::parse(text).unwrap()
    }

    #[test]
    fn a_source_gives_the_address_and_the_reference() {
        let address = "https://forge.example/o/p.git";
        assert_eq!(
            git_source(&format!("git+{address}?branch=main#abc")),
            Some((address, Spec::Main))
        );
        assert_eq!(
            git_source(&format!("git+{address}#abc")),
            Some((address, Spec::Main))
        );
        for reference in ["rev=abc", "tag=v1", "branch=next"] {
            assert_eq!(
                git_source(&format!("git+{address}?{reference}#abc")),
                Some((address, Spec::Other(reference.to_owned())))
            );
        }
        assert_eq!(git_source("registry+https://example/index"), None);
    }

    #[test]
    fn the_owner_and_name_are_the_end_of_any_spelling() {
        for url in [
            "https://forge.example/o/p",
            "https://forge.example/O/P.git",
            "ssh://git@forge.example/o/p.git/",
            "git@forge.example:o/p.git",
        ] {
            assert_eq!(owner_name(url), Some(repo("o/p")), "{url}");
        }
        assert_eq!(owner_name("p"), None);
    }

    #[test]
    fn a_name_that_would_leave_the_store_is_no_repository() {
        for text in [
            "o/..", "o/.", "../p", ".o/p", "o/-x", "o/p/q", "o", "o/", "/p", "o/p q", "o/p:q",
        ] {
            assert_eq!(Repo::parse(text), None, "{text}");
        }
        assert_eq!(repo("O/.github").to_string(), "o/.github");
    }
}
