//! `cidq adopt`: put green proposals of an update bot on main as signed commits, one at a time.
//!
//! The bot's commits are unsigned, so merging one would stop every cluster that verifies signatures. This program makes ONE
//! new commit on the current main, signed with the key it is handed, whose tree is main with the proposal's changes, after
//! it has checked itself that the bot made the proposal and every commit of it, that nothing but image lines changes
//! ([`check`]), that no app it touches is one for a person ([`state`]), that the digests are the registry's, that the
//! proposal and main are green, that the backups of the apps it touches are good, and that Flux has the apps ready. An app
//! that keeps data is backed up right before the push. Then it watches Flux apply it.
//!
//! A rollout that ends red is taken back by one more signed commit when the app keeps no data, and the version stays out
//! until a newer one is proposed. An app that keeps data is not taken back: the new program may have changed the data already,
//! and the old one on changed data can do more harm than an app that stands still. That, a red check on main and a take-back
//! that ends red itself stop the program until the stop file is removed.
//!
//! Exit codes: 0 done (or nothing to do, or switched off), 1 it could not look or could not write, 2 stopped.
pub mod check;
pub mod outside;
pub mod rules;
pub mod state;

use crate::gitproc::Git;
use check::{app_of, Change};
use outside::{DigestError, Forge, Kustomization, Proposal, World};
use rules::{Backup, Bot, Job, Rules};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// What the run needs beside the world outside.
#[derive(Debug, Clone)]
pub struct Settings {
    pub rules: Rules,
    /// The directory that holds `off`, `stopped`, `applying`, `lock` and the scratch clone.
    pub state: PathBuf,
    /// The push and fetch address of the repository.
    pub url: String,
    /// `GIT_SSH_COMMAND`, empty for none.
    pub ssh: String,
    /// The key id git signs with.
    pub signing_key: String,
    /// git's `gpg.program`.
    pub gpg: String,
    /// The keyring of git's gpg: the signing key and the public keys main's head may be signed with.
    pub gnupg_home: Option<PathBuf>,
    /// The metrics file, when one is wanted.
    pub metrics: Option<PathBuf>,
    pub dry_run: bool,
}

/// The file of the repository's main branch whose presence switches the program off.
pub const OFF_IN_REPO: &str = "ci/adopt-off";

/// What a run ended with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Fault,
    Stopped,
}

impl Outcome {
    pub fn code(self) -> i32 {
        match self {
            Outcome::Done => 0,
            Outcome::Fault => 1,
            Outcome::Stopped => 2,
        }
    }
}

fn say(line: &str) {
    println!("adopt: {line}");
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether every one of `wanted` is `success` in the newest statuses of a commit, and nothing else but the ignored ones is
/// anything but `success`.
fn green(
    statuses: &[(String, String)],
    wanted: &[String],
    ignored: &[String],
) -> Result<(), String> {
    for w in wanted {
        match statuses.iter().find(|(c, _)| c == w) {
            Some((_, s)) if s == "success" => {}
            Some((_, s)) => return Err(format!("{w} is {s}")),
            None => return Err(format!("{w} has not reported")),
        }
    }
    match statuses
        .iter()
        .find(|(c, s)| s != "success" && !ignored.contains(c) && !wanted.contains(c))
    {
        Some((c, s)) => Err(format!("{c} is {s}")),
        None => Ok(()),
    }
}

/// Every commit the proposal brings is one the bot made: unsigned (people and agents sign theirs), with its address as
/// author and committer, and no merge. An address can be claimed by anybody, so this finds a commit somebody added in good
/// faith; against a forger stand the forge's account that opened the proposal and the limits on its content.
pub fn own_commits(git: &Git, bot: &Bot, main: &str, head: &str) -> Result<(), String> {
    let (rc, list) = git.capture(&["rev-list", &format!("{main}..{head}")]);
    if rc != 0 {
        return Err("cannot list the commits of the branch".into());
    }
    for sha in list.lines() {
        let (rc, object) = git.capture(&["cat-file", "commit", sha]);
        if rc != 0 {
            return Err(format!("{sha}: cannot be read"));
        }
        let header: Vec<&str> = object.lines().take_while(|l| !l.is_empty()).collect();
        let by_bot = |role: &str| {
            header.iter().any(|l| {
                l.strip_prefix(role)
                    .is_some_and(|rest| rest.contains(&format!("<{}>", bot.email)))
            })
        };
        let parents = header.iter().filter(|l| l.starts_with("parent ")).count();
        let signed = header.iter().any(|l| l.starts_with("gpgsig"));
        if parents != 1 || signed || !by_bot("author ") || !by_bot("committer ") {
            return Err(format!(
                "{sha} on the branch is not the update bot's commit"
            ));
        }
    }
    Ok(())
}

/// The last time `job` was due: today's time, or yesterday's if that is still to come.
fn last_due(job: &Job) -> Result<u64, String> {
    let at = |day: &str| {
        let out = std::process::Command::new("date")
            .env("TZ", &job.zone)
            .args(["-d", &format!("{day} {}", job.due), "+%s"])
            .output()
            .map_err(|e| format!("date: {e}"))?;
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("date cannot tell when {day} {} {} was", job.due, job.zone))
    };
    let today = at("today")?;
    if today <= now() {
        Ok(today)
    } else {
        at("yesterday")
    }
}

/// What is at `path` itself, if it is a regular file.
fn plain(path: &Path) -> Option<std::fs::Metadata> {
    path.symlink_metadata().ok().filter(|m| m.is_file())
}

/// When a backup last succeeded. A stamp is a regular file of root's or our own: a link is never followed, so a name that
/// someone who may write the directory pointed elsewhere, or put there, counts as no backup. What is looked at is the file
/// that is read, not the name a second time.
fn stamped(path: &Path) -> Option<u64> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)
        .ok()?;
    let about = file.metadata().ok()?;
    let trusted = [0, rustix::process::geteuid().as_raw()].contains(&about.uid());
    if !about.is_file() || !trusted {
        return None;
    }
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    text.trim().parse().ok()
}

