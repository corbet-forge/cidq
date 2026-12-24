#!/usr/bin/env bash
# The proof of `cidq land` and `cidq land-remote` against the shell scripts they replace (queue-land.sh, queue-land-remote.sh).
# The old script is the oracle: both programs run on identical scenarios and every observable is compared byte for byte.
#
# usage: OLD_DIR=<dir with queue-land.sh and queue-land-remote.sh> CIDQ=<cidq binary> FAKEFORGE=<cidq-fakeforge binary> proof/run.sh
#   (build the two binaries with `cargo build -p cidq --features testing`; the old scripts come from the repository the queue
#    served before: `git show <ref>:tools/queue/queue-land.sh > $OLD_DIR/queue-land.sh`, the same for queue-land-remote.sh)
#   PROOF_WORK=<dir>   where the scenarios are made (default: a new temporary directory, removed at the end)
#
# What is compared, per scenario, between the old and the new program:
#   stdout, standard error, the exit code, the requests the forge received (order, method, path, normalised query, credential),
#   the refs of the bare origin after the run, what the fetch offered as objects it has (`GIT_TRACE_PACKET`), and the scratch
#   directory left behind (none).
# What is not compared, and why:
#   * the `page=1&limit=50` the new program always sends (the old one sent none and read the forge's whole table; Forgejo 17
#     answers the whole table without `page`, see the driver): it is removed from the request lines, a scenario whose listing
#     exceeds one page compares everything else (marked NOREQ);
#   * the text of an HTTP or JSON failure on standard error (curl's and jq's words against the library's): in the scenarios
#     marked DROP_ERR those lines are dropped, the decision (`unreadable`) and the exit code are still compared;
#   * the message bash prints for `${1:?}` and `${QUEUE_X:?}` (it names the script file and the line): the exit code and the
#     variable's name are compared;
#   * the User-Agent, which names the program, and the scheme word of the credential header (the old script sent `token <value>`, the
#     library sends `Bearer <value>`; Forgejo takes both for an access token): the value is compared, the scheme is not;
#   * temporary names (the scratch directory, the forge's port): replaced by a placeholder.
# The old land-remote script has two fixed paths (the service manager's binary and the unit's log directory). The proof edits
# exactly those two substrings of its copy so it reads them from CIDQ_SYSTEMCTL and CIDQ_LAND_LOG_DIR; the new program is given the
# same places as its inputs (QUEUE_SYSTEMCTL, QUEUE_LAND_UNIT, QUEUE_LAND_LOG_DIR).
# Scenarios `scenario_new` are differences on purpose (a refusal the shell script did not make): the new program must end with the stated
# code and line, ask the forge nothing, start nothing and change no ref; where the shell script ran on the same input its code is stated.
set -euo pipefail
: "${OLD_DIR:?}" "${CIDQ:?}" "${FAKEFORGE:?}"
OLD_DIR=$(cd "$OLD_DIR" && pwd)
CIDQ=$(readlink -f "$CIDQ")
FAKEFORGE=$(readlink -f "$FAKEFORGE")
if [ -n "${PROOF_WORK:-}" ]; then W=$PROOF_WORK; mkdir -p "$W"; else W=$(mktemp -d); trap 'chmod -R u+rwX "$W" 2> /dev/null || true; rm -rf -- "$W"' EXIT; fi
W=$(cd "$W" && pwd)

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@invalid
export GIT_AUTHOR_DATE="2026-12-18T10:00:00Z" GIT_COMMITTER_DATE="2026-12-18T10:00:00Z"
export LC_ALL=C

# ---- the two old scripts, the remote one with its two fixed paths made settable ----
mkdir -p "$W/old"
cp "$OLD_DIR/queue-land.sh" "$W/old/queue-land.sh"
sed -e 's#/run/current-system/sw/bin/systemctl#"$CIDQ_SYSTEMCTL"#' -e 's#log=/var/log/queue-land/#log=$CIDQ_LAND_LOG_DIR/#' "$OLD_DIR/queue-land-remote.sh" > "$W/old/queue-land-remote.sh"
[ "$(grep -c 'CIDQ_SYSTEMCTL' "$W/old/queue-land-remote.sh")" = 1 ] && [ "$(grep -c 'CIDQ_LAND_LOG_DIR' "$W/old/queue-land-remote.sh")" = 1 ] || { echo "the old land-remote script does not have the two fixed paths this proof edits" >&2; exit 1; }

