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
| `cidq` | library and binary | `cidq land <sha40>`, `cidq land-remote <sha40>`, `cidq run`, `cidq waiting`, `cidq regen [--config <path>] [--list \| --check]` |
| `cidqt` | library | the library behind `cidq waiting` (its waiting-ref age probe) and `cidq regen` (its declared generated-file regeneration) |
| `cidqglass` | library and binary | `queue-break-glass` (the one manual path to main; standalone, depending on neither `cidq` nor `cidf`) |
| `cfrgq` | library | the landing queue and read-only facts port of `cfrg` |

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

## `cidq run`

One whole queue run: take the queue lock (`refs/queue-lock/<run id>` on the forge, by a non-force push — see "The queue lock" above), then drain the waiting refs in
rounds. Each round builds a batch on a `queue-batch/<run id>-<seq>` ref, lets the declared workflows judge it, bisects on red (splitting refs known red on their own tip off
to run alone), and lands a green batch through `$QUEUE_LAND_CMD`. The verdict of a tree that was green before is reused through `refs/verdicts/<tree>`. A run hands its
waiting refs to a fresh `queue.yml` run after 50 rounds or when the hold budget is spent, and gives up after the same refs fail twice on the same picture (a follow-up
run at `attempt + 1`, or a final failed-twice line from the second attempt on). Exit `0` normally — including a give-up and a hand-over — and `1` when the first lock
acquire fails because another run holds the lock, or when a required variable is missing.

The required variables are `QUEUE_FORGE`, `QUEUE_REPO`, `QUEUE_TOKEN` and `QUEUE_LAND_CMD`. The lander is invoked as `sh -c '<cmd> "$1"' -- <sha>`, so an arbitrary command
string with arguments works.

| Variable | Meaning |
|---|---|
| `QUEUE_FORGE`, `QUEUE_REPO`, `QUEUE_TOKEN` | required: the forge's web address, the repository as `owner/name`, and the token the forge clients read and push with |
| `QUEUE_LAND_CMD` | required: the lander command run as `$QUEUE_LAND_CMD <sha>` on a green batch |
| `QUEUE_CI_WORKFLOWS` | optional: the gating workflows, separated by spaces; default `ci.yml` |
| `QUEUE_SHADOW_WORKFLOWS` | optional: shadow workflows run beside the gating ones; default empty |
| `QUEUE_SIGNED_PATHS`, `QUEUE_GENERATED_CMD` | optional: passed into batch building (signed paths, and the generated-files check command); default empty |
| `QUEUE_MAX_BATCH` | optional: the most refs in one batch; default `20` |
| `QUEUE_CI_WAIT`, `QUEUE_POLL` | optional: seconds to wait for a batch's CI, and to poll between checks; defaults `3600` and `15` |
| `QUEUE_RUN_ID` | optional: this run's id (the lock and batch refs); default the own pid |
| `QUEUE_ATTEMPT` | optional: the attempt number the give-up path reads; default `1` |
| `QUEUE_HOLD_MAX` | optional: the hold budget in seconds; unset, empty, `0` or negative is no budget |
| `QUEUE_BATCH_MAX_AGE` | optional: seconds after which a stale batch ref is pruned; default `21600` |
| `QUEUE_GIT_NAME`, `QUEUE_GIT_EMAIL` | optional: the identity of the batch merge commits; defaults are the repository's queue identity |
| `QUEUE_AUTOMATION_TRAILER` | optional: the trailer `batch` stamps on its merge commits; default from `cidq::batch` |

## `cidq waiting`

The waiting-ref age probe: asks the forge's Git API for `refs/heads/queue/` and each waiting ref's tip-commit timestamp, prints
`<age> <ref>` lines oldest first, and judges the age against `QUEUE_WAIT_MAX`.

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
unreadable or invalid is exit 2), then derivation or a built-in default. The token file and the log have
no built-in default: a host declares them (flag, variable or declared file), and a missing one is exit 2
with one line naming the flag and the key, before the forge is asked anything, so a misconfigured host
never leaves main open.

An example declared file (placeholder paths; write your own):

```json
{
  "token_sops": "/path/to/token.sops.yml",
  "log": "/path/to/break-glass.log"
}
```

| Setting | Flag | Variable | Default / derivation / where it comes from |
|---|---|---|---|
| forge | `--forge` | `QUEUE_FORGE` | `https://forge.corbet.ch` (the forge default the code already carries) |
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

## Differences from the shell scripts this replaces

The proof shows every other line, request and exit code equal. These differ on purpose, each with a scenario in the proof:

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
| `queue-break-glass` stopped by TERM or HUP to its pid alone | the whitelist restored at once, the child left running, exit 143 / 129 | the same: main closes at once and the child keeps running (`term-wrapper`, `hup-wrapper`) |
| `queue-break-glass` stopped by INT to its pid alone | nothing happens until the child ends, then the close, exit is the child's | the same (`int-wrapper`) |
| `queue-break-glass` stopped by INT or TERM to its whole group | the child dies too, close at once, killed by the signal (group INT exited 0 in the shell) | the same, except group INT exits 130 after the restore (`int-group`, `term-group`) |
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