/// Every backup job of the apps a change touches has succeeded since it was last due, none is running or has failed.
fn backups(rules: &Rules, change: &Change) -> Result<(), String> {
    for file in &change.files {
        let app = app_of(&rules.root, file).ok_or_else(|| format!("{file}: in no app"))?;
        let jobs = match rules.apps.get(app) {
            None => return Err(format!("{app} is not listed: it never moves by itself")),
            Some(Backup::None(_)) => continue,
            Some(Backup::Jobs(jobs)) => jobs,
        };
        for name in jobs {
            let job = rules
                .jobs
                .get(name)
                .ok_or_else(|| format!("{app}: no backup {name}"))?;
            let path = Path::new(&job.stamp);
            // Made anew right before the push instead.
            if job.unit.is_some() {
                continue;
            }
            let done =
                stamped(path).ok_or_else(|| format!("{app}: no good backup ({name} has none)"))?;
            if done > now() {
                return Err(format!("{app}: {name} has a stamp from the future"));
            }
            if done < last_due(job)? {
                return Err(format!(
                    "{app}: {name} has not succeeded since it was last due"
                ));
            }
            let beside = |what: &str| {
                path.parent()
                    .and_then(Path::parent)
                    .zip(path.file_name())
                    .map(|(d, n)| d.join(what).join(n))
            };
            if beside("failed").is_some_and(|f| f.symlink_metadata().is_ok()) {
                return Err(format!("{app}: {name} has failed"));
            }
            if let Some(arrived) = beside("arrived").filter(|a| a.symlink_metadata().is_ok()) {
                let changed = |p: &Path| plain(p).and_then(|m| m.modified().ok());
                let arrived = changed(&arrived)
                    .ok_or_else(|| format!("{app}: {name}: arrived is no file"))?;
                if Some(arrived) > changed(path) {
                    return Err(format!("{app}: {name} is running"));
                }
            }
        }
    }
    Ok(())
}

/// An app with a proof of its own: the proof is green, and nothing of the app changed on main since the commit the proposal
/// was made from, which is what the proof compared it with.
fn proven(
    git: &Git,
    rules: &Rules,
    change: &Change,
    statuses: &[(String, String)],
    main: &str,
    head: &str,
) -> Result<(), String> {
    for file in &change.files {
        let app = app_of(&rules.root, file).ok_or_else(|| format!("{file}: in no app"))?;
        let Some(proof) = rules.proofs.get(app) else {
            continue;
        };
        green(
            statuses,
            std::slice::from_ref(proof),
            &rules.ignored_contexts,
        )?;
        let (rc, base) = git.capture(&["merge-base", main, head]);
        if rc != 0 {
            return Err("cannot tell what the proposal was made from".into());
        }
        let folder = format!("{}{app}", rules.root);
        if git.run_silent(&["diff", "--quiet", base.trim(), main, "--", &folder]) != 0 {
            return Err(format!("{app} changed on main since {proof} looked at it"));
        }
    }
    Ok(())
}

fn goes_first(first: &Proposal) -> String {
    let draft = if first.draft { ", a draft," } else { "" };
    format!("#{}{draft} is of the same app and goes first", first.number)
}

/// The open proposal with the app's ordinary updates (`renovate/app-<app>`, also as a draft), when `p` is another one of the same app: a major,
/// or a program that is updated apart from the rest. The ordinary one goes first, so that two steps of one app never meet.
fn before<'a>(
    p: &Proposal,
    open: &'a [Proposal],
    root: &str,
    change: &Change,
) -> Option<&'a Proposal> {
    let app = app_of(root, change.files.first()?)?;
    let ordinary = format!("renovate/app-{app}");
    open.iter()
        .find(|q| q.branch == ordinary && q.number != p.number)
}

fn is_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `ancestor` is an ancestor of `descendant`: `Ok(true)` (git 0), `Ok(false)` (git 1),
/// or `Err` for any other exit code (including a missing commit object).
fn is_ancestor(git: &Git, ancestor: &str, descendant: &str) -> Result<bool, String> {
    match git.run_silent(&["merge-base", "--is-ancestor", ancestor, descendant]) {
        0 => Ok(true),
        1 => Ok(false),
        rc => Err(format!(
            "cannot tell whether {ancestor} is on {descendant} (git merge-base exited {rc})"
        )),
    }
}

/// The commit a revision of Flux names (`green@sha1:<40 hex>`).
fn commit_of(revision: &str) -> Option<&str> {
    revision
        .rsplit_once("sha1:")
        .map(|(_, sha)| sha)
        .filter(|s| is_sha(s))
}

/// The Kustomization that applies `file`: the one with the longest path holding it.
fn owner<'a>(all: &'a [Kustomization], file: &str) -> Option<&'a Kustomization> {
    all.iter()
        .filter(|k| {
            file.strip_prefix(&k.path)
                .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|k| k.path.len())
}

/// Whether `to` holds the same as `from` in what `k` applies: its folder and the shared parts.
fn unchanged(git: &Git, k: &Kustomization, from: &str, to: &str) -> bool {
    let what = ["diff", "--quiet", from, to, "--", &k.path, state::SHARED];
    git.run_silent(&what) == 0
}

/// The Kustomizations of the files of a change, each ready now and with all of `main` rolled out: a red answer after the
/// change is then not about something that was already waiting there.
fn ready_owners(
    git: &Git,
    main: &str,
    root: &str,
    all: &[Kustomization],
    files: &[String],
) -> Result<Vec<Kustomization>, String> {
    let mut owners: Vec<Kustomization> = Vec::new();
    for file in files {
        let k = owner(all, file).ok_or_else(|| format!("no Kustomization applies {file}"))?;
        // One that applies more than the app can change it from outside the app's folder, where nobody here looks, also
        // beside the app's own one.
        let app = app_of(root, file).ok_or_else(|| format!("{file}: in no app"))?;
        let folder = format!("{root}{app}");
        let wide = |k: &&Kustomization| {
            Path::new(file).starts_with(&k.path) && !Path::new(&k.path).starts_with(&folder)
        };
        if let Some(k) = all.iter().find(wide) {
            return Err(format!("{} applies more than {app}", k.id));
        }
        if k.suspended {
            return Err(format!("{} is suspended", k.id));
        }
        if k.ready != Some(true) {
            return Err(format!("{} is not ready", k.id));
        }
        if !k.wait {
            return Err(format!("{} does not wait for what it applies", k.id));
        }
        if commit_of(&k.revision).is_none() {
            return Err(format!("{} does not say which commit it has applied", k.id));
        }
        let Some(origin) = commit_of(&k.origin) else {
            return Err(format!(
                "{} does not say which commit its content is from",
                k.id
            ));
        };
        if k.applied != k.content || !unchanged(git, k, origin, main) {
            return Err(format!("{} has not rolled out what main holds yet", k.id));
        }
        if !owners.iter().any(|o| o.id == k.id) {
            owners.push(k.clone());
        }
    }
    Ok(owners)
}

/// The commit message: the proposal's title, then what moved with both references.
fn message(p: &Proposal, change: &Change) -> String {
    let mut text = format!("{}\n", p.title);
    let mut last = "";
    for (app, old, new) in &change.moved {
        if app != last {
            text.push_str(&format!("\n{app}:\n"));
            last = app;
        }
        text.push_str(&format!(
            "  {}: {}@{} -> {}@{}\n",
            new.name, old.tag, old.digest, new.tag, new.digest
        ));
    }
    text.push_str(&format!("\nAdopted-From: {}@{}\n", p.branch, p.head));
    text
}

/// Why a proposal was not adopted: either it stays a proposal, or the run could not look.
enum Hold {
    Refused(String),
    Fault(String),
}