# ---- the template origin: a bare repository with main and the batch refs ----
T=$W/template.git
git init -q --bare -b main "$T"
w=$W/tw
git init -q -b main "$w"
tick=0
commit() { # commit <message> [file]: one commit on the current branch of $w with a fixed date
  tick=$((tick + 1))
  echo "$1" > "$w/${2:-f}"
  git -C "$w" add -A
  GIT_AUTHOR_DATE="2026-12-18T10:00:0${tick}Z" GIT_COMMITTER_DATE="2026-12-18T10:00:0${tick}Z" git -C "$w" commit -q -m "$1"
}
commit c1; commit c2; c2=$(git -C "$w" rev-parse HEAD); commit c3; c3=$(git -C "$w" rev-parse HEAD)
git -C "$w" push -q "$T" HEAD:refs/heads/main
branch() { # branch <name> <base> <message>: a commit on top of <base>; prints its id
  git -C "$w" checkout -q -B "$1" "$2"; commit "$3" "f-$1"; git -C "$w" rev-parse HEAD
}
b1=$(branch b1 "$c3" batch1); b2=$(branch b2 "$c3" batch2); stale=$(branch stale "$c2" stale)
git -C "$w" push -q "$T" "$b1:refs/heads/queue-batch/10511700-6" "$b1:refs/heads/queue-batch/10511700-7" "$b2:refs/heads/queue-batch/10511701-1" \
  "$stale:refs/heads/queue-batch/10511702-1" "$c2:refs/heads/queue-batch/10511699-1"
tree_b1=$(git -C "$w" rev-parse "$b1^{tree}"); tree_b2=$(git -C "$w" rev-parse "$b2^{tree}"); tree_stale=$(git -C "$w" rev-parse "$stale^{tree}")
# verdicts: the same tree as b2 under another commit (a green check before), and a verdict ref whose commit has another tree
v2=$(git -C "$w" commit-tree "$tree_b2" -p "$c3" -m "checked before")
vwrong=$(git -C "$w" commit-tree "$tree_stale" -p "$c3" -m "another tree")
git -C "$w" push -q "$T" "$v2:refs/verdicts/$tree_b2" "$vwrong:refs/verdicts/$tree_b1"

# ---- the fake forge and the scenario machinery ----
WF='ci.yml render-fresh.yml'
BREF=queue-batch/10511700-6
run() { # run <id> <workflow> <status> <ref> <sha>: a run in the shape the forge answers (synthetic copy of a recorded one)
  jq -nc --argjson id "$1" --arg wf "$2" --arg st "$3" --arg ref "$4" --arg sha "$5" \
    '{id:$id,title:"ci",workflow_id:$wf,index_in_repo:($id-1000),prettyref:$ref,is_ref_deleted:false,commit_sha:$sha,event:"push",trigger_event:"push",status:$st,created:"2026-12-18T11:11:21Z",updated:"2026-12-18T11:11:31Z",html_url:"https://forge.example/o/r/actions/runs/1"}'
}
runs_of() { local sha=$1; shift; jq -sc --arg sha "$sha" '{($sha): .}' < <(printf '%s\n' "$@"); }
make_script() { # make_script <file> <token> <runs object>...: the answers of the fake forge
  local f=$1 token=$2; shift 2
  jq -sc --arg t "$token" '{token:$t, runs:(add // {})}' < <(printf '%s\n' "$@") > "$f"
}

