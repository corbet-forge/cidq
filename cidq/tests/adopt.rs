//! `cidq adopt` against real git repositories, with the forge, the registry and Flux played by the test and `gpg` by a stub
//! (no key is made): what it puts on main, and every reason it does not.
mod common;

use cidq::adopt::outside::{
    classify_digest_error, DigestError, Forge, Kustomization, Proposal, World,
};
use cidq::adopt::rules::{Backup, Image, Major, Rules};
use cidq::adopt::{adopt, Outcome, Settings};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const OLD: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const NEW: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn manifest(tag: &str, digest: &str) -> String {
    format!("kind: Deployment\nspec:\n  containers:\n    - name: a\n      image: docker.io/o/a:{tag}@{digest}   # why\n      args: [x]\n")
}

type Meanwhile = std::rc::Rc<dyn Fn(&Fake)>;

#[derive(Clone)]
struct Fake {
    origin: PathBuf,
    proposals: RefCell<Vec<Proposal>>,
    statuses: RefCell<HashMap<String, Vec<(String, String)>>>,
    digests: RefCell<HashMap<String, String>>,
    ready: Cell<Option<bool>>,
    /// What Flux answers after the commit is on main.
    after: Cell<Option<bool>>,
    first_main: String,
    apps: Vec<&'static str>,
    /// Looks at which Flux still has an older main applied.
    stale: Cell<u32>,
    waited: Cell<u32>,
    /// How a rollout ends after a take-back.
    after_back: Cell<Option<bool>>,
    /// Looks at which Flux still tells of the red rollout after the take-back is on main.
    old_red: Cell<u32>,
    /// Looks at which Flux is red about a main from before the adoption.
    not_yet: Cell<u32>,
    /// Flux is content with the first main until the adoption lands, whatever else lands before it.
    lags: Cell<bool>,
    /// Beside the apps' own ones, one more Kustomization applies this folder.
    wide: RefCell<Option<String>>,
    /// Somebody has suspended the Kustomizations after the adoption landed.
    suspended: Cell<bool>,
    /// Flux never took up the adoption, so a take-back brings it nothing new.
    never_left: Cell<bool>,
    /// Commits that somebody else puts on main while a backup is made, one per backup.
    during: RefCell<Vec<String>>,
    /// What else happens while the first backup is made.
    meanwhile: RefCell<Option<Meanwhile>>,
    /// The backup units started, and what they do: write this stamp, or fail.
    backed_up: RefCell<Vec<String>>,
    backup: RefCell<Result<Option<PathBuf>, String>>,
}

impl Forge for Fake {
    fn proposals(&self) -> Result<Vec<Proposal>, String> {
        Ok(self.proposals.borrow().clone())
    }
    fn statuses(&self, sha: &str) -> Result<Vec<(String, String)>, String> {
        let green = [
            ("check / lint (push)", "success"),
            ("check / render (push)", "success"),
        ];
        Ok(self.statuses.borrow().get(sha).cloned().unwrap_or_else(|| {
            green
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        }))
    }
}

impl World for Fake {
    fn digest(&self, name: &str, tag: &str) -> Result<String, DigestError> {
        self.digests
            .borrow()
            .get(&format!("{name}:{tag}"))
            .cloned()
            .ok_or_else(|| DigestError::Missing("no such tag".into()))
    }
    fn back_up(&self, unit: &str) -> Result<(), String> {
        assert!(
            !git(&self.origin, &["log", "--format=%B", "main"]).contains("Adopted-From: "),
            "the backup is from before the update"
        );
        if let Some(sha) = self.during.borrow_mut().pop() {
            git(&self.origin, &["update-ref", "refs/heads/main", &sha]);
        }
        let happens = self.meanwhile.borrow_mut().take();
        if let Some(happens) = happens {
            happens(self);
        }
        self.backed_up.borrow_mut().push(unit.to_owned());
        if let Some(stamp) = self.backup.borrow().clone()? {
            // A real backup takes longer than the second its stamp counts in.
            if self.backed_up.borrow().len() > 1 {
                std::thread::sleep(std::time::Duration::from_millis(1100));
            }
            let at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            std::fs::write(stamp, format!("{at}\n")).unwrap();
        }
        Ok(())
    }
    fn kustomizations(&self) -> Result<Vec<Kustomization>, String> {
        let main = git(&self.origin, &["rev-parse", "main"]);
        let ours = || git(&self.origin, &["log", "--format=%B", "main"]).contains("Adopted-From: ");
        let applied = main != self.first_main && (!self.lags.get() || ours());
        let back = git(&self.origin, &["log", "-1", "--format=%B", "main"])
            .lines()
            .last()
            .is_some_and(|l| l.starts_with("Takes-Back: "));
        // Its source still holds what was there before this main: `red`, the adoption's, or `before`.
        let old_red = back && self.old_red.get() > 0;
        let not_yet = applied && !back && self.not_yet.get() > 0;
        let (content, origin, ready) = if !applied {
            ("before", self.first_main.clone(), self.ready.get())
        } else if old_red {
            let red = git(&self.origin, &["rev-parse", "main^"]);
            ("adopted", red, Some(false))
        } else if not_yet {
            ("other", self.first_main.clone(), Some(false))
        } else if back {
            ("before", main.clone(), self.after_back.get())
        } else {
            ("adopted", main.clone(), self.after.get())
        };
        let good = ready == Some(true) && self.stale.get() == 0;
        // A take-back that brings content which never left has nothing to apply: the commit Flux names stays the old one.
        let applied_sha = if applied && good && !self.never_left.get() {
            main
        } else {
            self.first_main.clone()
        };
        let origin = if self.stale.get() > 0 {
            self.first_main.clone()
        } else {
            origin
        };
        let folders = self.apps.iter().map(|app| (*app, format!("apps/{app}")));
        let wide = self.wide.borrow().clone().map(|path| ("wide", path));
        Ok(folders
            .chain(wide)
            .map(|(name, path)| Kustomization {
                id: format!("ns/{name}"),
                path,
                ready,
                suspended: applied && self.suspended.get(),
                wait: true,
                revision: format!("green@sha1:{applied_sha}"),
                applied: if good { content } else { "before" }.to_owned(),
                tried: content.to_owned(),
                content: content.to_owned(),
                origin: format!("green@sha1:{origin}"),
            })
            .collect())
    }
    fn pause(&self) {
        if self.not_yet.get() > 0 {
            self.not_yet.set(self.not_yet.get() - 1);
            self.waited.set(self.waited.get() + 1);
            return;
        }
        if self.old_red.get() > 0 {
            self.old_red.set(self.old_red.get() - 1);
            self.waited.set(self.waited.get() + 1);
            return;
        }
        let left = self.stale.get();
        assert!(left > 0, "the run waits: {:?}", self.after.get());
        self.stale.set(left - 1);
        self.waited.set(self.waited.get() + 1);
    }
}

struct Case {
    _dir: tempfile::TempDir,
    origin: PathBuf,
    work: PathBuf,
    settings: Settings,
    fake: Fake,
}

fn write(dir: &Path, path: &str, text: &str) {
    let p = dir.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// main holds one app; `change` makes the proposal's commit on a branch from it.
fn case(change: impl Fn(&Path)) -> Case {
    case_with("apps/a/spare.yaml", change)
}

/// As [`case`], with one more manifest at `extra` on main.
fn case_with(extra: &str, change: impl Fn(&Path)) -> Case {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.git");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    git(&work, &["init", "-q", "-b", "main"]);
    let gpg = dir.path().join("gpg");
    common::exec_file(&gpg, "#!/bin/sh\ncase \"$*\" in\n*--verify*) cat >/dev/null; echo '[GNUPG:] NEWSIG'; echo '[GNUPG:] GOODSIG AAAA t'; echo '[GNUPG:] VALIDSIG AAAA 2026-01-01 0 0 4 0 1 8 00 AAAA'; echo '[GNUPG:] TRUST_ULTIMATE';;\n*) cat >/dev/null; printf '\\n[GNUPG:] SIG_CREATED D 1 8 00 1 AAAA\\n' >&2; printf -- '-----BEGIN PGP SIGNATURE-----\\nstub\\n-----END PGP SIGNATURE-----\\n';;\nesac\n");
    git(&work, &["config", "gpg.program", gpg.to_str().unwrap()]);
    git(&work, &["config", "commit.gpgsign", "true"]);
    write(&work, "apps/a/deployment.yaml", &manifest("1.2.0", OLD));
    write(&work, "apps/a/two.yaml", &manifest("2.0.0", OLD));
    write(&work, extra, &manifest("1.2.0", OLD));
    write(&work, "apps/a/app-secret.yaml", "a: 1\n");
    write(
        &work,
        "apps/a/sealed.yaml",
        &(manifest("1.2.0", OLD) + "x: ENC[y]\n"),
    );
    write(
        &work,
        "apps/a/made.yaml",
        &("# GENERATED\n".to_owned() + &manifest("1.2.0", OLD)),
    );
    write(&work, "other/a/x.yaml", &manifest("1.2.0", OLD));
    write(&work, "apps/b/deployment.yaml", &manifest("1.2.0", OLD));
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-qm", "base"]);
    git(&work, &["push", "-q", origin.to_str().unwrap(), "main"]);
    let first_main = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["checkout", "-qb", "renovate/x"]);
    git(&work, &["config", "commit.gpgsign", "false"]);
    change(&work);
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-qm", "deps: update a"]);
    git(
        &work,
        &["push", "-q", origin.to_str().unwrap(), "renovate/x"],
    );
    let head = git(&work, &["rev-parse", "HEAD"]);

    let stamps = dir.path().join("backup/verified");
    std::fs::create_dir_all(&stamps).unwrap();
    let stamp = stamps.join("a");
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(&stamp, format!("{at}\n")).unwrap();
    let rules = Rules::parse(&format!(
        "root = \"apps/\"\nproposal_contexts = [\"check / lint (pull_request)\", \"check / render (pull_request)\"]\nignored_contexts = [\"check / signatures (pull_request)\"]\nmain_contexts = [\"check / lint (push)\", \"check / render (push)\"]\n[backup.a-files]\nstamp = \"{}\"\ndue = \"00:00\"\nzone = \"UTC\"\n[apps]\na = [\"a-files\"]\n[bot]\nlogin = \"bot\"\nemail = \"t@example.invalid\"\n",
        stamp.display()
    ))
    .unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let fake = Fake {
        origin: origin.clone(),
        proposals: RefCell::new(vec![Proposal {
            number: 7,
            title: "deps: update a".into(),
            branch: "renovate/x".into(),
            head: head.clone(),
            author: "bot".into(),
            draft: false,
        }]),
        statuses: RefCell::new(HashMap::from([(
            head,
            vec![
                (
                    "check / lint (pull_request)".to_string(),
                    "success".to_string(),
                ),
                (
                    "check / render (pull_request)".to_string(),
                    "success".to_string(),
                ),
                (
                    "check / signatures (pull_request)".to_string(),
                    "failure".to_string(),
                ),
            ],
        )])),
        digests: RefCell::new(HashMap::from([
            ("docker.io/o/a:1.3.0".to_string(), NEW.to_string()),
            ("docker.io/o/a:2.0.0".to_string(), NEW.to_string()),
            ("docker.io/o/a:2.1.0".to_string(), NEW.to_string()),
        ])),
        ready: Cell::new(Some(true)),
        after: Cell::new(Some(true)),
        first_main,
        apps: vec!["a"],
        stale: Cell::new(0),
        waited: Cell::new(0),
        after_back: Cell::new(Some(true)),
        old_red: Cell::new(0),
        not_yet: Cell::new(0),
        lags: Cell::new(false),
        wide: RefCell::new(None),
        suspended: Cell::new(false),
        never_left: Cell::new(false),
        during: RefCell::new(Vec::new()),
        meanwhile: RefCell::new(None),
        backed_up: RefCell::new(Vec::new()),
        backup: RefCell::new(Ok(None)),
    };
    let settings = Settings {
        rules,
        url: origin.to_string_lossy().into_owned(),
        ssh: String::new(),
        signing_key: "AAAA".into(),
        gpg: gpg.to_string_lossy().into_owned(),
        gnupg_home: None,
        metrics: Some(dir.path().join("metrics.prom")),
        state,
        dry_run: false,
    };
    std::env::set_var("GIT_AUTHOR_NAME", "t");
    std::env::set_var("GIT_AUTHOR_EMAIL", "t@example.invalid");
    std::env::set_var("GIT_COMMITTER_NAME", "t");
    std::env::set_var("GIT_COMMITTER_EMAIL", "t@example.invalid");
    Case {
        _dir: dir,
        origin,
        work,
        settings,
        fake,
    }
}

fn bump(tag: &'static str) -> impl Fn(&Path) {
    move |w| write(w, "apps/a/deployment.yaml", &manifest(tag, NEW))
}

fn main_of(c: &Case) -> String {
    git(&c.origin, &["rev-parse", "main"])
}

fn run(c: &Case) -> Outcome {
    adopt(&c.settings, &c.fake, &c.fake)
}

/// What the check itself says about the proposal.
fn why(c: &Case) -> String {
    let head = c.fake.proposals.borrow()[0].head.clone();
    let git = cidq::gitproc::Git::in_dir(&c.origin);
    cidq::adopt::check::check(&git, &c.settings.rules, &main_of(c), &head)
        .err()
        .unwrap_or_default()
}

/// Nothing lands and the run ends well.
fn refused(c: &Case, what: &str) {
    assert_eq!(run(c), Outcome::Done, "{what}");
    assert_eq!(main_of(c), c.fake.first_main, "{what}: main moved");
}

#[test]
fn a_green_image_step_lands_as_one_signed_commit_on_main() {
    let c = case(bump("1.3.0"));
    assert_eq!(run(&c), Outcome::Done);
    let main = main_of(&c);
    assert_ne!(main, c.fake.first_main);
    let commit = git(&c.origin, &["cat-file", "commit", &main]);
    assert!(
        commit.contains("gpgsig -----BEGIN PGP SIGNATURE-----"),
        "{commit}"
    );
    assert_eq!(commit.matches("\nparent ").count(), 1, "{commit}");
    assert!(commit.contains(&format!("parent {}", c.fake.first_main)));
    assert!(commit.contains("Adopted-From: renovate/x@"));
    assert_eq!(
        git(&c.origin, &["show", "main:apps/a/deployment.yaml"]),
        manifest("1.3.0", NEW).trim_end()
    );
    assert!(!c.settings.state.join("applying").exists());
    assert!(!c.settings.state.join("stopped").exists());
}

#[test]
fn main_that_moved_elsewhere_keeps_its_change() {
    let c = case(bump("1.3.0"));
    git(&c.work, &["checkout", "-q", "main"]);
    git(&c.work, &["config", "commit.gpgsign", "true"]);
    write(&c.work, "apps/b/deployment.yaml", "other: 1\n");
    git(&c.work, &["commit", "-qam", "other"]);
    git(&c.work, &["push", "-q", c.origin.to_str().unwrap(), "main"]);
    let mut c = c;
    c.fake.first_main = main_of(&c);
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(
        git(&c.origin, &["show", "main:apps/b/deployment.yaml"]),
        "other: 1"
    );
    assert_eq!(
        git(&c.origin, &["show", "main:apps/a/deployment.yaml"]),
        manifest("1.3.0", NEW).trim_end()
    );
}

