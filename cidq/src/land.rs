//! `cidq land <sha40>`: fast-forward main to a green queue batch, and `cidq land-remote <sha40>`: the job's side of it.
//!
//! `land` is the ONLY writer of main besides the break-glass paths: it runs where the deploy key lives (a unit of the
//! landing host) and trusts nothing from its caller but the sha. It checks, itself:
//!
//! 1. the sha is the tip of a `queue-batch/**` ref;
//! 2. every workflow of `QUEUE_CI_WORKFLOWS` (default `ci.yml`) has runs of that batch ref on exactly this commit and all
//!    are a success, read from the forge now (runs of other refs on the same commit are not the batch's: a fast-forward
//!    batch's commit is the worker's and carries the runs of its hold ref); or there is no such run at all and the same
//!    TREE was green before (`refs/verdicts/<tree>` names a commit with that tree whose runs are green);
//! 3. main is an ancestor of the sha (a fast-forward, never a force);
//! 4. with `QUEUE_LAND_SIGNATURE_RULES` and `QUEUE_LAND_UNSIGNED_PATHS` set, what would be pushed holds main's own rules on
//!    unsigned commits ([`crate::landcheck`]).
//!
//! Exit codes of both: 0 landed (or already landed), 3 main moved (not a fast-forward: the queue rebuilds), 1 refused or
//! anything else. `land` alone: 4 the forge did not say how the runs are. A failed git command ends the run with git's own
//! exit code.
use crate::batch::checked_with_tree;
use crate::ci;
use crate::gitproc::{code_of, Git};
use crate::landcheck;
use crate::notice;
use crate::verdict;
use cidf::http::{Client, Redirects, Settings};
use cidf::{Api, Forge, Kind, RepoId, Run, RunFilter, Token};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

/// The environment of `land`.
#[derive(Debug, Clone)]
pub struct LandEnv {
    /// `QUEUE_FORGE`: the forge's web address.
    pub forge: String,
    /// `QUEUE_REPO`: `owner/name`.
    pub repo: String,
    /// `QUEUE_READ_TOKEN`: reads the Actions runs.
    pub read_token: String,
    /// `QUEUE_KEY_FILE`: the deploy key.
    pub key_file: String,
    /// `QUEUE_SSH_URL`: the push address.
    pub ssh_url: String,
    /// `QUEUE_CI_WORKFLOWS`: space separated, default `ci.yml`.
    pub ci_workflows: String,
    /// `QUEUE_KNOWN_HOSTS`: a file with the pinned SSH host key of the forge.
    pub known_hosts: Option<String>,
    /// `QUEUE_GIT_COPY`: the root of a local git copy whose objects the scratch repository borrows.
    pub git_copy: Option<String>,
    /// `QUEUE_BATCH_REF`: the batch branch this landing is for, set by `cidq run`. Only its runs are judged; without it
    /// those of every batch branch on the commit.
    pub batch_ref: Option<String>,
    /// `QUEUE_LAND_SIGNATURE_RULES` and `QUEUE_LAND_UNSIGNED_PATHS`: the lander's own rules, both or neither.
    pub rules: Option<landcheck::Rules>,
}

/// Why the environment of `land` is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvError {
    /// A required variable is unset or empty (its name).
    Missing(&'static str),
    /// `QUEUE_CI_WORKFLOWS` is set but names no workflow: nothing would be wanted, so anything would land.
    NoWorkflow,
    /// `QUEUE_LAND_UNIT` has no `{sha}`: every commit would start the same unit.
    UnitWithoutSha,
    /// One of the two rule files is named and the other is not: the look would be half a look.
    HalfRules,
}

impl EnvError {
    /// The line the refusal prints, with the prefix of the subcommand.
    pub fn line(&self, prefix: &str) -> String {
        match self {
            EnvError::Missing(name) => notice::missing_variable(prefix, name),
            EnvError::NoWorkflow => notice::no_workflow(prefix),
            EnvError::UnitWithoutSha => notice::unit_without_sha(prefix),
            EnvError::HalfRules => notice::half_rules(prefix),
        }
    }
}