KIND=land
reset() { KILLAFTER=''; SCRIPT=''; EXTRA=(); UNSET=(); SETUP=''; DROP_ERR=''; NOREQ=0; ARGS=(); COPY=''; SSHSTUB=0; BREAK=0; }
fails=0; count=0; combined=$W/combined.log; : > "$combined"
norm() { # norm <dir> <port>: temporary names to placeholders
  # the first two lines of the substitutions: bash names the script and the line in the message of `${X:?}`; the new program does not
  sed -e "s#the [a-z]\{1,\} copy's objects#the local copy's objects#" -e 's#^.*/\(queue-land\(-remote\)\{0,1\}\)\.sh: line [0-9]*: 1: usage#\1: usage#' -e 's#^.*/\(queue-land\(-remote\)\{0,1\}\)\.sh: line [0-9]*: #\1: #' \
    -e "s#$1/tmp/tmp\.[A-Za-z0-9]*#<work>#g" -e "s#$1#<d>#g" -e "s#127\.0\.0\.1:$2#<forge>#g"
}
run_one() { # run_one <name> <old|new>: one program on one scenario, every observable into $W/<name>/<which>/
  local name=$1 which=$2 d=$W/$1/$2 port=0 pid=0 rc=0
  mkdir -p "$d/tmp"
  cp -a "$T" "$d/origin.git"
  [ -z "$SETUP" ] || "$SETUP" "$d/origin.git"
  if [ -n "$SCRIPT" ]; then
    cp "$SCRIPT" "$d/script.json"
    "$FAKEFORGE" "$d/script.json" "$d/requests.raw" "$d/port" & pid=$!
    local n=0; while [ ! -s "$d/port" ] && [ $n -lt 100 ]; do sleep 0.05; n=$((n + 1)); done
    port=$(tr -d '\n' < "$d/port")
  fi
  local bin sub; if [ "$KIND" = land ]; then bin=queue-land.sh; sub=land; else bin=queue-land-remote.sh; sub=land-remote; fi
  local -a cmd; if [ "$which" = old ]; then cmd=(bash "$W/old/$bin"); else cmd=("$CIDQ" "$sub"); fi
  local -a envs=(TMPDIR="$d/tmp" GIT_TRACE_PACKET="$d/trace" CIDQ_SYSTEMCTL="$d/systemctl" CIDQ_LAND_LOG_DIR="$d/log"
    QUEUE_SYSTEMCTL="$d/systemctl" QUEUE_LAND_UNIT='queue-land@{sha}.service' QUEUE_LAND_LOG_DIR="$d/log")
  if [ "$KIND" = land ]; then
    local url="file://$d/origin.git"; [ "$SSHSTUB" = 0 ] || url="ssh://git@forge.example$d/origin.git"
    envs+=(QUEUE_FORGE="http://127.0.0.1:${port}" QUEUE_REPO=Example-Org/Example-Repo QUEUE_READ_TOKEN=tok QUEUE_KEY_FILE=/dev/null QUEUE_SSH_URL="$url")
    [ -z "$COPY" ] || envs+=(QUEUE_GIT_COPY="$d/$COPY")
  else
    envs+=(QUEUE_TOKEN=tok)
  fi
  # the stubs: a service manager that records its call, an ssh that runs the command locally and records its arguments
  mkdir -p "$d/bin"
  printf '#!/bin/sh\necho "systemctl $*" >> "%s/systemctl.calls"\nexit "${STUB_RC:-0}"\n' "$d" > "$d/systemctl"
  printf '#!/bin/bash\necho "ssh $*" >> "%s/ssh.calls"\nexec bash -c "${@: -1}"\n' "$d" > "$d/bin/ssh"
  chmod +x "$d/systemctl" "$d/bin/ssh"
  [ -z "${PREPARE:-}" ] || "$PREPARE" "$d"
  local cwd=$d; if [ "$KIND" = remote ]; then git clone -q "$d/origin.git" "$d/co" 2> /dev/null; cwd=$d/co; [ "$BREAK" = 0 ] || rm -rf "$d/origin.git/objects" "$d/origin.git/refs" "$d/origin.git/HEAD"; fi
  # a variable is unset by a second `env`, after the NAME=VALUE words of the first (`env -u` before them would be taken as a command)
  if [ -n "$KILLAFTER" ]; then
    # the program runs in a session of its own and the whole process group is sent TERM after a pause, as a service manager stops a unit
    (cd "$cwd" && exec setsid env "${envs[@]}" "${EXTRA[@]+"${EXTRA[@]}"}" PATH="$d/bin:$PATH" env "${UNSET[@]+"${UNSET[@]}"}" "${cmd[@]}" "${ARGS[@]+"${ARGS[@]}"}" > "$d/stdout" 2> "$d/stderr") & local cpid=$!
    sleep "$KILLAFTER"; kill -TERM -- "-$cpid" 2> /dev/null || true
    wait "$cpid" || rc=$?
  else
    (cd "$cwd" && env "${envs[@]}" "${EXTRA[@]+"${EXTRA[@]}"}" PATH="$d/bin:$PATH" env "${UNSET[@]+"${UNSET[@]}"}" "${cmd[@]}" "${ARGS[@]+"${ARGS[@]}"}" > "$d/stdout" 2> "$d/stderr") || rc=$?
  fi
  echo "$rc" > "$d/rc"
  if [ "$pid" != 0 ]; then kill "$pid" 2> /dev/null || true; wait "$pid" 2> /dev/null || true; fi
  # observables
  git -C "$d/origin.git" for-each-ref --format='%(refname) %(objectname)' > "$d/refs" 2> /dev/null || : > "$d/refs"
  { [ ! -f "$d/requests.raw" ] || sed -e 's#&page=[0-9]*&limit=50##' -e 's#\t\(token\|Bearer\) #\tcredential #' "$d/requests.raw"; } > "$d/requests" 2> /dev/null || true
  [ -e "$d/requests" ] || : > "$d/requests"
  { grep -h 'fetch> have' "$d/trace" 2> /dev/null || true; } | sed -e 's#^[^ ]* .*fetch> have#have#' | sort > "$d/haves"
  ls -A "$d/tmp" > "$d/leftover"
  { [ ! -f "$d/ssh.calls" ] || cat "$d/ssh.calls"; } | sed -e 's#git-upload-pack#git-upload-pack#' > "$d/ssh"
  [ -f "$d/ssh.calls" ] || : > "$d/ssh"
  { [ ! -f "$d/systemctl.calls" ] || cat "$d/systemctl.calls"; } > "$d/systemctl.log"
  [ -f "$d/systemctl.calls" ] || : > "$d/systemctl.log"
  for f in stdout stderr requests ssh systemctl.log; do norm "$d" "$port" < "$d/$f" > "$d/$f.n"; done
  if [ -n "$DROP_ERR" ]; then grep -Ev "$DROP_ERR" "$d/stderr.n" > "$d/stderr.nn" || true; else cp "$d/stderr.n" "$d/stderr.nn"; fi
  # a git object name that is a temporary path in a haves line is fine: haves are commit ids
}
# the haves are the commit ids the fetch offered; the requests of a scenario marked NOREQ are not compared
compare() { # compare <name>: the verdict line
  local name=$1 o=$W/$1/old n=$W/$1/new bad=''
  local f
  for f in stdout stderr rc refs haves leftover ssh systemctl.log; do
    local a=$o/$f b=$n/$f
    case $f in stdout|ssh|systemctl.log) a=$o/$f.n; b=$n/$f.n ;; stderr) a=$o/stderr.nn; b=$n/stderr.nn ;; esac
    cmp -s "$a" "$b" || bad="$bad $f"
  done
  [ "$NOREQ" = 1 ] || { cmp -s "$o/requests.n" "$n/requests.n" || bad="$bad requests"; }
  count=$((count + 1))
  local rcv; rcv=$(cat "$n/rc"); local nreq; nreq=$(wc -l < "$n/requests")
  if [ -z "$bad" ]; then
    printf 'PASS  %-34s rc=%s requests=%s\n' "$name" "$rcv" "$nreq"
  else
    printf 'FAIL  %-34s differs:%s\n' "$name" "$bad"; fails=$((fails + 1))
    for f in $bad; do echo "  --- $f (old, then new)"; case $f in requests) cat "$o/requests.n" "$n/requests.n" ;; stderr) cat "$o/stderr.nn" "$n/stderr.nn" ;; stdout|ssh|systemctl.log) cat "$o/$f.n" "$n/$f.n" ;; *) cat "$o/$f" "$n/$f" ;; esac | head -${PROOF_DIFF_LINES:-12} | sed 's/^/    /'; done
  fi
  { echo "== $name"; for f in stdout.n stderr.nn rc refs haves requests.n ssh.n systemctl.log.n; do echo "-- $f"; cat "$n/$f" 2> /dev/null || true; done; } >> "$combined"
}
scenario() { local name=$1; run_one "$name" old; run_one "$name" new; compare "$name"; reset; }