#[test]
fn what_is_not_an_image_line_is_refused() {
    type Edit = (&'static str, &'static str, fn(&Path));
    let edits: [Edit; 10] = [
        ("another line too", "a change outside an image line", |w| {
            write(
                w,
                "apps/a/deployment.yaml",
                &manifest("1.3.0", NEW).replace("args: [x]", "args: [y]"),
            )
        }),
        (
            "the comment of the line",
            "a change outside an image line",
            |w| {
                write(
                    w,
                    "apps/a/deployment.yaml",
                    &manifest("1.3.0", NEW).replace("# why", "# other"),
                )
            },
        ),
        ("an added line", "lines were added or removed", |w| {
            write(
                w,
                "apps/a/deployment.yaml",
                &(manifest("1.3.0", NEW) + "      privileged: true\n"),
            )
        }),
        ("a new file", "added, removed", |w| {
            write(w, "apps/a/new.yaml", &manifest("1.3.0", NEW))
        }),
        ("outside the manifests", "added, removed", |w| {
            write(w, ".forgejo/workflows/x.yml", "a: 1\n")
        }),
        ("a secret file", "a key or secret file", |w| {
            write(w, "apps/a/app-secret.yaml", "a: 2\n")
        }),
        ("a key file", "added, removed", |w| {
            write(w, "allowed-signers.gpg.txt", "x\n")
        }),
        ("a removed file", "added, removed", |w| {
            std::fs::remove_file(w.join("apps/a/two.yaml")).unwrap()
        }),
        ("a renamed file", "added, removed", |w| {
            std::fs::rename(w.join("apps/a/two.yaml"), w.join("apps/a/three.yaml")).unwrap()
        }),
        ("another mode", "added, removed", |w| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                w.join("apps/a/two.yaml"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }),
    ];
    for (what, reason, edit) in edits {
        let c = case(edit);
        assert!(why(&c).contains(reason), "{what}: {}", why(&c));
        refused(&c, what);
    }
}

#[test]
fn a_digest_that_is_not_the_tags_is_refused() {
    let c = case(bump("1.3.0"));
    c.fake
        .digests
        .borrow_mut()
        .insert("docker.io/o/a:1.3.0".into(), OLD.into());
    refused(&c, "another digest");
    c.fake.digests.borrow_mut().clear();
    refused(&c, "a tag the registry does not know");
}

#[test]
fn a_major_waits_unless_the_rules_let_it_through() {
    let mut c = case(bump("2.0.0"));
    assert!(why(&c).contains("a major version"), "{}", why(&c));
    refused(&c, "a major");
    c.settings.rules.majors.push(Major {
        image: "docker.io/o/a".into(),
        tag: "2.0.0".into(),
    });
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main);
}

#[test]
fn versions() {
    let image = |tag: &str, digest: &str| Image {
        name: "o/a".into(),
        tag: tag.into(),
        digest: digest.into(),
    };
    let ok = [
        ("1.2.0", "1.3.0"),
        ("v0.16.84", "v0.16.87"),
        ("3.22", "3.25"),
        ("9.2.1-alpine3.24", "9.2.1-alpine3.25"),
        ("latest", "latest"),
        ("0.8.0-pg16", "0.8.1-pg16"),
    ];
    for (a, b) in ok {
        cidq::adopt::rules::step(&image(a, OLD), &image(b, NEW), &[])
            .unwrap_or_else(|e| panic!("{e}"));
    }
    let not = [
        ("1.3.0", "1.2.0"),
        ("1.2.0", "2.0.0"),
        ("v5.12.0", "v6.0.1"),
        ("1.2.0", "1.3.0-rc1"),
        ("latest", "stable"),
        ("0.8.0-pg16", "0.8.0-pg17"),
        ("0.8.0-pg16", "0.9.0-pg15"),
        ("9.2.1-alpine3.24", "9.2.1-alpine4.0"),
        ("9.2.1-alpine3.25", "9.2.1-alpine3.24"),
        ("1.2.0-alpine", "1.3.0"),
    ];
    for (a, b) in not {
        assert!(
            cidq::adopt::rules::step(&image(a, OLD), &image(b, NEW), &[]).is_err(),
            "{a} to {b}"
        );
    }
}

#[test]
fn a_proposal_that_is_not_green_or_is_held_stays() {
    let c = case(bump("1.3.0"));
    let head = c.fake.proposals.borrow()[0].head.clone();
    let green = c.fake.statuses.borrow()[&head].clone();
    for (what, context, state) in [
        ("lint red", "check / lint (pull_request)", "failure"),
        ("another check pending", "other", "pending"),
    ] {
        let mut s = green.clone();
        s.retain(|(c, _)| c != context);
        s.push((context.into(), state.into()));
        c.fake.statuses.borrow_mut().insert(head.clone(), s);
        refused(&c, what);
    }
    c.fake
        .statuses
        .borrow_mut()
        .insert(head.clone(), Vec::new());
    refused(&c, "no status at all");
    c.fake.statuses.borrow_mut().insert(head.clone(), green);
    c.fake.proposals.borrow_mut()[0].branch = "renovate/data-hold-x".into();
    refused(&c, "a data hold");
}

#[test]
fn nothing_goes_onto_a_red_main() {
    let c = case(bump("1.3.0"));
    c.fake.statuses.borrow_mut().insert(
        c.fake.first_main.clone(),
        vec![("check / lint (push)".into(), "failure".into())],
    );
    refused(&c, "red main");
}

#[test]
fn a_link_planted_as_a_stamp_is_no_backup() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let backup = |c: &Case| c.settings.state.parent().unwrap().join("backup");

    // To a file the run may not read, and to one that would pass if it were followed.
    for mode in [0o000, 0o600] {
        let c = case(bump("1.3.0"));
        let stamp = backup(&c).join("verified/a");
        let secret = backup(&c).join("secret");
        std::fs::rename(&stamp, &secret).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(mode)).unwrap();
        symlink(&secret, &stamp).unwrap();
        refused(&c, "a link as the stamp");
    }

    // An arrival that is a link to something old must not say that nothing is running, and a failure counts as
    // whatever it is.
    for what in ["arrived", "failed"] {
        let c = case(bump("1.3.0"));
        std::fs::create_dir_all(backup(&c).join(what)).unwrap();
        symlink("/nonexistent", backup(&c).join(what).join("a")).unwrap();
        refused(&c, what);
    }
}

#[test]
fn an_app_whose_backup_is_not_done_or_that_is_not_listed_stays() {
    let beside =
        |c: &Case, what: &str| c.settings.state.parent().unwrap().join("backup").join(what);
    let mut kept: Vec<(&str, Case)> = Vec::new();
    for what in ["old", "future", "a link", "none", "failed", "running"] {
        kept.push((what, case(bump("1.3.0"))));
    }
    for (what, c) in kept {
        let stamp = beside(&c, "verified").join("a");
        match what {
            "old" => std::fs::write(&stamp, "1000\n").unwrap(),
            "future" => std::fs::write(&stamp, "99999999999\n").unwrap(),
            "a link" => {
                std::fs::rename(&stamp, stamp.with_extension("real")).unwrap();
                std::os::unix::fs::symlink(stamp.with_extension("real"), &stamp).unwrap();
            }
            "none" => std::fs::remove_file(&stamp).unwrap(),
            _ => {
                let dir = beside(
                    &c,
                    if what == "failed" {
                        "failed"
                    } else {
                        "arrived"
                    },
                );
                std::fs::create_dir_all(&dir).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(20));
                std::fs::write(dir.join("a"), "1\n").unwrap();
            }
        }
        refused(&c, what);
    }
    let mut c = case(bump("1.3.0"));
    c.settings.rules.apps.clear();
    refused(&c, "an app that is not listed");
    // no backup by decision
    c.settings
        .rules
        .apps
        .insert("a".into(), Backup::None("stateless".into()));
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main);
}

#[test]
fn flux_must_be_ready_before() {
    for ready in [Some(false), None] {
        let c = case(bump("1.3.0"));
        c.fake.ready.set(ready);
        refused(&c, "not ready");
    }
}

#[test]
fn a_red_rollout_of_an_app_with_data_stops_and_is_not_taken_back() {
    let c = case(bump("1.3.0"));
    c.fake.after.set(Some(false));
    assert_eq!(run(&c), Outcome::Stopped);
    let main = main_of(&c);
    assert_ne!(main, c.fake.first_main, "the commit stays");
    assert!(
        std::fs::read_to_string(c.settings.metrics.as_ref().unwrap())
            .unwrap()
            .contains("cidq_adopt_stopped 1")
    );
    c.fake.after.set(Some(true));
    assert_eq!(run(&c), Outcome::Stopped);
    assert_eq!(main_of(&c), main);
}

#[test]
fn a_red_check_on_main_after_it_stops() {
    let mut c = case(bump("1.3.0"));
    c.fake.after.set(None);
    // every commit other than the first is red
    let first = c.fake.first_main.clone();
    let green = vec![
        ("check / lint (push)".to_string(), "success".to_string()),
        ("check / render (push)".to_string(), "success".to_string()),
    ];
    c.fake.statuses.borrow_mut().insert(first, green);
    c.settings.rules.main_contexts = vec!["check / lint (push)".into()];
    struct Red(Fake);
    impl Forge for Red {
        fn proposals(&self) -> Result<Vec<Proposal>, String> {
            self.0.proposals()
        }
        fn statuses(&self, sha: &str) -> Result<Vec<(String, String)>, String> {
            if self.0.statuses.borrow().contains_key(sha) {
                return self.0.statuses(sha);
            }
            Ok(vec![("check / lint (push)".into(), "failure".into())])
        }
    }
    assert_eq!(
        adopt(&c.settings, &Red(c.fake.clone()), &c.fake),
        Outcome::Stopped
    );
}

#[test]
fn both_switches_and_the_dry_run_change_nothing() {
    let c = case(bump("1.3.0"));
    std::fs::write(c.settings.state.join("off"), "").unwrap();
    refused(&c, "the off file");
    let mut c = case(bump("1.3.0"));
    c.settings.dry_run = true;
    refused(&c, "dry run");
    let mut c = case(bump("1.3.0"));
    git(&c.work, &["checkout", "-q", "main"]);
    git(&c.work, &["config", "commit.gpgsign", "true"]);
    write(&c.work, "ci/adopt-off", "");
    git(&c.work, &["add", "-A"]);
    git(&c.work, &["commit", "-qm", "off"]);
    git(&c.work, &["push", "-q", c.origin.to_str().unwrap(), "main"]);
    c.fake.first_main = main_of(&c);
    refused(&c, "the marker on main");
}

