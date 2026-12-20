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
| `cidq` | library and binary | `cidq land <sha40>` and `cidq land-remote <sha40>` |

## `cidq land <sha40>`

Fast-forward the main branch to a green queue batch. It checks, itself, and in this order:

1. the commit is the tip of a `queue-batch/**` ref of the forge (read from the forge now, into a scratch repository);
2. every workflow of `QUEUE_CI_WORKFLOWS` has runs of that batch ref on exactly this commit, and all are a success, read from the
   forge's Actions interface now. Runs of other refs on the same commit are not the batch's: a fast-forward batch's commit is the
   worker's own and carries the runs of the worker's hold ref. Or the same TREE was green before: `refs/verdicts/<tree>` names a
   commit with that tree whose runs are green;
3. the main branch is an ancestor of the commit (a fast-forward, never a force).

Then it pushes the commit to the main branch. Git is the transport (a `git` process; no library inside), with the deploy key
alone (`IdentitiesOnly`), never a prompt, and the forge's host key either pinned (`QUEUE_KNOWN_HOSTS`) or the first one seen.

| Exit | Meaning |
|---|---|
| 0 | landed, or the commit was already part of the main branch |
| 3 | the main branch moved: the commit is no longer a fast-forward of it (the queue rebuilds the batch) |
| 1 | refused (not a batch tip, not green, the push refused, a variable missing) |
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

At most one queue run works at a time: a run takes a lock ref `refs/queue-lock/<run id>` on the forge by a
non-force push and ends at once when another active run holds it; a lock whose run is no longer running or
waiting is stale and is removed by the next run. The holder's loop ([`queue_drain`](cidq/src/lock.rs)) re-reads
the waiting refs before every round, hands over after 50 rounds or when the hold budget `QUEUE_HOLD_MAX` is
spent, and gives up when the same refs fail again on the same picture. The protocol is byte-identical to the
shell's (`queue-lock.sh`), so an old shell run and a new Rust run can overlap while the queue switches:
`proof/lock.sh` holds one lock with each implementation against the other.

One behaviour is kept on purpose and named here, unchanged: the waiting list is `fetch; waiting`, and in the
shell a failing fetch ends the process substitution, so the list read is EMPTY and the drain says
`the queue is empty`. The Rust [`Run::waiting`](cidq/src/lock.rs) keeps that: a failed fetch reads as an empty
queue.

## Differences from the shell scripts this replaces

The proof shows every other line, request and exit code equal. These differ on purpose, each with a scenario in `proof/run.sh`:

| Input | Shell script | `cidq` |
|---|---|---|
| `QUEUE_CI_WORKFLOWS` of only spaces | landed any batch tip (nothing wanted, nothing missing) | exit 1 and a line |
| an extra argument | ignored | usage, exit 2 |
| `land-remote` without the three inputs | paths fixed in the script | exit 1 before the unit is started |
| the line about the git copy | names the copy "srv copy" | "the local copy's objects are this fetch's alternate" |
| the listing of runs | the forge's whole table, no page | `page=1&limit=50` and every page, up to 1000 runs, then "unreadable" |
| a run the forge lists for another commit | counted | ignored |
| the credential header | `Authorization: token <value>` | `Authorization: Bearer <value>` (the forge takes both) |
| the unit stopped (TERM, INT, HUP) | the scratch directory removed by the shell's exit trap | the same, by a signal handler; exit 128 plus the signal |

## Proof

`proof/run.sh` runs the shell scripts this program replaced (the oracle) and `cidq` on the same scenarios against a scripted fake
forge (`cidq-fakeforge`, built with `--features testing`) and a local bare repository, and compares standard output, standard
error, the exit code, every request the forge received, the refs of the repository afterwards and the objects the fetch offered.
The header of the script lists what is compared and what is not, with the reason.

CI is declared once, in `.ci/ccid.toml`.

## Licence

LGPL-3.0-only WITH LGPL-3.0-linking-exception (see `LICENSE` and `LICENSES/`).