/// A variable that is set and not empty.
fn set(get: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    get(name).filter(|v| !v.is_empty())
}

impl LandEnv {
    /// Read the environment through `get`. The first required variable that is unset or empty is the error (its name),
    /// and so is a `QUEUE_CI_WORKFLOWS` that names no workflow (see [`EnvError`]).
    pub fn read(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, EnvError> {
        let need = |name: &'static str| set(get, name).ok_or(EnvError::Missing(name));
        let forge = need("QUEUE_FORGE")?;
        let repo = need("QUEUE_REPO")?;
        let read_token = need("QUEUE_READ_TOKEN")?;
        let key_file = need("QUEUE_KEY_FILE")?;
        let ssh_url = need("QUEUE_SSH_URL")?;
        // Unset or empty is the default, as a shell's `${QUEUE_CI_WORKFLOWS:-ci.yml}`. A value that is not empty but names
        // no workflow (only spaces) would make every batch green, since nothing is wanted: that is refused, where the
        // shell script let any batch tip land.
        let ci_workflows = set(get, "QUEUE_CI_WORKFLOWS").unwrap_or_else(|| "ci.yml".to_owned());
        if verdict::workflows(&ci_workflows).is_empty() {
            return Err(EnvError::NoWorkflow);
        }
        let rules = match (
            set(get, "QUEUE_LAND_SIGNATURE_RULES"),
            set(get, "QUEUE_LAND_UNSIGNED_PATHS"),
            set(get, "QUEUE_LAND_SIGNER_KEYS_URL"),
        ) {
            (Some(signatures), Some(unsigned_paths), Some(signer_keys_url)) => {
                Some(landcheck::Rules {
                    signatures,
                    unsigned_paths,
                    signer_keys_url,
                    program: "verifysig".to_owned(),
                })
            }
            (None, None, None) => None,
            _ => return Err(EnvError::HalfRules),
        };
        Ok(Self {
            rules,
            forge,
            repo,
            read_token,
            key_file,
            ssh_url,
            ci_workflows,
            known_hosts: set(get, "QUEUE_KNOWN_HOSTS"),
            git_copy: set(get, "QUEUE_GIT_COPY"),
            batch_ref: set(get, "QUEUE_BATCH_REF"),
        })
    }
}

/// Whether `sha` is 40 lowercase hex digits.
pub fn is_full_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `cidq land`: returns the exit code. `sha` is the one argument (`None`: missing), `get` reads the environment.
pub fn land(sha: Option<&str>, get: &dyn Fn(&str) -> Option<String>) -> i32 {
    let Some(sha) = sha else {
        eprintln!("{}", notice::land_usage());
        return 1;
    };
    if !is_full_sha(sha) {
        eprintln!("{}", notice::land_not_a_commit());
        return 1;
    }
    let env = match LandEnv::read(get) {
        Ok(env) => env,
        Err(error) => {
            eprintln!("{}", error.line(notice::LAND));
            return 1;
        }
    };
    let work = match tempfile::Builder::new()
        .prefix("tmp.")
        .rand_bytes(10)
        .tempdir()
    {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{}: cannot make a scratch directory: {e}", notice::LAND);
            return 1;
        }
    };
    // `work` is removed when this function returns, whatever the code, and when the process is told to stop (the unit's stop is
    // a TERM): the scratch directory holds the fetched batch and must not be left behind.
    remove_on_signal(work.path());
    match run(&env, sha, work.path()) {
        Ok(code) | Err(code) => code,
    }
}

/// Remove `dir` and end the process with the shell's code (128 plus the signal number) when TERM, INT or HUP arrives, as a
/// shell script's EXIT trap does. A process that dies of a signal runs no destructors, so the directory's own removal at the
/// end of `land` never happens then.
fn remove_on_signal(dir: &Path) {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let dir = dir.to_owned();
    let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGTERM, SIGINT, SIGHUP]) else {
        return;
    };
    std::thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            let _ = std::fs::remove_dir_all(&dir);
            std::process::exit(128 + signal);
        }
    });
}