#[test]
fn flux_answers_are_read() {
    let k = cidq::adopt::outside::parse_kustomizations(
        r#"{"items":[{"kind":"ExternalArtifact","metadata":{"namespace":"other","name":"a"},"status":{"artifact":{"revision":"latest@sha256:ff"}}},{"kind":"ExternalArtifact","metadata":{"namespace":"ns","name":"a"},"status":{"artifact":{"revision":"latest@sha256:ee","metadata":{"org.opencontainers.image.revision":"green@sha1:dd"}}}},{"kind":"Kustomization","metadata":{"namespace":"ns","name":"a"},"spec":{"path":"./apps/a/","sourceRef":{"kind":"ExternalArtifact","name":"a"}},"status":{"lastAppliedRevision":"r","conditions":[{"type":"Ready","status":"Unknown"}]}}]}"#,
    )
    .unwrap();
    assert_eq!(
        (
            k[0].id.as_str(),
            k[0].path.as_str(),
            k[0].ready,
            k[0].suspended
        ),
        ("ns/a", "apps/a", None, false)
    );
    assert_eq!(k.len(), 1, "the artifact is no Kustomization");
    assert_eq!(
        (k[0].content.as_str(), k[0].origin.as_str()),
        ("latest@sha256:ee", "green@sha1:dd")
    );
    assert!(cidq::adopt::outside::parse_kustomizations(r#"{"items":[]}"#).is_err());
}

#[test]
fn the_rules_refuse_what_they_do_not_know() {
    let base = "root = \"m/\"\nproposal_contexts = [\"l\"]\nignored_contexts = []\nmain_contexts = [\"l\"]\n[backup.j]\nstamp = \"s\"\ndue = \"02:00\"\nzone = \"UTC\"\n[apps]\na = [\"j\"]\nb = { none = \"stateless\" }\n[bot]\nlogin = \"l\"\nemail = \"e\"\n";
    assert!(Rules::parse(base).is_ok());
    for (from, to) in [
        ("due = \"02:00\"", "due = \"2 o'clock\""),
        ("zone = \"UTC\"\n", ""),
        ("a = [\"j\"]", "a = [\"other\"]"),
        ("a = [\"j\"]", "a = []"),
        ("none = \"stateless\"", "none = \"\""),
        ("proposal_contexts = [\"l\"]", "proposal_contexts = []"),
        ("root = \"m/\"", "root = \"m/\"\nsurprise = 1"),
        (
            "zone = \"UTC\"",
            "zone = \"UTC\"\nservice = \"dump.service\"",
        ),
    ] {
        let text = base.replace(from, to);
        assert_ne!(text, base);
        assert!(Rules::parse(&text).is_err(), "{to}");
    }
}

#[test]
fn a_main_head_nobody_signed_gets_no_signature_on_top() {
    let mut c = case(bump("1.3.0"));
    git(&c.work, &["checkout", "-q", "main"]);
    write(&c.work, "apps/b/deployment.yaml", "other: 1\n");
    git(
        &c.work,
        &["-c", "commit.gpgsign=false", "commit", "-qam", "unsigned"],
    );
    git(&c.work, &["push", "-q", c.origin.to_str().unwrap(), "main"]);
    c.fake.first_main = main_of(&c);
    assert_eq!(run(&c), Outcome::Fault);
    assert_eq!(main_of(&c), c.fake.first_main);
}

#[test]
fn every_step_is_judged_also_when_two_arrive_at_one_image() {
    // deployment.yaml comes from 1.2.0 (a major), two.yaml is on 2.x already; the second must not hide the first
    let c = case(|w| {
        write(w, "apps/a/deployment.yaml", &manifest("2.1.0", NEW));
        write(w, "apps/a/two.yaml", &manifest("2.1.0", NEW));
    });
    assert!(why(&c).contains("a major version"), "{}", why(&c));
    refused(&c, "the major of one file");
}

#[test]
fn bytes_that_are_not_text_are_refused() {
    let c = case(|w| {
        let mut bytes = manifest("1.3.0", NEW).into_bytes();
        bytes.extend_from_slice(b"# \xff\n");
        std::fs::write(w.join("apps/a/deployment.yaml"), bytes).unwrap();
    });
    assert!(why(&c).contains("not plain text"), "{}", why(&c));
    refused(&c, "not text");
}

#[test]
fn files_that_may_not_change_are_refused_by_name_or_content() {
    let cases: [(&str, &str, &str); 3] = [
        ("apps/a/sealed.yaml", "x: ENC[y]\n", "a key or secret file"),
        ("apps/a/made.yaml", "# GENERATED\n", "a generated file"),
        ("other/a/x.yaml", "", "not a manifest below"),
    ];
    for (path, extra, reason) in cases {
        let c = case(move |w| {
            let image = manifest("1.3.0", NEW);
            let text = if extra.starts_with('#') {
                format!("{extra}{image}")
            } else {
                image + extra
            };
            write(w, path, &text);
        });
        assert!(why(&c).contains(reason), "{path}: {}", why(&c));
        refused(&c, path);
    }
}

#[test]
fn several_apps_in_one_proposal_are_refused() {
    let mut c = case(|w| {
        write(w, "apps/a/deployment.yaml", &manifest("1.3.0", NEW));
        write(w, "apps/b/deployment.yaml", &manifest("1.3.0", NEW));
    });
    c.settings
        .rules
        .apps
        .insert("b".into(), Backup::None("stateless".into()));
    c.fake.apps = vec!["a", "b"];
    assert!(why(&c).contains("more than one app"), "{}", why(&c));
    refused(&c, "several apps");

    // Several files of one app still land together as one commit.
    let c = case(|w| {
        write(w, "apps/a/deployment.yaml", &manifest("1.3.0", NEW));
        write(w, "apps/a/two.yaml", &manifest("2.1.0", NEW));
    });
    assert_eq!(run(&c), Outcome::Done);
    let message = git(&c.origin, &["log", "-1", "--format=%B", "main"]);
    let first = format!("  docker.io/o/a: 1.2.0@{OLD} -> 1.3.0@{NEW}");
    let second = format!("  docker.io/o/a: 2.0.0@{OLD} -> 2.1.0@{NEW}");
    assert!(
        message.contains(&format!("a:\n{first}\n{second}\n")),
        "{message}"
    );
}

#[test]
fn a_secrets_path_is_refused_and_a_name_that_only_mentions_secrets_is_not() {
    for (path, refused_as_secret) in [
        ("apps/a/secrets/x.yaml", true),
        ("apps/a/secret.yaml", true),
        ("apps/a/db.enc.yaml", true),
        ("apps/a/signing-key.yaml", true),
        ("apps/a/Deployment-external-secrets.yaml", false),
        ("apps/a/valkey.yaml", false),
    ] {
        let c = case_with(path, move |w| write(w, path, &manifest("1.3.0", NEW)));
        assert_eq!(
            why(&c).contains("a key or secret file"),
            refused_as_secret,
            "{path}: {}",
            why(&c)
        );
    }
}

#[test]
fn a_rebuild_under_the_same_tag_goes_through() {
    let c = case(|w| write(w, "apps/a/deployment.yaml", &manifest("1.2.0", NEW)));
    c.fake
        .digests
        .borrow_mut()
        .insert("docker.io/o/a:1.2.0".into(), NEW.into());
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main);
}

#[test]
fn what_a_person_took_back_is_not_signed_again() {
    let c = case(bump("1.3.0"));
    assert_eq!(run(&c), Outcome::Done);
    // the person's revert; the proposal is still open
    git(&c.work, &["checkout", "-q", "main"]);
    git(&c.work, &["pull", "-q", c.origin.to_str().unwrap(), "main"]);
    git(&c.work, &["config", "commit.gpgsign", "true"]);
    write(&c.work, "apps/a/deployment.yaml", &manifest("1.2.0", OLD));
    git(&c.work, &["commit", "-qam", "take it back"]);
    git(&c.work, &["push", "-q", c.origin.to_str().unwrap(), "main"]);
    let reverted = main_of(&c);
    let again = Fake {
        first_main: reverted.clone(),
        ..c.fake.clone()
    };
    assert!(why(&c).contains("was taken back"), "{}", why(&c));
    assert_eq!(adopt(&c.settings, &again, &again), Outcome::Done);
    assert_eq!(main_of(&c), reverted);
}

#[test]
fn an_older_main_that_flux_applies_is_not_ours() {
    let c = case(bump("1.3.0"));
    c.fake.stale.set(2);
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(c.fake.waited.get(), 2);
    assert!(!c.settings.state.join("applying").exists());
}

#[test]
fn a_data_hold_goes_only_for_the_image_and_tag_the_rules_name() {
    let mut c = case(bump("2.0.0"));
    c.fake.proposals.borrow_mut()[0].branch = "renovate/data-hold-x".into();
    git(
        &c.work,
        &[
            "push",
            "-q",
            c.origin.to_str().unwrap(),
            "renovate/x:renovate/data-hold-x",
        ],
    );
    refused(&c, "no major named");
    c.settings.rules.majors.push(Major {
        image: "docker.io/o/a".into(),
        tag: "3.0.0".into(),
    });
    refused(&c, "another major named");
    c.settings.rules.majors.push(Major {
        image: "docker.io/o/a".into(),
        tag: "2.0.0".into(),
    });
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main);
}

#[test]
fn a_named_major_lets_no_later_rebuild_of_it_through_a_data_hold() {
    let mut c = case(|w| write(w, "apps/a/deployment.yaml", &manifest("1.2.0", NEW)));
    c.fake.proposals.borrow_mut()[0].branch = "renovate/data-hold-x".into();
    git(
        &c.work,
        &[
            "push",
            "-q",
            c.origin.to_str().unwrap(),
            "renovate/x:renovate/data-hold-x",
        ],
    );
    c.fake
        .digests
        .borrow_mut()
        .insert("docker.io/o/a:1.2.0".into(), NEW.into());
    c.settings.rules.majors.push(Major {
        image: "docker.io/o/a".into(),
        tag: "1.2.0".into(),
    });
    refused(&c, "a rebuild of a named tag");
}

#[test]
fn only_what_flux_can_watch_and_a_cronjob_is_named() {
    let of = |kind: &str| {
        let c = case(|w| write(w, "apps/a/spare.yaml", &manifest("1.3.0", NEW)));
        git(&c.work, &["checkout", "-q", "main"]);
        git(&c.work, &["config", "commit.gpgsign", "true"]);
        write(
            &c.work,
            "apps/a/spare.yaml",
            &manifest("1.2.0", OLD).replace("kind: Deployment", kind),
        );
        git(&c.work, &["commit", "-qam", "kind"]);
        git(&c.work, &["push", "-q", c.origin.to_str().unwrap(), "main"]);
        git(&c.work, &["checkout", "-qB", "renovate/x"]);
        git(&c.work, &["config", "commit.gpgsign", "false"]);
        write(
            &c.work,
            "apps/a/spare.yaml",
            &manifest("1.3.0", NEW).replace("kind: Deployment", kind),
        );
        git(&c.work, &["commit", "-qam", "deps"]);
        git(
            &c.work,
            &["push", "-qf", c.origin.to_str().unwrap(), "renovate/x"],
        );
        let head = git(&c.work, &["rev-parse", "HEAD"]);
        let git = cidq::gitproc::Git::in_dir(&c.origin);
        cidq::adopt::check::check(&git, &c.settings.rules, "refs/heads/main", &head)
    };
    assert_eq!(of("kind: CronJob").unwrap().cronjobs, ["apps/a/spare.yaml"]);
    assert!(of("kind: Cluster")
        .unwrap_err()
        .contains("cannot tell whether it runs"));
    assert!(of("metadata: {}").unwrap_err().contains("without a kind"));
}

#[test]
fn the_keyring_does_not_outlive_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("gnupg");
    std::fs::create_dir_all(home.join("private-keys-v1.d")).unwrap();
    std::fs::write(home.join("private-keys-v1.d/k"), "secret").unwrap();
    // a run that fails before it does anything: the environment names no rules
    let state = dir.path().to_string_lossy().into_owned();
    let keyring = format!("{state}/gnupg");
    let get = move |name: &str| match name {
        "ADOPT_STATE" => Some(state.clone()),
        "ADOPT_KEYRING" => Some(keyring.clone()),
        _ => None,
    };
    assert_eq!(cidq::adopt::run(&get, false), 1);
    assert!(!home.exists());
}

#[test]
fn flux_waiting_for_another_is_no_red_and_the_origin_commit_counts() {
    let k = cidq::adopt::outside::parse_kustomizations(
        r#"{"items":[{"kind":"Kustomization","metadata":{"namespace":"ns","name":"a.after"},"spec":{"path":"apps/a/after","wait":true},"status":{"lastAppliedRevision":"latest@sha256:aa","lastAppliedOriginRevision":"green@sha1:bb","conditions":[{"type":"Ready","status":"False","reason":"DependencyNotReady"}]}},{"kind":"Kustomization","metadata":{"namespace":"ns","name":"b"},"spec":{"path":"apps/b"},"status":{"lastAppliedRevision":"green@sha1:cc","conditions":[{"type":"Ready","status":"False","reason":"HealthCheckFailed"}]}}]}"#,
    )
    .unwrap();
    assert_eq!(
        (k[0].ready, k[0].wait, k[0].revision.as_str()),
        (None, true, "green@sha1:bb")
    );
    assert_eq!(
        (k[1].ready, k[1].wait, k[1].revision.as_str()),
        (Some(false), false, "green@sha1:cc")
    );
    let k = cidq::adopt::outside::parse_kustomizations(
        r#"{"items":[{"kind":"Kustomization","metadata":{"namespace":"ns","name":"c"},"spec":{"path":"apps/c"},"status":{"lastAttemptedRevision":"latest@sha256:dd","conditions":[{"type":"Ready","status":"False","reason":"ArtifactFailed"}]}}]}"#,
    )
    .unwrap();
    assert_eq!(
        (k[0].ready, k[0].tried.as_str()),
        (None, "latest@sha256:dd")
    );
}

#[test]
fn a_version_taken_back_stays_out_when_its_tag_is_built_again() {
    const REBUILT: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";
    let c = case(bump("1.3.0"));
    assert_eq!(run(&c), Outcome::Done);
    git(&c.work, &["checkout", "-q", "main"]);
    git(&c.work, &["pull", "-q", c.origin.to_str().unwrap(), "main"]);
    git(&c.work, &["config", "commit.gpgsign", "true"]);
    write(&c.work, "apps/a/deployment.yaml", &manifest("1.2.0", OLD));
    git(&c.work, &["commit", "-qam", "take it back"]);
    git(&c.work, &["push", "-q", c.origin.to_str().unwrap(), "main"]);
    // the bot offers the same tag, now with another digest
    git(&c.work, &["checkout", "-qB", "renovate/x", "main"]);
    git(&c.work, &["config", "commit.gpgsign", "false"]);
    write(
        &c.work,
        "apps/a/deployment.yaml",
        &manifest("1.3.0", REBUILT),
    );
    git(&c.work, &["commit", "-qam", "deps: rebuilt"]);
    git(
        &c.work,
        &["push", "-qf", c.origin.to_str().unwrap(), "renovate/x"],
    );
    c.fake.proposals.borrow_mut()[0].head = git(&c.work, &["rev-parse", "HEAD"]);
    assert!(why(&c).contains("was taken back"), "{}", why(&c));
}

/// A further manifest of app `a` on main, signed like the rest of main.
fn main_gets(c: &mut Case, path: &str, text: &str) {
    git(&c.work, &["checkout", "-q", "main"]);
    git(&c.work, &["config", "commit.gpgsign", "true"]);
    write(&c.work, path, text);
    git(&c.work, &["add", "-A"]);
    git(&c.work, &["commit", "-qm", "more"]);
    git(&c.work, &["push", "-q", c.origin.to_str().unwrap(), "main"]);
    c.fake.first_main = main_of(c);
}

fn held_by(manifest: &str, what: &str) {
    let mut c = case(bump("1.3.0"));
    main_gets(&mut c, "apps/a/more.yaml", manifest);
    let why = why(&c);
    assert!(why.contains("it waits for a person"), "{what}: {why}");
    refused(&c, what);
}

/// As [`held_by`], for what a backup answers: held in an app listed as one without data, let through in an app with backups.
fn held_without_backup_by(manifest: &str, what: &str) {
    let mut c = case(bump("1.3.0"));
    main_gets(&mut c, "apps/a/more.yaml", manifest);
    assert_eq!(why(&c), "", "{what}, with a backup");
    listed_without_data(&mut c);
    let why = why(&c);
    assert!(why.contains("it waits for a person"), "{what}: {why}");
    refused(&c, what);
}

fn listed_without_data(c: &mut Case) {
    c.settings
        .rules
        .apps
        .insert("a".into(), Backup::None("stateless".into()));
}

#[test]
fn a_red_rollout_of_an_app_without_data_is_taken_back() {
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    c.fake.after.set(Some(false));
    // Flux still tells of the red rollout for a while after the take-back is pushed.
    c.fake.old_red.set(2);
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(c.fake.waited.get(), 2);
    let log = git(&c.origin, &["log", "--format=%s", "main"]);
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        ["Take back \"deps: update a\"", "deps: update a", "base"]
    );
    let trees = git(&c.origin, &["log", "--format=%T", "main"]);
    let trees: Vec<_> = trees.lines().collect();
    assert_eq!(trees[0], trees[2], "main is as before");
    assert!(git(&c.origin, &["cat-file", "commit", "main"]).contains("gpgsig"));
    assert!(!c.settings.state.join("applying").exists());
    assert!(!c.settings.state.join("stopped").exists());
    // The version stays out, also when the program looks again.
    let main = main_of(&c);
    c.fake.first_main = main.clone();
    c.fake.after.set(Some(true));
    assert!(why(&c).contains("was taken back"), "{}", why(&c));
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(main_of(&c), main);
}

#[test]
fn a_take_back_that_ends_red_too_stops() {
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    c.fake.after.set(Some(false));
    c.fake.after_back.set(Some(false));
    assert_eq!(run(&c), Outcome::Stopped);
    assert_eq!(
        git(&c.origin, &["rev-list", "--count", "main"]),
        "3",
        "one take-back, not another"
    );
    assert!(c.settings.state.join("stopped").exists());
}

#[test]
fn a_take_back_cut_off_after_its_push_is_watched_to_its_end() {
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    c.fake.after.set(Some(false));
    c.fake.after_back.set(Some(false));
    assert_eq!(run(&c), Outcome::Stopped);
    // The state a kill between that push and Flux's answer leaves.
    std::fs::remove_file(c.settings.state.join("stopped")).unwrap();
    let back = main_of(&c);
    let base = git(&c.origin, &["rev-parse", "main^"]);
    std::fs::write(
        c.settings.state.join("applying"),
        format!("{back}\n{base}\nns/a\n"),
    )
    .unwrap();
    c.fake.old_red.set(1);
    c.fake.after_back.set(Some(true));
    assert_eq!(run(&c), Outcome::Done);
    assert!(!c.settings.state.join("applying").exists());
    assert_eq!(main_of(&c), back);
}

#[test]
fn a_red_answer_about_what_was_there_before_is_none_about_the_adoption() {
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    c.fake.not_yet.set(2);
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(c.fake.waited.get(), 2);
    assert_eq!(git(&c.origin, &["rev-list", "--count", "main"]), "2");
}

