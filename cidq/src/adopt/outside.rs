//! What `cidq adopt` asks of the world beside git: the forge, the image registry and Flux.
use cidf::{Api, PageRequest, PullFilter, PullState, RepoId};
use std::path::{Component, Path};
use std::process::Command;
use std::time::Duration;

/// An open proposal of the repository's own branches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub number: u64,
    pub title: String,
    pub branch: String,
    pub head: String,
    /// The login of the account that opened it.
    pub author: String,
    /// Not ready to go itself; it still holds what has to wait for it.
    pub draft: bool,
}

/// A Flux Kustomization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kustomization {
    /// `namespace/name`.
    pub id: String,
    /// The directory of the repository it applies, without `./` or a trailing `/`.
    pub path: String,
    /// The Ready condition: `None` is Unknown or not there.
    pub ready: Option<bool>,
    pub suspended: bool,
    /// `spec.wait`: Ready means that what it applied has rolled out.
    pub wait: bool,
    /// The commit whose rollout ended well last.
    pub revision: String,
    /// The content that rolled out well last, and the one Flux tried last: Ready is about that one.
    pub applied: String,
    pub tried: String,
    /// The content its source holds now, and the commit that is from. Flux names content by its digest, so only the source
    /// says which commit an answer is about.
    pub content: String,
    pub origin: String,
}

pub trait Forge {
    fn proposals(&self) -> Result<Vec<Proposal>, String>;
    /// The newest status of every context of a commit, as (context, state).
    fn statuses(&self, sha: &str) -> Result<Vec<(String, String)>, String>;
}

/// Why the registry gave no digest for a tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigestError {
    /// The registry answered that the tag does not exist.
    Missing(String),
    /// The registry could not be asked, timed out, or answered with another error.
    Fault(String),
}

pub trait World {
    /// The digest the registry names for `name:tag` (the index of a multi-platform image).
    fn digest(&self, name: &str, tag: &str) -> Result<String, DigestError>;
    fn kustomizations(&self) -> Result<Vec<Kustomization>, String>;
    /// Run a backup job now and wait for its end.
    fn back_up(&self, unit: &str) -> Result<(), String>;
    /// Between two looks at Flux.
    fn pause(&self);
}

/// The forge through `cidf`.
pub struct ForgeApi {
    pub api: Box<dyn Api>,
    pub repo: RepoId,
}

impl Forge for ForgeApi {
    fn proposals(&self) -> Result<Vec<Proposal>, String> {
        let mut out = Vec::new();
        let mut page = PageRequest::first(50);
        loop {
            let found = self
                .api
                .pulls(&self.repo, PullFilter::Open, page)
                .map_err(|e| format!("listing the proposals: {e}"))?;
            out.extend(
                found
                    .items
                    .into_iter()
                    .filter(|p| {
                        p.state == PullState::Open
                            && p.base.branch == "main"
                            && p.head.repo.as_ref() == Some(&self.repo)
                    })
                    .map(|p| Proposal {
                        number: p.number,
                        title: p.title,
                        branch: p.head.branch,
                        head: p.head.sha,
                        author: p.author,
                        draft: p.draft,
                    }),
            );
            match found.next {
                Some(next) => page = next,
                None => return Ok(out),
            }
        }
    }

    fn statuses(&self, sha: &str) -> Result<Vec<(String, String)>, String> {
        let list = self
            .api
            .statuses_listing(&self.repo, sha)
            .map_err(|e| format!("reading the statuses of {sha}: {e}"))?;
        if !list.is_complete() {
            return Err(format!("the statuses of {sha} are not all there"));
        }
        let mut newest: Vec<(String, i64, String)> = Vec::new();
        for s in list.items {
            let id = s.id.unwrap_or(0);
            match newest.iter_mut().find(|(c, _, _)| *c == s.context) {
                Some(n) if n.1 < id => *n = (s.context, id, s.state.as_str().to_owned()),
                Some(_) => {}
                None => newest.push((s.context, id, s.state.as_str().to_owned())),
            }
        }
        Ok(newest.into_iter().map(|(c, _, s)| (c, s)).collect())
    }
}

/// `skopeo` for the registry and `kubectl` for Flux, both from PATH.
pub struct Programs {
    pub kubeconfig: String,
    pub pause: Duration,
}

