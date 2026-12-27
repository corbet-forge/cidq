//! `cidq adopt`: put green proposals of an update bot on main as signed commits, one at a time.
//!
//! The bot's commits are unsigned, so merging one would stop every cluster that verifies signatures. This program makes ONE
//! new commit on the current main, signed with the key it is handed, whose tree is main with the proposal's changes, after
//! it has checked itself that the bot made the proposal and every commit of it, that nothing but image lines changes
//! ([`check`]), that no app it touches is one for a person ([`state`]), that the digests are the registry's, that the
//! proposal and main are green, that the backups of the apps it touches are good, and that Flux has the apps ready. Then
//! it watches Flux apply it. A red answer stops it for good until a person removes the stop file; it never takes a commit
//! back.
//!
//! Exit codes: 0 done (or nothing to do, or switched off), 1 it could not look or could not write, 2 stopped.
pub mod check;
pub mod outside;
pub mod rules;
pub mod state;

use crate::gitproc::Git;
use check::{app_of, Change};
use outside::{Forge, Kustomization, Proposal, World};
use rules::{Backup, Bot, Job, Rules};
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
            // A stamp is a regular file: a link is never followed, so a name that someone who may write the directory
            // pointed elsewhere counts as no backup.
            let done: u64 = plain(path)
                .and_then(|_| std::fs::read_to_string(path).ok())
                .and_then(|t| t.trim().parse().ok())
                .ok_or_else(|| format!("{app}: no good backup ({name} has none)"))?;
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

fn is_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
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