#[test]
fn a_red_that_may_be_another_commits_is_not_taken_back() {
    for (path, stops) in [
        ("apps/a/more.yaml", true),
        ("components/x/c.yaml", true),
        ("apps/b/more.yaml", false),
    ] {
        let (c, red, back) = cut_off_before_the_take_back();
        std::fs::write(
            c.settings.state.join("applying"),
            format!("{red}\n{}\nns/a\n", c.fake.first_main),
        )
        .unwrap();
        let other = somebody_adds(&c, &red, path, "a: 1\n");
        git(&c.origin, &["update-ref", "refs/heads/main", &other]);
        if stops {
            assert_eq!(run(&c), Outcome::Stopped, "{path}");
            assert_eq!(main_of(&c), other, "{path}");
        } else {
            assert_eq!(run(&c), Outcome::Done, "{path}");
            assert_eq!(git(&c.origin, &["rev-parse", "main^"]), other, "{path}");
            assert_ne!(main_of(&c), back);
        }
    }
}

#[test]
fn one_mixed_red_among_several_stops() {
    let (mut c, red, _) = cut_off_before_the_take_back();
    c.fake.apps = vec!["a", "b"];
    let first = &c.fake.first_main;
    let applying = c.settings.state.join("applying");
    std::fs::write(applying, format!("{red}\n{first}\nns/a\nns/b\n")).unwrap();
    let other = somebody_adds(&c, &red, "apps/a/more.yaml", "a: 1\n");
    git(&c.origin, &["update-ref", "refs/heads/main", &other]);
    assert_eq!(run(&c), Outcome::Stopped);
    assert_eq!(main_of(&c), other);
    let why = std::fs::read_to_string(c.settings.state.join("stopped")).unwrap();
    assert!(why.contains("another commit"), "{why}");
}

#[test]
fn a_take_back_leaves_an_app_somebody_touched_since() {
    // It keeps data now, beside the image that would go back.
    let (c, red, _) = cut_off_before_the_take_back();
    let data = somebody_adds(&c, &red, "apps/a/pvc.yaml", "kind: PersistentVolumeClaim\n");
    git(&c.origin, &["update-ref", "refs/heads/main", &data]);
    assert_eq!(run(&c), Outcome::Stopped);
    assert_eq!(main_of(&c), data);

    // The file went to another app since: git would change it there.
    let (c, red, _) = cut_off_before_the_take_back();
    somebody_adds(&c, &red, "apps/b/more.yaml", "a: 1\n");
    git(
        &c.work,
        &["mv", "apps/a/deployment.yaml", "apps/b/moved.yaml"],
    );
    let moved = somebody_adds(&c, "HEAD", "apps/b/more.yaml", "a: 2\n");
    git(&c.origin, &["update-ref", "refs/heads/main", &moved]);
    assert_eq!(run(&c), Outcome::Stopped);
    assert_eq!(main_of(&c), moved);
}

#[test]
fn an_adoption_main_was_set_back_from_is_forgotten() {
    // Somebody set main back and put the same image there by hand: theirs, and nothing of ours to undo.
    let (c, red, _) = cut_off_before_the_take_back();
    let first = c.fake.first_main.clone();
    let image = git(
        &c.origin,
        &["show", &format!("{red}:apps/a/deployment.yaml")],
    ) + "\n";
    let theirs = somebody_adds(&c, &first, "apps/a/deployment.yaml", &image);
    git(&c.origin, &["update-ref", "refs/heads/main", &theirs]);
    c.fake.after.set(Some(true));
    c.fake.proposals.borrow_mut().clear();
    assert_eq!(run(&c), Outcome::Done);
    assert!(!c.settings.state.join("applying").exists());
    assert_eq!(main_of(&c), theirs);
}

#[test]
fn the_path_of_a_kustomization_is_read_without_dots() {
    for (written, read) in [
        (".", ""),
        ("./", ""),
        ("", ""),
        ("/", ""),
        ("./apps/./a//", "apps/a"),
        ("apps/a", "apps/a"),
    ] {
        let text = format!(
            r#"{{"items":[{{"kind":"Kustomization","metadata":{{"namespace":"ns","name":"a"}},"spec":{{"path":"{written}"}}}}]}}"#
        );
        assert_eq!(
            cidq::adopt::outside::parse_kustomizations(&text).unwrap()[0].path,
            read,
            "{written}"
        );
    }
}

#[test]
fn a_kustomization_of_more_than_the_app_stays() {
    for path in ["apps", ""] {
        let (c, _) = backed_by_a_unit();
        *c.fake.wide.borrow_mut() = Some(path.to_owned());
        refused(&c, "one Kustomization for all apps, beside the app's own");
        assert!(
            c.fake.backed_up.borrow().is_empty(),
            "nothing is backed up for it"
        );
    }
}

#[test]
fn a_take_back_waits_while_main_says_off() {
    let (c, red, _) = cut_off_before_the_take_back();
    let off = somebody_adds(&c, &red, "ci/adopt-off", "off\n");
    git(&c.origin, &["update-ref", "refs/heads/main", &off]);
    assert_eq!(run(&c), Outcome::Stopped);
    assert_eq!(main_of(&c), off);
}

#[test]
fn a_title_that_reads_like_a_take_back_is_a_title() {
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    let first = c.fake.first_main.clone();
    c.fake.proposals.borrow_mut()[0].title = format!("Takes-Back: {first}");
    assert_eq!(run(&c), Outcome::Done);
    let adoption = main_of(&c);
    assert_ne!(adoption, first);
    // Its push is recorded, and main went elsewhere: forgotten, and nothing is reverted.
    let other = somebody_adds(&c, &first, "apps/b/more.yaml", "a: 1\n");
    git(&c.origin, &["update-ref", "refs/heads/main", &other]);
    let applying = c.settings.state.join("applying");
    std::fs::write(applying, format!("{adoption}\n{first}\nns/a\n")).unwrap();
    assert_eq!(run(&c), Outcome::Done);
    assert!(!git(&c.origin, &["log", "--format=%s", "main"]).contains("Take back"));
}

#[test]
fn a_rollout_somebody_suspends_stops() {
    let c = case(bump("1.3.0"));
    c.fake.stale.set(1);
    c.fake.suspended.set(true);
    assert_eq!(run(&c), Outcome::Stopped);
}

#[test]
fn an_app_whose_last_change_has_not_rolled_out_waits() {
    for (path, waits) in [
        ("apps/a/more.yaml", true),
        ("components/x/c.yaml", true),
        ("apps/b/more.yaml", false),
    ] {
        let c = case(bump("1.3.0"));
        c.fake.lags.set(true);
        let other = somebody_adds(&c, &c.fake.first_main.clone(), path, "a: 1\n");
        git(&c.origin, &["update-ref", "refs/heads/main", &other]);
        assert_eq!(run(&c), Outcome::Done, "{path}");
        assert_eq!(main_of(&c) == other, waits, "{path}");
    }
}

#[test]
fn a_take_back_of_what_flux_never_took_up_ends() {
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    c.fake.after.set(Some(false));
    c.fake.never_left.set(true);
    assert_eq!(run(&c), Outcome::Done);
    assert!(git(&c.origin, &["log", "-1", "--format=%s", "main"]).starts_with("Take back"));
    assert!(!c.settings.state.join("applying").exists());
}

/// A red adoption on main, and the state a kill leaves between the record of its take-back and the push: the adoption, the
/// take-back, and the state's text.
fn cut_off_before_the_take_back() -> (Case, String, String) {
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    c.fake.after.set(Some(false));
    assert_eq!(run(&c), Outcome::Done);
    let back = main_of(&c);
    let red = git(&c.origin, &["rev-parse", "main^"]);
    git(&c.origin, &["update-ref", "refs/heads/main", &red]);
    std::fs::write(
        c.settings.state.join("applying"),
        format!("{back}\n{red}\nns/a\n"),
    )
    .unwrap();
    (c, red, back)
}

/// One more signed commit on top of `on`, made in the work folder and put on main.
fn somebody_adds(c: &Case, on: &str, path: &str, text: &str) -> String {
    git(
        &c.work,
        &["fetch", "-q", c.origin.to_str().unwrap(), "main"],
    );
    git(&c.work, &["checkout", "-q", "--detach", on]);
    git(&c.work, &["config", "commit.gpgsign", "true"]);
    write(&c.work, path, text);
    git(&c.work, &["add", "-A"]);
    git(&c.work, &["commit", "-qm", "somebody else"]);
    let sha = git(&c.work, &["rev-parse", "HEAD"]);
    git(
        &c.work,
        &[
            "push",
            "-q",
            c.origin.to_str().unwrap(),
            "HEAD:refs/heads/other",
        ],
    );
    sha
}

#[test]
fn a_take_back_cut_off_before_its_push_is_finished() {
    // Main has not moved: the first push may still arrive, so the same commit goes out.
    let (c, _, back) = cut_off_before_the_take_back();
    c.fake.old_red.set(1);
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(main_of(&c), back);
    assert!(!c.settings.state.join("applying").exists());

    // Something else landed in between: the red adoption is still taken back, and the other change stays.
    let (c, red, _) = cut_off_before_the_take_back();
    let other = somebody_adds(&c, &red, "apps/b/more.yaml", "a: 1\n");
    git(&c.origin, &["update-ref", "refs/heads/main", &other]);
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(git(&c.origin, &["rev-parse", "main^"]), other);
    assert!(git(&c.origin, &["log", "-1", "--format=%B", "main"])
        .contains(&format!("Takes-Back: {red}")));
    assert_eq!(
        git(&c.origin, &["show", "main:apps/a/deployment.yaml"]),
        manifest("1.2.0", OLD).trim()
    );
    assert_eq!(git(&c.origin, &["show", "main:apps/b/more.yaml"]), "a: 1");
    assert!(!c.settings.state.join("applying").exists());

    // Somebody took it back in the meantime: no empty commit on top.
    let (c, red, _) = cut_off_before_the_take_back();
    let theirs = somebody_adds(&c, &red, "apps/a/deployment.yaml", &manifest("1.2.0", OLD));
    git(&c.origin, &["update-ref", "refs/heads/main", &theirs]);
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(main_of(&c), theirs);
    assert!(!c.settings.state.join("applying").exists());
    assert!(!c.settings.state.join("stopped").exists());
}

#[test]
fn an_app_listed_with_data_since_is_no_longer_taken_back() {
    let (mut c, red, _) = cut_off_before_the_take_back();
    c.settings
        .rules
        .apps
        .insert("a".into(), Backup::Jobs(vec!["a-files".into()]));
    assert_eq!(run(&c), Outcome::Stopped);
    assert_eq!(main_of(&c), red);
}

#[test]
fn an_outage_during_a_take_back_is_a_fault_and_the_next_run_finishes_it() {
    let (c, red, back) = cut_off_before_the_take_back();
    // The forge takes no push now, and says so in no way that settles it.
    let hook = c.origin.join("hooks/pre-receive");
    common::exec_file(&hook, "#!/bin/sh\nexit 1\n");
    assert_eq!(run(&c), Outcome::Fault);
    assert_eq!(main_of(&c), red);
    assert!(c.settings.state.join("applying").exists());
    assert!(!c.settings.state.join("stopped").exists());
    std::fs::remove_file(&hook).unwrap();
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(main_of(&c), back);
}

#[test]
fn a_version_taken_back_stays_out_also_beside_a_container_that_has_it() {
    let two = |tag: &str, digest: &str| {
        manifest("1.3.0", NEW)
            + &format!("    - name: b\n      image: docker.io/o/a:{tag}@{digest}\n")
    };
    let mut c = case_with("apps/a/pair.yaml", |w| {
        write(w, "apps/a/pair.yaml", &two("1.3.0", NEW));
    });
    listed_without_data(&mut c);
    // The proposal's branch starts from a main whose second container is one behind.
    main_gets(&mut c, "apps/a/pair.yaml", &two("1.2.0", OLD));
    git(&c.work, &["checkout", "-qB", "renovate/x", "main"]);
    git(&c.work, &["config", "commit.gpgsign", "false"]);
    write(&c.work, "apps/a/pair.yaml", &two("1.3.0", NEW));
    git(&c.work, &["commit", "-qam", "deps: update a"]);
    git(
        &c.work,
        &["push", "-qf", c.origin.to_str().unwrap(), "renovate/x"],
    );
    let head = git(&c.work, &["rev-parse", "HEAD"]);
    let green = c.fake.statuses.borrow().values().next().unwrap().clone();
    c.fake.statuses.borrow_mut().insert(head.clone(), green);
    c.fake.proposals.borrow_mut()[0].head = head;
    c.fake.after.set(Some(false));
    assert_eq!(why(&c), "");
    assert_eq!(run(&c), Outcome::Done);
    assert!(git(&c.origin, &["log", "-1", "--format=%s", "main"]).starts_with("Take back"));
    assert!(why(&c).contains("was taken back"), "{}", why(&c));
}

/// The app `a` with a backup that a unit makes, whose stamp is old.
fn backed_by_a_unit() -> (Case, PathBuf) {
    let mut c = case(bump("1.3.0"));
    let job = c.settings.rules.jobs.get_mut("a-files").unwrap();
    job.unit = Some("dump.service".into());
    let stamp = PathBuf::from(&job.stamp);
    std::fs::write(&stamp, "1\n").unwrap();
    (c, stamp)
}

#[test]
fn an_app_with_data_is_backed_up_right_before_its_update() {
    let (mut c, stamp) = backed_by_a_unit();
    main_gets(&mut c, "apps/a/more.yaml", "kind: StatefulSet\n");
    *c.fake.backup.borrow_mut() = Ok(Some(stamp));
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main);
    assert_eq!(*c.fake.backed_up.borrow(), ["dump.service"]);
}

#[test]
fn without_its_backup_nothing_lands() {
    let (c, _) = backed_by_a_unit();
    *c.fake.backup.borrow_mut() = Err("it failed".into());
    refused(&c, "the unit failed");
    assert_eq!(c.fake.backed_up.borrow().len(), 1);
    let (c, _) = backed_by_a_unit();
    refused(&c, "the unit ended well and made no backup");
}

#[test]
fn a_stamp_that_the_backup_did_not_write_does_not_count() {
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // One from the future, as a wrong clock leaves it, and one that was already there.
    for ahead in [1000, 1] {
        let (c, stamp) = backed_by_a_unit();
        std::fs::write(&stamp, format!("{}\n", at + ahead)).unwrap();
        refused(&c, "an old stamp");
        assert_eq!(c.fake.backed_up.borrow().len(), 1);
    }
}