/// The ssh command git uses: the deploy key, only that key, never a prompt, and the host key either pinned (a file) or the
/// first one seen, kept in the scratch directory.
fn ssh_command(env: &LandEnv, work: &Path) -> String {
    let hostkeys = match &env.known_hosts {
        Some(file) => format!("-o StrictHostKeyChecking=yes -o UserKnownHostsFile={file}"),
        None => format!(
            "-o StrictHostKeyChecking=accept-new -o UserKnownHostsFile={}/known_hosts",
            work.display()
        ),
    };
    format!(
        "ssh -i {} -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 {hostkeys}",
        env.key_file
    )
}

/// What the runs of a commit say. Four answers, not two: only [`Judged::NoRun`] leaves room for what an older commit with
/// the same tree said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Judged {
    /// Every wanted workflow has runs which count, and all of them are a success.
    Green,
    /// There are runs which count, and they are not that: failed, cancelled, skipped, still going, or not of every wanted
    /// workflow.
    NotGreen,
    /// No run which counts.
    NoRun,
    /// The forge did not answer a readable listing.
    Unreadable,
}

impl Judged {
    /// The word the refusal prints.
    fn word(self) -> &'static str {
        match self {
            Judged::Green => "success",
            Judged::NotGreen => "not green",
            Judged::NoRun => "missing",
            Judged::Unreadable => "unreadable",
        }
    }
}

/// Read the runs of `sha` from the forge now and judge those of the `wanted` workflows, on `refs` where it is given.
fn judge(
    api: &dyn Api,
    repo: &RepoId,
    sha: &str,
    wanted: &[String],
    refs: Option<&[String]>,
) -> Judged {
    let filter = RunFilter {
        commit: Some(sha.to_owned()),
        ..RunFilter::default()
    };
    match api.all_runs(repo, &filter) {
        Ok(mut runs) => {
            // The forge filters by commit; a run it lists for another commit is not this commit's verdict, whatever it says.
            // Nor is a run of an event which does not count.
            runs.retain(|r| r.commit == sha && verdict::counts(r));
            let ours = |r: &Run| {
                wanted.contains(&r.workflow) && refs.is_none_or(|refs| refs.contains(&r.git_ref))
            };
            if verdict::green(&runs, wanted, refs) {
                Judged::Green
            } else if runs.iter().any(ours) {
                Judged::NotGreen
            } else {
                Judged::NoRun
            }
        }
        Err(e) => {
            eprintln!("{}: reading the runs of {sha}: {e}", notice::LAND);
            Judged::Unreadable
        }
    }
}