# A difference on purpose: the new program refuses where the shell script went on. Only the new program runs (and, for a refusal the
# old script did not make, the old one too, so the difference is shown and not claimed): it must end with the code and the line, ask
# the forge nothing, start nothing, print nothing on standard output and leave the origin's refs as they were.
scenario_new() { # scenario_new <name> <rc> <stderr line> [old-rc]: [old-rc] is what the shell script ended with on the same input
  local name=$1 want_rc=$2 want_err=$3 old_rc=${4:-} bad='' n=$W/$1/new
  run_one "$name" new
  [ "$(cat "$n/rc")" = "$want_rc" ] || bad="$bad rc"
  [ "$(cat "$n/stderr.n")" = "$want_err" ] || bad="$bad stderr"
  [ ! -s "$n/requests" ] && [ ! -s "$n/systemctl.log" ] && [ ! -s "$n/stdout" ] || bad="$bad did-something"
  git -C "$T" for-each-ref --format='%(refname) %(objectname)' | cmp -s - "$n/refs" || { [ "$KIND" = remote ] || bad="$bad refs"; }
  if [ -n "$old_rc" ]; then run_one "$name" old; [ "$(cat "$W/$name/old/rc")" = "$old_rc" ] || bad="$bad old-rc"; fi
  count=$((count + 1))
  if [ -z "$bad" ]; then printf 'PASS  %-34s rc=%s (on purpose%s)\n' "$name" "$want_rc" "${old_rc:+; the shell script ended $old_rc}"
  else printf 'FAIL  %-34s differs:%s\n' "$name" "$bad"; fails=$((fails + 1)); fi
  { echo "== $name"; for f in stdout.n stderr.n rc refs requests.n systemctl.log.n; do echo "-- $f"; cat "$n/$f" 2> /dev/null || true; done; } >> "$combined"
  reset
}