#[test]
fn an_app_that_changed_since_its_backup_gets_a_new_one() {
    for (path, backups) in [
        ("apps/a/more.yaml", 2),
        ("components/x/c.yaml", 2),
        ("apps/b/more.yaml", 1),
    ] {
        let (c, stamp) = backed_by_a_unit();
        *c.fake.backup.borrow_mut() = Ok(Some(stamp.clone()));
        let other = somebody_adds(&c, &c.fake.first_main, path, "a: 1\n");
        c.fake.during.borrow_mut().push(other.clone());
        assert_eq!(run(&c), Outcome::Done);
        assert_eq!(git(&c.origin, &["rev-parse", "main^"]), other, "{path}");
        assert_eq!(c.fake.backed_up.borrow().len(), backups, "{path}");
    }
    // Undone again it looks the same, and it ran in between.
    let (c, stamp) = backed_by_a_unit();
    *c.fake.backup.borrow_mut() = Ok(Some(stamp));
    let other = somebody_adds(&c, &c.fake.first_main, "apps/a/more.yaml", "a: 1\n");
    git(&c.work, &["revert", "--no-edit", &other]);
    let undone = somebody_adds(&c, "HEAD", "apps/b/more.yaml", "a: 1\n");
    c.fake.during.borrow_mut().push(undone);
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(c.fake.backed_up.borrow().len(), 2);

    // The same on a branch whose merge hides it.
    let (c, stamp) = backed_by_a_unit();
    *c.fake.backup.borrow_mut() = Ok(Some(stamp));
    let first = c.fake.first_main.clone();
    let side = somebody_adds(&c, &first, "apps/a/more.yaml", "a: 1\n");
    git(&c.work, &["revert", "--no-edit", &side]);
    let side = git(&c.work, &["rev-parse", "HEAD"]);
    git(&c.origin, &["update-ref", "-d", "refs/heads/other"]);
    somebody_adds(&c, &first, "apps/b/more.yaml", "a: 1\n");
    git(&c.work, &["merge", "-q", "--no-edit", &side]);
    let merged = somebody_adds(&c, "HEAD", "apps/b/more.yaml", "a: 2\n");
    c.fake.during.borrow_mut().push(merged);
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(c.fake.backed_up.borrow().len(), 2);
}

#[test]
fn a_volume_of_the_node_is_no_data_of_the_app() {
    let mut c = case(bump("1.3.0"));
    main_gets(
        &mut c,
        "apps/a/more.yaml",
        "kind: PersistentVolume\nspec:\n  local: { path: /srv/x }\n",
    );
    assert!(
        why(&c).contains("reaches storage outside its pod"),
        "{}",
        why(&c)
    );
}

#[test]
fn a_sign_the_rules_accept_by_name_does_not_hold_that_app() {
    let rights = "kind: Role\n---\nspec: { serviceAccountName: x }\n";
    let mut c = case(bump("1.3.0"));
    main_gets(&mut c, "apps/a/more.yaml", rights);
    let accept = |c: &mut Case, signs: &[&str]| {
        let signs = signs.iter().map(|s| (*s).to_string()).collect();
        c.settings.rules.accepts.insert("a".into(), signs);
    };
    accept(&mut c, &["rights"]);
    assert!(why(&c).contains("has an account"), "{}", why(&c));
    accept(&mut c, &["rights", "account"]);
    assert_eq!(why(&c), "");
    // Without data and with a password: only the password is accepted.
    main_gets(&mut c, "apps/a/more.yaml", "secretKeyRef: { name: x }\n");
    listed_without_data(&mut c);
    assert!(why(&c).contains("holds a credential"), "{}", why(&c));
    accept(&mut c, &["credential"]);
    assert_eq!(why(&c), "");
    // What cannot be read is no sign to accept.
    main_gets(&mut c, "apps/a/more.yaml", "helmCharts:\n  - name: x\n");
    assert!(why(&c).contains("cannot be read"), "{}", why(&c));
}

#[test]
fn the_rules_of_an_app_are_read_whole() {
    let rules = |apps: &str| {
        Rules::parse(&format!("root = \"apps/\"\nproposal_contexts = [\"a\"]\nignored_contexts = []\nmain_contexts = [\"b\"]\n[backup.db]\nstamp = \"/s\"\ndue = \"00:00\"\nzone = \"UTC\"\nunit = \"dump.service\"\n[bot]\nlogin = \"b\"\nemail = \"b\"\n[apps]\n{apps}\n"))
    };
    let r = rules("a = { backups = [\"db\"], accepts = [\"rights\"] }\nb = { none = \"x\", accepts = [\"credential\"] }\nc = [\"db\"]").unwrap();
    assert_eq!(r.apps["a"], Backup::Jobs(vec!["db".into()]));
    assert_eq!(r.apps["b"], Backup::None("x".into()));
    assert_eq!(r.apps["c"], r.apps["a"]);
    assert_eq!(r.accepts["a"], ["rights"]);
    assert_eq!(r.jobs["db"].unit.as_deref(), Some("dump.service"));
    for bad in [
        "a = { backups = [\"db\"], accepts = [\"everything\"] }",
        "a = { backups = [\"db\"], none = \"x\" }",
        "a = { backup = [\"db\"] }",
        "a = { accepts = [\"rights\"] }",
        "a = { backups = [] }",
    ] {
        assert!(rules(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_refused_proposal_starts_no_backup() {
    let (c, stamp) = backed_by_a_unit();
    *c.fake.backup.borrow_mut() = Ok(Some(stamp));
    c.fake.digests.borrow_mut().clear();
    refused(&c, "no such tag at the registry");
    assert!(c.fake.backed_up.borrow().is_empty());
}

#[test]
fn the_forge_and_what_writes_to_it_wait_for_a_person() {
    held_by("kind: Deployment\nspec:\n  volumes:\n    - name: d\n      hostPath: { path: /srv/forgejo/data }\n", "forgejo");
    held_without_backup_by("env:\n  - name: T\n    valueFrom: { secretKeyRef: { name: forge-bridge-renovate, key: t } }\n", "a forge token");
}

#[test]
fn databases_and_stores_wait_for_a_person() {
    held_without_backup_by("kind: StatefulSet\n", "MariaDB, mongo");
    held_without_backup_by(
        "volumes:\n  - persistentVolumeClaim:\n      claimName: valkey\n",
        "valkey, tuwunel",
    );
    held_without_backup_by("kind: PersistentVolumeClaim\n", "a claim");
    held_without_backup_by(
        "envFrom:\n  - secretRef:\n      name: planka-env\n",
        "a database behind a password",
    );
    held_without_backup_by("kind: ExternalSecret\n", "mail and its stores");
    held_without_backup_by(
        "volumes:\n  - name: c\n    secret:\n      secretName: stalwart\n",
        "a mounted credential",
    );
    held_without_backup_by("volumes:\n  - name: c\n    projected:\n      sources:\n        - secret:\n            name: overleaf-env\n", "a projected credential");
}

#[test]
fn backup_and_storage_programs_wait_for_a_person() {
    held_by(
        "volumes:\n  - name: s\n    csi: { driver: csi.juicefs.com }\n",
        "a mounted store",
    );
    held_by("volumes:\n  - nfs:\n      server: s\n", "nfs");
    held_without_backup_by("secretName: \"app-backup-push\"\n", "a backup program");
}

#[test]
fn what_reaches_the_node_or_the_kernel_waits_for_a_person() {
    held_by(
        "kind: DaemonSet\nspec:\n  hostPID: true\n",
        "host processes",
    );
    held_by("securityContext: { privileged: true }\n", "privileged");
    held_by("securityContext: {\"privileged\":true}\n", "privileged");
    held_by(
        "metadata: {\"note\":\"issue #4\",\"x\":{\"privileged\":true}}\n",
        "privileged",
    );
    held_by("securityContext:\n  privileged: yes\n", "privileged");
    held_without_backup_by(
        "volumes:\n  - secret: # use \"name\", not \"secretName\"\n      name: db-password\n",
        "credential",
    );
    held_by(
        "{\"commonAnnotations\":{\"t\":\"issue #4\"},\"components\":[\"../../other/db\"]}\n",
        "outside its folder",
    );
    held_by("securityContext:\n  privileged:\n    true\n", "privileged");
}

#[test]
fn operators_and_crds_wait_for_a_person() {
    held_by("kind: ClusterRoleBinding\n", "an operator");
    held_by("spec:\n  serviceAccountName: reloader\n", "an account");
    held_by("kind: CustomResourceDefinition\n", "a CRD");
    held_by("kind: ValidatingWebhookConfiguration\n", "a webhook");
    held_by(
        "resources:\n  - ../shared/x.yaml\n",
        "manifests from elsewhere",
    );
    // the repository's shared parts are judged with the app
    let mut c = case(bump("1.3.0"));
    main_gets(&mut c, "components/x/c.yaml", "kind: ClusterRole\n");
    main_gets(
        &mut c,
        "apps/a/k.yaml",
        "components:\n  - ../../components/x\n",
    );
    refused(&c, "a shared part with rights");
}

#[test]
fn a_real_statefulset_is_held_and_a_patch_naming_one_is_not() {
    let patch = "kind: Component\npatches:\n  - target:\n      kind: StatefulSet\n    patch: |\n      - op: add\n        path: /spec/template/spec/priorityClassName\n        value: low\n";
    // A component patch targeting StatefulSet on an app without one goes through.
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    main_gets(&mut c, "components/x/c.yaml", patch);
    main_gets(
        &mut c,
        "apps/a/k.yaml",
        "components:\n  - ../../components/x\n",
    );
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main, "{}", why(&c));

    // A kustomize patch in the app's own folder targeting StatefulSet on an app without one goes through.
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    main_gets(
        &mut c,
        "apps/a/kustomization.yaml",
        &patch.replace("kind: Component", "kind: Kustomization"),
    );
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main, "{}", why(&c));

    // An app whose own manifests contain a real StatefulSet is held even alongside the patch.
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    main_gets(&mut c, "components/x/c.yaml", patch);
    main_gets(
        &mut c,
        "apps/a/k.yaml",
        "components:\n  - ../../components/x\n",
    );
    main_gets(&mut c, "apps/a/sts.yaml", "kind: StatefulSet\n");
    assert!(why(&c).contains("it waits for a person"), "{}", why(&c));
    refused(&c, "own real StatefulSet");

    // A real StatefulSet document inside a shared component is also held.
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    main_gets(
        &mut c,
        "components/x/c.yaml",
        "kind: Component\n---\nkind: StatefulSet\n",
    );
    main_gets(
        &mut c,
        "apps/a/k.yaml",
        "components:\n  - ../../components/x\n",
    );
    assert!(why(&c).contains("it waits for a person"), "{}", why(&c));
    refused(&c, "real StatefulSet in component");
}

#[test]
fn a_file_named_only_as_a_patch_creates_no_statefulset() {
    let component = "kind: Component\npatches:\n- target: {kind: Deployment}\n  path: d.yaml\n- target: {kind: StatefulSet}\n  path: s.yaml\nreplacements:\n- targets:\n  - select: {kind: StatefulSet}\n    fieldPaths: [spec.x]\n";
    let with = |component: &str, file: &str, content: &str| {
        let mut c = case(bump("1.3.0"));
        listed_without_data(&mut c);
        main_gets(&mut c, "components/x/kustomization.yaml", component);
        main_gets(&mut c, "components/x/d.yaml", "kind: Deployment\n");
        main_gets(&mut c, &format!("components/x/{file}"), content);
        main_gets(
            &mut c,
            "apps/a/kustomization.yaml",
            "components:\n- ../../components/x\n",
        );
        c
    };
    let c = with(component, "s.yaml", "kind: StatefulSet\nspec: {}\n");
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main, "{}", why(&c));

    // The same file as a resource too, a file no patch names, a comment that names it, and every other sign in the patch.
    let listed = format!("{component}resources:\n- s.yaml\n");
    let dotted = format!("{component}resources:\n- ./s.yaml\n");
    let comment = component.replace("  path: s.yaml", "  # path: s.yaml");
    let claims = "kind: StatefulSet\nspec:\n  volumeClaimTemplates: []\n";
    for (component, file, content, what) in [
        (
            listed.as_str(),
            "s.yaml",
            "kind: StatefulSet\n",
            "also a resource",
        ),
        (
            dotted.as_str(),
            "s.yaml",
            "kind: StatefulSet\n",
            "also a resource, dotted",
        ),
        (
            component,
            "other.yaml",
            "kind: StatefulSet\n",
            "not a patch",
        ),
        (
            comment.as_str(),
            "s.yaml",
            "kind: StatefulSet\n",
            "named in a comment",
        ),
        (component, "s.yaml", claims, "a patch that adds a claim"),
    ] {
        let c = with(component, file, content);
        assert!(
            why(&c).contains("keeps data on a volume"),
            "{what}: {}",
            why(&c)
        );
        refused(&c, what);
    }
}

#[test]
fn an_app_that_holds_nothing_still_goes_through() {
    let mut c = case(bump("1.3.0"));
    main_gets(&mut c, "apps/a/tls.yaml", "# a persistentVolumeClaim: none\nkind: Certificate\nspec:\n  secretName: a-tls\n  volumes:\n    - name: t\n      secret: { secretName: a-tls }\n  annotations:\n    secret.reloader.stakater.com/reload: a-tls\n  securityContext: { privileged: false }\n");
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main, "{}", why(&c));
}

#[test]
fn only_the_bots_own_proposal_and_commits_are_adopted() {
    let c = case(bump("1.3.0"));
    c.fake.proposals.borrow_mut()[0].author = "someone".into();
    refused(&c, "a foreign author");
    let add = |args: &[&str], what: &str| {
        let c = case(bump("1.3.0"));
        git(&c.work, &["config", "commit.gpgsign", "false"]);
        git(&c.work, args);
        git(
            &c.work,
            &["push", "-q", c.origin.to_str().unwrap(), "renovate/x"],
        );
        let head = git(&c.work, &["rev-parse", "HEAD"]);
        let first = c.fake.proposals.borrow()[0].head.clone();
        let statuses = c.fake.statuses.borrow()[&first].clone();
        c.fake.statuses.borrow_mut().insert(head.clone(), statuses);
        c.fake.proposals.borrow_mut()[0].head = head;
        refused(&c, what);
    };
    add(
        &[
            "commit",
            "--allow-empty",
            "-qm",
            "mine",
            "--author",
            "x <x@example.invalid>",
        ],
        "another author",
    );
    add(
        &["commit", "--allow-empty", "-S", "-qm", "signed"],
        "a signed commit",
    );
}

#[test]
fn a_lost_push_reply_keeps_applying_until_main_settles_it() {
    // 1. Push lands on origin, reply is lost, freshly fetched main sees it and finishes watching.
    let mut c = case(bump("1.3.0"));
    let ssh = c._dir.path().join("ssh-drop-reply");
    common::exec_file(
        &ssh,
        "#!/bin/sh\nfor cmd in \"$@\"; do :; done\ncase \"$cmd\" in\n  git-receive-pack*) sh -c \"$cmd\"; exit 1 ;;\n  *) exec sh -c \"$cmd\" ;;\nesac\n",
    );
    c.settings.url = format!("ssh://fake{}", c.origin.display());
    c.settings.ssh = ssh.to_string_lossy().into_owned();
    c.fake.stale.set(1);
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main);
    assert_eq!(c.fake.waited.get(), 1);
    assert!(!c.settings.state.join("applying").exists());

    // 2. Push lands, reply is lost, and the follow-up fetch also fails: `applying` stays for the next run to finish.
    let mut c = case(bump("1.3.0"));
    let drop_fetch = c._dir.path().join("drop-fetch");
    let ssh = c._dir.path().join("ssh-outage");
    common::exec_file(
        &ssh,
        &format!(
            "#!/bin/sh\nfor cmd in \"$@\"; do :; done\ncase \"$cmd\" in\n  git-receive-pack*) sh -c \"$cmd\"; : > \"{flag}\"; exit 1 ;;\n  *) [ -e \"{flag}\" ] && exit 1; exec sh -c \"$cmd\" ;;\nesac\n",
            flag = drop_fetch.display()
        ),
    );
    c.settings.url = format!("ssh://fake{}", c.origin.display());
    c.settings.ssh = ssh.to_string_lossy().into_owned();
    c.fake.after.set(Some(false));
    assert_eq!(run(&c), Outcome::Fault);
    assert_ne!(main_of(&c), c.fake.first_main);
    assert!(c.settings.state.join("applying").exists());
    std::fs::remove_file(&drop_fetch).unwrap();
    assert_eq!(run(&c), Outcome::Stopped);
    assert!(c.settings.state.join("stopped").exists());

    // 3. Push fails while main has not moved: undecided, so `applying` is kept.
    let mut c = case(bump("1.3.0"));
    let ssh = c._dir.path().join("ssh-refuse");
    common::exec_file(
        &ssh,
        "#!/bin/sh\nfor cmd in \"$@\"; do :; done\ncase \"$cmd\" in\n  git-receive-pack*) exit 1 ;;\n  *) exec sh -c \"$cmd\" ;;\nesac\n",
    );
    c.settings.url = format!("ssh://fake{}", c.origin.display());
    c.settings.ssh = ssh.to_string_lossy().into_owned();
    assert_eq!(run(&c), Outcome::Fault);
    assert_eq!(main_of(&c), c.fake.first_main);
    assert!(c.settings.state.join("applying").exists());
}