/// The record of a push nobody knows the end of.
struct Undecided {
    sha: String,
    /// The main it was pushed on.
    base: String,
    /// The Kustomizations to watch once it is on main.
    owners: Vec<String>,
}

/// The line of a take-back's message that names the commit it undoes.
const TAKES_BACK: &str = "Takes-Back: ";

/// One start of a backup unit.
struct Made {
    /// The main it was made for: an app that changed on main since needs a new one.
    main: String,
    /// The latest moment that can be called the start, and the stamps as they were then.
    at: u64,
    before: BTreeMap<String, Option<u64>>,
}

/// How a watched commit ended.
enum Seen {
    RolledOut,
    /// Flux could not make this Kustomization ready with it.
    /// The Kustomization that is red.
    Red(String),
}

enum Land {
    Pushed(String),
    Moved,
    Off,
}

enum Push {
    Landed,
    Moved,
    Undecided,
}

enum Settled {
    Landed,
    Moved,
}

struct Run<'a> {
    settings: &'a Settings,
    world: &'a dyn World,
    forge: &'a dyn Forge,
    git: Git,
}

impl Run<'_> {
    fn file(&self, name: &str) -> PathBuf {
        self.settings.state.join(name)
    }

    fn switched_off(&self) -> Result<bool, String> {
        self.file("off")
            .try_exists()
            .map_err(|e| format!("cannot check the off file: {e}"))
    }

    /// Whether the commit `main` of the repository says so.
    fn off_on(&self, main: &str) -> Result<bool, String> {
        let (rc, found) = self
            .git
            .capture(&["ls-tree", "--name-only", main, "--", OFF_IN_REPO]);
        if rc != 0 {
            return Err(format!("cannot tell whether {OFF_IN_REPO} is on {main}"));
        }
        Ok(!found.trim().is_empty())
    }

    fn metrics(&self, stopped: bool) {
        let Some(path) = &self.settings.metrics else {
            return;
        };
        let text = format!(
            "cidq_adopt_stopped {}\ncidq_adopt_last_run_timestamp_seconds {}\n",
            u8::from(stopped),
            now()
        );
        let part = path.with_extension("part");
        if std::fs::write(&part, text)
            .and_then(|()| std::fs::rename(&part, path))
            .is_err()
        {
            eprintln!("adopt: cannot write {}", path.display());
        }
    }

    fn stop(&self, why: &str) -> Outcome {
        let stopped = self.file("stopped");
        let part = stopped.with_extension("part");
        eprintln!(
            "adopt: STOPPED: {why}. Remove {} to go on.",
            stopped.display()
        );
        // The record itself becomes the stop file: one rename, so no kill leaves both, and removing `stopped` never
        // resumes the red commit. The reason replaces the text afterwards.
        match std::fs::rename(self.file("applying"), &stopped) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                eprintln!("adopt: cannot write the stop file: {e}");
            }
            _ => {
                if let Err(e) = std::fs::write(&part, format!("{why}\n"))
                    .and_then(|()| std::fs::rename(&part, &stopped))
                {
                    let _ = std::fs::remove_file(&part);
                    eprintln!("adopt: cannot write the reason into the stop file: {e}");
                }
            }
        }
        self.metrics(true);
        Outcome::Stopped
    }

    /// Decide the fate of a leased push of `sha` onto `base` against a freshly fetched `main`.
    /// Leaves `applying` alone: whether a push that went elsewhere is forgotten is the caller's to say.
    fn settle(&self, sha: &str, base: &str) -> Result<Push, String> {
        let now = self.main()?;
        // A wrong base would make an unmoved main look moved and drop the record of a push that can still land.
        let (rc, line) = self.git.capture(&["rev-list", "--parents", "-n1", sha]);
        if rc != 0 || line.trim() != format!("{sha} {base}") {
            return Err(format!(
                "the applying file is damaged: {sha} is not one commit on {base}"
            ));
        }
        if is_ancestor(&self.git, sha, "refs/heads/main")? {
            return Ok(Push::Landed);
        }
        if now != base {
            return Ok(Push::Moved);
        }
        Ok(Push::Undecided)
    }

    /// Nothing is under way any more.
    fn forget(&self) -> Result<(), String> {
        std::fs::remove_file(self.file("applying"))
            .map_err(|e| format!("cannot remove the applying file: {e}"))
    }

    /// Push `sha` with a lease on `base` and settle the outcome by the three rules.
    /// Keeps `applying` and returns an error if the push stays undecided.
    fn push_leased(&self, sha: &str, base: &str) -> Result<Settled, String> {
        let lease = format!("--force-with-lease=refs/heads/main:{base}");
        let target = format!("{sha}:refs/heads/main");
        if self
            .git
            .run(&["push", "-q", &lease, &self.settings.url, &target])
            == 0
        {
            return Ok(Settled::Landed);
        }
        match self.settle(sha, base)? {
            Push::Landed => Ok(Settled::Landed),
            Push::Moved => Ok(Settled::Moved),
            Push::Undecided => Err(format!(
                "push of {sha} is undecided: main is still {base}; keeping applying"
            )),
        }
    }

    fn main(&self) -> Result<String, String> {
        let spec = "+refs/heads/main:refs/heads/main";
        if self
            .git
            .run(&["fetch", "-q", "--no-tags", &self.settings.url, spec])
            != 0
        {
            return Err("cannot fetch main".into());
        }
        let (rc, sha) = self.git.capture(&["rev-parse", "refs/heads/main"]);
        if rc != 0 {
            return Err("cannot read main".into());
        }
        Ok(sha.trim().to_owned())
    }

    /// Watch Flux until every Kustomization of the pending adoption has applied a commit that holds ours and is ready,
    /// which with `spec.wait` means rolled out. No time limit of this program: a red answer, of Flux or of main's checks, is
    /// what ends the wait early.
    fn watch(&self, sha: &str, owners: &[String]) -> Result<Seen, Outcome> {
        loop {
            let all = self.world.kustomizations().map_err(|e| {
                eprintln!("adopt: cannot ask Flux: {e}");
                Outcome::Fault
            })?;
            let main = self.main().map_err(|e| {
                eprintln!("adopt: {e}");
                Outcome::Fault
            })?;
            let mut waiting = Vec::new();
            let mut red = None;
            let holds_ours = |revision: &str| match commit_of(revision) {
                Some(commit) => is_ancestor(&self.git, sha, commit).map_err(|e| {
                    eprintln!("adopt: {e}");
                    Outcome::Fault
                }),
                None => Ok(false),
            };
            for id in owners {
                let Some(k) = all.iter().find(|k| &k.id == id) else {
                    return Err(self.stop(&format!("{sha}: {id} is gone")));
                };
                // Once ours has rolled out, a later commit's red is not ours any more.
                if holds_ours(&k.revision)? {
                    continue;
                }
                if k.suspended {
                    return Err(self.stop(&format!("{sha}: {id} was suspended before it was done")));
                }
                // An answer is about ours when it is about the content the folder has now, and that is of a commit that
                // holds ours. A folder that went to another content and back before Flux looked has nothing to roll out.
                let ours = holds_ours(&k.origin)?;
                match k.ready {
                    Some(true) if ours && k.applied == k.content => {}
                    Some(false) if ours && k.tried == k.content => red = Some(id.clone()),
                    _ => waiting.push(id.as_str()),
                }
            }
            // Check main's statuses before clearing `applying` so a red check wins over a ready rollout.
            for commit in [sha, main.as_str()] {
                let statuses = self.forge.statuses(commit).map_err(|e| {
                    eprintln!("adopt: {e}");
                    Outcome::Fault
                })?;
                if let Some((c, s)) = statuses.iter().find(|(c, s)| {
                    self.settings.rules.main_contexts.contains(c)
                        && (s == "failure" || s == "error")
                }) {
                    return Err(self.stop(&format!(
                        "{sha}: {c} is {s} on {commit}, it will not be deployed"
                    )));
                }
            }
            if let Some(id) = red {
                return Ok(Seen::Red(id));
            }
            if waiting.is_empty() {
                say(&format!("{sha} is applied and rolled out"));
                return std::fs::remove_file(self.file("applying"))
                    .map(|()| Seen::RolledOut)
                    .map_err(|e| {
                        eprintln!("adopt: cannot remove the applying file: {e}");
                        Outcome::Fault
                    });
            }
            say(&format!("{sha}: waiting for {}", waiting.join(", ")));
            self.world.pause();
        }
    }

    /// Watch `sha` to its end, and take it back if its rollout ends red and its app keeps no data.
    fn see_through(&self, sha: &str, owners: &[String]) -> Result<(), Outcome> {
        let mut sha = sha.to_owned();
        loop {
            let id = match self.watch(&sha, owners)? {
                Seen::RolledOut => return Ok(()),
                Seen::Red(id) => id,
            };
            let red = format!("{sha}: {id} is not ready after it");
            match self.may_take_back(&sha) {
                Ok(true) => {}
                Ok(false) => return Err(self.stop(&red)),
                Err(e) => return Err(self.stop(&format!("{red}, and {e}"))),
            }
            say(&format!("{red}: taking it back"));
            match self.take_back(&sha, owners)? {
                Some(back) => sha = back,
                None => return Ok(()),
            }
        }
    }

    /// Whether `sha` is an adoption, no take-back, and every app it touches is listed as one without data.
    fn may_take_back(&self, sha: &str) -> Result<bool, String> {
        if self.takes_back(sha)?.is_some() {
            return Ok(false);
        }
        let rules = &self.settings.rules;
        let files = self.files_between(&format!("{sha}^"), sha)?;
        Ok(!files.is_empty()
            && files.iter().all(|f| {
                app_of(&rules.root, f)
                    .is_some_and(|a| matches!(rules.apps.get(a), Some(Backup::None(_))))
            }))
    }

    /// The files that differ between two commits or trees, a moved one by both its names.
    fn files_between(&self, from: &str, to: &str) -> Result<BTreeSet<String>, String> {
        let what = ["diff-tree", "-r", "-z", "--name-only", "--no-renames"];
        let (rc, files) = self.git.capture(&[&what[..], &[from, to]].concat());
        if rc != 0 {
            return Err(format!("the files of {to} cannot be read"));
        }
        let files = files.split('\0').filter(|f| !f.is_empty());
        Ok(files.map(str::to_owned).collect())
    }

    /// The commit `sha` takes back, if it is a take-back. Only the last line of a message says so, which is always written by
    /// this program: the first one is the proposal's title, and that can say anything.
    fn takes_back(&self, sha: &str) -> Result<Option<String>, String> {
        let (rc, body) = self.git.capture(&["log", "-1", "--format=%B", sha]);
        if rc != 0 {
            return Err(format!("{sha} cannot be read"));
        }
        Ok(body
            .trim_end()
            .lines()
            .last()
            .and_then(|l| l.strip_prefix(TAKES_BACK))
            .map(|s| s.trim().to_owned()))
    }

    /// Put the current main without the changes of `sha` on main and give that commit. Everything that landed since stays.
    /// `None`: main has none of them any more, somebody else took them back.
    ///
    /// The record of a take-back that did not reach main stays until the next one replaces it: it is all that says main
    /// still carries a red adoption. So an outage is a fault, and the next run goes on; only what no later run can do
    /// better stops the program.
    fn take_back(&self, sha: &str, owners: &[String]) -> Result<Option<String>, Outcome> {
        let fault = |e: String| {
            eprintln!("adopt: {e}");
            Outcome::Fault
        };
        let cannot = |e: &str| {
            self.stop(&format!(
                "{sha} ended red, and it cannot be taken back: {e}"
            ))
        };
        // Main may move while the commit is made; each round starts from the main of that moment.
        loop {
            if self.switched_off().map_err(fault)? {
                return Err(cannot("it is switched off"));
            }
            let main = self.main().map_err(fault)?;
            if self.off_on(&main).map_err(fault)? {
                return Err(cannot("it is switched off on main"));
            }
            self.known_signature(&main).map_err(|e| cannot(&e))?;
            if !is_ancestor(&self.git, sha, &main).map_err(fault)? {
                say(&format!("{sha}: main was set back to before it"));
                self.forget().map_err(fault)?;
                return Ok(None);
            }
            let base = format!("--merge-base={sha}");
            let before = format!("{sha}^");
            let (rc, tree) = self.git.capture(&[
                "merge-tree",
                "--write-tree",
                "--no-messages",
                &base,
                &main,
                &before,
            ]);
            if rc != 0 {
                return Err(cannot("what landed since changed the same lines"));
            }
            let (rc, had) = self
                .git
                .capture(&["rev-parse", &format!("{main}^{{tree}}")]);
            if rc != 0 {
                return Err(fault(format!("{main} cannot be read")));
            }
            if had.trim() == tree.trim() {
                say(&format!("{sha}: somebody took it back already"));
                self.forget().map_err(fault)?;
                return Ok(None);
            }
            // Another commit in the app may be what is red, may have put data beside the new image, or may have moved the
            // files. So it goes back only as long as nobody else touched it.
            let rules = &self.settings.rules;
            let mut folders = vec![state::SHARED.to_owned()];
            for file in self.files_between(&before, sha).map_err(fault)? {
                let app = app_of(&rules.root, &file)
                    .ok_or_else(|| cannot(&format!("{file} is in no app")))?;
                folders.push(format!("{}{app}", rules.root));
            }
            let folders: Vec<&str> = folders.iter().map(String::as_str).collect();
            if !self.untouched(sha, &main, &folders) {
                return Err(cannot("another commit changed the app since"));
            }
            let (rc, title) = self.git.capture(&["log", "-1", "--format=%s", sha]);
            if rc != 0 {
                return Err(fault(format!("{sha} cannot be read")));
            }
            let message = format!(
                "Take back \"{}\"\n\nIts rollout ended red. The version stays out until a newer one is proposed.\n\n{TAKES_BACK}{sha}\n",
                title.trim()
            );
            let back = self.signed(&main, tree.trim(), &message).map_err(fault)?;
            self.record(&back, &main, owners).map_err(fault)?;
            if let Settled::Landed = self.push_leased(&back, &main).map_err(fault)? {
                return Ok(Some(back));
            }
        }
    }

    /// Write the `applying` file.
    fn record(&self, sha: &str, main: &str, owners: &[String]) -> Result<(), String> {
        let mut applying = format!("{sha}\n{main}\n");
        for id in owners {
            applying.push_str(&format!("{id}\n"));
        }
        let path = self.file("applying");
        let part = path.with_extension("part");
        std::fs::write(&part, applying)
            .and_then(|()| std::fs::rename(&part, &path))
            .map_err(|e| e.to_string())
    }

    /// Whether `to` came after `from` and no commit between them touched `paths`: one that was undone again has run in the
    /// meantime.
    fn untouched(&self, from: &str, to: &str, paths: &[&str]) -> bool {
        if is_ancestor(&self.git, from, to) != Ok(true) {
            return false;
        }
        let range = format!("{from}..{to}");
        // `--full-history`: also what a merge has hidden again.
        let mut args = vec!["log", "-1", "--full-history", "--format=%H", &range, "--"];
        args.extend(paths);
        let (rc, found) = self.git.capture(&args);
        rc == 0 && found.trim().is_empty()
    }

    /// Make the backups of the apps a change touches that name a unit. `made`: the units this run has started, or why one
    /// failed. One start serves every app that has not changed on main since: it is from before all the run lands on it.
    fn back_up(
        &self,
        change: &Change,
        main: &str,
        made: &mut BTreeMap<String, Result<Made, String>>,
    ) -> Result<(), String> {
        let rules = &self.settings.rules;
        for file in &change.files {
            let app = app_of(&rules.root, file).ok_or_else(|| format!("{file}: in no app"))?;
            let Some(Backup::Jobs(names)) = rules.apps.get(app) else {
                continue;
            };
            for name in names {
                let job = rules
                    .jobs
                    .get(name)
                    .ok_or_else(|| format!("{app}: no backup {name}"))?;
                let Some(unit) = &job.unit else { continue };
                let folder = format!("{}{app}", rules.root);
                let serves = made.get(unit).is_some_and(|m| match m {
                    Ok(m) => {
                        m.main == main || self.untouched(&m.main, main, &[&folder, state::SHARED])
                    }
                    Err(_) => true,
                });
                if !serves {
                    say(&format!("{app}: backing up first ({unit})"));
                    let start = Made {
                        main: main.to_owned(),
                        at: now(),
                        before: rules
                            .jobs
                            .values()
                            .filter(|j| j.unit.as_ref() == Some(unit))
                            .map(|j| (j.stamp.clone(), stamped(Path::new(&j.stamp))))
                            .collect(),
                    };
                    made.insert(unit.clone(), self.world.back_up(unit).map(|()| start));
                }
                let start = made[unit]
                    .as_ref()
                    .map_err(|e| format!("{app}: the backup {name} failed: {e}"))?;
                // A unit can end well without having made this backup; only its stamp says so: another one than before, and
                // from between the start and now.
                let stamp = stamped(Path::new(&job.stamp));
                let new = stamp.is_some_and(|done| (start.at..=now()).contains(&done))
                    && start.before.get(&job.stamp) != Some(&stamp);
                if !new {
                    return Err(format!(
                        "{app}: {unit} ran and left no new stamp for {name}"
                    ));
                }
            }
        }
        Ok(())
    }

    /// The adoption a former run left unfinished: watched to its end if its commit reached main, forgotten if main went
    /// elsewhere. Undecided, its record comes back: the push may still arrive, so that commit is the only one that
    /// may be pushed until main moves, and only after every check of its proposal passed again.
    fn resume(&self) -> Result<Option<Undecided>, Outcome> {
        let path = self.file("applying");
        match path.symlink_metadata() {
            Ok(m) if m.is_file() => {}
            Ok(_) => {
                eprintln!("adopt: the applying file is not a regular file");
                return Err(Outcome::Fault);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                eprintln!("adopt: cannot read the applying file: {e}");
                return Err(Outcome::Fault);
            }
        }
        if self.settings.dry_run {
            say("an unfinished adoption is recorded; a dry run leaves it alone");
            return Err(Outcome::Done);
        }
        let text = std::fs::read_to_string(&path).map_err(|e| {
            eprintln!("adopt: cannot read the applying file: {e}");
            Outcome::Fault
        })?;
        let mut lines = text.lines();
        let sha = lines.next().unwrap_or_default().to_owned();
        let base = lines.next().unwrap_or_default().to_owned();
        let owners: Vec<String> = lines.map(str::to_owned).collect();
        let whole = |s: &String| !s.is_empty() && !s.contains(char::is_whitespace);
        if !is_sha(&sha) || !is_sha(&base) || owners.is_empty() || !owners.iter().all(whole) {
            eprintln!("adopt: the applying file is damaged");
            return Err(Outcome::Fault);
        }
        let fault = |e: String| {
            eprintln!("adopt: {e}");
            Outcome::Fault
        };
        let push = self.settle(&sha, &base).map_err(fault)?;
        // A take-back that is not on main yet: main still carries the red adoption, and no proposal comes before that.
        if !matches!(push, Push::Landed) {
            if let Some(red) = self.takes_back(&sha).map_err(fault)? {
                return self
                    .finish_taking_back(&red, &sha, &base, &owners, &push)
                    .map(|()| None);
            }
        }
        match push {
            Push::Landed => self.see_through(&sha, &owners).map(|()| None),
            Push::Moved => self.forget().map(|()| None).map_err(fault),
            Push::Undecided => Ok(Some(Undecided { sha, base, owners })),
        }
    }

    /// Go on where a run was cut off between a red adoption `red` and its take-back `back` on main. As long as main has not
    /// moved, that push may still arrive, so the very same commit is pushed again; afterwards a new one is made.
    fn finish_taking_back(
        &self,
        red: &str,
        back: &str,
        base: &str,
        owners: &[String],
        push: &Push,
    ) -> Result<(), Outcome> {
        let fault = |e: String| {
            eprintln!("adopt: {e}");
            Outcome::Fault
        };
        // The rules may have changed since: an app now listed with data is no longer taken back.
        if !self.may_take_back(red).map_err(fault)? {
            return Err(self.stop(&format!("{red} ended red")));
        }
        say(&format!("{red}: going on to take it back"));
        // Switched off on main, `take_back` stops with the reason.
        if matches!(push, Push::Undecided) && !self.off_on(base).map_err(fault)? {
            self.known_signature(base).map_err(fault)?;
            if let Settled::Landed = self.push_leased(back, base).map_err(fault)? {
                return self.see_through(back, owners);
            }
        }
        match self.take_back(red, owners)? {
            Some(back) => self.see_through(&back, owners),
            None => Ok(()),
        }
    }

    /// Whether `sha` is the commit this very proposal would become: the same tree and the same message, which names the
    /// proposal's head.
    fn is_commit_of(&self, sha: &str, p: &Proposal, change: &Change) -> Result<bool, String> {
        let (rc, text) = self.git.capture(&["log", "-1", "--format=%T%n%B", sha]);
        if rc != 0 {
            return Err(format!("cannot read {sha}"));
        }
        let own = format!("{}\n{}", change.tree, message(p, change));
        Ok(text.trim() == own.trim())
    }

    /// Every check of one proposal.
    fn judge(&self, p: &Proposal, main: &str) -> Result<(Change, Vec<Kustomization>), Hold> {
        let rules = &self.settings.rules;
        if p.author != rules.bot.login {
            return Err(Hold::Refused(format!(
                "opened by {}, not by the update bot",
                p.author
            )));
        }
        let statuses = self.forge.statuses(&p.head).map_err(Hold::Fault)?;
        green(&statuses, &rules.proposal_contexts, &rules.ignored_contexts)
            .map_err(Hold::Refused)?;
        let branch_ref = format!("refs/heads/{}", p.branch);
        let spec = format!("+{branch_ref}:refs/remotes/proposal");
        if self
            .git
            .run(&["fetch", "-q", "--no-tags", &self.settings.url, &spec])
            != 0
        {
            // Exit 2 means the forge answered that the branch is gone; any other result is an outage.
            let rc =
                self.git
                    .run_silent(&["ls-remote", "--exit-code", &self.settings.url, &branch_ref]);
            return Err(if rc == 2 {
                Hold::Refused("the branch is gone".into())
            } else {
                Hold::Fault("cannot fetch the branch".into())
            });
        }
        let (rc, tip) = self.git.capture(&["rev-parse", "refs/remotes/proposal"]);
        if rc != 0 {
            return Err(Hold::Fault("cannot read the fetched branch".into()));
        }
        if tip.trim() != p.head {
            return Err(Hold::Refused("the branch moved".into()));
        }
        own_commits(&self.git, &rules.bot, main, &p.head).map_err(Hold::Refused)?;
        let change = check::check(&self.git, rules, main, &p.head).map_err(Hold::Refused)?;
        proven(&self.git, rules, &change, &statuses, main, &p.head).map_err(Hold::Refused)?;
        backups(rules, &change).map_err(Hold::Refused)?;
        for (_, _, image) in &change.moved {
            let found = self
                .world
                .digest(&image.name, &image.tag)
                .map_err(|e| match e {
                    DigestError::Missing(why) => Hold::Refused(why),
                    DigestError::Fault(why) => Hold::Fault(why),
                })?;
            if found != image.digest {
                return Err(Hold::Refused(format!(
                    "{}:{} is {found} at the registry, the proposal says {}",
                    image.name, image.tag, image.digest
                )));
            }
        }
        let all = self.world.kustomizations().map_err(Hold::Fault)?;
        let owners = ready_owners(&self.git, main, &rules.root, &all, &change.files)
            .map_err(Hold::Refused)?;
        Ok((change, owners))
    }

    /// Asked once more right before the push, for a backup takes minutes: whether the proposal is still the one that was
    /// judged, its checks are still green, and nothing of its app that goes first was opened.
    fn still(&self, p: &Proposal, main: &str, change: &Change) -> Result<(), Hold> {
        let rules = &self.settings.rules;
        let open = self.forge.proposals().map_err(Hold::Fault)?;
        let same = |q: &Proposal| {
            q.number == p.number && q.branch == p.branch && q.head == p.head && !q.draft
        };
        if !open.iter().any(same) {
            return Err(Hold::Refused("it changed during its backup".into()));
        }
        if let Some(first) = before(p, &open, &rules.root, change) {
            return Err(Hold::Refused(goes_first(first)));
        }
        let statuses = self.forge.statuses(&p.head).map_err(Hold::Fault)?;
        green(&statuses, &rules.proposal_contexts, &rules.ignored_contexts)
            .and_then(|()| proven(&self.git, rules, change, &statuses, main, &p.head))
            .map_err(Hold::Refused)
    }

    /// Commit, push and remember what to watch. `again` is the commit of an undecided push, taken as it is.
    fn land(
        &self,
        p: &Proposal,
        main: &str,
        change: &Change,
        owners: &[String],
        again: Option<&str>,
    ) -> Result<Land, String> {
        let sha = match again {
            Some(sha) => sha.to_owned(),
            None => self.commit(p, main, change)?,
        };
        if self.switched_off()? {
            return Ok(Land::Off);
        }
        self.record(&sha, main, owners)?;
        match self.push_leased(&sha, main)? {
            Settled::Landed => {
                say(&format!(
                    "#{} is on main as {sha}: {}",
                    p.number,
                    change.files.join(" ")
                ));
                Ok(Land::Pushed(sha))
            }
            Settled::Moved => {
                self.forget()?;
                Ok(Land::Moved)
            }
        }
    }

    /// The proposal's tree as one signed commit on `main`, not pushed yet.
    fn commit(&self, p: &Proposal, main: &str, change: &Change) -> Result<String, String> {
        self.signed(main, &change.tree, &message(p, change))
    }

    /// A signature on top of a commit nobody signed would make that commit's content deployable.
    fn known_signature(&self, main: &str) -> Result<(), String> {
        let program = format!("gpg.program={}", self.settings.gpg);
        let rc = self.git.run(&[
            "-c",
            "gpg.format=openpgp",
            "-c",
            &program,
            "verify-commit",
            main,
        ]);
        if rc != 0 {
            return Err(format!("{main} on main is not signed by a known key"));
        }
        Ok(())
    }

    /// One signed commit of `tree` on `main`.
    fn signed(&self, main: &str, tree: &str, message: &str) -> Result<String, String> {
        let gpg = format!("gpg.program={}", self.settings.gpg);
        let key = format!("-S{}", self.settings.signing_key);
        let (rc, sha) = self.git.capture(&[
            "-c",
            "gpg.format=openpgp",
            "-c",
            &gpg,
            "commit-tree",
            &key,
            "-p",
            main,
            "-m",
            message,
            tree,
        ]);
        let sha = sha.trim().to_owned();
        if rc != 0 || sha.is_empty() {
            return Err("cannot make a signed commit".into());
        }
        Ok(sha)
    }

    fn run(&self) -> Outcome {
        let fault = |e: String| {
            eprintln!("adopt: {e}");
            Outcome::Fault
        };
        match self.switched_off() {
            Ok(true) => {
                say("switched off (the off file)");
                return Outcome::Done;
            }
            Ok(false) => {}
            Err(e) => return fault(e),
        }
        let stopped = self.file("stopped");
        match stopped.symlink_metadata() {
            Ok(m) if m.is_file() => match std::fs::read_to_string(&stopped) {
                Ok(why) => {
                    eprintln!("adopt: still stopped: {}", why.trim());
                    self.metrics(true);
                    return Outcome::Stopped;
                }
                Err(e) => return fault(format!("cannot read the stop file: {e}")),
            },
            Ok(_) => return fault("the stop file is not a regular file".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return fault(format!("cannot read the stop file: {e}")),
        }
        self.metrics(false);
        let mut done: Vec<u64> = Vec::new();
        let mut made = BTreeMap::new();
        loop {
            match self.switched_off() {
                Ok(true) => {
                    say("switched off (the off file)");
                    return Outcome::Done;
                }
                Ok(false) => {}
                Err(e) => return fault(e),
            }
            let undecided = match self.resume() {
                Ok(u) => u,
                Err(outcome) => return outcome,
            };
            let main = match self.main() {
                Ok(m) => m,
                Err(e) => return fault(e),
            };
            if undecided.as_ref().is_some_and(|u| u.base != main) {
                continue;
            }
            if let Err(e) = self.known_signature(&main) {
                return fault(e);
            }
            match self.off_on(&main) {
                Ok(true) => {
                    say(&format!("switched off ({OFF_IN_REPO} is on main)"));
                    return Outcome::Done;
                }
                Ok(false) => {}
                Err(e) => return fault(e),
            }
            let statuses = match self.forge.statuses(&main) {
                Ok(s) => s,
                Err(e) => return fault(e),
            };
            let main_green = green(
                &statuses,
                &self.settings.rules.main_contexts,
                &statuses.iter().map(|(c, _)| c.clone()).collect::<Vec<_>>(),
            );
            if let Err(why) = main_green {
                say(&format!("nothing is put on main now: {why} on {main}"));
                return Outcome::Done;
            }
            let mut proposals = match self.forge.proposals() {
                Ok(p) => p,
                Err(e) => return fault(e),
            };
            proposals.sort_by_key(|p| p.number);
            let mut landed = false;
            let mut moved = false;
            for p in proposals.iter().filter(|p| !done.contains(&p.number)) {
                if !p.branch.starts_with("renovate/") || p.draft {
                    continue;
                }
                let held = p.branch.starts_with("renovate/data-hold-");
                if held && self.settings.rules.majors.is_empty() {
                    say(&format!("#{}: a data hold, the owner's", p.number));
                    continue;
                }
                let (change, owners) = match self.judge(p, &main) {
                    Ok(found) => found,
                    Err(Hold::Refused(why)) => {
                        say(&format!("#{} stays a proposal: {why}", p.number));
                        continue;
                    }
                    Err(Hold::Fault(e)) => return fault(e),
                };
                if let Some(first) = before(p, &proposals, &self.settings.rules.root, &change) {
                    say(&format!("#{} waits: {}", p.number, goes_first(first)));
                    continue;
                }
                // Named is the step to a tag, not what comes after it under the same tag.
                let named = |old: &rules::Image, new: &rules::Image| {
                    let majors = &self.settings.rules.majors;
                    old.tag != new.tag
                        && majors
                            .iter()
                            .any(|m| m.image == new.name && m.tag == new.tag)
                };
                if held && !change.moved.iter().all(|(_, old, new)| named(old, new)) {
                    say(&format!("#{}: a data hold, the owner's", p.number));
                    continue;
                }
                if self.settings.dry_run {
                    say(&format!(
                        "#{} would be adopted: {}",
                        p.number,
                        change.files.join(" ")
                    ));
                    continue;
                }
                let watched: Vec<String> = owners.iter().map(|k| k.id.clone()).collect();
                let again = undecided.as_ref().map(|u| u.sha.as_str());
                if let Some(u) = &undecided {
                    // Whoever owned the files when the commit was first pushed is watched: other owners now, and the
                    // record would name them while the first push may still arrive.
                    let same_owners = watched.iter().collect::<BTreeSet<_>>()
                        == u.owners.iter().collect::<BTreeSet<_>>();
                    match self.is_commit_of(&u.sha, p, &change) {
                        Ok(true) if same_owners => {}
                        Ok(_) => {
                            say(&format!(
                                "#{} waits: the push of {} is undecided until main moves",
                                p.number, u.sha
                            ));
                            continue;
                        }
                        Err(e) => return fault(e),
                    }
                }
                // After every check that can refuse it: a backup is work.
                if let Err(why) = self.back_up(&change, &main, &mut made) {
                    say(&format!("#{} stays a proposal: {why}", p.number));
                    continue;
                }
                match self.still(p, &main, &change) {
                    Ok(()) => {}
                    Err(Hold::Refused(why)) => {
                        say(&format!("#{} stays a proposal: {why}", p.number));
                        continue;
                    }
                    Err(Hold::Fault(e)) => return fault(e),
                }
                match self.land(p, &main, &change, &watched, again) {
                    Ok(Land::Pushed(sha)) => {
                        for file in &change.cronjobs {
                            say(&format!(
                                "{file}: a CronJob; its first run is still to come"
                            ));
                        }
                        done.push(p.number);
                        landed = true;
                        if let Err(outcome) = self.see_through(&sha, &watched) {
                            return outcome;
                        }
                    }
                    Ok(Land::Moved) => {
                        say("main moved during the push, looking again");
                        moved = true;
                    }
                    Ok(Land::Off) => {
                        say("switched off (the off file)");
                        return Outcome::Done;
                    }
                    Err(e) => return fault(e),
                }
                break;
            }
            if !landed && !moved {
                return Outcome::Done;
            }
        }
    }
}