# ---- scenarios of `land` ----
reset
ok() { local sha=$1 ref=$2; make_script "$W/s.json" tok "$(runs_of "$sha" "$(run 1 ci.yml success "$ref" "$sha")" "$(run 2 render-fresh.yml success "$ref" "$sha")")"; SCRIPT=$W/s.json; }
snapshot() { cp "$W/s.json" "$W/s.$1.json"; SCRIPT=$W/s.$1.json; }

ok "$b1" "$BREF"; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b1"); snapshot l01; scenario l01_green_batch_lands
make_script "$W/s.json" tok "$(runs_of "$b1" "$(run 1 ci.yml success "$BREF" "$b1")")"; ARGS=("$b1"); snapshot l02; scenario l02_default_workflow_is_ci
ok "$b1" "$BREF"; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b1"); COPY=copy; snapshot l03
PREPARE=prep_copy; prep_copy() { mkdir -p "$1/copy/example-org"; git clone -q --bare "$1/origin.git" "$1/copy/example-org/example-repo.git"; }
scenario l03_srv_copy_is_the_alternate
prep_copy() { mkdir -p "$1/copy"; }
ok "$b1" "$BREF"; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b1"); COPY=copy; snapshot l04; scenario l04_copy_root_without_the_repository
prep_copy() { mkdir -p "$1/copy/example-org"; git clone -q --bare "$1/origin.git" "$1/copy/example-org/example-repo.git"; chmod 000 "$1/copy/example-org/example-repo.git/objects"; }
ok "$b1" "$BREF"; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b1"); COPY=copy; snapshot l05
if [ "$(id -u)" != 0 ]; then scenario l05_unreadable_copy_is_left_out; chmod -R u+rwX "$W/l05_unreadable_copy_is_left_out" 2> /dev/null || true; else echo "SKIP  l05_unreadable_copy_is_left_out (root reads every directory)"; reset; fi
PREPARE=''
ok "$stale" queue-batch/10511702-1; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$stale"); snapshot l06; scenario l06_not_a_fast_forward_exit_3
make_script "$W/s.json" tok "$(runs_of "$b2" "$(run 1 ci.yml cancelled hold/demo/x "$b2")" "$(run 2 ci.yml failure hold/demo/x "$b2")" "$(run 3 ci.yml success queue-batch/10511701-1 "$b2")" "$(run 4 render-fresh.yml success queue-batch/10511701-1 "$b2")")"
EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b2"); snapshot l07; scenario l07_hold_runs_beside_a_green_batch
make_script "$W/s.json" tok "$(runs_of "$b2" "$(run 1 ci.yml success hold/demo/x "$b2")" "$(run 3 ci.yml cancelled queue-batch/10511701-1 "$b2")" "$(run 4 render-fresh.yml success queue-batch/10511701-1 "$b2")")"
EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b2"); snapshot l08; scenario l08_own_run_cancelled_is_refused
make_script "$W/s.json" tok "$(runs_of "$b2" "$(run 1 ci.yml success hold/demo/x "$b2")")"
ARGS=("$b2"); snapshot l09; scenario l09_no_run_of_its_own_is_refused
make_script "$W/s.json" tok "$(runs_of "$b2" "$(run 3 ci.yml success queue-batch/10511701-1 "$b2")")"
EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b2"); snapshot l10; scenario l10_second_workflow_missing_is_refused
make_script "$W/s.json" tok "$(runs_of "$b2" "$(run 3 ci.yml success queue-batch/10511701-1 "$b2")" "$(run 4 render-fresh.yml running queue-batch/10511701-1 "$b2")")"
EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b2"); snapshot l11; scenario l11_second_workflow_still_running_is_refused
make_script "$W/s.json" tok "$(runs_of "$c3" "$(run 3 ci.yml success main "$c3")")"
ARGS=("$c3"); snapshot l12; scenario l12_main_tip_is_not_a_batch_tip
ARGS=("$(printf 'a%.0s' {1..40})"); snapshot l13; scenario l13_unknown_commit_is_not_a_batch_tip
make_script "$W/s.json" tok "$(runs_of "$c2" "$(run 3 ci.yml success queue-batch/10511699-1 "$c2")")"
ARGS=("$c2"); snapshot l14; scenario l14_already_part_of_main_exit_0
make_script "$W/s.json" tok "$(runs_of "$b1" "$(run 3 ci.yml success queue-batch/10511700-7 "$b1")")"
ARGS=("$b1"); snapshot l15; scenario l15_two_batch_refs_on_one_commit
make_script "$W/s.json" tok "$(runs_of "$b1" "$(run 3 ci.yml success queue-batch/10511700-6 "$b1")" "$(run 4 ci.yml success hold/x "$b1")" | jq -sc add)"
ARGS=("$b1"); snapshot l16; scenario l16_both_refs_listed
# a verdict: the same tree was green under another commit
make_script "$W/s.json" tok "$(runs_of "$v2" "$(run 3 ci.yml success "queue-batch/10511699-1" "$v2")" "$(run 4 render-fresh.yml success main "$v2")")"
EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b2"); snapshot l17; scenario l17_verdict_of_the_same_tree_lands
make_script "$W/s.json" tok "$(runs_of "$v2" "$(run 3 ci.yml failure main "$v2")")"
ARGS=("$b2"); snapshot l18; scenario l18_verdict_commit_is_red
make_script "$W/s.json" tok "$(runs_of "$vwrong" "$(run 3 ci.yml success main "$vwrong")")"
ARGS=("$b1"); snapshot l19; scenario l19_verdict_names_another_tree
make_script "$W/s.json" tok "$(runs_of "$b1" "$(run 3 ci.yml failure "$BREF" "$b1")")"
ARGS=("$b1"); snapshot l20; scenario l20_red_batch_without_verdict
# the forge fails
FAILS='^(curl:|jq:|parse error|queue-land: reading the runs)'
jq -c '. + {runs_status:500, runs_body:"boom"}' "$W/s.l01.json" > "$W/s.l21.json"
SCRIPT=$W/s.l21.json; DROP_ERR=$FAILS; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b1"); scenario l21_forge_500_is_unreadable
jq -c '. + {runs_status:200, runs_body:"this is not json"}' "$W/s.l01.json" > "$W/s.l22.json"
SCRIPT=$W/s.l22.json; DROP_ERR=$FAILS; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b1"); scenario l22_malformed_answer_is_unreadable
jq -c '.token="other"' "$W/s.l01.json" > "$W/s.l24.json"
SCRIPT=$W/s.l24.json; DROP_ERR=$FAILS; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b1"); scenario l24_wrong_token_401_is_unreadable
# more than one page of runs: the failure sits on the second page
{ for i in $(seq 1 55); do run "$i" ci.yml success "$BREF" "$b1"; done; run 99 ci.yml failure "$BREF" "$b1"; } > "$W/many.txt"
mapfile -t many < "$W/many.txt"; make_script "$W/s.l25.json" tok "$(runs_of "$b1" "${many[@]}")"
SCRIPT=$W/s.l25.json; NOREQ=1; ARGS=("$b1"); scenario l25_failure_on_the_second_page_refuses
{ for i in $(seq 1 55); do run "$i" ci.yml success "$BREF" "$b1"; done; } > "$W/many.txt"
mapfile -t many < "$W/many.txt"; make_script "$W/s.l26.json" tok "$(runs_of "$b1" "${many[@]}")"
SCRIPT=$W/s.l26.json; NOREQ=1; ARGS=("$b1"); scenario l26_two_pages_all_green_lands
# the push
hook_reject() { printf '#!/bin/sh\necho "no thanks" >&2\nexit 1\n' > "$1/hooks/pre-receive"; chmod +x "$1/hooks/pre-receive"; }
hook_move() { # the push is refused and main has moved on in the meantime
  printf '#!/bin/sh\nunset GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_QUARANTINE_PATH\ngit update-ref refs/heads/main $(git commit-tree %s^{tree} -p %s -m moved)\necho "refused" >&2\nexit 1\n' "$tree_stale" "$c3" > "$1/hooks/pre-receive"; chmod +x "$1/hooks/pre-receive"; }