fn output(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{program}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The Kustomizations of a `kubectl get -o json` answer that also lists the artifacts they apply.
pub fn parse_kustomizations(text: &str) -> Result<Vec<Kustomization>, String> {
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let items = v["items"].as_array().ok_or("no items")?;
    if !items.iter().any(|i| i["kind"] == "Kustomization") {
        return Err("Flux lists no Kustomization".into());
    }
    let artifact = |k: &serde_json::Value| {
        let from = &k["spec"]["sourceRef"];
        let namespace = [&from["namespace"], &k["metadata"]["namespace"]]
            .into_iter()
            .find(|n| n.is_string());
        items
            .iter()
            .find(|i| {
                i["kind"] == from["kind"]
                    && i["metadata"]["name"] == from["name"]
                    && Some(&i["metadata"]["namespace"]) == namespace
            })
            .map_or(&serde_json::Value::Null, |i| &i["status"]["artifact"])
    };
    Ok(items
        .iter()
        .filter(|i| i["kind"] == "Kustomization")
        .map(|k| {
            let s = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_owned();
            let ready = k["status"]["conditions"]
                .as_array()
                .and_then(|c| c.iter().find(|c| c["type"] == "Ready"))
                .and_then(|c| match c["status"].as_str() {
                    Some("True") => Some(true),
                    // Waiting for another Kustomization, or for the folder's content to arrive, is no answer about this one.
                    Some("False")
                        if c["reason"] != "DependencyNotReady"
                            && c["reason"] != "ArtifactFailed" =>
                    {
                        Some(false)
                    }
                    _ => None,
                });
            // of an artifact cut out of a repository, the commit it was cut from
            let commit = |origin: &str, own: &str| {
                Some(s(&k["status"][origin]))
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| s(&k["status"][own]))
            };
            Kustomization {
                id: format!(
                    "{}/{}",
                    s(&k["metadata"]["namespace"]),
                    s(&k["metadata"]["name"])
                ),
                // without any `.` or doubled `/`: the root of the repository is the empty path
                path: Path::new(&s(&k["spec"]["path"]))
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(part) => part.to_str(),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("/"),
                ready,
                suspended: k["spec"]["suspend"].as_bool().unwrap_or(false),
                wait: k["spec"]["wait"].as_bool().unwrap_or(false),
                revision: commit("lastAppliedOriginRevision", "lastAppliedRevision"),
                applied: s(&k["status"]["lastAppliedRevision"]),
                tried: s(&k["status"]["lastAttemptedRevision"]),
                content: s(&artifact(k)["revision"]),
                origin: s(&artifact(k)["metadata"]["org.opencontainers.image.revision"]),
            }
        })
        .collect())
}

/// Classify a failed `skopeo inspect` message: only the registry's own word for a tag it does not have refuses. A plain
/// "not found" or a 404 also comes from a wrong address, a sign-in page or a missing helper program: that is an outage.
pub fn classify_digest_error(stderr: &str) -> DigestError {
    let msg = format!("skopeo: {}", stderr.trim());
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("manifest unknown") || lower.contains("manifest_unknown") {
        DigestError::Missing(msg)
    } else {
        DigestError::Fault(msg)
    }
}

impl World for Programs {
    fn digest(&self, name: &str, tag: &str) -> Result<String, DigestError> {
        let image = format!("docker://{name}:{tag}");
        let out = Command::new("skopeo")
            .args(["inspect", "--no-tags", "--format", "{{.Digest}}", &image])
            .output()
            .map_err(|e| DigestError::Fault(format!("skopeo: {e}")))?;
        if !out.status.success() {
            return Err(classify_digest_error(&String::from_utf8_lossy(&out.stderr)));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn kustomizations(&self) -> Result<Vec<Kustomization>, String> {
        parse_kustomizations(&output(
            "kubectl",
            &[
                "--kubeconfig",
                &self.kubeconfig,
                "get",
                "kustomizations.kustomize.toolkit.fluxcd.io,externalartifacts.source.toolkit.fluxcd.io",
                "--all-namespaces",
                "-o",
                "json",
            ],
        )?)
    }

    fn back_up(&self, unit: &str) -> Result<(), String> {
        output("systemctl", &["start", "--wait", unit]).map(|_| ())
    }

    fn pause(&self) {
        std::thread::sleep(self.pause);
    }
}