#[test]
fn a_red_check_on_main_wins_over_a_ready_rollout_in_the_same_poll() {
    let mut c = case(bump("1.3.0"));
    // Rollout is ready immediately on the same poll where main's check is red.
    c.fake.after.set(Some(true));
    let first = c.fake.first_main.clone();
    c.fake.statuses.borrow_mut().insert(
        first,
        vec![("check / lint (push)".into(), "success".into())],
    );
    c.settings.rules.main_contexts = vec!["check / lint (push)".into()];
    struct RedNew(Fake);
    impl Forge for RedNew {
        fn proposals(&self) -> Result<Vec<Proposal>, String> {
            self.0.proposals()
        }
        fn statuses(&self, sha: &str) -> Result<Vec<(String, String)>, String> {
            if self.0.statuses.borrow().contains_key(sha) {
                return self.0.statuses(sha);
            }
            Ok(vec![("check / lint (push)".into(), "failure".into())])
        }
    }
    assert_eq!(
        adopt(&c.settings, &RedNew(c.fake.clone()), &c.fake),
        Outcome::Stopped
    );
    assert!(c.settings.state.join("stopped").exists());
    assert!(!c.settings.state.join("applying").exists());
}

#[test]
fn an_unreadable_or_damaged_applying_file_faults_the_run() {
    use std::os::unix::fs::PermissionsExt;
    for (what, bytes) in [
        ("empty", b"".as_slice()),
        ("bad sha", b"not-a-sha\nns/a\n".as_slice()),
        ("invalid utf-8", b"\xff\xfe\n".as_slice()),
    ] {
        let c = case(bump("1.3.0"));
        let path = c.settings.state.join("applying");
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(run(&c), Outcome::Fault, "{what}");
        assert_eq!(main_of(&c), c.fake.first_main, "{what}");
        assert!(path.exists(), "{what}: applying was removed");
    }

    // Valid SHA without base or owner lines is damaged too.
    let c = case(bump("1.3.0"));
    let path = c.settings.state.join("applying");
    std::fs::write(&path, format!("{}\nns/a\n", c.fake.first_main)).unwrap();
    assert_eq!(run(&c), Outcome::Fault, "missing leased main");
    assert_eq!(main_of(&c), c.fake.first_main);
    assert!(path.exists());

    // Valid SHA and leased main without any owner lines is damaged too.
    let c = case(bump("1.3.0"));
    let path = c.settings.state.join("applying");
    std::fs::write(
        &path,
        format!("{}\n{}\n", c.fake.first_main, c.fake.first_main),
    )
    .unwrap();
    assert_eq!(run(&c), Outcome::Fault, "missing owners");
    assert_eq!(main_of(&c), c.fake.first_main);
    assert!(path.exists());

    // Unreadable file (permission denied).
    let c = case(bump("1.3.0"));
    let path = c.settings.state.join("applying");
    std::fs::write(
        &path,
        format!("{}\n{}\nns/a\n", c.fake.first_main, c.fake.first_main),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let outcome = run(&c);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(outcome, Outcome::Fault, "unreadable");
    assert_eq!(main_of(&c), c.fake.first_main);
    assert!(path.exists());

    // A directory in place of `applying`.
    let c = case(bump("1.3.0"));
    let path = c.settings.state.join("applying");
    std::fs::create_dir(&path).unwrap();
    assert_eq!(run(&c), Outcome::Fault, "directory");
    assert_eq!(main_of(&c), c.fake.first_main);
}

#[test]
fn a_second_run_while_one_holds_the_lock_exits_zero_at_once() {
    // 1. A second run invoked while the first run is inside `watch` exits Done without calling the forge.
    let c = case(bump("1.3.0"));
    c.fake.stale.set(1);
    struct CountingForge {
        calls: Cell<u32>,
    }
    impl Forge for CountingForge {
        fn proposals(&self) -> Result<Vec<Proposal>, String> {
            self.calls.set(self.calls.get() + 1);
            Ok(Vec::new())
        }
        fn statuses(&self, _: &str) -> Result<Vec<(String, String)>, String> {
            self.calls.set(self.calls.get() + 1);
            Ok(Vec::new())
        }
    }
    struct Concurrent<'a> {
        inner: &'a Fake,
        settings: &'a Settings,
        second_outcome: Cell<Option<Outcome>>,
        second_calls: Cell<u32>,
    }
    impl World for Concurrent<'_> {
        fn back_up(&self, unit: &str) -> Result<(), String> {
            Err(format!("no backup is asked for here: {unit}"))
        }
        fn digest(&self, name: &str, tag: &str) -> Result<String, DigestError> {
            self.inner.digest(name, tag)
        }
        fn kustomizations(&self) -> Result<Vec<Kustomization>, String> {
            self.inner.kustomizations()
        }
        fn pause(&self) {
            let probe = CountingForge {
                calls: Cell::new(0),
            };
            self.second_outcome
                .set(Some(adopt(self.settings, &probe, self.inner)));
            self.second_calls.set(probe.calls.get());
            self.inner.pause();
        }
    }
    let world = Concurrent {
        inner: &c.fake,
        settings: &c.settings,
        second_outcome: Cell::new(None),
        second_calls: Cell::new(99),
    };
    assert_eq!(adopt(&c.settings, &c.fake, &world), Outcome::Done);
    assert_eq!(world.second_outcome.get(), Some(Outcome::Done));
    assert_eq!(world.second_calls.get(), 0);
    assert_ne!(main_of(&c), c.fake.first_main);

    // 2. While an external holder keeps the lock, `adopt` exits Done without moving main; once released it proceeds.
    let c = case(bump("1.3.0"));
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(c.settings.state.join("lock"))
        .unwrap();
    lock.try_lock().unwrap();
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(main_of(&c), c.fake.first_main);
    lock.unlock().unwrap();
    drop(lock);
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main);
}

#[test]
fn an_off_file_created_during_a_rollout_stops_before_the_next_push() {
    let c = case(bump("1.3.0"));
    // Add a second green proposal for the same app's other manifest.
    git(&c.work, &["checkout", "-qb", "renovate/y", "main"]);
    git(&c.work, &["config", "commit.gpgsign", "false"]);
    write(&c.work, "apps/a/two.yaml", &manifest("2.1.0", NEW));
    git(&c.work, &["add", "-A"]);
    git(&c.work, &["commit", "-qm", "deps: update two"]);
    git(
        &c.work,
        &["push", "-q", c.origin.to_str().unwrap(), "renovate/y"],
    );
    let head2 = git(&c.work, &["rev-parse", "HEAD"]);
    c.fake.proposals.borrow_mut().push(Proposal {
        number: 8,
        title: "deps: update two".into(),
        branch: "renovate/y".into(),
        head: head2.clone(),
        author: "bot".into(),
        draft: false,
    });
    let first_head = c.fake.proposals.borrow()[0].head.clone();
    let green = c.fake.statuses.borrow()[&first_head].clone();
    c.fake.statuses.borrow_mut().insert(head2, green);
    c.fake.stale.set(1);

    struct OffOnPause<'a> {
        inner: &'a Fake,
        off: PathBuf,
    }
    impl World for OffOnPause<'_> {
        fn back_up(&self, unit: &str) -> Result<(), String> {
            Err(format!("no backup is asked for here: {unit}"))
        }
        fn digest(&self, name: &str, tag: &str) -> Result<String, DigestError> {
            self.inner.digest(name, tag)
        }
        fn kustomizations(&self) -> Result<Vec<Kustomization>, String> {
            self.inner.kustomizations()
        }
        fn pause(&self) {
            std::fs::write(&self.off, "").unwrap();
            self.inner.pause();
        }
    }
    let world = OffOnPause {
        inner: &c.fake,
        off: c.settings.state.join("off"),
    };
    assert_eq!(adopt(&c.settings, &c.fake, &world), Outcome::Done);
    assert_eq!(
        git(&c.origin, &["show", "main:apps/a/deployment.yaml"]),
        manifest("1.3.0", NEW).trim_end()
    );
    assert_eq!(
        git(&c.origin, &["show", "main:apps/a/two.yaml"]),
        manifest("2.0.0", OLD).trim_end()
    );

    // Also when `off` appears right before the very first push (during `judge`).
    let c = case(bump("1.3.0"));
    struct OffOnKustomizations<'a> {
        inner: &'a Fake,
        off: PathBuf,
    }
    impl World for OffOnKustomizations<'_> {
        fn back_up(&self, unit: &str) -> Result<(), String> {
            Err(format!("no backup is asked for here: {unit}"))
        }
        fn digest(&self, name: &str, tag: &str) -> Result<String, DigestError> {
            self.inner.digest(name, tag)
        }
        fn kustomizations(&self) -> Result<Vec<Kustomization>, String> {
            std::fs::write(&self.off, "").unwrap();
            self.inner.kustomizations()
        }
        fn pause(&self) {
            self.inner.pause();
        }
    }
    let world = OffOnKustomizations {
        inner: &c.fake,
        off: c.settings.state.join("off"),
    };
    assert_eq!(adopt(&c.settings, &c.fake, &world), Outcome::Done);
    assert_eq!(main_of(&c), c.fake.first_main);
}

#[test]
fn an_outage_reading_a_proposals_status_faults_the_run() {
    let c = case(bump("1.3.0"));
    let head = c.fake.proposals.borrow()[0].head.clone();
    struct Outage {
        inner: Fake,
        fail_sha: String,
    }
    impl Forge for Outage {
        fn proposals(&self) -> Result<Vec<Proposal>, String> {
            self.inner.proposals()
        }
        fn statuses(&self, sha: &str) -> Result<Vec<(String, String)>, String> {
            if sha == self.fail_sha {
                return Err("reading the statuses: 503".into());
            }
            self.inner.statuses(sha)
        }
    }
    let forge = Outage {
        inner: c.fake.clone(),
        fail_sha: head,
    };
    assert_eq!(adopt(&c.settings, &forge, &c.fake), Outcome::Fault);
    assert_eq!(main_of(&c), c.fake.first_main);
}

#[test]
fn git_merge_base_error_keeps_applying_and_faults() {
    // 1. In `resume`: a missing commit object causes `git merge-base --is-ancestor` to exit 128 -> Fault, keeping `applying`.
    let c = case(bump("1.3.0"));
    let missing = "0000000000000000000000000000000000000000";
    let path = c.settings.state.join("applying");
    std::fs::write(&path, format!("{missing}\n{}\nns/a\n", c.fake.first_main)).unwrap();
    assert_eq!(run(&c), Outcome::Fault);
    assert!(path.exists(), "applying must stay when git cannot tell");
    assert_eq!(main_of(&c), c.fake.first_main);

    // 2. In `watch`: Flux reports a commit unknown to our repo (git merge-base exits 128) -> Fault, keeping `applying`.
    let c = case(bump("1.3.0"));
    struct UnknownRevision<'a>(&'a Fake);
    impl World for UnknownRevision<'_> {
        fn back_up(&self, unit: &str) -> Result<(), String> {
            Err(format!("no backup is asked for here: {unit}"))
        }
        fn digest(&self, name: &str, tag: &str) -> Result<String, DigestError> {
            self.0.digest(name, tag)
        }
        fn kustomizations(&self) -> Result<Vec<Kustomization>, String> {
            let mut ks = self.0.kustomizations()?;
            let main = git(&self.0.origin, &["rev-parse", "main"]);
            if main != self.0.first_main {
                ks[0].revision = "green@sha1:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into();
            }
            Ok(ks)
        }
        fn pause(&self) {
            panic!("watch must fault instead of waiting on merge-base 128");
        }
    }
    assert_eq!(
        adopt(&c.settings, &c.fake, &UnknownRevision(&c.fake)),
        Outcome::Fault
    );
    assert!(c.settings.state.join("applying").exists());

    // 3. In `land`: push fails and our commit object vanishes before merge-base (exits 128) -> Fault, keeping `applying`.
    let mut c = case(bump("1.3.0"));
    let ssh = c._dir.path().join("ssh-wipe-commit");
    common::exec_file(
        &ssh,
        &format!(
            "#!/bin/sh\nfor cmd in \"$@\"; do :; done\ncase \"$cmd\" in\n  git-receive-pack*)\n    sha=$(head -n1 \"{applying}\")\n    rm -f \"{repo}/objects/${{sha%??????????????????????????????????????}}/${{sha#??}}\"\n    exit 1 ;;\n  *) exec sh -c \"$cmd\" ;;\nesac\n",
            applying = c.settings.state.join("applying").display(),
            repo = c.settings.state.join("repo").display(),
        ),
    );
    c.settings.url = format!("ssh://fake{}", c.origin.display());
    c.settings.ssh = ssh.to_string_lossy().into_owned();
    assert_eq!(run(&c), Outcome::Fault);
    assert!(c.settings.state.join("applying").exists());
    assert_eq!(main_of(&c), c.fake.first_main);
}