struct Lock(std::fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

enum Acquired {
    Held(Lock),
    Busy,
}

/// One lock for the whole run so concurrent runs never share the keyring, scratch repo, or state files.
fn lock_state(state: &Path) -> Result<Acquired, String> {
    let file = std::fs::create_dir_all(state)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(state.join("lock"))
        })
        .map_err(|e| format!("cannot open the lock file: {e}"))?;
    match file.try_lock() {
        Ok(()) => Ok(Acquired::Held(Lock(file))),
        Err(std::fs::TryLockError::WouldBlock) => {
            say("another run is active");
            Ok(Acquired::Busy)
        }
        Err(std::fs::TryLockError::Error(e)) => {
            Err(format!("cannot lock the state directory: {e}"))
        }
    }
}

/// One run, assuming the caller holds the state lock.
fn adopt_locked(settings: &Settings, forge: &dyn Forge, world: &dyn World) -> Outcome {
    let scratch = settings.state.join("repo");
    if !scratch.join("HEAD").exists()
        && Git::here().run(&["init", "-q", "--bare", &scratch.to_string_lossy()]) != 0
    {
        eprintln!("adopt: cannot make the scratch repository");
        return Outcome::Fault;
    }
    let mut git = Git::in_dir(&scratch);
    if let Some(home) = &settings.gnupg_home {
        git = git.env("GNUPGHOME", &home.to_string_lossy());
    }
    if !settings.ssh.is_empty() {
        git = git.env("GIT_SSH_COMMAND", &settings.ssh);
    }
    Run {
        settings,
        world,
        forge,
        git,
    }
    .run()
}