/// The transport: 60 seconds an exchange, no redirect followed.
pub(crate) fn client() -> Client {
    Client::with(Settings {
        user_agent: concat!("cidq/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout: Duration::from_secs(60),
        redirects: Redirects::None,
        ..Settings::default()
    })
}

/// The client for the forge's interface: the read token, 60 seconds an exchange, no redirect followed.
fn api_of(env: &LandEnv) -> Result<(Box<dyn Api>, RepoId), String> {
    let forge = Forge::new(Kind::Forgejo, &env.forge).map_err(|e| e.to_string())?;
    let repo = RepoId::parse(&env.repo).map_err(|e| e.to_string())?;
    let api = cidf::connect(
        forge,
        Arc::new(client()),
        Some(Token::new(env.read_token.clone())),
    );
    Ok((api, repo))
}

/// The run: `Ok(code)` is a decision of the queue, `Err(code)` a failed command that ends the run with its own code.
fn run(env: &LandEnv, sha: &str, work: &Path) -> Result<i32, i32> {
    let ssh = ssh_command(env, work);
    let scratch = work.join("r");
    let init = Git::here().env("GIT_SSH_COMMAND", &ssh).run(&[
        "init",
        "-q",
        "--bare",
        &scratch.to_string_lossy(),
    ]);
    if init != 0 {
        return Err(init);
    }
    let git = Git::in_dir(&scratch).env("GIT_SSH_COMMAND", &ssh);

    // The local git copy of this repository (the root of the tree, <owner>/<repo>.git, lowercase) as the object store of the
    // scratch repository. The fetch below still asks the forge for the refs and for every object it needs, but git offers the
    // copy's refs as objects it already has, so the forge sends what the copy lacks (the batch) and not the whole history of
    // main. Objects are content-addressed: a stale copy costs bytes, never correctness. Left out without the variable, without
    // a copy of this repository, or when the copy cannot be read.
    if let Some(root) = &env.git_copy {
        let objects = Path::new(root)
            .join(format!("{}.git", env.repo.to_lowercase()))
            .join("objects");
        if objects.is_dir() && usable_dir(&objects) {
            let alternates = scratch.join("objects/info/alternates");
            if std::fs::write(&alternates, format!("{}\n", objects.display())).is_err() {
                return Err(1);
            }
            println!("{}", notice::land_alternate());
        }
    }
    let fetched = git.run(&[
        "fetch",
        "-q",
        "--no-tags",
        &env.ssh_url,
        "+refs/heads/main:refs/heads/main",
        "+refs/heads/queue-batch/*:refs/remotes/batch/*",
        "+refs/queue-batches/queue-batch/*:refs/remotes/record/*",
    ]);
    if fetched != 0 {
        return Err(fetched);
    }

    let (_, tips) = git.capture(&[
        "for-each-ref",
        "--format=%(objectname)",
        "refs/remotes/batch/",
    ]);
    if !tips.lines().any(|l| l == sha) {
        eprintln!("{}", notice::land_not_a_batch_tip(sha));
        return Ok(1);
    }
    if git.succeeds(&["merge-base", "--is-ancestor", sha, "refs/heads/main"]) {
        println!("{}", notice::land_already_part(sha));
        return Ok(0);
    }
    // The main sha everything below is judged against: the lease on the push and the base of the
    // rules check name exactly this commit.
    let (rc, main_out) = git.capture(&["rev-parse", "refs/heads/main"]);
    if rc != 0 {
        return Err(rc);
    }
    let checked_main = main_out.trim().to_owned();
    let wanted = verdict::workflows(&env.ci_workflows);
    // The batch refs whose tip is the sha (one, unless a batch was rebuilt on the same commit), named as the runs name them.
    let (_, listing) = git.capture(&[
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        "refs/remotes/batch/",
    ]);
    let batches: Vec<String> = listing
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(o, _)| *o == sha)
        .filter_map(|(_, r)| r.strip_prefix("refs/remotes/batch/"))
        .map(|r| format!("queue-batch/{r}"))
        .filter(|r| env.batch_ref.as_ref().is_none_or(|b| b == r))
        .collect();
    if batches.is_empty() {
        eprintln!("{}", notice::land_not_a_batch_tip(sha));
        return Ok(1);
    }
    let (api, repo) = match api_of(env) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("{}: {e}", notice::LAND);
            return Ok(1);
        }
    };
    let mut state = judge(&*api, &repo, sha, &wanted, Some(&batches));
    let mut judged = sha.to_owned();
    if state == Judged::NoRun {
        // The same TREE checked green before (refs/verdicts/<tree> names a commit with the same tree whose runs are green):
        // the verdict is keyed by what was checked. Only without a run of its own: any other word of the batch's runs is
        // the later one.
        let (rc, tree) = git.capture(&["rev-parse", &format!("{sha}^{{tree}}")]);
        if rc != 0 {
            return Err(rc);
        }
        let tree = tree.trim_end_matches('\n');
        let (rc, remote) =
            git.capture(&["ls-remote", &env.ssh_url, &format!("refs/verdicts/{tree}")]);
        if rc != 0 {
            return Err(rc);
        }
        let vcommit = remote
            .lines()
            .next()
            .and_then(|l| l.split('\t').next())
            .unwrap_or("");
        if !vcommit.is_empty()
            && git.run_quiet(&[
                "fetch",
                "-q",
                "--no-tags",
                &env.ssh_url,
                &format!("+refs/verdicts/{tree}:refs/verdicts/cur"),
            ]) == 0
        {
            // Both against the one fetched object: the tree it carries and the runs it supplies
            // are of the same commit, even if the verdict ref moved in between.
            let (rc, fetched) = git.capture(&["rev-parse", "refs/verdicts/cur"]);
            let fetched = fetched.trim();
            if rc == 0
                && is_full_sha(fetched)
                && fetched == vcommit
                && git.capture(&["rev-parse", "refs/verdicts/cur^{tree}"]).1 == format!("{tree}\n")
            {
                state = judge(&*api, &repo, fetched, &wanted, None);
                fetched.clone_into(&mut judged);
                // A batch with this tree, or a commit of main, whose checks were not green after that is the later word; the
                // branch of a red batch stays while the green does. Another branch may hold the very commit which is to land.
                if state == Judged::Green {
                    let green = ci::runs_on(&*api, &repo, fetched);
                    let later = |commit: &String| {
                        ci::not_green_since(&*api, &repo, commit, green.as_ref()?, &wanted)
                    };
                    match checked_with_tree(&git, "refs/remotes/batch/", "refs/heads/main", tree) {
                        None => state = Judged::Unreadable,
                        Some(same) => {
                            for commit in same {
                                let later = later(&commit);
                                if later != Some(false) {
                                    state = later.map_or(Judged::Unreadable, |_| Judged::NotGreen);
                                    judged = commit;
                                    break;
                                }
                            }
                        }
                    }
                }
                if state == Judged::Green {
                    println!("{}", notice::land_tree_was_green(tree, fetched));
                }
            }
        }
    }
    if state != Judged::Green {
        eprintln!(
            "{}",
            notice::land_not_success(&env.ci_workflows, &judged, state.word())
        );
        return Ok(if state == Judged::Unreadable { 4 } else { 1 });
    }
    if !git.succeeds(&["merge-base", "--is-ancestor", &checked_main, sha]) {
        eprintln!("{}", notice::land_main_moved(sha));
        return Ok(3);
    }
    // Main may have gone back since the batch was built: the batch would then bring back what was taken out of main. The
    // record of a batch stands on the main commit the batch was built on; a batch without one was not built by `cidq run`.
    let bases: Vec<String> = batches
        .iter()
        .filter_map(|b| b.strip_prefix("queue-batch/"))
        .map(|b| {
            git.capture(&[
                "rev-parse",
                "-q",
                "--verify",
                &format!("refs/remotes/record/{b}^"),
            ])
        })
        .filter(|(rc, _)| *rc == 0)
        .map(|(_, base)| base.trim().to_owned())
        .collect();
    if !bases.is_empty() && !bases.contains(&checked_main) {
        eprintln!("{}", notice::land_other_base(sha));
        return Ok(3);
    }
    if let Some(rules) = &env.rules {
        let looked = landcheck::signers(&client(), &rules.signer_keys_url, work)
            .map_err(landcheck::Refused::Cannot)
            .and_then(|keys| {
                landcheck::check(&git, &scratch, work, &checked_main, sha, rules, &keys)
            });
        match looked {
            Ok(count) => println!("{}", notice::land_rules_hold(count)),
            Err(refused) => {
                let reasons = match refused {
                    landcheck::Refused::Cannot(why) => vec![why],
                    landcheck::Refused::Commits(reasons) => reasons,
                };
                for why in reasons {
                    eprintln!("{}", notice::land_rules_refused(&why));
                }
                return Ok(1);
            }
        }
    }
    // The push is leased on exactly the main that was checked: a main which moved in between, to a
    // descendant of what was checked included, refuses here and lands nothing under other rules.
    let lease = format!("--force-with-lease=refs/heads/main:{checked_main}");
    if git.run(&[
        "push",
        "-q",
        &lease,
        &env.ssh_url,
        &format!("{sha}:refs/heads/main"),
    ]) != 0
    {
        let fetched = git.run(&[
            "fetch",
            "-q",
            "--no-tags",
            &env.ssh_url,
            "+refs/heads/main:refs/heads/main",
        ]);
        if fetched != 0 {
            return Err(fetched);
        }
        // The forge may have moved main and only its answer got lost.
        if git.capture(&["rev-parse", "refs/heads/main"]).1.trim() == sha {
            println!("{}", notice::land_done(sha));
            return Ok(0);
        }
        if git.succeeds(&["merge-base", "--is-ancestor", sha, "refs/heads/main"]) {
            println!("{}", notice::land_already_part(sha));
            return Ok(0);
        }
        if !git.succeeds(&["merge-base", "--is-ancestor", "refs/heads/main", sha]) {
            eprintln!("{}", notice::land_main_moved_during_push());
            return Ok(3);
        }
        eprintln!("{}", notice::land_push_refused());
        return Ok(1);
    }
    println!("{}", notice::land_done(sha));
    Ok(0)
}