#[test]
fn leased_push_handles_landed_moved_and_undecided_in_land_and_resume() {
    let push_other_to_main = |c: &Case, file: &str, content: &str| {
        git(&c.work, &["checkout", "-q", "main"]);
        git(&c.work, &["config", "commit.gpgsign", "true"]);
        write(&c.work, file, content);
        git(&c.work, &["add", "-A"]);
        git(&c.work, &["commit", "-qm", "concurrent"]);
        git(&c.work, &["push", "-q", c.origin.to_str().unwrap(), "main"]);
        main_of(c)
    };

    // --- Three cases in `land` ---

    // land 1: commit is on main (lost reply) -> watches and finishes.
    let mut c = case(bump("1.3.0"));
    let ssh = c._dir.path().join("ssh-landed");
    common::exec_file(
        &ssh,
        "#!/bin/sh\nfor cmd in \"$@\"; do :; done\ncase \"$cmd\" in\n  git-receive-pack*) sh -c \"$cmd\"; exit 1 ;;\n  *) exec sh -c \"$cmd\" ;;\nesac\n",
    );
    c.settings.url = format!("ssh://fake{}", c.origin.display());
    c.settings.ssh = ssh.to_string_lossy().into_owned();
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main);
    assert!(!c.settings.state.join("applying").exists());

    // land 2: not on main, main moved past old main -> removes `applying`, returns Land::Moved, looks again and lands.
    let mut c = case(bump("1.3.0"));
    let moved_flag = c._dir.path().join("moved-once");
    let ssh = c._dir.path().join("ssh-moved");
    common::exec_file(
        &ssh,
        &format!(
            "#!/bin/sh\nfor cmd in \"$@\"; do :; done\ncase \"$cmd\" in\n  git-receive-pack*)\n    if [ ! -e \"{flag}\" ]; then\n      : > \"{flag}\"\n      git -C \"{work}\" checkout -q main\n      git -C \"{work}\" config commit.gpgsign true\n      printf 'moved: 1\\n' > \"{work}/apps/b/deployment.yaml\"\n      git -C \"{work}\" commit -qam 'other'\n      git -C \"{work}\" push -q \"{origin}\" main\n      exit 1\n    fi\n    exec sh -c \"$cmd\" ;;\n  *) exec sh -c \"$cmd\" ;;\nesac\n",
            flag = moved_flag.display(),
            work = c.work.display(),
            origin = c.origin.display(),
        ),
    );
    c.settings.url = format!("ssh://fake{}", c.origin.display());
    c.settings.ssh = ssh.to_string_lossy().into_owned();
    assert_eq!(run(&c), Outcome::Done);
    assert!(moved_flag.exists());
    assert!(!c.settings.state.join("applying").exists());
    assert_eq!(
        git(&c.origin, &["show", "main:apps/b/deployment.yaml"]),
        "moved: 1"
    );
    assert_eq!(
        git(&c.origin, &["show", "main:apps/a/deployment.yaml"]),
        manifest("1.3.0", NEW).trim_end()
    );

    // Helper: leave an undecided `applying` via a failing push in `land`.
    let make_undecided = || {
        let mut c = case(bump("1.3.0"));
        let block = c._dir.path().join("block-push");
        std::fs::write(&block, "").unwrap();
        let ssh = c._dir.path().join("ssh-gated");
        common::exec_file(
            &ssh,
            &format!(
                "#!/bin/sh\nfor cmd in \"$@\"; do :; done\ncase \"$cmd\" in\n  git-receive-pack*) [ -e \"{block}\" ] && exit 1; exec sh -c \"$cmd\" ;;\n  *) exec sh -c \"$cmd\" ;;\nesac\n",
                block = block.display(),
            ),
        );
        c.settings.url = format!("ssh://fake{}", c.origin.display());
        c.settings.ssh = ssh.to_string_lossy().into_owned();
        // land 3: not on main, main is still old main -> undecided: keeps `applying`, returns Fault.
        assert_eq!(run(&c), Outcome::Fault);
        assert_eq!(main_of(&c), c.fake.first_main);
        let text = std::fs::read_to_string(c.settings.state.join("applying")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert_eq!(lines[1], c.fake.first_main);
        assert_eq!(lines[2], "ns/a");
        let recorded = lines[0].to_owned();
        (c, block, recorded)
    };

    // --- Three cases in `resume` ---

    // resume 1: delayed push landed on main before next run -> watches and finishes without pushing again.
    let (c, _block, recorded) = make_undecided();
    git(
        &c.settings.state.join("repo"),
        &[
            "push",
            "-q",
            c.origin.to_str().unwrap(),
            &format!("{recorded}:refs/heads/main"),
        ],
    );
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(main_of(&c), recorded);
    assert!(!c.settings.state.join("applying").exists());

    // resume 2: main moved past old main before next run -> removes `applying`, looks again and lands a new commit.
    let (mut c, block, recorded) = make_undecided();
    let other_main = push_other_to_main(&c, "apps/b/deployment.yaml", "other: 2\n");
    c.fake.first_main = other_main.clone();
    std::fs::remove_file(&block).unwrap();
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), other_main);
    assert_ne!(main_of(&c), recorded);
    assert!(!c.settings.state.join("applying").exists());
    assert_eq!(
        git(&c.origin, &["show", "main:apps/b/deployment.yaml"]),
        "other: 2"
    );
    assert_eq!(
        git(&c.origin, &["show", "main:apps/a/deployment.yaml"]),
        manifest("1.3.0", NEW).trim_end()
    );

    // resume 3: main is still old main ->
    //   (a) retry still fails -> still undecided: keeps `applying` with the same sha, returns Fault;
    //   (b) with `off` present -> does not push, keeps `applying`, returns Done;
    //   (c) once push works -> pushes the SAME commit with the SAME lease (never a new commit), watches and finishes.
    let (c, block, recorded) = make_undecided();
    assert_eq!(run(&c), Outcome::Fault);
    assert_eq!(main_of(&c), c.fake.first_main);
    let text = std::fs::read_to_string(c.settings.state.join("applying")).unwrap();
    assert_eq!(text.lines().next(), Some(recorded.as_str()));

    std::fs::write(c.settings.state.join("off"), "").unwrap();
    std::fs::remove_file(&block).unwrap();
    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(main_of(&c), c.fake.first_main);
    assert!(c.settings.state.join("applying").exists());
    std::fs::remove_file(c.settings.state.join("off")).unwrap();

    assert_eq!(run(&c), Outcome::Done);
    assert_eq!(
        main_of(&c),
        recorded,
        "resume must push the same commit, never a new one"
    );
    assert!(!c.settings.state.join("applying").exists());

    // While a push is undecided and the way to main is open again, nothing is pushed unless every check of that very
    // proposal passes again, and the record stays.
    type Spoil = fn(&mut Case);
    let spoilt: [(&str, Outcome, Spoil); 7] = [
        ("other owners than the record names", Outcome::Done, |c| {
            let path = c.settings.state.join("applying");
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, text.replace("ns/a", "ns/z")).unwrap();
        }),
        ("a dry run", Outcome::Done, |c| c.settings.dry_run = true),
        ("a withdrawn proposal", Outcome::Done, |c| {
            c.fake.proposals.borrow_mut().clear()
        }),
        ("a check turned red", Outcome::Done, |c| {
            for checks in c.fake.statuses.borrow_mut().values_mut() {
                checks[0].1 = "failure".into();
            }
        }),
        ("no backup any more", Outcome::Done, |c| {
            std::fs::remove_file(c._dir.path().join("backup/verified/a")).unwrap()
        }),
        ("another proposal", Outcome::Done, |c| {
            c.fake.proposals.borrow_mut()[0].title = "deps: something else".into()
        }),
        ("a wrong base in the record", Outcome::Fault, |c| {
            let path = c.settings.state.join("applying");
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, text.replace(&c.fake.first_main, &"1".repeat(40))).unwrap();
        }),
    ];
    for (what, outcome, spoil) in spoilt {
        let (mut c, block, _) = make_undecided();
        std::fs::remove_file(&block).unwrap();
        spoil(&mut c);
        let before = std::fs::read(c.settings.state.join("applying")).unwrap();
        assert_eq!(run(&c), outcome, "{what}");
        assert_eq!(main_of(&c), c.fake.first_main, "{what}: main moved");
        let after = std::fs::read(c.settings.state.join("applying")).unwrap();
        assert_eq!(after, before, "{what}: the record changed");
    }
}

#[test]
fn run_locks_before_touching_the_keyring_and_does_not_double_lock() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let keyring = dir.path().join("gnupg");
    std::fs::create_dir_all(keyring.join("private-keys-v1.d")).unwrap();
    let marker = keyring.join("private-keys-v1.d/active");
    std::fs::write(&marker, "in-use").unwrap();

    // The run needs only that the import succeeds: a stand-in, because the forge's job room has no gpg.
    let bin = dir.path().join("bin");
    for program in ["gpg", "gpgconf"] {
        common::exec_file(&bin.join(program), "#!/bin/sh\nexit 0\n");
    }
    let trusted = dir.path().join("trusted.asc");
    std::fs::write(&trusted, "").unwrap();

    let rules_file = dir.path().join("rules.toml");
    std::fs::write(
        &rules_file,
        "root = \"apps/\"\nproposal_contexts = [\"l\"]\nignored_contexts = []\nmain_contexts = [\"l\"]\n[apps]\na = { none = \"stateless\" }\n[bot]\nlogin = \"b\"\nemail = \"b@example.invalid\"\n",
    )
    .unwrap();
    // Putting `stopped` in state lets `adopt_locked` finish immediately with exit 2 without network calls,
    // distinguishing a real run (2) from a double-lock WouldBlock (0).
    std::fs::write(state.join("stopped"), "held for test\n").unwrap();

    let env_map = HashMap::from([
        ("GIT_AUTHOR_NAME", "t".to_string()),
        ("GIT_AUTHOR_EMAIL", "t@example.invalid".to_string()),
        ("GIT_COMMITTER_NAME", "t".to_string()),
        ("GIT_COMMITTER_EMAIL", "t@example.invalid".to_string()),
        ("ADOPT_RULES", rules_file.to_string_lossy().into_owned()),
        ("ADOPT_STATE", state.to_string_lossy().into_owned()),
        ("ADOPT_KEYRING", keyring.to_string_lossy().into_owned()),
        ("ADOPT_TRUSTED_KEYS", trusted.to_string_lossy().into_owned()),
        ("ADOPT_FORGE", "https://forge.invalid".to_string()),
        ("ADOPT_REPO", "o/r".to_string()),
        ("ADOPT_TOKEN", "tok".to_string()),
        ("ADOPT_URL", dir.path().to_string_lossy().into_owned()),
        ("ADOPT_KUBECONFIG", "/dev/null".to_string()),
    ]);
    // The program itself, so that the stand-in's PATH reaches no other test.
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_cidq"))
            .args(["adopt", "--dry-run"])
            .envs(&env_map)
            .env("PATH", &path)
            .status()
            .unwrap()
            .code()
    };

    // 1. While another run holds the lock, `run` exits 0 and leaves the active keyring untouched.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(state.join("lock"))
        .unwrap();
    lock.try_lock().unwrap();
    assert_eq!(run(), Some(0));
    assert!(
        marker.exists(),
        "a run that finds the lock taken must not touch the keyring"
    );
    lock.unlock().unwrap();
    drop(lock);

    // 2. Once free, `run` takes the lock once, runs `adopt_locked` (returning 2 for `stopped`),
    //    removes the keyring, and releases the lock.
    assert_eq!(run(), Some(2));
    assert!(!keyring.exists());
    let lock2 = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(state.join("lock"))
        .unwrap();
    lock2.try_lock().unwrap();
}

#[test]
fn branch_fetch_and_registry_outages_fault_while_missing_refuses() {
    // 1. Branch deleted on origin -> `ls-remote --exit-code` exits 2 -> Refused (Done).
    let c = case(bump("1.3.0"));
    git(&c.origin, &["branch", "-D", "renovate/x"]);
    refused(&c, "deleted branch");

    // 2. Fetch fails due to transport outage while branch still exists -> Fault.
    let mut c = case(bump("1.3.0"));
    let fail_branch = c._dir.path().join("fail-branch");
    let ssh = c._dir.path().join("ssh-fetch-outage");
    // Let the first upload-pack (main) succeed, then fail the proposal branch fetch and ls-remote.
    common::exec_file(
        &ssh,
        &format!(
            "#!/bin/sh\nfor cmd in \"$@\"; do :; done\nif [ -e \"{flag}\" ]; then exit 1; fi\n: > \"{flag}\"\nexec sh -c \"$cmd\"\n",
            flag = fail_branch.display(),
        ),
    );
    c.settings.url = format!("ssh://fake{}", c.origin.display());
    c.settings.ssh = ssh.to_string_lossy().into_owned();
    assert_eq!(run(&c), Outcome::Fault);
    assert_eq!(main_of(&c), c.fake.first_main);

    // 3. Fetch fails even though `ls-remote` answers 0 (branch exists) -> Fault.
    let mut c = case(bump("1.3.0"));
    let count = c._dir.path().join("count");
    let ssh = c._dir.path().join("ssh-fetch-only-fail");
    // Call 1: main fetch succeeds; call 2: proposal fetch fails; call 3: ls-remote succeeds (exit 0, branch exists).
    common::exec_file(
        &ssh,
        &format!(
            "#!/bin/sh\nfor cmd in \"$@\"; do :; done\nn=$(cat \"{c}\" 2>/dev/null || echo 0)\nn=$((n + 1))\necho \"$n\" > \"{c}\"\nif [ \"$n\" -eq 2 ]; then exit 1; fi\nexec sh -c \"$cmd\"\n",
            c = count.display(),
        ),
    );
    c.settings.url = format!("ssh://fake{}", c.origin.display());
    c.settings.ssh = ssh.to_string_lossy().into_owned();
    assert_eq!(run(&c), Outcome::Fault);
    assert_eq!(main_of(&c), c.fake.first_main);

    // 4. Registry outage -> Fault (not Refused).
    let c = case(bump("1.3.0"));
    struct RegistryOutage<'a>(&'a Fake);
    impl World for RegistryOutage<'_> {
        fn back_up(&self, unit: &str) -> Result<(), String> {
            Err(format!("no backup is asked for here: {unit}"))
        }
        fn digest(&self, _: &str, _: &str) -> Result<String, DigestError> {
            Err(DigestError::Fault(
                "skopeo: context deadline exceeded".into(),
            ))
        }
        fn kustomizations(&self) -> Result<Vec<Kustomization>, String> {
            self.0.kustomizations()
        }
        fn pause(&self) {
            self.0.pause();
        }
    }
    assert_eq!(
        adopt(&c.settings, &c.fake, &RegistryOutage(&c.fake)),
        Outcome::Fault
    );
    assert_eq!(main_of(&c), c.fake.first_main);

    // 5. Skopeo error classification: only explicit "does not exist" refuses; everything else faults.
    for missing in [
        "time=\"...\" level=fatal msg=\"reading manifest 1.3.0 in docker.io/o/a: manifest unknown\"",
        "reading manifest 1.3.0 in docker.io/o/a: errors: MANIFEST_UNKNOWN",
    ] {
        assert!(
            matches!(classify_digest_error(missing), DigestError::Missing(_)),
            "{missing}"
        );
    }
    for outage in [
        "pinging container registry registry.invalid: received unexpected HTTP status: 404 Not Found",
        "requesting bearer token: invalid status code from registry 404 (Not Found)",
        "Tag not found",
        "Get \"https://registry.invalid/v2/\": context deadline exceeded",
        "received unexpected HTTP status: 503 Service Unavailable",
        "received unexpected HTTP status: 401 Unauthorized",
        "reading manifest 404 in docker.io/o/a: connection reset by peer",
        "dial tcp 10.0.0.1:4040: connection refused",
        "pinging registry: dial tcp: lookup registry.invalid: host not found",
        "exec: \"docker-credential-x\": executable file not found in $PATH",
    ] {
        assert!(
            matches!(classify_digest_error(outage), DigestError::Fault(_)),
            "{outage}"
        );
    }
}