/// One run.
pub fn adopt(settings: &Settings, forge: &dyn Forge, world: &dyn World) -> Outcome {
    let _lock = match lock_state(&settings.state) {
        Ok(Acquired::Held(lock)) => lock,
        Ok(Acquired::Busy) => return Outcome::Done,
        Err(e) => {
            eprintln!("adopt: {e}");
            return Outcome::Fault;
        }
    };
    adopt_locked(settings, forge, world)
}

/// The environment of `cidq adopt`.
pub fn run(get: &dyn Fn(&str) -> Option<String>, dry_run: bool) -> i32 {
    let Some(state) = get("ADOPT_STATE").filter(|v| !v.is_empty()) else {
        eprintln!("adopt: ADOPT_STATE is not set");
        return 1;
    };
    // Declared before the keyring so the keyring is removed while the lock is still held.
    let _lock = match lock_state(Path::new(&state)) {
        Ok(Acquired::Held(lock)) => lock,
        Ok(Acquired::Busy) => return Outcome::Done.code(),
        Err(e) => {
            eprintln!("adopt: {e}");
            return Outcome::Fault.code();
        }
    };
    // removed however the run ends, a half-made keyring included
    let _keyring = get("ADOPT_KEYRING")
        .filter(|v| !v.is_empty())
        .map(|home| Keyring(PathBuf::from(home)));
    match from_environment(get, dry_run) {
        Ok((settings, forge, world)) => adopt_locked(&settings, &forge, &world).code(),
        Err(e) => {
            eprintln!("adopt: {e}");
            1
        }
    }
}