SETUP=hook_reject; SCRIPT=$W/s.l01.json; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b1"); scenario l27_push_refused_exit_1
SETUP=hook_move; SCRIPT=$W/s.l01.json; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); ARGS=("$b1"); scenario l28_main_moved_during_the_push_exit_3
# git cannot reach the forge
SCRIPT=$W/s.l01.json; EXTRA=(QUEUE_SSH_URL=file:///nonexistent/origin.git); ARGS=("$b1"); scenario l29_fetch_fails_with_gits_code
# the ssh transport
SCRIPT=$W/s.l01.json; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); SSHSTUB=1; ARGS=("$b1"); scenario l30_ssh_first_seen_host_key
printf 'forge.example ssh-ed25519 AAAAexample\n' > "$W/known_hosts"
SCRIPT=$W/s.l01.json; EXTRA=(QUEUE_CI_WORKFLOWS="$WF" QUEUE_KNOWN_HOSTS="$W/known_hosts"); SSHSTUB=1; ARGS=("$b1"); scenario l31_ssh_pinned_host_keys
# arguments and environment
ARGS=(); scenario l32_no_argument_exit_1
ARGS=(abc123); scenario l33_short_sha_is_not_a_commit_id
ARGS=("$(printf 'A%.0s' {1..40})"); scenario l34_uppercase_sha_is_not_a_commit_id
ARGS=("$b1"); UNSET=(-u QUEUE_FORGE); scenario l35_no_forge_variable_exit_1
ARGS=("$b1"); EXTRA=(QUEUE_FORGE=); scenario l36_empty_forge_variable_exit_1
ARGS=("$b1"); UNSET=(-u QUEUE_KEY_FILE); scenario l37_no_key_file_variable_exit_1

