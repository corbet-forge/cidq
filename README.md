# cidq

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

The landing queue of a git forge, as one program: workers push their work to `queue/<lane>/<topic>`, a queue run merges what
waits into a batch on a `queue-batch/**` ref, lets the forge's workflows judge it, and the green batch lands on the main branch
by fast-forward. The main branch is written by one place only, `cidq land`, which holds the deploy key and trusts nothing from
its caller but a commit id.

The workspace also holds `cfrgq`, the landing queue and read-only facts port of cfrg. It moved here from the cfrg repository
with its history.

This letter holds the packages of the queue, each in a directory of one Cargo workspace.

| Package | Kind | What |
|---|---|---|
| `cidq` | library and binary | `cidq land <sha40>`, `cidq land-remote <sha40>`, `cidq run`, `cidq waiting`, `cidq regen [--config <path>] [--list \| --check]`, `cidq qbatch <round> [--dry-classify \| --settle]`, `cidq qbatch --retry <name>…`, `cidq dependents plan\|test <repositories.json> <store> <change>...`, `cidq dependents test --commits <file.toml> [<store>]`, `cidq adopt [--dry-run]` |
| `cidqt` | library | the library behind `cidq waiting` (its waiting-ref age probe) and `cidq regen` (its declared generated-file regeneration) |
| `cidqglass` | library and binary | `queue-break-glass` (the one manual path to main; standalone, depending on neither `cidq` nor `cidf`) |
| `cfrgq` | library | the landing queue and read-only facts port of `cfrg` |

## `cidq land <sha40>`

Fast-forward the main branch to a green queue batch. It checks, itself, and in this order:

1. the commit is the tip of a `queue-batch/**` ref of the forge (read from the forge now, into a scratch repository);
2. every workflow of `QUEUE_CI_WORKFLOWS` has runs of that batch ref on exactly this commit, and all are a success, read from the
   forge's Actions interface now. Runs of other refs on the same commit are not the batch's: a fast-forward batch's commit is the
   worker's own and carries the runs of the worker's hold ref. Or there is no such run at all, and the same TREE was green before:
   `refs/verdicts/<tree>` names a commit with that tree whose runs are all green. A run of the batch which failed, was cancelled or
   skipped, or still goes is the later word: an older green does not help it. So is another `queue-batch/**` ref with that tree,
   or a commit of main with it, whose newer run is anything but a success (see "A red main"). The ref alone never counts: the runs are read. And
   of all these only the runs count whose event is `push` or `workflow_dispatch`; the forge names it in two fields, and every one which is not empty has to
   say so. A run of a pull request (`pull_request`, `pull_request_target`) may have run another commit, or a workflow its author
   wrote. It is no verdict here, nor for `cidq run`, and neither is one of a schedule or of any other event.
   Do not let a gating workflow start by itself on a push of `queue-batch/**`: `cidq run` starts it where it is needed. Where a tree
   was green before it is not needed, and the run which started by itself is not done when the lander looks: the batch is refused, and
   its entries stay queued;
3. the main branch is an ancestor of the commit (a fast-forward, never a force), and it is the very commit the batch was
   built on: `cidq run` puts each batch's record (`refs/queue-batches/<batch ref>`) on that commit. Where main went back since,
   the batch would bring back what was taken out. A batch without such a record is held to the fast-forward alone.

Then it pushes the commit to the main branch. Git is the transport (a `git` process; no library inside), with the deploy key
alone (`IdentitiesOnly`), never a prompt, and the forge's host key either pinned (`QUEUE_KNOWN_HOSTS`) or the first one seen.

| Exit | Meaning |
|---|---|
| 0 | landed, or the commit was already part of the main branch |
| 3 | the main branch moved: the commit is no longer a fast-forward of it, or was built on another commit of it (the queue rebuilds the batch) |
| 1 | refused (not a batch tip, not green, the push refused, a variable missing) |
| 4 | refused by `cidq land` because the forge did not say how the runs are; nothing is known against the commit |
| other | a failed `git` command ends the run with git's own exit code |

The line `queue-land: main is now <sha>` on standard output is an interface: a caller that publishes after a landing reads it.
Every other line of both subcommands is listed in [`notice.rs`](cidq/src/notice.rs).

| Variable | Meaning |
|---|---|
| `QUEUE_FORGE`, `QUEUE_REPO` | the forge's web address and the repository as `owner/name` |
| `QUEUE_READ_TOKEN` | a token that reads the repository's Actions runs |
| `QUEUE_KEY_FILE`, `QUEUE_SSH_URL` | the deploy key and the address of the push |
| `QUEUE_CI_WORKFLOWS` | the workflows that must be green, separated by spaces; unset or empty is `ci.yml`. A value that names no workflow (only spaces) is refused with exit 1: nothing wanted would make every batch green |
| `QUEUE_KNOWN_HOSTS` | optional: a file with the pinned SSH host key of the forge |
| `QUEUE_GIT_COPY` | optional: the root of a local git copy (`<owner>/<repo>.git`, lowercase); its objects become the alternate of the scratch repository, so the forge sends only what the copy lacks |
| `QUEUE_LAND_SIGNATURE_RULES`, `QUEUE_LAND_UNSIGNED_PATHS`, `QUEUE_LAND_SIGNER_KEYS_URL` | optional, all or none: the lander's own look at the commits, see below |

### The lander's own look at the commits

`cidq run` given the same three settings makes the same look at each entry's own commits, with the files of main, before anything is checked. An entry holding a commit the lander would refuse leaves the queue at once (reason word `signature`, a commit status of `failure`) and the others go on. When the look cannot be made (a file missing on main, `verifysig` not there) nobody is set aside: the run ends and the entries stay queued.

The checks of a batch run from the batch's own tree: a queued ref can edit the check that judges it, and green workflows
say nothing then. With the three variables set, `cidq land` judges `main..<sha>` itself, right before the push, with both
rule files read from **main**, never from the batch:

1. `verifysig present` (on the lander's `PATH`) with the rules file named by `QUEUE_LAND_SIGNATURE_RULES`;
2. a commit without a signature, merges included, changes by itself only what `QUEUE_LAND_UNSIGNED_PATHS` allows it:
   `{"merge": ["path", "folder/"], "trailers": {"Key: value": ["path"]}}`. A merge's own changes are what differs from the
   automatic merge of its parents, and the paths that merge leaves conflicted;
3. every signature verifies against the public keys read from `QUEUE_LAND_SIGNER_KEYS_URL` (a forge serves them at
   `<forge>/<user>.keys` without a login), read for each landing and before each batch. SSH signatures only; an OpenPGP one is refused. When the keys cannot
   be read, or the list is empty, nothing lands and no ref is blamed.

Whoever can add an SSH key to that account can have a signature accepted. With the keys read from the forge the queue pushes
to, that widens nothing: who can add a key to the account can also push as it.

A refusal is exit `1`, one line per reason, and nothing is pushed. `cidq run` with the same three settings sets the ref
that carries the commit aside before it comes so far. Whatever cannot be read or run refuses. A batch which changes one of the
two files is judged by the files main has, so a new path that unsigned commits write has to be on main first.

## `cidq land-remote <sha40>`

The job's side of a landing: a job holds no write key. It starts the landing unit through the service manager (a rule of the
host lets the job start exactly that unit), prints the last 20 lines of the unit's log, and then judges the outcome from the
forge itself, not from the unit's word: it fetches the main branch (`origin`, with `QUEUE_TOKEN` as the credential) and answers
`0` when the commit is part of it, `3` when the main branch moved and the commit is no longer a fast-forward, and `1` otherwise.

| Variable | Meaning |
|---|---|
| `QUEUE_SYSTEMCTL` | the service manager's control program, run as `<it> start <unit>` |
| `QUEUE_LAND_UNIT` | the unit's name with `{sha}` where the commit goes, for example `queue-land@{sha}.service` |
| `QUEUE_LAND_LOG_DIR` | the directory that holds `<unit>.log`, the landing unit's log |
| `QUEUE_TOKEN` | reads the main branch |

The first three have no defaults: unset or empty ends with exit 1 before anything is started, and so does a unit name without
`{sha}`.

## The queue lock (`cidq::lock`)

At most one queue run works at a time: a run takes the shared lock `refs/meta/queue-lock` on the forge (a commit
whose message is its run id, created only while the ref does not exist). A run that finds it held by a run the forge
reports as running or waiting ends at once, in success, and names `cidq waiting`: the forge may call a run running whose
runner is gone. So once the lock is held for longer than the workflow of the queue lets a run work, such a run ends in failure,
and so it does when that time cannot be read. It is the greatest `timeout-minutes` of a job in `queue.yml` on main (in
`.forgejo/workflows`, `.gitea/workflows` or `.github/workflows`), and for a job without one 180, the three hours after
which the forge stops a job by default (`ENDLESS_TASK_TIMEOUT` of the server, `timeout` of the runner). Where the forge or
its runner stops every job after a fixed time, `timeout-minutes` must not say more than that: `cidq run` takes it for the
time it has, and a run which is stopped earlier leaves its lock and its batch behind for the next one. The lock
stays, a run called running never loses it. A lock is stale, and is removed by the next run, when its
run has ended (`success`, `failure`, `cancelled`, `skipped`); the removal is leased on the commit read, so of two
runs one alone takes over.