/// The keyring of a run: the secret key in it does not outlive the run, and neither does its agent.
pub struct Keyring(pub PathBuf);

impl Drop for Keyring {
    fn drop(&mut self) {
        let _ = std::process::Command::new("gpgconf")
            .arg("--homedir")
            .arg(&self.0)
            .args(["--kill", "all"])
            .status();
        if self.0.exists() && std::fs::remove_dir_all(&self.0).is_err() {
            eprintln!("adopt: cannot remove the keyring {}", self.0.display());
        }
    }
}

/// The signing key file and the trusted public keys into a keyring of its own at `home`, made anew each run; the
/// fingerprint to sign with.
fn import_keys(home: &Path, file: Option<&str>, trusted: &str) -> Result<String, String> {
    use std::os::unix::fs::DirBuilderExt;
    if home.exists() {
        std::fs::remove_dir_all(home).map_err(|e| e.to_string())?;
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home)
        .map_err(|e| e.to_string())?;
    let gpg = |args: &[&str]| {
        std::process::Command::new("gpg")
            .arg("--homedir")
            .arg(home)
            .args(["--batch", "--quiet"])
            .args(args)
            .output()
            .map_err(|e| format!("gpg: {e}"))
    };
    if !gpg(&["--import", trusted])?.status.success() {
        return Err("gpg cannot import the trusted keys".into());
    }
    let Some(file) = file else {
        return Ok(String::new());
    };
    if !gpg(&["--import", file])?.status.success() {
        return Err("gpg cannot import the signing key".into());
    }
    let out = gpg(&["--with-colons", "--list-secret-keys"])?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut keys = text.lines().filter(|l| l.starts_with("fpr:"));
    keys.next()
        .and_then(|l| l.split(':').nth(9))
        .map(str::to_owned)
        .ok_or_else(|| "the signing key file holds no secret key".into())
}