/// The Kustomizations of the files of a change, each ready now.
fn ready_owners(all: &[Kustomization], files: &[String]) -> Result<Vec<Kustomization>, String> {
    let mut owners: Vec<Kustomization> = Vec::new();
    for file in files {
        let k = owner(all, file).ok_or_else(|| format!("no Kustomization applies {file}"))?;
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

enum Land {
    Pushed(String),
    Moved,
    Off,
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
        eprintln!(
            "adopt: STOPPED: {why}. Nothing is taken back. Remove {} to go on.",
            self.file("stopped").display()
        );
        if std::fs::write(self.file("stopped"), format!("{why}\n")).is_err() {
            eprintln!("adopt: cannot write the stop file");
        }
        self.metrics(true);
        Outcome::Stopped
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
    fn watch(&self, sha: &str, owners: &[String]) -> Result<(), Outcome> {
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
            for id in owners {
                let Some(k) = all.iter().find(|k| &k.id == id) else {
                    return Err(self.stop(&format!("{sha}: {id} is gone")));
                };
                // a red answer about an older commit is none about ours: it was ready before the push
                if k.ready == Some(false) {
                    return Err(self.stop(&format!("{sha}: {id} is not ready after it")));
                }
                let holds_ours = commit_of(&k.revision).is_some_and(|applied| {
                    self.git
                        .run_silent(&["merge-base", "--is-ancestor", sha, applied])
                        == 0
                });
                if k.ready != Some(true) || !holds_ours {
                    waiting.push(id.as_str());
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
            if waiting.is_empty() {
                say(&format!("{sha} is applied and rolled out"));
                return std::fs::remove_file(self.file("applying")).map_err(|e| {
                    eprintln!("adopt: cannot remove the applying file: {e}");
                    Outcome::Fault
                });
            }
            say(&format!("{sha}: waiting for {}", waiting.join(", ")));
            self.world.pause();
        }
    }

    /// The adoption a former run left unfinished, if its commit reached main.
    fn resume(&self) -> Result<(), Outcome> {
        let path = self.file("applying");
        match path.symlink_metadata() {
            Ok(m) if m.is_file() => {}
            Ok(_) => {
                eprintln!("adopt: the applying file is not a regular file");
                return Err(Outcome::Fault);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                eprintln!("adopt: cannot read the applying file: {e}");
                return Err(Outcome::Fault);
            }
        }
        let text = std::fs::read_to_string(&path).map_err(|e| {
            eprintln!("adopt: cannot read the applying file: {e}");
            Outcome::Fault
        })?;
        let mut lines = text.lines();
        let sha = lines.next().unwrap_or_default().to_owned();
        let owners: Vec<String> = lines.map(str::to_owned).collect();
        if !is_sha(&sha)
            || owners.is_empty()
            || owners.iter().any(|o| o.trim().is_empty() || o.trim() != o)
        {
            eprintln!("adopt: the applying file is damaged");
            return Err(Outcome::Fault);
        }
        self.main().map_err(|e| {
            eprintln!("adopt: {e}");
            Outcome::Fault
        })?;
        if !self.git.succeeds_quietly(&format!("{sha}^{{commit}}"))
            || self
                .git
                .run_silent(&["merge-base", "--is-ancestor", &sha, "refs/heads/main"])
                != 0
        {
            // the push never happened
            return std::fs::remove_file(&path).map_err(|e| {
                eprintln!("adopt: cannot remove the applying file: {e}");
                Outcome::Fault
            });
        }
        self.watch(&sha, &owners)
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
        let spec = format!("+refs/heads/{}:refs/remotes/proposal", p.branch);
        if self
            .git
            .run(&["fetch", "-q", "--no-tags", &self.settings.url, &spec])
            != 0
        {
            return Err(Hold::Refused("cannot fetch the branch".into()));
        }
        let (_, tip) = self.git.capture(&["rev-parse", "refs/remotes/proposal"]);
        if tip.trim() != p.head {
            return Err(Hold::Refused("the branch moved".into()));
        }
        own_commits(&self.git, &rules.bot, main, &p.head).map_err(Hold::Refused)?;
        let change = check::check(&self.git, rules, main, &p.head).map_err(Hold::Refused)?;
        backups(rules, &change).map_err(Hold::Refused)?;
        for (_, _, image) in &change.moved {
            let found = self
                .world
                .digest(&image.name, &image.tag)
                .map_err(Hold::Refused)?;
            if found != image.digest {
                return Err(Hold::Refused(format!(
                    "{}:{} is {found} at the registry, the proposal says {}",
                    image.name, image.tag, image.digest
                )));
            }
        }
        let all = self.world.kustomizations().map_err(Hold::Fault)?;
        let owners = ready_owners(&all, &change.files).map_err(Hold::Refused)?;
        Ok((change, owners))
    }

    /// Commit, push and remember what to watch.
    fn land(
        &self,
        p: &Proposal,
        main: &str,
        change: &Change,
        owners: &[Kustomization],
    ) -> Result<Land, String> {
        let message = message(p, change);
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
            &message,
            &change.tree,
        ]);
        let sha = sha.trim().to_owned();
        if rc != 0 || sha.is_empty() {
            return Err("cannot make a signed commit".into());
        }
        if self.switched_off()? {
            return Ok(Land::Off);
        }
        let mut applying = format!("{sha}\n");
        for k in owners {
            applying.push_str(&format!("{}\n", k.id));
        }
        let path = self.file("applying");
        let part = path.with_extension("part");
        std::fs::write(&part, applying)
            .and_then(|()| std::fs::rename(&part, &path))
            .map_err(|e| e.to_string())?;
        let lease = format!("--force-with-lease=refs/heads/main:{main}");
        let target = format!("{sha}:refs/heads/main");
        if self
            .git
            .run(&["push", "-q", &lease, &self.settings.url, &target])
            != 0
        {
            // Keep `applying` until a freshly fetched main settles whether our commit landed.
            let now = self.main()?;
            if self
                .git
                .run_silent(&["merge-base", "--is-ancestor", &sha, "refs/heads/main"])
                != 0
            {
                std::fs::remove_file(&path)
                    .map_err(|e| format!("cannot remove the applying file: {e}"))?;
                if now != main {
                    return Ok(Land::Moved);
                }
                return Err("the push was refused".into());
            }
        }
        say(&format!(
            "#{} is on main as {sha}: {}",
            p.number,
            change.files.join(" ")
        ));
        Ok(Land::Pushed(sha))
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
        if let Ok(why) = std::fs::read_to_string(self.file("stopped")) {
            eprintln!("adopt: still stopped: {}", why.trim());
            self.metrics(true);
            return Outcome::Stopped;
        }
        self.metrics(false);
        if let Err(outcome) = self.resume() {
            return outcome;
        }
        let mut done: Vec<u64> = Vec::new();
        loop {
            match self.switched_off() {
                Ok(true) => {
                    say("switched off (the off file)");
                    return Outcome::Done;
                }
                Ok(false) => {}
                Err(e) => return fault(e),
            }
            let main = match self.main() {
                Ok(m) => m,
                Err(e) => return fault(e),
            };
            // A signature on top of a commit nobody signed would make that commit's content deployable.
            let program = format!("gpg.program={}", self.settings.gpg);
            if self.git.run(&[
                "-c",
                "gpg.format=openpgp",
                "-c",
                &program,
                "verify-commit",
                &main,
            ]) != 0
            {
                return fault(format!("{main} on main is not signed by a known key"));
            }
            if self.git.succeeds_quietly(&format!("{main}:{OFF_IN_REPO}")) {
                say(&format!("switched off ({OFF_IN_REPO} is on main)"));
                return Outcome::Done;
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
                if !p.branch.starts_with("renovate/") {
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
                let ids: Vec<String> = owners.iter().map(|k| k.id.clone()).collect();
                match self.land(p, &main, &change, &owners) {
                    Ok(Land::Pushed(sha)) => {
                        for file in &change.cronjobs {
                            say(&format!(
                                "{file}: a CronJob; its first run is still to come"
                            ));
                        }
                        done.push(p.number);
                        landed = true;
                        if let Err(outcome) = self.watch(&sha, &ids) {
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

/// One run.
pub fn adopt(settings: &Settings, forge: &dyn Forge, world: &dyn World) -> Outcome {
    // One lock for the whole run so concurrent runs never share the scratch repo or state files.
    let lock = match std::fs::create_dir_all(&settings.state).and_then(|()| {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(settings.state.join("lock"))
    }) {
        Ok(file) => file,
        Err(e) => {
            eprintln!("adopt: cannot open the lock file: {e}");
            return Outcome::Fault;
        }
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            say("another run is active");
            return Outcome::Done;
        }
        Err(std::fs::TryLockError::Error(e)) => {
            eprintln!("adopt: cannot lock the state directory: {e}");
            return Outcome::Fault;
        }
    }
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
    let outcome = Run {
        settings,
        world,
        forge,
        git,
    }
    .run();
    let _ = lock.unlock();
    drop(lock);
    outcome
}

/// The environment of `cidq adopt`.
pub fn run(get: &dyn Fn(&str) -> Option<String>, dry_run: bool) -> i32 {
    // removed however the run ends, a half-made keyring included
    let _keyring = get("ADOPT_KEYRING")
        .filter(|v| !v.is_empty())
        .map(|home| Keyring(PathBuf::from(home)));
    match from_environment(get, dry_run) {
        Ok((settings, forge, world)) => adopt(&settings, &forge, &world).code(),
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