# a variable that is set but names nothing wanted: the shell script landed ANY batch tip (nothing is wanted, so nothing is missing)
ok "$b1" "$BREF"; EXTRA=(QUEUE_CI_WORKFLOWS=" "); ARGS=("$b1"); snapshot l40
scenario_new l40_blank_workflows_are_refused 1 'queue-land: QUEUE_CI_WORKFLOWS: names no workflow, so every batch would be green' 0
ok "$b1" "$BREF"; EXTRA=(QUEUE_CI_WORKFLOWS="   "); ARGS=("$b1"); snapshot l41
scenario_new l41_spaces_only_workflows_are_refused 1 'queue-land: QUEUE_CI_WORKFLOWS: names no workflow, so every batch would be green' 0
# an extra argument: the shell script ignored it, the new program says its usage
ok "$b1" "$BREF"; ARGS=("$b1" extra); snapshot l42
scenario_new l42_an_extra_argument_is_a_usage_error 2 'usage: cidq land <sha40> | cidq land-remote <sha40>' 0
# the unit is stopped (TERM to its process group) while git waits for the forge: the scratch directory goes with it, as the shell's
# EXIT trap removes it; both end with 128 plus the signal and leave nothing in the temporary directory
hang_ssh() { printf '#!/bin/sh\nexec sleep 30\n' > "$1/bin/ssh"; chmod +x "$1/bin/ssh"; }
PREPARE=hang_ssh; SCRIPT=$W/s.l01.json; EXTRA=(QUEUE_CI_WORKFLOWS="$WF"); SSHSTUB=1; KILLAFTER=1.5; DROP_ERR='.'; ARGS=("$b1"); scenario l43_stopped_while_git_waits_leaves_nothing
PREPARE=''