fn from_environment(
    get: &dyn Fn(&str) -> Option<String>,
    dry_run: bool,
) -> Result<(Settings, outside::ForgeApi, outside::Programs), String> {
    let need = |name: &str| {
        get(name)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("{name} is not set"))
    };
    // git takes the author and committer of the commit from these; without them it would take the machine's.
    for name in [
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
    ] {
        need(name)?;
    }
    let rules = need("ADOPT_RULES")?;
    let rules =
        Rules::parse(&std::fs::read_to_string(&rules).map_err(|e| format!("{rules}: {e}"))?)?;
    let state = PathBuf::from(need("ADOPT_STATE")?);
    // the secret key goes where it vanishes with the unit, however the run ends
    let home = PathBuf::from(need("ADOPT_KEYRING")?);
    let key_file = if dry_run {
        None
    } else {
        Some(need("ADOPT_SIGNING_KEY_FILE")?)
    };
    let signing_key = import_keys(&home, key_file.as_deref(), &need("ADOPT_TRUSTED_KEYS")?)?;
    let ssh = match get("ADOPT_DEPLOY_KEY_FILE").filter(|v| !v.is_empty()) {
        Some(key) => format!(
            "ssh -i {key} -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile={}",
            need("ADOPT_KNOWN_HOSTS")?
        ),
        None => String::new(),
    };
    let forge =
        cidf::Forge::new(cidf::Kind::Forgejo, &need("ADOPT_FORGE")?).map_err(|e| e.to_string())?;
    let repo = cidf::RepoId::parse(&need("ADOPT_REPO")?).map_err(|e| e.to_string())?;
    let token = cidf::Token::new(need("ADOPT_TOKEN")?);
    let api = cidf::connect(
        forge,
        std::sync::Arc::new(crate::land::client()),
        Some(token),
    );
    let settings = Settings {
        rules,
        url: need("ADOPT_URL")?,
        ssh,
        signing_key,
        gpg: "gpg".into(),
        gnupg_home: Some(home),
        metrics: get("ADOPT_METRICS")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        state,
        dry_run,
    };
    let world = outside::Programs {
        kubeconfig: need("ADOPT_KUBECONFIG")?,
        pause: Duration::from_secs(30),
    };
    Ok((settings, outside::ForgeApi { api, repo }, world))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn is_ancestor_distinguishes_yes_no_and_git_128() {
        let dir = tempfile::tempdir().unwrap();
        let fake_git = dir.path().join("git");
        let code_file = dir.path().join("rc");
        std::fs::write(
            &fake_git,
            format!("#!/bin/sh\nexit \"$(cat '{}')\"\n", code_file.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let git = Git::in_dir(dir.path()).env("PATH", &path);

        std::fs::write(&code_file, "0\n").unwrap();
        assert_eq!(is_ancestor(&git, "a", "b"), Ok(true));
        std::fs::write(&code_file, "1\n").unwrap();
        assert_eq!(is_ancestor(&git, "a", "b"), Ok(false));
        std::fs::write(&code_file, "128\n").unwrap();
        let err = is_ancestor(&git, "a", "b").unwrap_err();
        assert!(err.contains("128"), "{err}");
    }
}