A run which was cleaned away has no status any more. The forge answers 404 for it, but also for a run this login
cannot see. To tell them apart the queue asks with the same login for its own run: where the forge shows that one, it shows
the runs of this repository, and the other is gone. The shared lock of a run which is gone is stale once it is older than
the greatest `timeout-minutes` above, so no job of it can be left. That also covers a `cidq run` which somebody started
outside the forge under a number of his own.

A holder that cannot be read keeps the lock: an unreadable or malformed answer, no answer, any other status, a 404 where
the own run is not shown either, a lock which is not that old or whose age is not read (a per-id lock). The run then
ends in failure, naming the holder and the exact
command an operator uses after proving himself that the holder stopped: for the shared lock,
`git push origin --force-with-lease=refs/meta/queue-lock:<commit> :refs/meta/queue-lock` (with the commit the message
names); for a per-id lock `refs/queue-lock/<run id>` (the shell's, still read), the same with that ref and its tip.
A release the forge does not take is tried three times; when the lock stays all the same, the run ends in failure.
The holder's loop ([`queue_drain`](cidq/src/lock.rs)) re-reads
the waiting refs before every round, hands over after 50 rounds or when the hold budget `QUEUE_HOLD_MAX` is
spent, and gives up when the same refs fail again on the same picture. The protocol is byte-identical to the
shell's (`queue-lock.sh`), so an old shell run and a new Rust run can overlap while the queue switches:
`proof/lock.sh` holds one lock with each implementation against the other. An older version does not see
the one shared lock (`refs/meta/queue-lock`): before switching to this version, or going back to an older
one, let the old workers finish — two runs could both take the queue while the switch is in flight.

A queue that cannot be read is never taken for an empty one (the shell did): the read is tried three times, then
the run releases the lock, starts one follow-up run (`attempt + 1`, none from the second attempt on) and ends in
failure. The same holds when the lock cannot be taken although no working run holds it, and when a read inside a
round fails (nothing is built or rebuilt on an old picture). A dispatch carries no commit, so one whose answer is
lost is sent again: at most three follow-up runs can start instead of one. After "main moved" a batch is rebuilt on a
fresh read, at most three times in a round (then it waits for the next round); if main did not move, the round
fails. The same rebuild is made for a red batch when main moved while it was checked: its red may be that of the old
main. Otherwise the red is held against the main the batch was built on: while that main's own checks still go,
cannot be read, or have no run yet, nobody is rejected, the entries stay queued and the round fails. A gating workflow without a run on
main is waited for only when its file on that main declares that a push to main starts it (`on: push`, with branch
patterns which take in main, without a filter on tags or paths, and no `[skip ci]` in the commit's message), and
the queue did not find that main green itself before it landed it (a push made with a workflow's own token starts
nothing). Any other may never have a run there, so its absence says nothing, and a main no check is declared for
counts as not red. A read of the forge answered with a
`5xx` is tried three times. An entry whose tip got no verdict for a reason outside it goes behind the others for the rest of
the run, so that it does not hide them from a small batch. Before a run gives up it releases the lock and reads the
queue again, as on an empty queue. Which entries these are is kept in memory only, but for those of a batch whose
checks ended without a verdict: they are marked as `refs/queue-unended/<tip>/<number of such batches>`, and
the later runs try them after all others too, those with the fewest first and each time in halves, until the one which
hangs is alone. The mark is for the order only: it puts no entry out of the
queue, because a wait can also run out while the runners are busy. A verdict removes it, and a new tip has none. While
new entries keep a run busy to its end, marked ones wait. A run from which no entry left the queue is followed as after a give-up
(`attempt + 1`), never by a fresh first attempt. A job which did not run is run
again once; when it does not run then, or the forge refuses the re-run, or nothing of the checks can go on and there is no verdict, or they were stopped from outside twice, that is no verdict: several entries are halved, and one
alone stays queued, the round counting as failed.

**The queue ends nothing for its age.** A running job, a waiting job some runner can take, jobs which cannot be read
and a listing which cannot be read are waited for. Whether a running job is stuck is the runner's business, a dead
group of runners is the runners' alarm, and `cidq waiting` names the batch which stands. When the run's own time
(below) is up while the checks go on, the run ends and leaves the batch as it is: nothing is cancelled and nothing is
marked, and a later run takes its result without checking it again. Such a later run is started by the next push, or
by the batch's own workflow (`QUEUE_AFTER_RUN` below).

**A job no runner can take** is known by its labels: `QUEUE_RUNNER_LABELS` in `queue.yml` names what the fleet serves.
A job which waits and asks for a label missing from that list is given up, once nothing else of the batch can go on; a
job which has started is never touched, whatever the list says. The reason names the job, the label and the list, so
that a typing error in `ci.yml`, or a list which does not know a new label yet, is seen at once. Without the list, or
where the forge does not say a job's labels, nothing is ever given up for them. Such checks are no verdict: where no
job of the batch started, the entries which change no workflow file (in `.forgejo/workflows`, `.gitea/workflows` or
`.github/workflows`, itself or through `QUEUE_GENERATED_CMD`) are tried first, as one batch, and then each of the
others alone, once in a run, behind the rest of the queue; where some jobs started, the batch is halved.

After its first batch a run starts another one only while its hold budget (`QUEUE_HOLD_MAX`) lasts, also between two
halves. While no entry has left the queue in this run, it makes one more batch over the budget, so that what waits
behind an entry without a verdict gets its turn; a batch which is made again counts as the same one. No batch is made after the run's own time: the time limit of the queue's workflow (`timeout-minutes` of `queue.yml`
on main, the least where jobs differ, else three hours, less a quarter and at most five minutes for the work around
it). No run waits past it: the forge would kill the run, and its lock would stay. What is not tried any more stays
queued, and the run hands over.

A lander which ends with neither 0 nor 3 is asked up to three times, five seconds apart, since a push which did not get
through looks to it like a refused one. A lander which still exits 1 then refused: the same refs on the same main could only be refused again, so no follow-up run is
started, and the status of each waiting entry says so. A commit which lands because its tree was green before has no
run of its own; its status `queue` names the commit which was checked.

## `cidq run`

One whole queue run: take the queue lock (see "The queue lock" above), then drain the waiting refs in
rounds. Once per drain, before the first round, it cleans up batches left behind: where the queue run the ref names is known finished, it cancels what of the batch still runs; once nothing on the branch runs any more, branch and record are deleted together. A batch whose runs cannot be read completely stays for a later queue run; one with a record from before 0.2.2 (it names no branch) goes only when the record is older than a day. Each round builds a batch on a `queue-batch/<run id>-<seq>` ref, lets the declared workflows judge it, bisects on red (splitting refs known red on their own tip off
to run alone), and lands a green batch through `$QUEUE_LAND_CMD`. The verdict of a tree that was green before is reused through `refs/verdicts/<tree>`; the ref names the commit whose checks were green, and a reader reads that commit's runs. A red tree never gets such a ref and loses the one it had (see "A red main"). A run hands its
waiting refs to a fresh `queue.yml` run after 50 rounds or when the hold budget is spent, and gives up after the same refs at the same tips fail twice on the same main (a follow-up
run at `attempt + 1`, or a final failed-twice line from the second attempt on; when main is red and nothing else went wrong (a red still unreadable or dropped after its repeat is something else gone wrong), no follow-up run: each waiting ref gets a failed status at once). See "A red main" below. A workflow dispatch the forge drops (a broken connection, a `5xx`) is tried three times,
and not again once the batch commit's run is there. A red batch is run again by itself only when every failed job's log shows a dropped forge connection or a fetch that failed on the other side (a `5xx`, no connection, no name, said by `curl`, `git` or `ccid` in a line of its own, not about the job's own machine, and with no later line which shows that the fetch came through or that a check ran: a test which prints such words is judged) and none of them `ccid`'s line for a red check (`ccid: check <name> failed: `). A log that cannot be read, also at the second try, says nothing either way (a job whose runner was lost leaves none), so such a red is run again too unless another log shows a failure of its own; a job whose log names no failing check and has no end line with an exit code (a runner which went away) counts as not read. A red which is still nothing but dropped connections after its repeat is no verdict either: several entries are halved, and one alone STAYS queued, the round counting as failed. When there is otherwise still no verdict after the repeat, several entries are halved, and one alone leaves the queue (reason word `no-verdict`, a commit status of `error`). It is no judgement on the change, and the line goes on: an entry without a verdict never holds up what is behind it (when the forge or the runners are broken, entry after entry leaves this way). For whoever queued a ref which left as `no-verdict`: nothing says the change is wrong, and it is not taken up again by itself; it is `queue-rejected/<name>` now, so push it to `queue/<name>` again once the forge and the runners are well. Either repeat happens once per tree, also over a restart of the queue: it is marked as `refs/queue-retried/<tree>`. A red which is only time limits (every failed job's log shows a command `ccid` ended at its time limit, and no check which failed otherwise) is no verdict about any entry: nothing is bisected, the entries stay queued and are tried once more in the next batch, marked as `refs/queue-timeouts/<tip>/<size of the batch>`. When that happens again the batch is halved, and a half which runs into the limit is halved at once. An entry alone gets one more batch of its own; when that does not finish either it leaves the queue (reason word `time-limit`, said as `did not finish in N minutes twice, alone`, a commit status of `error`, not `failure`). The marks are the state of this search: a restart goes on where it stood, and marked entries are batched apart from new ones. Any verdict removes the mark. What was stopped from outside (a cancelled run, an interrupted command, signal 9) judges nothing and sets no mark: it is run once more, then several entries are halved and one alone stays queued, the round counting as failed. What git itself could not merge (a full disk, a file it may not write) is no conflict: the entry stays queued, the others go on and the round counts as failed. Generated files are regenerated in one commit when the batch holds a merge commit, a `Queue-Replayed: true` trailer
(see `cidq qbatch`) or a `Generated-by: flake-update` trailer. A generator which was ended by a signal (exit `129` and up), or whose last error or the lines under it say that the network stopped it (a name, a connection, a time-out, a `502` to `504`; a warning about a cache beside a real error does not count), or which does not start (`126`, `127`) on main either, says nothing about the tree: it is run again, 3 times in all, 60 s apart; then nothing is checked, every entry stays queued, one line says why and the round counts as failed. When it fails otherwise, it is run by itself (no CI) on main and on the batch as it stood after each entry: where it passes on main, the first entry it fails behind is found, run alone on main, and rejected with one line of the generator's error if it fails there too, or left for a later batch if it fails only behind the others; the batch is made again without it. Where it fails on main as well, the batch stays as merged and the run goes on. An entry of the generator lane (`QUEUE_GENERATOR_LANE`: the lane under `queue/` whose entries change what the generated files are made from) that is alone in its batch is rejected without the run on main. An entry is rejected for a conflict (or, with a signed path, because it is no fast-forward) only against main itself: one which conflicts with an entry before it in the batch is left out, and tried on main when that batch has ended. When the forge refuses to delete the ref of an entry which landed or which main holds already, the round counts as failed. A rejection writes its reason as `refs/queue-reasons/<tip>/<word>` (`red`, `conflict`, `signed-paths` or `generator`); each run first deletes
the reasons whose tip is no longer that of a waiting or a rejected entry. A give-up which no run follows leaves on every waiting ref, also on those it did not get to, a commit status which says why. Exit `0` normally — including a give-up, a hand-over and finding another working run on the lock — `2` when nothing says that anybody takes care of the queue, also when the follow-up run of a give-up or a hand-over did not start (the last status of each waiting ref then says that the next push starts one), when the lock could not be released, or when the forge could not be read (where the follow-up run cannot read it either, the entries stay queued with the status they had and only the failed queue run shows it; the next push, or a queue run started by hand, ends that), and `1` when a required variable is missing, or, after its work, when the forge did
not take the reason of a rejection (the entry is rejected all the same; the last line names it).

**A red main.** Main is red when a run of its own checks on its commit failed, or when the queue itself found it red (below) and no later run on main is green. Where the last check of main was cancelled, or is one of the queue's which never ended, nobody knows: the next run checks main once more before it begins, and until there is an answer nobody is rejected. An entry may be what repairs it, so on a red main a push gets at most two batches: first the newest entry which was not yet tried alone on this commit of main; then the oldest such entry, so that an old one gets its turn however many new ones come. When there is no second one, all the waiting entries without a mark of a wait which ran out are tried together instead (as many as `QUEUE_MAX_BATCH` allows), once, unless exactly these were red on this commit before. An entry with that mark (`refs/queue-unended`: its checks did not end in time before) is tried alone, and only when fewer than two batches were made without it. What is green lands, and the queue goes on as usual. When neither is, nothing is rejected and nothing is halved: the round ends, everything stays queued, and each waiting ref gets a status which says that main is red and what was tried. The next push begins again, with the next entries.

What was red is marked as `refs/tried/<tree>`, which points at the red batch. Only `cidq run` reads these marks, only on a red main, and only to pass over what was tried there: a mark lands nothing and rejects nobody, and it counts only while the runs of its batch are red. An older green of the tree (`refs/verdicts/<tree>`) is deleted in the push which writes the mark, all or nothing: the same content pushed again is checked again. Where that push fails three times, the branch of the red batch stays, and it is what tells of the red: neither `cidq run` nor `cidq land` takes a green for one while a batch with the same tree is there whose newer run is anything but a success. The same holds for every commit of main with that tree, also after its change was taken out again: what was red on main and comes back is checked again. (The forge calls a run with a failed job `cancelled` when its other jobs were stopped, as the queue does; one that was only stopped costs a check too. A run which somebody starts again keeps its number and so its age: when it turns red then, it does not count as newer.) So the red needs no record of its own which could fail to be written: a batch is checked only after its branch was pushed. The next queue run deletes the old green first and then the branch, and while it cannot, both stay and the same content is checked again each time. Whoever deletes such a branch by hand must delete `refs/verdicts/<tree>` first: with the branch alone gone, the content lands on the old green. The line about a batch which stays therefore gives one command for both, which the forge takes whole or not at all. A green of such a check is the newest word, whatever branch is left, so no red holds a tree back for longer than one check. A green check of the tree removes its mark, and the first run which sees that main moved deletes all those whose batch does not hold the new commit of main.

**When every entry is red.** Something outside can break every check while main's last run is still green. Entries which were red alone are therefore rejected at the end of their round, and where there are several and no batch of the round was green, main's commit is checked once more first, on a batch branch of its own. When that is red, main is red (above) and nobody is rejected; when it judges nothing, nobody is either. Where only such a check of the queue says that main is red, and main's own runs do not, the next run checks main once more before it begins: what was broken outside may be over, and then the queue goes on as usual. That one check comes on top of the two batches. For a single red entry main is not checked again: one entry which is red alone is the usual case, and a second look would cost a whole check of main for each of them. The reason says instead when main was last found green, so that whoever reads it can judge how much that still means.

**An entry which waits for main's checks.** Where main was pushed from outside the queue with a workflow's own token, the forge starts no run on it. An entry which is red alone then stays queued, and the run says `whether main itself is red (...) cannot be read or is still being checked`; it ends when somebody starts the gating workflow on main by hand, or when main moves: the next queue run then judges it.

**After an outage of the forge.** A queue run which cannot read the forge, also after its tries, ends red with exit `2`. Its entries stay queued and get no status, because that could not be written either, and nothing starts by itself when the forge is back: there is no periodic run. Any push to `queue/**` starts one, and it takes up all that waits. Without a push, start `queue.yml` on main by hand: in the web interface under Actions, `queue.yml`, "Run workflow", or with a token which may write to Actions:

```sh
curl -fsS -X POST -H "Authorization: token $TOKEN" -H 'Content-Type: application/json' \
  -d '{"ref":"main"}' "$QUEUE_FORGE/api/v1/repos/$QUEUE_REPO/actions/workflows/queue.yml/dispatches"
```

For that `queue.yml` has to declare `workflow_dispatch` beside its `push` on `queue/**`. The queue starts its own follow-up runs in the same way, with an input `attempt`, which `queue.yml` declares and hands on as `QUEUE_ATTEMPT` (`${{ inputs.attempt || '1' }}`): without it every follow-up run takes itself for a first one and starts another. An extra run does no harm: it finds the lock of a working one, or an empty queue, and ends.

The checkout `queue.yml` makes holds the whole history of main as `origin/main` before `cidq run` starts (`git fetch origin '+refs/heads/*:refs/remotes/origin/*'`): the time limit in `queue.yml` is read from there to judge whether a lock is still held. Without it a push during a working run ends red with exit `2` and starts one more run.

`cidq run` works in the checkout it is started in. That checkout is the workflow's, not its own: a tool an earlier step put there may be untracked, so it removes only the untracked files its own generator run left, and none that lay there when it began. A run which is killed while the generator works can leave such files: a workflow which uses a checkout again gives the queue a clean one (`git clean -ffd`; a checkout step does it by default). The checkout of `cidq qbatch` is its own, and is cleaned before every entry.

The required variables are `QUEUE_FORGE`, `QUEUE_REPO`, `QUEUE_TOKEN` and `QUEUE_LAND_CMD`. The lander is invoked as `sh -c '<cmd> "$1"' -- <sha>`, so an arbitrary command
string with arguments works. It finds the batch branch in `QUEUE_BATCH_REF`; `cidq land` then judges only that branch's runs (a lander started elsewhere does not get it and judges every batch branch on the commit).

| Variable | Meaning |
|---|---|
| `QUEUE_FORGE`, `QUEUE_REPO`, `QUEUE_TOKEN` | required: the forge's web address, the repository as `owner/name`, and the token the forge clients read and push with. It needs write access to the repository: to its Actions and commit statuses, and to push branches and the queue's own refs beside them (`refs/queue-*`, `refs/verdicts/*`, `refs/tried/*`). The protection of branches does not cover those: whoever may push to the repository may write them, which is why no verdict is taken from a ref without reading the runs of the commit it names |
| `QUEUE_LAND_CMD` | required: the lander command run as `$QUEUE_LAND_CMD <sha>` on a green batch |
| `QUEUE_CI_WORKFLOWS` | optional: the gating workflows, separated by spaces; default `ci.yml` |
| `QUEUE_SHADOW_WORKFLOWS` | optional: shadow workflows run beside the gating ones; default empty |
| `QUEUE_SIGNED_PATHS`, `QUEUE_GENERATED_CMD` | optional: passed into batch building (signed paths, and the generated-files check command); default empty |
| `QUEUE_GENERATOR_LANE` | optional: the generator lane, see above; default empty. Whoever sets `QUEUE_GENERATED_CMD` sets this too, for `cidq run` and in the environment of `cidq qbatch`; without it a line at the start says that a failed generator rejects nobody |
| `QUEUE_MAX_BATCH` | optional: the most refs in one batch; default `20` |
| `QUEUE_POLL` | optional: seconds between two looks at the forge, at least 1; default `15` |
| `QUEUE_RUNNER_LABELS` | optional: the runner labels the fleet serves, space-separated; a waiting job which asks for another is given up |
| `QUEUE_RUN_ID` | optional on a forge run: this run's id (the lock and batch refs), set by the workflow to the forge's own run id, so it cannot repeat — required where the queue runs on the forge; `GITHUB_RUN_ID` is read when `QUEUE_RUN_ID` is unset. Without either (a local run) the id names this process and when it started, since a bare pid can be reused by another run |
| `QUEUE_ATTEMPT` | optional: the attempt number the give-up path reads; default `1` |
| `QUEUE_HOLD_MAX` | optional: the hold budget in seconds, looked at before every batch but the first (one more is made while no entry has left the queue in this run); unset, empty, `0` or negative is no budget |
| `QUEUE_BATCH_MAX_AGE` | ignored: batch clean-up no longer looks at a commit's age; a batch is cleaned up once its queue run is known finished and every run on it has ended |
| `QUEUE_DETACH` | optional: set to anything but `0`, a run starts a batch and ends; a later run takes its result, see below; default off |
| `QUEUE_AFTER_RUN` | optional: the id of the run which started this one; it is waited for before the queue is read |
| `QUEUE_GIT_NAME`, `QUEUE_GIT_EMAIL` | required: the identity of the queue's commits; there is no default, and a missing one is exit `2` |
| `QUEUE_AUTOMATION_TRAILER` | optional: the trailer `batch` stamps on its merge commits; default from `cidq::batch` |

### Without a waiting run (`QUEUE_DETACH`)

A run which waits for its batch's checks holds a runner for as long as they take. With `QUEUE_DETACH=1` it publishes the batch, starts the checks and ends. Nothing new is stored: the batch's record, its runs, `refs/verdicts` and `refs/tried` say what is left to do. The next run finds the batch whose record stands on the current main and whose entries all wait at the recorded tips. While its checks go on, that run ends at once; when they have ended, it lands the batch, or rejects or halves it, and starts the next one. A batch of which something runs or can still be taken is left alone however old it is. One of which nothing can go on is taken over and judged by what there is; one which has no run at all was never judged, and its entries are batched anew. A red batch is rejected or halved by the run which finds it, and the halves are started and left in the same way. Runs after a failure nobody can put on an entry, the halving of a batch without a verdict, and everything on a red main wait as before. Set it for `cidq run` in `queue.yml` only.

Something has to start the queue when the checks end. A push to `queue/**` does, so a lost start is made up by the next entry. For the rest, a last job in the batch's workflow dispatches `queue.yml`:

```yaml
  queue:
    if: ${{ always() && startsWith(github.ref_name, 'queue-batch/') }}
    needs: [build]   # every other job of the workflow
    runs-on: linux
    steps:
      - env:
          TOKEN: ${{ github.token }}
        run: |
          printf 'Authorization: token %s\n' "$TOKEN" | curl -q -fsS --retry 3 --max-time 60 -H @- -H 'Content-Type: application/json' \
            -d '{"ref":"main","inputs":{"after":"${{ github.run_id }}"}}' \
            "${{ github.server_url }}/api/v1/repos/${{ github.repository }}/actions/workflows/queue.yml/dispatches" \
            || echo "queue: not started; the next push to queue/** takes this result"
```

The step never fails: a failed job would make the batch red.

`queue.yml` then declares the input `after` under `workflow_dispatch` and hands it on as `QUEUE_AFTER_RUN: ${{ inputs.after }}`.

### A forge which cannot be reached

`cidq run` and `cidq land-remote` wait for a forge which does not answer, without a bound: they say so once, ask
`/api/v1/version` every few seconds and go on where they were. No answer is: no connection, a broken one, 60 seconds
without a byte, a `5xx`. A request which gets none while the version is answered is
asked three times in all. Every answer (not found, not allowed, a certificate which does not hold) and every fault of the machine ends at once. A run
which ends so is red and leaves the entries queued. A write which was never sent is sent when the forge is back; one
whose answer was lost is not sent again. A lander which failed while the forge was gone is asked again, and the time
waited counts against no deadline of the checks.

### What the queue removes

While it holds the lock, a run removes a `queue-rejected/<entry>` whose work is kept elsewhere: the commit is on main or
on another branch, or merging it into main (or into the entry handed in again) would change nothing there; or a later
commit of the same topic has reached main which changes at least every file the rejected one changed. The log line names the commit. One which neither holds for stays, however old, and `cidq waiting` lists it with its age. A `queue-batch/*` of a finished queue run goes too, also
without a record, unless a run on it still goes or it is all that tells of a red.

### A silent connection

A transfer of git over http which moves no byte for 60 seconds ends, and one over ssh whose far side answers nothing for
as long. A slow transfer which moves goes on. A read of the forge's interface which the network loses is asked twice
more. None of this makes a batch red: nothing was judged.

### Lost jobs (`QUEUE_DESK_URL`)

A machine can give a job up, and the forge then shows it as failed. Where a runner desk knows of it, set
`QUEUE_DESK_URL` to its address and `QUEUE_REPEAT_LABELS` to the runner labels whose jobs may be run again. Before a
batch with a failed job is taken for red, the desk is asked (`GET <url>/lost?repository=owner/name&job=<id>&handle=<h>`,
no secret). A job it calls `lost` is run again with the job token once its run has ended, each time it is lost, with one
line in the log; `cidq waiting` names jobs past their first attempt. The batch is red as before when a failed job is
`not_lost`, the desk cannot be asked (the log says so), it still answers `unknown` after two minutes, or the forge refuses the repeat three times.

A repeat deletes the run's artifacts and also runs the jobs which need the lost one. So no job of a run is repeated
when any job in it asks for a label outside `QUEUE_REPEAT_LABELS`: keep the labels of release, registry and signing
jobs out of it. Without `QUEUE_DESK_URL` nothing changes. A run of `QUEUE_DETACH` starts the repeat and ends.

## `cidq qbatch <round> [--dry-classify | --settle]`

One reviewed round of the queue, for any repository: classify the reviewed chains (`h` list files only, `m` list files and others, `g` other), replay them onto `origin/main` into a few entries in a work checkout the program owns, check each entry with the repository's own check, and hand the green entries to the landing queue (`cidq run` owns landing; this command only pushes entries to it). Nothing about one repository is built in.

A chain is named by a line `name<TAB>note<TAB>tip <sha40> READY for the queue LAND by <reviewer>` in `<chains>/SUMMARY.tsv`; `<chains>/<name>/ctx/BASE` holds its base and `<chains>/<name>/<source dir>` its checkout.

What an entry is, and what keeps the queue from refusing it:

| Rule | Effect |
|---|---|
| No entry stands on another | every entry starts on `origin/main`, so one red entry rejects only itself |
| No file is in two entries of a round | a chain that shares a file with an entry joins it when all they share are list files and the entry has room; otherwise it is deferred to a later round |
| List files are never merged with `merge=union` | a conflict that is two appends to a declared list file is resolved by putting the reviewed block, byte for byte, after what the file holds; anything else (JSON, a key outside a table of its own, the same `name` twice) stays a conflict |
| Replays are proven | each replayed commit must carry the added and removed lines of the reviewed one, and every declared `.toml`/`.json` list file must still parse |
| Replays are marked | a chain replayed onto another commit than its base gains the trailer `Queue-Replayed: true`, on which `cidq run` regenerates generated files |
| The repository's check runs on every entry | a red entry is not handed over; its chains go alone in the next round |
| Only the entry's own fault counts | when an entry does not pass, the check also runs once on main's tip; only where it passes there does the entry count. A check which could not run (not found, not executable, ended by a signal, an exit above 125) makes the round exit `1` |
| Red twice | a tip that was red twice (or once, alone, in the queue) is set aside until it has a new tip |
| No hand-over into a conflict | a chain whose refused entry conflicts with a queued entry, of any lane, waits until that one landed or left (`held` in the state directory) |
| Already landed | a chain whose changes `origin/main` holds is recorded `already-in-main`, not called a conflict |
| Dropped connections | clone, fetch and hand-over are tried three times; a hand-over that still fails leaves its chains for the next round and counts against nobody |

Every candidate is handed over, set aside, or logged in the state directory's `out` file with its reason. At most `QUEUE_QBATCH_GROUP` chains that change more than list files share an entry; tags are `h<r>` (the list entry), `m<r>x<k>`, `g<r>x<k>`, and a chain that goes alone has an entry of its own. A round name is used once.

On success the verdicts (`LAND …-samelines-…` lines, one per replayed commit) are appended to `QUEUE_QBATCH_VERDICTS_FILE` (committing that file stays the caller's step), the entry is pushed with `sh -c '<QUEUE_QBATCH_PUSH_CMD> "$1" "$2"' -- <tag> <tip>` in the work checkout, `refs` records `tag<TAB>tip<TAB>rc<TAB>names…`, and only `rc = 0` appends `name<TAB>tag` lines to `sent`.

It needs git 2.45 or newer (`cherry-pick --empty=drop`).

The check is `sh -c '<QUEUE_QBATCH_CHECK_CMD> "$1" "$2"' -- <work checkout> <tip>`, run in the work checkout with the entry checked out; exit `0` passes, `1` to `125` is red, anything else means it did not judge, and its output is kept in `<state>/check.<tag>.log`. Make it run what the queue's CI runs on the entry, as far as it can run here; a repository with generated files should include `cidq regen --check`.

`--settle` takes in the queue's verdicts on a round that was handed over: an entry is landed when its tip is on `origin/main`, rejected when `queue-rejected/<lane>/<tag>` names it, waiting when `queue/<lane>/<tag>` does. While one waits nothing changes (exit `3`). Otherwise the chains of entries that did not land leave `sent`, a rejected entry counts against its chains only when the queue wrote that the reason is in the change itself (`refs/queue-reasons/<tip>/red`; `conflict` and `signed-paths` say where main or the queue stood, `generator` does not tell whether the change or the queue failed, and an unknown word counts nobody; without any word the entry counts once, never as surely its chains' fault, unless it conflicts with main or with a queued entry), and the round is settled once.

With `--dry-classify` only the candidates load and the counts line prints and logs; no checkout is created and nothing is pushed.

A tip the queue set aside for a reason that lies in no judgement (`no-verdict`, `signature`, `time-limit`) is held at that tip: pushing the same tip again never lifts the hold. `cidq qbatch --retry <name>…` lifts it for the named chains — it clears their recorded weight in `fails` and takes them out of `skip`, and the next round takes the same tip again. It needs only `QUEUE_QBATCH_STATE`; a name that is not held is said so and blocks nobody. The hold message in `out` names this form.

| Variable | Meaning |
|---|---|
| `QUEUE_QBATCH_CHAINS` | required: where the chains and their `SUMMARY.tsv` live |
| `QUEUE_QBATCH_REPO`, `QUEUE_REPO` | one is required: the repository as `owner/name`, named in verdict lines |
| `QUEUE_QBATCH_STATE` | required: the one state directory (`log`, `out`, `refs`, `sent`, `members`, `fails`, `red`, `held`, `settled`, an optional `skip`) |
| `QUEUE_QBATCH_VERDICTS_FILE` | required: where verdict lines of accepted chains are appended |
| `QUEUE_QBATCH_CHECK_CMD` | required unless `--dry-classify`: the check of one entry, run as `<it> <work checkout> <tip>` |
| `QUEUE_QBATCH_PUSH_CMD` | required unless `--dry-classify`: the hand-over command run as `<it> <tag> <tip>` |
| `QUEUE_QBATCH_LANE` | required by `--settle`: the lane under `queue/` the hand-over pushes to |
| `QUEUE_GENERATOR_LANE` | optional: the landing queue's generator lane; a `QUEUE_QBATCH_LANE` which is that lane is exit `2`, since a `generator` rejection counts against nobody and the entry would go round without end |
| `QUEUE_QBATCH_WORK` | optional: the work checkout; default `<state>/work` |
| `QUEUE_QBATCH_CLONE_URL` | optional: clone source when the work checkout is missing; derived from `QUEUE_FORGE` and the repository |
| `QUEUE_QBATCH_SOURCE_DIR` | optional: a chain's source checkout name inside its directory; default the repository's name |
| `QUEUE_QBATCH_GROUP` | optional: chains per entry; default `6` |
| `QUEUE_QBATCH_HOT` | optional: the list files, space-separated path suffixes; default none |
| `QUEUE_QBATCH_TRAILER_WHEN`, `QUEUE_QBATCH_TRAILER` | optional, both or neither: a tip whose diff holds the first text gains the second as a trailer |
| `QUEUE_QBATCH_SIGN` | optional: `0` turns the replay's signing off; default on |
| `QUEUE_QBATCH_RETRY_WAIT` | optional: seconds between tries of a network step; default `5` |
| `QUEUE_GIT_NAME`, `QUEUE_GIT_EMAIL` | required unless `--dry-classify` or `--settle`, which commit nothing: the identity of the replayed commits |

| Exit | Meaning |
|---|---|
| 0 | the round completed (entries may individually fail); with `--settle`, the round is settled |
| 1 | a fatal setup error (state directory, clone, fetch, `origin/main`, a record that cannot be written), or the check could not run |
| 2 | a required variable is missing (it is named), or the round name was used before |
| 3 | `--settle` only: an entry still waits in the queue |

### Upgrading

`qbatch --settle` counts a queue rejection only when the queue wrote its reason. Upgrade the program which runs the queue
(`cidq run`) first: until it writes reasons, `--settle` cannot tell a red entry from a refused signed change, so a red
one is handed over twice and a good one may be set aside. The forge and its hooks must accept and delete refs below `refs/queue-reasons/`.

## `cidq adopt [--dry-run]`

Puts the green proposals of an update bot on main as signed commits, one at a time, where the bot's own unsigned commits
must not arrive: a cluster that verifies signatures would stop. A run takes the open proposals from `renovate/**` (never
`renovate/data-hold-**`) by number and, for each, makes one new commit on the current main whose tree is main with the
proposal's changes. It does so only when

- the account of `[bot]` `login` opened the proposal, and every commit it brings is unsigned, no merge, with `[bot]` `email`
  as author and committer;
- no app it touches shows on main one of these signs: a volume claim or a StatefulSet; storage outside its pod (`hostPath`,
  `nfs`, `csi`); a secret other than a certificate's (`*-tls`), so a database behind a password or a key to a forge; a
  service account, a Role or a binding; a CRD or a webhook; a privileged or host-namespace pod; manifests from outside its
  folder other than the repository's `components/`, which are read with the app. These are read from the app, not from a list of names.
  An app that names its backups under `[apps]` may keep data on a volume and hold credentials (`volume`, `credential`); the
  other signs hold it all the same, unless its row accepts one by name: `accepts` takes `volume`, `credential`,
  `outside-storage`, `account`, `rights`, `node` and `cluster`. What cannot be read (`helmCharts`, `secretGenerator`) is never accepted;
- main's head is signed by a key of `ADOPT_TRUSTED_KEYS` and holds every status of `main_contexts`;
- the proposal's head holds every status of `proposal_contexts` and nothing else but `ignored_contexts` is short of green;
- every changed file is an existing `.yaml`/`.yml` below `root` in one app only (several apps in one proposal are
  refused), no key, secret or generated file, and every changed line is an `image:` line that differs only in the
  reference, in any number of files of that app; the commit message lists what moved;
- an app with a `proof` in its row (the status of a check that tries the update itself, the old program and the new one on
  the same data) has it as `success`, and nothing in the app's folder changed on main since the commit the proposal was made
  from: the proof is then about what is on main. The bot has to bring such a proposal up to date when main moves (`rebaseWhen`);
- no other open proposal is `renovate/app-<app>`, the app's ordinary updates, also not as a draft: they go before a major and
  before a program of the app that is updated apart from the rest;
- right before the push, after the backups, the forge is asked once more: the proposal has the same head and is still open and
  no draft, its statuses and its proof are green, and no ordinary proposal of the app was opened;
- each step is the same image with a newer tag, or the same tag rebuilt (another digest); the same kind of tag; no new
  major, where every number in a suffix is a version of its own (`pg16` to `pg17` is one), unless a `[[major]]` names
  image and tag. A `renovate/data-hold-**` proposal goes only when every step in it is named so;
- the registry names exactly the proposal's digest for the tag;
- the reference was not in that file on main before and taken back: that is a person's no, until a newer one comes (the update bot's merge step, merge-green,
  compares whole files instead, because it sees any file);
- each image sits in a Deployment, StatefulSet, DaemonSet, CronJob or Job;
- each app touched is listed under `[apps]`, and each backup job it names has succeeded since it was last due, none is
  running or has failed. A job with a `unit` (a systemd service) is instead made anew: the unit is started when every other
  check has passed, and must have written a new stamp before the push; another app of the same run uses it too, unless
  a commit touched that app on main since;
- the Flux Kustomizations of the changed files are ready, have `spec.wait` and say which commit they applied and
  which one their source's content is from, and have rolled out all that main holds for them.

Before pushing, it records the new commit, the main it is leased on, and the Kustomizations to watch in `applying` in the
state directory so an interrupted or undecided push can be settled and watched without making a new commit; once rolled
out it removes `applying`. After the push it watches until those Kustomizations have applied a commit that holds the new
one and are ready, which with `spec.wait` means the Deployments, StatefulSets and DaemonSets have rolled out. A CronJob
counts when it is accepted; the log says its first run is still to come.

A rollout that ends red is taken back when the app is listed with `none` (it keeps no data): one more signed commit puts
the current main without that change on main, with `Takes-Back: <sha>` in its message, and is watched like an adoption. Flux's
answer counts for a commit only when it is about the content its source holds now, and that content is from a main that
holds the commit. When
another commit changed the app in between, nobody can tell whose fault the red is: the program stops, as below. A run cut off or without a connection in the middle leaves the record, and the next one finishes. The version stays out until a newer one is
proposed, and the run goes on with the next proposal.

An app with backups is not taken back: the new program may have changed the data already, and the old one on changed data
can do more harm than an app that stands still. That red answer, one of main's checks, and one after a take-back write the
reason into `stopped`, which takes the place of `applying`, and the metric `cidq_adopt_stopped 1`. Nothing further is
adopted until main is dealt with and `stopped` removed, after which the next run starts afresh. The program sets no time limit on the wait. A pod that starts to crash after it was ready once
is not seen here: that is the monitoring's to report.

Switched off by the file `off` in the state directory, or by `ci/adopt-off` on the repository's main.

Exit codes: 0 done or nothing to do, 1 it could not look or write, 2 stopped. `--dry-run` says what would be adopted and
signs and pushes nothing.

The environment: `ADOPT_RULES` (the rules file, never one of the repository it changes), `ADOPT_STATE`, `ADOPT_FORGE`,
`ADOPT_KEYRING` (a directory for the run's gpg keyring, to be on memory that goes with the unit), `ADOPT_REPO`, `ADOPT_TOKEN` (reads), `ADOPT_URL` (fetch and push), `ADOPT_DEPLOY_KEY_FILE` and `ADOPT_KNOWN_HOSTS` (ssh),
`ADOPT_SIGNING_KEY_FILE`, `ADOPT_TRUSTED_KEYS` (public keys), `ADOPT_KUBECONFIG` (reads Kustomizations),
`ADOPT_METRICS` (optional), and `GIT_AUTHOR_*`/`GIT_COMMITTER_*`. It runs `git`, `gpg`, `gpgconf`, `ssh`, `date`, `skopeo`, `kubectl`, and `systemctl start --wait` when a backup names its unit
from `PATH`.

```toml
root = "apps/"
bot = { login = "update-bot", email = "update-bot@example.invalid" }
proposal_contexts = ["check / lint (pull_request)", "check / render (pull_request)"]
ignored_contexts = ["check / signatures (pull_request)"]
main_contexts = ["check / lint (push)", "check / render (push)", "check / signatures (push)"]

[backup.files-nextcloud]    # a regular file (a link is no stamp) with the epoch of the last success;
                            # failed/ and arrived/ beside its directory
stamp = "/var/lib/backups/verified/files-nextcloud"
due = "02:00"               # the job's own schedule
zone = "Europe/Zurich"

[apps]                      # an app that is not listed never moves by itself
cyberchef = { none = "stateless" }
nextcloud = ["files-nextcloud"]

[[major]]                   # one major the owner lets through
image = "ghcr.io/owner/app"
tag = "3.0.0"
```

## `cidq waiting`

The waiting-ref age probe: asks the forge's Git API for `refs/heads/queue/` and each waiting ref's tip-commit timestamp, prints
`<age> <ref>` lines oldest first, and judges the age against `QUEUE_WAIT_MAX`. A batch whose record names a tip which still
waits is listed too, as `<age> <batch> (a batch which is not settled)`: one which nobody settles (its last job never ran and
nothing was pushed since) is seen here, and its entries turn the probe red.

| Variable | Meaning |
|---|---|
| `QUEUE_FORGE`, `QUEUE_REPO` | required: the forge's web address and the repository as `owner/name`; missing is exit `2` |
| `QUEUE_READ_TOKEN_FILE` | required: a file whose trimmed contents are the read token (the token is never read from `QUEUE_TOKEN` itself); unset, unreadable or empty is exit `2` |
| `QUEUE_WAIT_MAX` | optional: the wait limit in seconds; unset or empty is `7200`; a non-numeric value is exit `2` |
| `QUEUE_NOW` | optional: the "now" in epoch seconds (for tests); unset is the system clock; a non-numeric value is exit `2` |

| Exit | Meaning |
|---|---|
| 0 | no waiting ref is older than `QUEUE_WAIT_MAX` (an empty queue is `0`) |
| 1 | the oldest waiting ref has waited more than `QUEUE_WAIT_MAX` seconds |
| 2 | configuration is missing or invalid, or the forge could not be queried |

## `cidq regen [--config <path>] [--list | --check]`

Declared generated-file regeneration from configured external commands, so this module stays independent of any particular repository. The configuration is a JSON file named by
`--config` or, failing that, `QUEUE_REGEN_CONFIG` (neither is exit `2`); it must name non-empty `list_cmd` and `build_cmd` argv arrays. In each argument of every configured
command, `{repo}` is replaced by the repository root and, for `list_cmd`, `{rev}` by the revision being listed.

| JSON key | Meaning |
|---|---|
| `list_cmd` | required: a command printing a JSON array of the generated paths of a revision |
| `build_cmd` | required: a command whose last non-empty stdout line is the directory holding freshly generated files |
| `ccid_finder_cmd` | optional: a command whose trimmed stdout is a `ccid` executable path; when one is found, its rendered adapters are listed, checked and rewritten too — when none is found, a warning is printed and the adapters are skipped, never fatal |
| `stale_hint` | optional: the hint shown in the `--check` stale message; default `cidq regen` |

| Mode | Meaning |
|---|---|
| `--list` | print the generated paths of `origin/main`, then the paths a found `ccid` render names for that revision; changes nothing |
| `--check` | build into a scratch directory and compare: exit `1` (with the stale paths and `run <hint> and commit`) when a generated file differs or a found `ccid render --check` fails; exit `0` and `regen-generated: the generated files are fresh` otherwise; changes nothing |
| plain (no flag) | rewrite every stale generated file (up to three rounds, until a round changes nothing), render the adapters when a `ccid` is found, and print every path written or rendered |

Configuration problems and bad flags are exit `2`.

## `cidq dependents plan <repositories.json> <store> <change>...`

Says which repositories a change to a producer reaches, before it lands. It builds nothing and writes nothing but its own
copies of the listed repositories.

- `<repositories.json>`: a JSON file whose object `repositories` is keyed by `owner/name`.
- `<store>`: a directory for bare copies of those repositories (`<owner>/<name>.git`): the newest commit of main and its
  trees, file contents as they are first read.
- `<change>`: `owner/name` (who uses it), or `owner/name=<git dir>@<revision>` (a commit of a local repository that is to
  become main). Several changes are one set.

A dependent is a repository whose committed `Cargo.lock` takes a changed repository from its main, or that takes a
dependent from its main. A lock names the whole dependency tree of the day it was written, so what a taken package now
takes by path, and what a taken repository now follows, is added. A dependent is skipped only when every changed file is surely unread by it:
documents and CI files no source includes or names with `../`, a package it does not reach, a `Cargo.lock`. A root `Cargo.toml`, a
package it takes that is gone or renamed, a build script or an `include!` that cannot be followed all mean: test.

| Line (each starts with `dependents: `) | Meaning |
|---|---|
| `change <repo> <main>..<commit>, <n> files` | what the candidate changes against main |
| `test <repo>: the change` | the changed repository itself |
| `test <repo>@<main>: follows <producers>` | a dependent to build and test |
| `skip <repo>: reads none of the changed files of <producers>` | |
| `pinned <repo>: <producer> at <reference>, not tested` | a `rev`, `tag` or other branch: the landing does not reach it |
| `unseen <repo>: <manifest> takes <producer> and has no Cargo.lock` | a user the locks cannot show in full |
| `spelling <repo>: <address> counts as the listed <name>` | the same name under another owner, as after a move: counted as a use |
| `unlisted <repo>: <address> is not a listed repository` | a source of the forge, or of an owner with listed repositories, under a name the declaration does not know |
| `unread <repo>: <reason>` | a listed repository that could not be read; it could be a dependent |

The last line counts them. Exit `0`: every listed repository was read; `1`: one was not, or a changed one was not (the forge answers a repository
that does not exist and one that may not be read alike, so neither is guessed away); `2`: a wrong call or
configuration. A repository whose `main` did not move costs one request: what was read of a commit stays in the store, and a damaged
copy is read anew. At most 16 are asked at a time; a 429 halves that, it comes back one by one, and the call is made
again after the answer's `Retry-After`, else after 5, 10, 20 and 40 seconds.

| Variable | Meaning |
|---|---|
| `QUEUE_FORGE` | the forge's web address; a repository is `<QUEUE_FORGE>/<owner>/<name>.git`, read with git's own credentials |

## `cidq dependents test <repositories.json> <store> <change>...`

Builds the changed repositories and then every dependent of the plan against the candidates, one after another. Each
`<change>` needs its `=<git dir>@<revision>`. The plan is printed first. No dependent is tested unless every changed
repository passes itself.

The candidates reach a build through git's address override: a mirror below the store whose main is the candidate, and
`url.<mirror>.insteadOf` for each spelling the locks use. In a checkout below the store the lock entries of the changed
repositories, and of the dependents on the way to them, are moved with `cargo update`. A dependent whose locks then
hold no package of the change is skipped; one which holds such a package from another address is not judged. Each job of `[verdict] jobs` in `.ci/ccid.toml`, else
`verify`, is run as its CI runs it (`ccid job-run --local`: the job's command, environment and tools, and the comparison
of generated adapters). Events the job declares are not asked; what these jobs do not build is not tested. `cargo` and
`git` are taken from `PATH`. `ccid` is the program `CCID_BIN` names, else the one on `PATH`, else the `ccid` which runs
this command as a check; it needs the fleet data named by `CCID_FLEET_FILE` where a repository floats dependencies.

The store keeps one checkout with its build output per repository, `work/<owner>/<name>`, for the next run. A run first
removes the checkouts of repositories which take nothing from another one any more; only below `work/`, and only those
this command made.

**A check which is red on main already hides a new break.** Only check names are compared, not what fails inside
one, so `ALREADY RED` does not say that the change is fine for that repository.

A job which fails is run again without the candidates. `ccid` stops at the first check which fails and names it
(`ccid: check <name> failed`). A job was already red only when the same check fails without the candidates too and it is
the last check of the job: whatever stands behind it has not run. A job which fails outside a named check, or has a
command of its own, cannot be told apart and counts against the change. A check which cargo stopped at the lock compiled
nothing and names nothing. After the update one `cargo metadata` settles the lock. A run killed by signal 9 is repeated
once.

| Line | Meaning |
|---|---|
| `ok <repo>: passes with the change` | the lock files it passed with are kept in `<store>/tested/<repo>/` |
| `RED <repo> <job>: fails with the change, <why>` | `passes without it`, `another check fails without it` or `cannot tell: …`; the first errors and the log follow |
| `ALREADY RED <repo> <job> check <name>: not judged fine: red with and without the change, so a new break would not be seen` | the last check of the job fails both times; does not refuse |
| `skip <repo>: no lock of it holds a package of the change` | nothing to run; does not refuse |
| `NOT JUDGED <repo>: <reason>` | no answer: no verdict job, a checkout or lock that cannot be prepared, `ccid` ending with 2 and naming no failed check, two kills, a lock that does not name the candidate, a manifest which takes a tested repository and has no lock |
| `refused: <why>; no dependent was tested` | a changed repository did not pass itself |

| Exit | Meaning |
|---|---|
| `0` | every dependent was judged and none is broken by the change |
| `1` | the change breaks a dependent, or does not pass itself |
| `2` | a wrong call or configuration |
| `3` | not judged: a dependent or a changed repository could not be judged, a listed repository could not be read, or the test itself could not be set up |

A lander takes only `0`.

### `cidq dependents test --commits <file.toml> [<store>]`

Tests a set of proposed commits against each other without a `<repositories.json>` or local checkouts, for a forge job
that holds only a small TOML file. The file holds one table `[commits]` mapping `owner/name` to a 40-character
lowercase hex commit id, and nothing else (an unknown key or table is refused):

```toml
[commits]
"owner/first" = "0123456789abcdef0123456789abcdef01234567"
"owner/second" = "fedcba9876543210fedcba9876543210fedcba98"
```

The listed repositories are exactly the entries of `[commits]`: nothing outside the set is asked, read or tested. Each
commit is fetched by its id from the forge into a copy of its own below `<store>/commits/`, and then stands as that repository's candidate while the rest of `cidq dependents test` runs unchanged. Every
repository in the set is tested even when another one is red, and nothing is pushed or landed.

Without `<store>` the set has a folder of its own in the runner's build output,
`$CI_CACHE_ROOT/targets/commit-set-<sha256 of the repositories' names>`: the next run of the same set builds on it, and
the runner's cleaner removes it once it has not been used for a while. Every run holds `<store>/.ccid/lock`; another run
with the same store waits for it. As a check of a forge job, started by hand:

```toml
[checks.commit-set]
kind = "commands"
commands = [["cidq", "dependents", "test", "--commits", ".ci/commits.toml"]] # the program first: only the home runner has it, so the job stays there
fleet = true
cache = false # the answer depends on the commits of the other repositories

[jobs.commit-set]
scheduler = "forgejo"
runs_on = "linux"
checks = ["commit-set"]
workflow = "commit-set"
command = ["ccid:run-declared-checks"]
environment = { QUEUE_FORGE = "https://git.corbet.ch" }
events = ["manual"]
```

The exit codes follow the table above: `0` when every repository passes against the set's candidates; `1` when any
repository is broken by the change (worst exit code wins); `2` on wrong usage, a missing `QUEUE_FORGE`, an unreadable
or unparseable file, an unknown key or table, an empty `[commits]` table, a name that is not `owner/name`, a duplicate
name, or a commit that is not 40 lowercase hex characters; `3` when a commit is missing on the forge or a fetch fails
(printing `NOT JUDGED` with the repository and commit) or when any repository cannot be judged.

## `queue-break-glass [--forge URL] [--repo OWNER/NAME] [--user NAME] [--token-sops FILE] [--log FILE] [--config FILE] -- COMMAND...`

The one manual path to main when the queue cannot be used, as its own program (`cidqglass`, one binary
`queue-break-glass`, depending on neither `cidq` nor `cidf`, so a broken queue cannot stop the emergency
path). It reads the branch protection of `main`, adds the user to its push whitelist, runs the command with
`QUEUE_BREAK_GLASS` set to its own pid, and restores the exact previous list on every path out — success,
failure, a command that cannot be started, a TERM/HUP to the wrapper (main closes at once and the child
keeps running, as the shell script), and even a panic in this program itself (a drop guard restores the
whitelist; the release profile keeps `panic = "unwind"` for it). One line is logged before main is opened.

No environment variable is required. Each setting is read from the flag, then the environment variable,
then a declared JSON file (`--config FILE`, default `$XDG_CONFIG_HOME/queue-break-glass.json` or
`~/.config/queue-break-glass.json`, keys `forge`, `repo`, `user`, `token_sops`, `log`; absent is fine,
unreadable or invalid is exit 2), then derivation. The forge, the token file and the log are neither
derived nor built in: a host declares them (flag, variable or declared file), and a missing one is exit 2
with one line naming the flag and the key, before the forge is asked anything, so a misconfigured host
never leaves main open.

An example declared file (placeholder paths; write your own):

```json
{
  "forge": "https://forge.example",
  "token_sops": "/path/to/token.sops.yml",
  "log": "/path/to/break-glass.log"
}
```

| Setting | Flag | Variable | Default / derivation / where it comes from |
|---|---|---|---|
| forge | `--forge` | `QUEUE_FORGE` | the forge's web address; no default: only the flag, the variable or the `forge` key of the declared file; none of them is exit 2 naming `--forge` and `forge` |
| repo | `--repo` | `QUEUE_BREAK_REPO` | derived from `git remote get-url origin` (https, `ssh://` and scp forms; last two path parts, `.git` removed); nothing derivable is exit 2 naming `--repo` |
| user | `--user` | `QUEUE_BREAK_USER` | the token's own login, `GET /api/v1/user`; a failure is exit 1 before anything is opened |
| token file | `--token-sops` | `QUEUE_BREAK_TOKEN_SOPS` | no default: only the flag, the variable or the `token_sops` key of the declared file; none of them is exit 2 naming `--token-sops` and `token_sops`. The token is `sops --decrypt --extract '["api_token"]' <file>` run as a process, never on a command line |
| config file | `--config` | — | (see above) |
| log | `--log` | `QUEUE_BREAK_LOG` | no default: only the flag, the variable or the `log` key of the declared file; none of them is exit 2 naming `--log` and `log` |

`$HOME` unset (a clean environment) is taken from the passwd entry. The command's exit code is the program's
(`128+n` when it died of signal n); usage, an unreadable declared file and a missing token file or log path are exit 2; a missing option value
is exit 1. A consumer's pre-push hook lets a push to main pass when `QUEUE_BREAK_GLASS` names a live process
whose command line contains `queue-break-glass` — the installed file name, kept unchanged, so the hook needs
no change.

A failed **closing** request is loud: the program prints that main is STILL OPEN for the user on the
repository, names the previous whitelist as JSON to set back, and exits 3 whatever the command did. The
manual closing request is a `PATCH` of `/api/v1/repos/<repo>/branch_protections/main` with
`{"push_whitelist_usernames": <previous list>}` and the same token. SIGKILL cannot be caught: if the program
is killed that way, main stays open and the same manual request closes it.

## What the queue does, and the test which shows it

The files are under `cidq/tests/`. Where several tests cover one ability, one or two are named.

| Ability | Code | Test |
|---|---|---|
| generated files: a conflict only on them is completed, a stale one regenerated | `batch.rs` | `batch.rs`: `generated_only_conflict_is_completed_and_regenerated`, `regen_after_clean_merge_regenerates_a_stale_generated_file` |
| a failing generator leaves the batch; alone, its entry is rejected | `batch.rs` | `batch.rs`: `failing_generator_leaves_the_batch_as_it_was`, `a_lone_entry_of_the_generator_lane_is_rejected_with_the_generators_error` |
| a generator the network stops is run again, then nothing is checked; one entry it fails on is found without CI | none | `batch.rs`: `a_generator_the_network_stops_once_is_run_again`, `a_generator_the_network_keeps_stopping_leaves_every_entry_queued`, `the_entry_the_generator_fails_on_is_found_without_a_check` |
| signed paths are taken by fast-forward only | `batch.rs` | `batch.rs`: `signed_alone_is_a_fast_forward_and_is_kept`, `stale_signed_ref_after_main_moved_is_rejected_never_merged` |
| an entry main already holds is dropped, one which repeats an earlier entry stays | `batch.rs` | `batch.rs`: `main_holds_ref_and_nothing_to_land`, `a_ref_which_repeats_an_earlier_one_of_the_batch_is_kept` |
| a rejection is one atomic push; a topic rejected twice keeps the second commit | `batch.rs` | `batch.rs`: `reject_is_one_atomic_push_and_leaves_no_ref_without_a_name`, `a_topic_rejected_twice_keeps_the_second_commit` |
| one run at a time, stale locks, refs which arrive meanwhile, hand-over | `lock.rs` | `lock.rs`: `two_readers_both_seeing_no_lock_only_one_wins`, `a_ref_pushed_during_a_batch_lands_in_the_same_run` |
| a landing only for a green batch, by fast-forward | `land.rs` | `land.rs`: `only_the_runs_of_the_batch_refs_of_that_commit_count`, `a_batch_that_is_not_a_fast_forward_of_main_is_refused_with_code_three` |
| red at once on a failed job, stuck runs, orphaned runs, jobs which did not run | `ci.rs` | `ci.rs`: `case_2_a_failed_job_is_red_at_once_and_cancels_only_the_batch_run`, `case_13d_settle_faults_reruns_once_and_the_batch_goes_green` |
| a batch of one says every reason it is red | `ci.rs` | `run.rs`: `a_batch_of_one_waits_for_the_run_which_still_goes` |
| one repeat of a red nobody can read; a red main rejects nobody | `run.rs` | `run.rs`: `a_red_with_an_unreadable_log_is_run_again_once_and_then_leaves_without_a_verdict`, `a_red_main_rejects_nobody_and_tells_everybody` |
| the forge token is on no command line of git | `gitproc.rs` | `land.rs`: `the_forge_token_is_never_on_a_command_line_of_git` |

## Differences from the shell scripts this replaces

The proof shows every other line, request and exit code equal. These differ on purpose, each with a scenario in the proof (those of `cidq run`, which the proof does not reach, with a test in `cidq/tests`):

| Input | Shell script | `cidq` |
|---|---|---|
| `QUEUE_CI_WORKFLOWS` of only spaces | landed any batch tip (nothing wanted, nothing missing) | exit 1 and a line |
| an extra argument | ignored | usage, exit 2 |
| `land-remote` without the three inputs | paths fixed in the script | exit 1 before the unit is started |
| the line about the git copy | names the copy after the machine the script runs on | "the local copy's objects are this fetch's alternate" |
| the listing of runs | the forge's whole table, no page | `page=1&limit=50` and every page, up to 1000 runs, then "unreadable" |
| a run the forge lists for another commit | counted | ignored |
| the credential header | `Authorization: token <value>` | `Authorization: Bearer <value>` (the forge takes both) |
| the unit stopped (TERM, INT, HUP) | the scratch directory removed by the shell's exit trap | the same, by a signal handler; exit 128 plus the signal |
| `queue-break-glass` stopped by TERM or HUP to its pid alone | the whitelist restored at once, the child left running, exit 143 / 129 | the same: main closes at once and the child keeps running (`term-wrapper`, `hup-wrapper`) |
| `queue-break-glass` stopped by INT to its pid alone | nothing happens until the child ends, then the close, exit is the child's | the same (`int-wrapper`) |
| `queue-break-glass` stopped by INT or TERM to its whole group | the child dies too, close at once, killed by the signal (group INT exited 0 in the shell) | the same, except group INT exits 130 after the restore (`int-group`, `term-group`) |
| the forge drops a workflow dispatch (connection, `5xx`) | the run fails at once | up to three tries, none once the batch commit's run is there |
| a batch of replayed commits with no merge commit (`Queue-Replayed: true`) | generated files left as they are | regenerated, as after a merge |
| TERM to the command alone | close at once, exit 143 | the same (`child-term`) |
| a failed closing request | only curl's error line, no `closed` line, main left open, curl's 22 replaces the command's code | a `main is STILL OPEN \u2026` line naming the previous list as JSON, exit 3 whatever the command did (`stillopen_close_fails_command_7`, `stillopen_close_fails_command_0`) |
| a failed opening request | closes anyway, ends 22 | closes anyway, ends 1 (`open-refused_exits_1`) |
| repo and user | baked-in defaults in the script | derived (`cleanenv`); one extra read, `GET /api/v1/user`, in the request sequence |
| the log file | a path fixed in the script | declared, never defaulted: `--log`, `QUEUE_BREAK_LOG` or the declared file's `log`; missing is exit 2 before the forge |
| the token | read from a fixed secrets file by `sops` | read through the declared token file (`--token-sops`, `QUEUE_BREAK_TOKEN_SOPS` or the declared file; no built-in default); never in the child's environment |
| a command that cannot be started | bash's line naming the script and its line | `queue-break-glass: <name>: command not found` (127) or `Is a directory` / `Permission denied` (126) |
| a `--repo`/`--user` without a value | exit 1, bash's unbound-variable line naming the script | exit 1, `queue-break-glass: $2: unbound variable` |

## Proof

`proof/run.sh` runs the shell scripts this program replaced (the oracle) and `cidq` on the same scenarios against a scripted fake
forge (`cidq-fakeforge`, built with `--features testing`) and a local bare repository, and compares standard output, standard
error, the exit code, every request the forge received, the refs of the repository afterwards and the objects the fetch offered.
The header of the script lists what is compared and what is not, with the reason.

`proof/breakglass.sh` does the same for `queue-break-glass` (41 scenarios, including `cleanenv`, `stillopen`, the
signal set, `hook-compat` and the `bgq` queue-down set): standard output, the exit code, every request the forge received
(method, path, credential and, for a whitelist patch, the body), the log line, and, for the signals, the request log's own
timestamps. The differences on purpose are the rows of the table above, each with a named scenario.

CI is declared once, in `.ci/ccid.toml`.

Releases are declared in `.ci/release.toml` and cut on demand through `cidr` as a forge-only release: one tag `v<version>` carrying the two static `x86_64-unknown-linux-musl` binaries `cidq` and `queue-break-glass` plus `SHA256SUMS`, with no external registry.

## Licence

LGPL-3.0-only WITH LGPL-3.0-linking-exception (see `LICENSE` and `LICENSES/`).