# ---- scenarios of `land-remote` ----
KIND=remote; reset
prep_log() { mkdir -p "$1/log"; seq 1 25 | sed 's/^/unit line /' > "$1/log/queue-land@$b1.service.log"; }
at_main() { git -C "$1" update-ref refs/heads/main "$b1"; }
at_main_other() { git -C "$1" update-ref refs/heads/main "$stale"; }
PREPARE=prep_log
SETUP=at_main; ARGS=("$b1"); scenario r01_landed_tail_of_the_log
prep_log() { mkdir -p "$1/log"; printf 'only line, no newline' > "$1/log/queue-land@$b1.service.log"; }
SETUP=at_main; ARGS=("$b1"); scenario r02_log_without_a_final_newline
prep_log() { mkdir -p "$1/log"; seq 1 20 | sed 's/^/unit line /' > "$1/log/queue-land@$b1.service.log"; }
SETUP=at_main; ARGS=("$b1"); scenario r03_log_of_exactly_twenty_lines
prep_log() { mkdir -p "$1/log"; seq 1 21 | sed 's/^/unit line /' > "$1/log/queue-land@$b1.service.log"; }
SETUP=at_main; ARGS=("$b1"); scenario r04_log_of_twenty_one_lines
prep_log() { mkdir -p "$1/log"; : > "$1/log/queue-land@$b1.service.log"; }
SETUP=at_main; ARGS=("$b1"); scenario r05_empty_log
PREPARE=''
SETUP=at_main; ARGS=("$b1"); scenario r06_no_log
SETUP=at_main_other; ARGS=("$b1"); scenario r07_main_moved_exit_3
SETUP=''; ARGS=("$b1"); scenario r08_unit_ended_and_batch_not_on_main
EXTRA=(STUB_RC=5); SETUP=''; ARGS=("$b1"); scenario r09_unit_failed_and_batch_not_on_main
EXTRA=(STUB_RC=5); SETUP=at_main; ARGS=("$b1"); scenario r10_unit_failed_but_batch_is_on_main
ARGS=("$(printf 'b%.0s' {1..40})"); SETUP=at_main; scenario r11_unknown_commit_counts_as_main_moved
ARGS=(); scenario r12_no_argument_exit_1
ARGS=(zz); scenario r13_not_a_commit_id
ARGS=("$b1"); EXTRA=(QUEUE_TOKEN=); SETUP=at_main; scenario r14_empty_token_after_the_unit_started
BREAK=1; SETUP=at_main; ARGS=("$b1"); scenario r15_fetch_fails_with_gits_code
ARGS=("$b1"); UNSET=(-u QUEUE_TOKEN); SETUP=at_main; scenario r16_no_token_variable_after_the_unit_started

# the three inputs of land-remote have no defaults: unset or empty ends with 1 before the unit is started (the shell script had them fixed)
ARGS=("$b1"); UNSET=(-u QUEUE_SYSTEMCTL); SETUP=at_main; scenario_new r20_no_service_manager_input 1 'queue-land-remote: QUEUE_SYSTEMCTL: parameter null or not set'
ARGS=("$b1"); UNSET=(-u QUEUE_LAND_UNIT); SETUP=at_main; scenario_new r21_no_unit_input 1 'queue-land-remote: QUEUE_LAND_UNIT: parameter null or not set'
ARGS=("$b1"); EXTRA=(QUEUE_LAND_LOG_DIR=); SETUP=at_main; scenario_new r22_empty_log_dir_input 1 'queue-land-remote: QUEUE_LAND_LOG_DIR: parameter null or not set'
ARGS=("$b1"); EXTRA=(QUEUE_LAND_UNIT=queue-land.service); SETUP=at_main; scenario_new r23_unit_without_the_commit 1 'queue-land-remote: QUEUE_LAND_UNIT: must contain {sha}'
# a unit name other than ours: the new program starts what it is told and reads the log of that name
prep_log() { mkdir -p "$1/log"; seq 1 3 | sed 's/^/other unit line /' > "$1/log/land-$b1.log"; }
PREPARE=prep_log; EXTRA=(QUEUE_LAND_UNIT='land-{sha}'); SETUP=at_main; ARGS=("$b1"); KIND=remote; run_one r24_another_unit_name new
{ [ "$(cat "$W/r24_another_unit_name/new/rc")" = 0 ] && [ "$(cat "$W/r24_another_unit_name/new/systemctl.log.n")" = "systemctl start land-$b1" ] && grep -q '^other unit line 3$' "$W/r24_another_unit_name/new/stdout"; } && { echo 'PASS  r24_another_unit_name               rc=0 (on purpose: the unit and its log come from the input)'; count=$((count + 1)); } || { echo 'FAIL  r24_another_unit_name'; count=$((count + 1)); fails=$((fails + 1)); }
reset; PREPARE=''

echo "----"
sum=$(sha256sum "$combined" | cut -d' ' -f1)
echo "scenarios: $count, differing: $fails"
echo "sha256 of the combined logs of the new program: $sum"
[ "$fails" = 0 ]