/// Whether the directory can be read and entered by this process (a shell's `-r` and `-x`, which use the effective ids).
fn usable_dir(dir: &Path) -> bool {
    use rustix::fs::{accessat, Access, AtFlags, CWD};
    accessat(
        CWD,
        dir,
        Access::READ_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    )
    .is_ok()
}

/// What `land-remote` is told about the landing unit, none of it with a default: where the service manager is, the unit's
/// name (with `{sha}` where the commit goes) and the directory of the unit's logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEnv {
    /// `QUEUE_SYSTEMCTL`: the service manager's control program, run as `<it> start <unit>`.
    pub systemctl: String,
    /// `QUEUE_LAND_UNIT`: the unit's name, `{sha}` standing for the commit (for example `queue-land@{sha}.service`).
    pub unit: String,
    /// `QUEUE_LAND_LOG_DIR`: the directory that holds `<unit>.log` of the landing unit.
    pub log_dir: String,
}

impl RemoteEnv {
    /// Read the three inputs through `get`: the first one unset or empty is the error, and so is a unit name without `{sha}`.
    pub fn read(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, EnvError> {
        let need = |name: &'static str| set(get, name).ok_or(EnvError::Missing(name));
        let env = Self {
            systemctl: need("QUEUE_SYSTEMCTL")?,
            unit: need("QUEUE_LAND_UNIT")?,
            log_dir: need("QUEUE_LAND_LOG_DIR")?,
        };
        if !env.unit.contains("{sha}") {
            return Err(EnvError::UnitWithoutSha);
        }
        Ok(env)
    }

    /// The unit's name for a commit.
    pub fn unit_of(&self, sha: &str) -> String {
        self.unit.replace("{sha}", sha)
    }

    /// The unit's log for a commit: `<log dir>/<unit>.log`.
    pub fn log_of(&self, sha: &str) -> std::path::PathBuf {
        Path::new(&self.log_dir).join(format!("{}.log", self.unit_of(sha)))
    }
}

/// The last `n` lines of `bytes` as `tail -n` prints them: a last line without a newline is printed as it is.
pub fn tail_lines(bytes: &[u8], n: usize) -> &[u8] {
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let mut seen = 0;
    for (i, b) in body.iter().enumerate().rev() {
        if *b == b'\n' {
            seen += 1;
            if seen == n {
                return &bytes[i + 1..];
            }
        }
    }
    bytes
}

/// `cidq land-remote`: the job holds no write key. It starts the landing unit (`QUEUE_LAND_UNIT` with the commit in place of
/// `{sha}`, through `QUEUE_SYSTEMCTL`; a rule of the host lets the job start exactly that unit) and then judges the outcome from the forge itself, not from the unit's
/// word: 0 the batch is part of main now, 3 main moved (the batch is no longer a fast-forward), 1 anything else. It runs in a
/// checkout whose `origin` is the forge; `QUEUE_TOKEN` reads main.
pub fn land_remote(sha: Option<&str>, get: &dyn Fn(&str) -> Option<String>) -> i32 {
    let Some(sha) = sha else {
        eprintln!("{}", notice::remote_usage());
        return 1;
    };
    if !is_full_sha(sha) {
        eprintln!("{}", notice::remote_not_a_commit());
        return 1;
    }
    // Nothing is started before the three inputs are known.
    let remote = match RemoteEnv::read(get) {
        Ok(env) => env,
        Err(error) => {
            eprintln!("{}", error.line(notice::LAND_REMOTE));
            return 1;
        }
    };
    crate::reach::wait_for_the_forge();
    let rc = match Command::new(&remote.systemctl)
        .arg("start")
        .arg(remote.unit_of(sha))
        .status()
    {
        Ok(status) => code_of(status),
        Err(_) => 127,
    };
    if let Ok(bytes) = std::fs::read(remote.log_of(sha)) {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(tail_lines(&bytes, 20));
        let _ = out.flush();
    }
    let Some(token) = set(get, "QUEUE_TOKEN") else {
        eprintln!(
            "{}",
            notice::missing_variable(notice::LAND_REMOTE, "QUEUE_TOKEN")
        );
        return 1;
    };
    // No configuration of the machine or of the caller's environment reaches this fetch, only the header.
    let git = Git::here().with_token(&token);
    let fetched = git.run(&["fetch", "-q", "origin", "main"]);
    if fetched != 0 {
        return fetched;
    }
    if git.succeeds(&["merge-base", "--is-ancestor", sha, "FETCH_HEAD"]) {
        println!("{}", notice::remote_part_of_main(sha));
        return 0;
    }
    if !git.succeeds(&["merge-base", "--is-ancestor", "FETCH_HEAD", sha]) {
        eprintln!("{}", notice::remote_main_moved());
        return 3;
    }
    eprintln!("{}", notice::remote_not_on_main(rc, sha));
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_sha_is_forty_lowercase_hex_digits() {
        assert!(is_full_sha(&"a1".repeat(20)));
        assert!(!is_full_sha(&"A1".repeat(20)));
        assert!(!is_full_sha(&"a".repeat(39)));
        assert!(!is_full_sha(&"a".repeat(41)));
        assert!(!is_full_sha(&"g".repeat(40)));
        assert!(!is_full_sha(""));
    }

    #[test]
    fn the_environment_names_the_first_missing_variable_and_defaults_the_workflow() {
        let all = |name: &str| -> Option<String> {
            match name {
                "QUEUE_FORGE" | "QUEUE_REPO" | "QUEUE_READ_TOKEN" | "QUEUE_KEY_FILE"
                | "QUEUE_SSH_URL" => Some("x".to_owned()),
                _ => None,
            }
        };
        let env = LandEnv::read(&all).unwrap();
        assert_eq!(env.ci_workflows, "ci.yml");
        assert!(env.known_hosts.is_none() && env.git_copy.is_none());
        let none = |_: &str| None;
        assert_eq!(
            LandEnv::read(&none).unwrap_err(),
            EnvError::Missing("QUEUE_FORGE")
        );
        let empty_repo = |name: &str| {
            if name == "QUEUE_REPO" {
                Some(String::new())
            } else {
                all(name)
            }
        };
        assert_eq!(
            LandEnv::read(&empty_repo).unwrap_err(),
            EnvError::Missing("QUEUE_REPO")
        );
        // an empty value is the default, a value that names no workflow is refused
        let empty_wf = |name: &str| {
            if name == "QUEUE_CI_WORKFLOWS" {
                Some(String::new())
            } else {
                all(name)
            }
        };
        assert_eq!(LandEnv::read(&empty_wf).unwrap().ci_workflows, "ci.yml");
        for blank in [" ", "   ", "  "] {
            let blank_wf = |name: &str| {
                if name == "QUEUE_CI_WORKFLOWS" {
                    Some(blank.to_owned())
                } else {
                    all(name)
                }
            };
            assert_eq!(LandEnv::read(&blank_wf).unwrap_err(), EnvError::NoWorkflow);
        }
    }

    #[test]
    fn tail_prints_the_last_lines_as_tail_does() {
        let lines =
            |from: usize, to: usize| (from..=to).map(|i| format!("l{i}\n")).collect::<String>();
        assert_eq!(
            tail_lines(lines(1, 25).as_bytes(), 20),
            lines(6, 25).as_bytes()
        );
        assert_eq!(
            tail_lines(lines(1, 20).as_bytes(), 20),
            lines(1, 20).as_bytes()
        );
        assert_eq!(tail_lines(b"only", 20), b"only");
        assert_eq!(tail_lines(b"", 20), b"");
        // a last line without its newline is still a line
        assert_eq!(tail_lines(b"a\nb\nc", 2), b"b\nc");
    }

    #[test]
    fn the_remote_inputs_have_no_defaults_and_the_unit_names_the_commit() {
        let all = |name: &str| -> Option<String> {
            match name {
                "QUEUE_SYSTEMCTL" => Some("/bin/ctl".to_owned()),
                "QUEUE_LAND_UNIT" => Some("land@{sha}.service".to_owned()),
                "QUEUE_LAND_LOG_DIR" => Some("/var/log/x".to_owned()),
                _ => None,
            }
        };
        let env = RemoteEnv::read(&all).unwrap();
        assert_eq!(env.unit_of("abc"), "land@abc.service");
        assert_eq!(
            env.log_of("abc"),
            Path::new("/var/log/x/land@abc.service.log")
        );
        let none = |_: &str| None;
        assert_eq!(
            RemoteEnv::read(&none).unwrap_err(),
            EnvError::Missing("QUEUE_SYSTEMCTL")
        );
        let no_dir = |name: &str| {
            if name == "QUEUE_LAND_LOG_DIR" {
                None
            } else {
                all(name)
            }
        };
        assert_eq!(
            RemoteEnv::read(&no_dir).unwrap_err(),
            EnvError::Missing("QUEUE_LAND_LOG_DIR")
        );
        let fixed_unit = |name: &str| {
            if name == "QUEUE_LAND_UNIT" {
                Some("land.service".to_owned())
            } else {
                all(name)
            }
        };
        assert_eq!(
            RemoteEnv::read(&fixed_unit).unwrap_err(),
            EnvError::UnitWithoutSha
        );
    }

    #[test]
    fn a_refused_environment_prints_the_line_of_its_reason_with_the_subcommands_prefix() {
        assert_eq!(
            EnvError::Missing("QUEUE_FORGE").line("queue-land"),
            "queue-land: QUEUE_FORGE: parameter null or not set"
        );
        assert_eq!(
            EnvError::NoWorkflow.line("queue-land-remote"),
            "queue-land-remote: QUEUE_CI_WORKFLOWS: names no workflow, so every batch would be green"
        );
        assert_eq!(
            EnvError::UnitWithoutSha.line("queue-land"),
            "queue-land: QUEUE_LAND_UNIT: must contain {sha}"
        );
    }

    fn land_env(known_hosts: Option<&str>) -> LandEnv {
        let get = |name: &str| -> Option<String> {
            match name {
                "QUEUE_KEY_FILE" => Some("/keys/deploy".to_owned()),
                "QUEUE_KNOWN_HOSTS" => known_hosts.map(str::to_owned),
                "QUEUE_FORGE" | "QUEUE_REPO" | "QUEUE_READ_TOKEN" | "QUEUE_SSH_URL" => {
                    Some("x".to_owned())
                }
                _ => None,
            }
        };
        LandEnv::read(&get).unwrap()
    }

    #[test]
    fn ssh_uses_only_the_deploy_key_and_never_asks() {
        let work = Path::new("/scratch/tmp.work");
        assert_eq!(
            ssh_command(&land_env(None), work),
            "ssh -i /keys/deploy -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 \
             -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=/scratch/tmp.work/known_hosts"
        );
        assert_eq!(
            ssh_command(&land_env(Some("/etc/pinned_hosts")), work),
            "ssh -i /keys/deploy -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 \
             -o StrictHostKeyChecking=yes -o UserKnownHostsFile=/etc/pinned_hosts"
        );
    }

    #[test]
    fn a_directory_is_usable_only_when_it_can_be_read_and_entered() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let mode = |bits: u32| {
            std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(bits)).unwrap();
            usable_dir(&sub)
        };
        assert!(mode(0o700));
        let enforced = {
            std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
            std::fs::read_dir(&sub).is_err()
        };
        if enforced {
            assert!(!mode(0o300), "write and enter without read");
            assert!(!mode(0o400), "read without enter");
            assert!(!mode(0o000));
        }
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!usable_dir(&dir.path().join("missing")));
    }
}