#[test]
fn removing_stopped_after_repair_lets_the_next_run_adopt_afresh() {
    use std::os::unix::fs::PermissionsExt;

    // 1. Proposal 1 lands and its main check is red -> writes `stopped` and removes `applying`.
    let mut c = case(bump("1.3.0"));
    let first = c.fake.first_main.clone();
    c.fake.statuses.borrow_mut().insert(
        first,
        vec![("check / lint (push)".into(), "success".into())],
    );
    c.settings.rules.main_contexts = vec!["check / lint (push)".into()];
    let bad_sha = RefCell::new(None::<String>);
    struct RedFirst<'a> {
        inner: &'a Fake,
        bad: &'a RefCell<Option<String>>,
    }
    impl Forge for RedFirst<'_> {
        fn proposals(&self) -> Result<Vec<Proposal>, String> {
            self.inner.proposals()
        }
        fn statuses(&self, sha: &str) -> Result<Vec<(String, String)>, String> {
            if let Some(s) = self.inner.statuses.borrow().get(sha) {
                return Ok(s.clone());
            }
            let mut bad = self.bad.borrow_mut();
            if bad.is_none() {
                *bad = Some(sha.to_owned());
            }
            if bad.as_deref() == Some(sha) {
                return Ok(vec![("check / lint (push)".into(), "failure".into())]);
            }
            Ok(vec![("check / lint (push)".into(), "success".into())])
        }
    }
    assert_eq!(
        adopt(
            &c.settings,
            &RedFirst {
                inner: &c.fake,
                bad: &bad_sha,
            },
            &c.fake
        ),
        Outcome::Stopped
    );
    let stopped = c.settings.state.join("stopped");
    let applying = c.settings.state.join("applying");
    assert!(stopped.exists());
    assert!(std::fs::read_to_string(&stopped)
        .unwrap()
        .contains("failure"));
    assert!(
        !applying.exists(),
        "applying must be removed once stopped is written"
    );

    // 2. Operator repairs main, removes `stopped`, and a second green proposal is open.
    git(&c.work, &["checkout", "-q", "main"]);
    git(&c.work, &["pull", "-q", c.origin.to_str().unwrap(), "main"]);
    git(&c.work, &["config", "commit.gpgsign", "true"]);
    write(&c.work, "apps/b/deployment.yaml", "repaired: true\n");
    git(&c.work, &["commit", "-qam", "repair"]);
    git(&c.work, &["push", "-q", c.origin.to_str().unwrap(), "main"]);
    let repaired = main_of(&c);
    c.fake.first_main = repaired.clone();
    c.fake.statuses.borrow_mut().insert(
        repaired.clone(),
        vec![("check / lint (push)".into(), "success".into())],
    );
    git(&c.work, &["checkout", "-qb", "renovate/y", "main"]);
    git(&c.work, &["config", "commit.gpgsign", "false"]);
    write(&c.work, "apps/a/two.yaml", &manifest("2.1.0", NEW));
    git(&c.work, &["commit", "-qam", "deps: update two"]);
    git(
        &c.work,
        &["push", "-q", c.origin.to_str().unwrap(), "renovate/y"],
    );
    let head2 = git(&c.work, &["rev-parse", "HEAD"]);
    c.fake.proposals.borrow_mut().clear();
    c.fake.proposals.borrow_mut().push(Proposal {
        number: 9,
        title: "deps: update two".into(),
        branch: "renovate/y".into(),
        head: head2.clone(),
        author: "bot".into(),
        draft: false,
    });
    c.fake.statuses.borrow_mut().insert(
        head2,
        vec![
            ("check / lint (pull_request)".into(), "success".into()),
            ("check / render (pull_request)".into(), "success".into()),
        ],
    );
    std::fs::remove_file(&stopped).unwrap();

    // 3. Next run starts afresh and adopts proposal 9 despite the old red commit still being red in forge history.
    assert_eq!(
        adopt(
            &c.settings,
            &RedFirst {
                inner: &c.fake,
                bad: &bad_sha,
            },
            &c.fake
        ),
        Outcome::Done
    );
    assert_ne!(main_of(&c), repaired);
    assert_eq!(
        git(&c.origin, &["show", "main:apps/a/two.yaml"]),
        manifest("2.1.0", NEW).trim_end()
    );
    assert!(!stopped.exists());
    assert!(!applying.exists());

    // 4. If `stopped` cannot be written, `stop` keeps `applying` and still returns Stopped.
    let c = case(bump("1.3.0"));
    c.fake.after.set(Some(false));
    struct BlockStopped<'a> {
        inner: &'a Fake,
        stopped: PathBuf,
    }
    impl World for BlockStopped<'_> {
        fn back_up(&self, unit: &str) -> Result<(), String> {
            Err(format!("no backup is asked for here: {unit}"))
        }
        fn digest(&self, name: &str, tag: &str) -> Result<String, DigestError> {
            self.inner.digest(name, tag)
        }
        fn kustomizations(&self) -> Result<Vec<Kustomization>, String> {
            let ks = self.inner.kustomizations()?;
            // Once pushed (ready == Some(false)), plant a directory at `stopped` so rename fails.
            if ks[0].ready == Some(false) && !self.stopped.exists() {
                std::fs::create_dir(&self.stopped).unwrap();
            }
            Ok(ks)
        }
        fn pause(&self) {
            self.inner.pause();
        }
    }
    let world = BlockStopped {
        inner: &c.fake,
        stopped: c.settings.state.join("stopped"),
    };
    assert_eq!(adopt(&c.settings, &c.fake, &world), Outcome::Stopped);
    assert!(c.settings.state.join("applying").exists());

    // 5. An existing `stopped` that cannot be read (directory, mode 000, invalid UTF-8) faults the run.
    assert_eq!(run(&c), Outcome::Fault);
    std::fs::remove_dir(c.settings.state.join("stopped")).unwrap();

    let c = case(bump("1.3.0"));
    let stop_file = c.settings.state.join("stopped");
    std::fs::write(&stop_file, "red\n").unwrap();
    std::fs::set_permissions(&stop_file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let outcome = run(&c);
    std::fs::set_permissions(&stop_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(outcome, Outcome::Fault);
    assert_eq!(main_of(&c), c.fake.first_main);

    std::fs::write(&stop_file, b"\xff\xfe\n").unwrap();
    assert_eq!(run(&c), Outcome::Fault);
    assert_eq!(main_of(&c), c.fake.first_main);
}

#[test]
fn zero_indented_kustomize_patches_for_statefulset_and_following_doc() {
    let indented = "kind: Component\npatches:\n  - target:\n      kind: StatefulSet\n    patch: |\n      - op: add\n        path: /spec/template/spec/priorityClassName\n        value: low\n";
    let unindented = "kind: Component\npatches:\n- target:\n    kind: StatefulSet\n  patch: |\n    - op: add\n      path: /spec/template/spec/priorityClassName\n      value: low\n";
    let unindented_inline = "kind: Component\npatches:\n- target: { kind: StatefulSet }\n  patch: |\n    - op: add\n      path: /spec/template/spec/priorityClassName\n      value: low\n";

    for (what, patch) in [
        ("indented", indented),
        ("unindented", unindented),
        ("unindented inline", unindented_inline),
    ] {
        let mut c = case(bump("1.3.0"));
        listed_without_data(&mut c);
        main_gets(&mut c, "components/x/c.yaml", patch);
        main_gets(
            &mut c,
            "apps/a/k.yaml",
            "components:\n  - ../../components/x\n",
        );
        assert_eq!(run(&c), Outcome::Done, "{what}");
        assert_ne!(main_of(&c), c.fake.first_main, "{what}: {}", why(&c));
    }

    // A real StatefulSet in the next document after a zero-indented patch still holds.
    let mut c = case(bump("1.3.0"));
    listed_without_data(&mut c);
    main_gets(
        &mut c,
        "components/x/c.yaml",
        &format!("{unindented}---\nkind: StatefulSet\n"),
    );
    main_gets(
        &mut c,
        "apps/a/k.yaml",
        "components:\n  - ../../components/x\n",
    );
    assert!(why(&c).contains("it waits for a person"), "{}", why(&c));
    refused(&c, "real StatefulSet in next doc after zero-indented patch");
}

const PROOF: &str = "check / proof (pull_request)";

/// The case where app `a` has a proof of its own, which says `state` (nothing without one).
fn proof_case(state: Option<&str>) -> Case {
    with_proof(case(bump("1.3.0")), state)
}

fn with_proof(mut c: Case, state: Option<&str>) -> Case {
    c.settings.rules.proofs.insert("a".into(), PROOF.into());
    let head = c.fake.proposals.borrow()[0].head.clone();
    if let Some(state) = state {
        c.fake
            .statuses
            .borrow_mut()
            .get_mut(&head)
            .unwrap()
            .push((PROOF.into(), state.into()));
    }
    c
}

/// Somebody else's commit on main that writes `text` to `path`.
fn main_moves(c: &mut Case, path: &str, text: &str) {
    git(&c.work, &["checkout", "-q", "main"]);
    git(&c.work, &["config", "commit.gpgsign", "true"]);
    write(&c.work, path, text);
    git(&c.work, &["add", "-A"]);
    git(&c.work, &["commit", "-qm", "other"]);
    git(&c.work, &["push", "-q", c.origin.to_str().unwrap(), "main"]);
    c.fake.first_main = main_of(c);
}

#[test]
fn an_app_with_a_proof_moves_only_when_it_is_green() {
    for state in [None, Some("pending"), Some("failure")] {
        refused(&proof_case(state), &format!("the proof is {state:?}"));
    }
    let c = proof_case(Some("success"));
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main);
}

#[test]
fn a_proof_is_about_the_app_as_it_is_on_main() {
    let mut c = proof_case(Some("success"));
    main_moves(&mut c, "apps/a/settings.json", "{}\n");
    refused(&c, "the app's folder moved after the proof");

    // Another app may move: the proof is still about this one.
    let mut c = proof_case(Some("success"));
    main_moves(&mut c, "apps/b/deployment.yaml", "other: 1\n");
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main);
}

#[test]
fn the_ordinary_update_of_an_app_goes_before_its_other_ones() {
    let other = |branch: &str| {
        let c = case(bump("1.3.0"));
        // Its checks have not reported, so it cannot go itself.
        c.fake.proposals.borrow_mut().push(Proposal {
            number: 9,
            title: "deps: update a's webmail".into(),
            branch: branch.into(),
            head: "0".repeat(40),
            author: "bot".into(),
            draft: false,
        });
        c
    };
    refused(&other("renovate/app-a"), "the ordinary one waits");
    let c = other("renovate/app-b");
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main, "another app holds nothing");
}

/// The case where app `a` has a proof and a backup made right before the push, during which `happens`.
fn during_the_backup(happens: impl Fn(&Fake) + 'static) -> Case {
    let (c, stamp) = backed_by_a_unit();
    let c = with_proof(c, Some("success"));
    *c.fake.backup.borrow_mut() = Ok(Some(stamp));
    *c.fake.meanwhile.borrow_mut() = Some(std::rc::Rc::new(happens));
    c
}

#[test]
fn what_happens_during_the_backup_counts() {
    fn webmail(draft: bool) -> Proposal {
        Proposal {
            number: 9,
            title: "deps: update a's webmail".into(),
            branch: "renovate/app-a".into(),
            head: "0".repeat(40),
            author: "bot".into(),
            draft,
        }
    }
    let says = |context: &'static str, state: &'static str| {
        move |f: &Fake| {
            let head = f.proposals.borrow()[0].head.clone();
            let mut all = f.statuses.borrow_mut();
            let list = all.get_mut(&head).unwrap();
            list.retain(|(c, _)| c != context);
            list.push((context.into(), state.into()));
        }
    };
    let c = during_the_backup(|_| {});
    assert_eq!(run(&c), Outcome::Done);
    assert_ne!(main_of(&c), c.fake.first_main, "{}", why(&c));

    for (what, c) in [
        (
            "the proof runs again",
            during_the_backup(says(PROOF, "pending")),
        ),
        (
            "the proof is red",
            during_the_backup(says(PROOF, "failure")),
        ),
        (
            "a check is red",
            during_the_backup(says("check / lint (pull_request)", "failure")),
        ),
        (
            "the webmail comes",
            during_the_backup(|f| f.proposals.borrow_mut().push(webmail(false))),
        ),
        (
            "the webmail comes as a draft",
            during_the_backup(|f| f.proposals.borrow_mut().push(webmail(true))),
        ),
        (
            "it is closed",
            during_the_backup(|f| f.proposals.borrow_mut().clear()),
        ),
        (
            "it becomes a draft",
            during_the_backup(|f| f.proposals.borrow_mut()[0].draft = true),
        ),
        (
            "its branch moves",
            during_the_backup(|f| f.proposals.borrow_mut()[0].head = "1".repeat(40)),
        ),
    ] {
        assert_eq!(run(&c), Outcome::Done, "{what}");
        assert_eq!(c.fake.backed_up.borrow().len(), 1, "{what}: the backup ran");
        assert_eq!(main_of(&c), c.fake.first_main, "{what}");
    }
}

#[test]
fn a_draft_does_not_go_and_still_holds_what_waits_for_it() {
    let c = case(bump("1.3.0"));
    c.fake.proposals.borrow_mut()[0].draft = true;
    refused(&c, "a draft");
    let c = case(bump("1.3.0"));
    c.fake.proposals.borrow_mut().push(Proposal {
        number: 9,
        title: "deps: update a's webmail".into(),
        branch: "renovate/app-a".into(),
        head: "0".repeat(40),
        author: "bot".into(),
        draft: true,
    });
    refused(&c, "the ordinary one is a draft");
}

#[test]
fn a_proof_whose_status_is_ignored_elsewhere_must_still_be_green() {
    for (state, moves) in [
        (None, false),
        (Some("pending"), false),
        (Some("failure"), false),
        (Some("success"), true),
    ] {
        let mut c = proof_case(state);
        c.settings.rules.ignored_contexts.push(PROOF.into());
        assert_eq!(run(&c), Outcome::Done);
        assert_eq!(main_of(&c) != c.fake.first_main, moves, "{state:?}");
    }
}

#[test]
fn a_key_at_the_wrong_place_is_an_error() {
    let rules = |bot: &str, major: &str| {
        Rules::parse(&format!(
            "root = \"apps/\"\nproposal_contexts = [\"l\"]\nignored_contexts = []\nmain_contexts = [\"l\"]\nbot = {{ login = \"bot\", email = \"b@x\"{bot} }}\n[apps]\na = {{ none = \"no data\" }}\n[[major]]\nimage = \"i\"\ntag = \"2\"\n{major}"
        ))
    };
    assert!(rules("", "").is_ok());
    assert!(rules(", proof = \"p\"", "").is_err());
    assert!(rules("", "proof = \"p\"\n").is_err());
}

#[test]
fn a_proof_names_a_status() {
    let rules = |proof: &str| {
        Rules::parse(&format!(
            "root = \"apps/\"\nproposal_contexts = [\"l\"]\nignored_contexts = []\nmain_contexts = [\"l\"]\nbot = {{ login = \"bot\", email = \"b@x\" }}\n[apps]\na = {{ none = \"no data\", proof = {proof} }}\n"
        ))
    };
    assert_eq!(rules("\"p\"").unwrap().proofs["a"], "p");
    for wrong in ["\"\"", "\" \"", "true", "[\"p\"]"] {
        assert!(rules(wrong).is_err(), "{wrong}");
    }
}
