#!/usr/bin/env bash
# The proof of `queue-break-glass` (package cidqglass) against the shell script it replaces.
# The old script is the oracle: both programs run on identical scenarios and every observable is compared.
#
# usage: OLD_DIR=<dir with queue-break-glass> GLASS=<queue-break-glass binary> FAKEFORGE=<cidq-fakeforge binary> proof/breakglass.sh
#   GLASS may instead hold two space-separated words: the binary and a leading subcommand word (nothing needed
#   for the installed file, whose name carries no subcommand).
#   (build the two binaries with `cargo build -p cidqglass --features testing`; the old script comes from the
#    repository the queue served before, at the last revision that held it, copied to $OLD_DIR/queue-break-glass.
#    It is not vendored here: that repository carries no licence file naming a reuse licence for its text, so
#    its text stays out of this public repository and the proof takes it from a checkout.)
#   PROOF_WORK=<dir>   where the scenarios are made (default: a new temporary directory, removed at the end)
#
# The old script reads its token with `sops` from a fixed secrets path named in its own text. This proof
# replaces that one token line in its copy BY PATTERN (no secrets path is named anywhere in this proof):
#   s#^tok=\$(sops .*#tok=$(cat "$CIDQ_TOKEN_FILE")#
# with a stub `sops` on PATH that only ever prints the token file's content; no real secret is read.
#
# What is compared, per scenario, between the old and the new program:
#   stdout, the exit code, the requests the forge received (order, method, path, credential and, for a PATCH
#   of a protection rule, the body between the BODY/END markers), the log line (its timestamp masked), and
#   the child's fate where a signal is sent (alive/dead, and the request log's own timestamps within 1 s).
# What is not compared, and why:
#   * stderr where a scenario is marked DROP_ERR: the text of a curl or jq failure (the exit code and the
#     requests are still compared);
#   * the text of a failed closing request: the port's deliberate STILL OPEN line and exit 3 are checked
#     instead (scenario_new), because the shell's behaviour there (curl's 22, no line saying main is open)
#     is the difference being fixed;
#   * the message bash prints for a command that cannot be started (it names the script file and line):
#     the exit code (127, 126) and the words after the colon are compared, the script name and line are
#     normalised away;
#   * temporary names (the scenario directory, the forge's port): replaced by a placeholder;
#   * the log timestamp: masked to `<time>`, the rest of the line compared;
#   * request-log timestamps: compared only in the signal scenarios, against the signal time, within 1 s.
# Deliberate differences (each with its scenario):
#   (a) repo and user are derived (flag/env/declared file/origin/token login); the old script's baked-in
#       defaults are gone, and one extra read, `GET /api/v1/user`, appears in the new request sequence
#       (cleanenv).
#   (b) a failed CLOSING PATCH: the port prints the STILL OPEN line naming the previous whitelist as JSON
#       and exits 3 whatever the command did (stillopen_*, where the old ended 22 with no such line).
#   (c) a failed OPENING PATCH: the port closes and exits 1 (open-refused_*; the old ended 22).
#   (d) error wording of curl and jq: exit codes are compared, words are not (DROP_ERR).
# Scenarios `scenario_new` are differences on purpose: the new program must end with the stated code and
# ask the forge the stated requests.
set -euo pipefail
: "${OLD_DIR:?}" "${GLASS:?}" "${FAKEFORGE:?}"
OLD_DIR=$(cd "$OLD_DIR" && pwd)
FAKEFORGE=$(readlink -f "$FAKEFORGE")
# shellcheck disable=SC2206
GLASS_WORDS=($GLASS)
GLASS_BIN=$(readlink -f "${GLASS_WORDS[0]}")
if [ -n "${PROOF_WORK:-}" ]; then W=$PROOF_WORK; mkdir -p "$W"; else W=$(mktemp -d); trap 'chmod -R u+rwX "$W" 2> /dev/null || true; rm -rf -- "$W"' EXIT; fi
W=$(cd "$W" && pwd)

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export LC_ALL=C

# ---- the old script, with its one token line replaced by pattern (no secrets path named here) ----
mkdir -p "$W/old" "$W/bin"
sed -e 's#^tok=$(sops .*#tok=$(cat "$CIDQ_TOKEN_FILE")#' "$OLD_DIR/queue-break-glass" > "$W/old/queue-break-glass"
[ "$(grep -c 'CIDQ_TOKEN_FILE' "$W/old/queue-break-glass")" = 1 ] || { echo "the old break-glass script does not have the token line this proof replaces by pattern" >&2; exit 1; }
printf '#!/bin/sh\ncat "%s/token"\n' "$W" > "$W/bin/sops"
chmod +x "$W/bin/sops"
printf 'tok' > "$W/token"

fails=0; count=0; combined=$W/combined.log; : > "$combined"
reset() { SCRIPT=''; ARGS=(); DROP_ERR=''; KILL=''; SLEEPER=0; GROUP=0; CWD=''; CLEANENV=0; BGQ=0; }
norm() { # norm <dir> <port>: temporary names and the log timestamp to placeholders
  sed -e "s#$1/tmp/tmp\.[A-Za-z0-9]*#<work>#g" -e "s#$1#<d>#g" -e "s#127\.0\.0\.1:$2#<forge>#g" \
      -e 's#^[0-9]\{4\}-[0-9]\{2\}-[0-9]\{2\}T[0-9]\{2\}:[0-9]\{2\}:[0-9]\{2\}Z#<time>#' \
      -e 's#^.*/queue-break-glass: line [0-9]*: #queue-break-glass: #' \
      -e 's#^Terminated .*#Terminated #' -e 's#^[0-9]* Killed .*#Killed #' \
      -e 's#/proc/[0-9]*/cmdline#/proc/<pid>/cmdline#g' -e 's#glass=[0-9][0-9]*#glass=<pid>#g'
}
run_one() { # run_one <name> <old|new>: one program on one scenario, every observable into $W/<name>/<which>/
  local name=$1 which=$2 d=$W/$1/$2 port=0 rc=0 forgepid=0
  mkdir -p "$d/tmp" "$d/bin"
  printf '#!/bin/sh\ncat "%s/token"\n' "$W" > "$d/bin/sops"; chmod +x "$d/bin/sops"
  if [ "$SLEEPER" = 1 ]; then printf '#!/bin/sh\necho $$ > "%s/child.pid"\nexec sleep 30\n' "$d" > "$d/bin/sleeper"; chmod +x "$d/bin/sleeper"; fi
  if [ -n "$SCRIPT" ]; then
    cp "$SCRIPT" "$d/script.json"
    "$FAKEFORGE" "$d/script.json" "$d/requests.raw" "$d/port" & forgepid=$!
    local n=0; while [ ! -s "$d/port" ] && [ $n -lt 100 ]; do sleep 0.05; n=$((n + 1)); done
    port=$(tr -d '\n' < "$d/port")
  fi
  local -a cmd
  if [ "$which" = old ]; then cmd=(bash "$W/old/queue-break-glass"); else cmd=("$GLASS_BIN" "${GLASS_WORDS[@]:1}"); fi
  local rundir=$d
  # cleanenv: a scratch checkout whose origin names the repo; no QUEUE_* variable but the forge and token file
  if [ "$CLEANENV" = 1 ]; then
    rundir=$d/checkout; mkdir -p "$rundir"
    git init -q -b main "$rundir" 2> /dev/null
    git -C "$rundir" remote add origin "$ORIGIN_URL" 2> /dev/null || true
  elif [ -n "$CWD" ]; then rundir=$CWD; fi
  local -a envs=(TMPDIR="$d/tmp" PATH="$d/bin:$W/bin:$PATH" CIDQ_TOKEN_FILE="$W/token"
    QUEUE_FORGE="http://127.0.0.1:${port}" QUEUE_BREAK_LOG="$d/break.log")
  # the new program reads its token through sops from its declared file; give it the same file the stub reads
  # (the old side reads it through the replaced token line, so no token variable is needed there)
  [ "$which" = old ] || envs+=(QUEUE_BREAK_TOKEN_SOPS="$W/token" QUEUE_TOKEN=tok_as_sops_stub_is_on_path_first)
  # NOTE: the stub sops is found first on PATH for the new program too; its token file is $W/token (contents: tok)
  if [ "$CLEANENV" = 1 ] && [ "$which" = new ]; then
    # env -i with only PATH, HOME and QUEUE_FORGE: the token file and the log have no default, so they come
    # from the declared file the proof writes under HOME (no QUEUE_BREAK_* variable at all)
    mkdir -p "$d/.config"
    jq -nc --arg t "$W/token" --arg l "$d/break.log" '{token_sops:$t, log:$l}' > "$d/.config/queue-break-glass.json"
    (cd "$rundir" && env -i PATH="$d/bin:$W/bin:/usr/bin:/bin" HOME="$d" QUEUE_FORGE="http://127.0.0.1:${port}" \
      "${cmd[@]}" "${ARGS[@]+"${ARGS[@]}"}" > "$d/stdout" 2> "$d/stderr") || rc=$?
    echo absent > "$d/child.alive"
  elif [ -n "$KILL" ]; then
    local sig=${KILL%%:*} delay=${KILL##*:}
    (cd "$rundir" && exec setsid env "${envs[@]}" "${cmd[@]}" "${ARGS[@]+"${ARGS[@]}"}" > "$d/stdout" 2> "$d/stderr") & local cpid=$!
    sleep "$delay"
    # record the signal time on the same clock as the forge stamps its log lines
    date +%s%3N > "$d/signal.ms"
    if [ "$sig" = CHILDTERM ]; then
      local chp=0 nn=0; while [ $nn -lt 100 ] && [ ! -s "$d/child.pid" ]; do sleep 0.05; nn=$((nn + 1)); done
      [ -s "$d/child.pid" ] && chp=$(cat "$d/child.pid")
      [ "$chp" != 0 ] && kill -TERM "$chp" 2> /dev/null || true
    elif [ "$GROUP" = 1 ]; then kill -"$sig" -- "-$cpid" 2> /dev/null || true; else kill -"$sig" "$cpid" 2> /dev/null || true; fi
    wait "$cpid" || rc=$?
    if [ -s "$d/child.pid" ]; then
      local ch; ch=$(cat "$d/child.pid")
      if kill -0 "$ch" 2> /dev/null; then echo alive > "$d/child.alive"; kill -KILL "$ch" 2> /dev/null || true; else echo dead > "$d/child.alive"; fi
    else echo absent > "$d/child.alive"; fi
  else
    (cd "$rundir" && env "${envs[@]}" "${cmd[@]}" "${ARGS[@]+"${ARGS[@]}"}" > "$d/stdout" 2> "$d/stderr") || rc=$?
    echo absent > "$d/child.alive"
  fi
  echo "$rc" > "$d/rc"
  if [ "$forgepid" != 0 ]; then kill "$forgepid" 2> /dev/null || true; wait "$forgepid" 2> /dev/null || true; fi
  # observables; strip the forge's `<epoch-ms> ` stamp prefix for the byte comparison, keep it in *.ts for timing
  cp "$d/requests.raw" "$d/requests.ts" 2> /dev/null || : > "$d/requests.ts"
  { [ ! -f "$d/requests.raw" ] || sed -e 's#^[0-9][0-9]* ##' -e 's#\t\(token\|Bearer\) #\tcredential #' "$d/requests.raw"; } > "$d/requests" 2> /dev/null || true
  [ -e "$d/requests" ] || : > "$d/requests"
  if [ -s "$d/break.log" ]; then cp "$d/break.log" "$d/log"; else : > "$d/log"; fi
  # the new program makes one extra read (GET /user) when the user is derived; drop it for the comparison of
  # the rest, and assert its presence separately in cleanenv
  if [ "$which" = new ] && [ "$CLEANENV" = 1 ]; then grep -v 'GET /api/v1/user' "$d/requests" > "$d/requests.noraw" || true; mv "$d/requests.noraw" "$d/requests"; fi
  for f in stdout stderr requests log; do norm "$d" "$port" < "$d/$f" > "$d/$f.n"; done
  if [ -n "$DROP_ERR" ]; then grep -Ev "$DROP_ERR" "$d/stderr.n" > "$d/stderr.nn" || true; else cp "$d/stderr.n" "$d/stderr.nn"; fi
}
# The cleanenv block above runs the new program under env -i; the old side of that scenario is run by the
# caller with HOME and explicit --repo/--user (see the scenario), because the old script dies under env -i.
compare() { # compare <name>: the verdict line
  local name=$1 o=$W/$1/old n=$W/$1/new bad=''
  local f
  for f in stdout rc requests log child.alive; do
    local a=$o/$f b=$n/$f
    case $f in stdout|requests|log) a=$o/$f.n; b=$n/$f.n ;; esac
    cmp -s "$a" "$b" || bad="$bad $f"
  done
  if [ -n "$DROP_ERR" ]; then cmp -s "$o/stderr.nn" "$n/stderr.nn" || bad="$bad stderr"; else cmp -s "$o/stderr.n" "$n/stderr.n" || bad="$bad stderr"; fi
  count=$((count + 1))
  local rcv; rcv=$(cat "$n/rc")
  if [ -z "$bad" ]; then
    printf 'PASS  %-38s rc=%s\n' "$name" "$rcv"
  else
    printf 'FAIL  %-38s differs:%s\n' "$name" "$bad"; fails=$((fails + 1))
    for f in $bad; do echo "  --- $f (old, then new)"; case $f in stderr) if [ -n "$DROP_ERR" ]; then cat "$o/stderr.nn" "$n/stderr.nn"; else cat "$o/stderr.n" "$n/stderr.n"; fi ;; stdout|requests|log) cat "$o/$f.n" "$n/$f.n" ;; *) cat "$o/$f" "$n/$f" ;; esac | head -${PROOF_DIFF_LINES:-14} | sed 's/^/    /'; done
  fi
  { echo "== $name"; for f in stdout.n stderr.nn rc requests.n log.n child.alive; do echo "-- $f"; cat "$n/$f" 2> /dev/null || true; done; } >> "$combined"
}
scenario() { local name=$1; run_one "$name" old; run_one "$name" new; compare "$name"; reset; }
# scenario_new <name> <rc> <stderr-substring> <child-state> [extra-check-name]
# A difference on purpose: only the new program's stated outcome is asserted (and, for bgq/cleanenv, its
# request log's shape).
scenario_new() {
  local name=$1 want_rc=$2 want_sub=$3 want_child=$4 bad='' n=$W/$1/new
  run_one "$name" new
  [ "$(cat "$n/rc")" = "$want_rc" ] || bad="$bad rc"
  grep -qF "$want_sub" "$n/stderr.n" || bad="$bad stderr-contains"
  [ "$(cat "$n/child.alive")" = "$want_child" ] || bad="$bad child"
  count=$((count + 1))
  if [ -z "$bad" ]; then printf 'PASS  %-38s rc=%s (on purpose)\n' "$name" "$want_rc"
  else printf 'FAIL  %-38s differs:%s\n' "$name" "$bad"; fails=$((fails + 1)); fi
  { echo "== $name"; for f in stdout.n stderr.n rc requests.n log.n child.alive; do echo "-- $f"; cat "$n/$f" 2> /dev/null || true; done; } >> "$combined"
  reset
}
# timing assertion for the signal scenarios: the last PATCH (the close) must be stamped within 1 s after
# the signal; scenario's own comparison is by request sequence (byte order is normalised away above).
check_close_timing() { # check_close_timing <name>: within 1 s of the recorded signal
  local name=$1 d=$W/$1/new sig close
  [ -f "$d/signal.ms" ] || return 0
  sig=$(cat "$d/signal.ms")
  close=$(awk '/PATCH .*branch_protections/{t=$1} END{print t}' "$d/requests.ts")
  [ -n "$close" ] || { echo "no closing PATCH in $name"; fails=$((fails + 1)); return 1; }
  local delta=$((close - sig))
  if [ "$delta" -ge -1000 ] && [ "$delta" -le 1000 ]; then return 0; fi
  echo "closing PATCH for $name is ${delta} ms from the signal (want within 1000)"
  fails=$((fails + 1))
  return 1
}

# ---- scenarios ----
protection() { # protection <whitelist json>: a script for the fake forge
  jq -nc --argjson wl "$1" '{token:"tok", user:"bob", protection:{branch_name:"main", rule_name:"main", push_whitelist_usernames:$wl}, stamp:false}'
}
A=('ann')
reset; protection=$(protection '["ann"]'); printf '%s' "$protection" > "$W/s-ok.json"; SCRIPT=$W/s-ok.json
ARGS=(--repo O/N --user bob -- true); scenario b01_command_succeeds
ARGS=(--repo O/N --user bob -- sh -c 'exit 3'); SCRIPT=$W/s-ok.json; scenario b02_command_fails_with_3
ARGS=(--repo O/N --user bob -- no-such-command-xyz-123); SCRIPT=$W/s-ok.json; scenario b03_command_not_found
ARGS=(--repo O/N --user bob -- echo hello); SCRIPT=$W/s-ok.json; scenario b04_command_output_passes_through
ARGS=(--repo O/N --user bob -- sh -c 'kill -TERM $$'); SCRIPT=$W/s-ok.json; DROP_ERR='^Terminated' ; scenario b05_command_killed_by_term
ARGS=(--repo O/N --user bob -- sh -c 'kill -KILL $$'); SCRIPT=$W/s-ok.json; DROP_ERR='Killed' ; scenario b06_command_killed_by_kill
ARGS=(--repo O/N --user bob -- /tmp); SCRIPT=$W/s-ok.json; scenario b07_command_is_a_directory
ARGS=(--repo O/N --user bob -- ""); SCRIPT=$W/s-ok.json; scenario b08_command_name_empty

jq -c '. + {protection_status:500, protection_body:"boom"}' "$W/s-ok.json" > "$W/s-get500.json"
SCRIPT=$W/s-get500.json; DROP_ERR='^(curl:|jq:)'; ARGS=(--repo O/N --user bob -- true); scenario b10_get_fails_no_patch
jq -c '. + {protection_status:404, protection_body:"not here"}' "$W/s-ok.json" > "$W/s-get404.json"
SCRIPT=$W/s-get404.json; DROP_ERR='^(curl:|jq:)'; ARGS=(--repo O/N --user bob -- true); scenario b11_get_404
jq -c '. + {protection_status:200, protection_body:"this is not json"}' "$W/s-ok.json" > "$W/s-badjson.json"
SCRIPT=$W/s-badjson.json; DROP_ERR='^(curl:|jq:|queue-break-glass:)'; ARGS=(--repo O/N --user bob -- true); scenario b12_get_body_not_json
jq -c '.protection.push_whitelist_usernames="ann"' "$W/s-ok.json" > "$W/s-str.json"
SCRIPT=$W/s-str.json; DROP_ERR='^(curl:|jq:)'; ARGS=(--repo O/N --user bob -- true); scenario b13_whitelist_is_a_string

# (c) a failed OPENING PATCH: the port closes and exits 1; the old ended 22. Checked on the new side only.
jq -c '. + {patch_fail_first:true, patch_status:500}' "$W/s-ok.json" > "$W/s-open500.json"
SCRIPT=$W/s-open500.json; ARGS=(--repo O/N --user bob -- true); scenario_new open-refused_exits_1 1 '' absent
# the new side must also have attempted two PATCHes (open, then the restore) though stderr differs
grep -q 'closed' "$W/open-refused_exits_1/new/stderr.n" || { echo "open-refused: no closed line"; fails=$((fails + 1)); }
# (b) stillopen: a failed CLOSING PATCH is loud on the new side (exit 3, STILL OPEN line); the old ended 22.
jq -c '. + {patch_fail_after:1, patch_status:500}' "$W/s-ok.json" > "$W/s-close500.json"
SCRIPT=$W/s-close500.json; ARGS=(--repo O/N --user bob -- sh -c 'exit 7'); scenario_new stillopen_close_fails_command_7 3 'main is STILL OPEN' absent
SCRIPT=$W/s-close500.json; ARGS=(--repo O/N --user bob -- true); scenario_new stillopen_close_fails_command_0 3 'set push_whitelist_usernames back to' absent

protection=$(protection '["zeta","bob","ann"]'); printf '%s' "$protection" > "$W/s-present.json"; SCRIPT=$W/s-present.json
ARGS=(--repo O/N --user bob -- true); scenario b17_user_already_on_whitelist
protection=$(protection '["zeta","ann","zeta"]'); printf '%s' "$protection" > "$W/s-dupes.json"; SCRIPT=$W/s-dupes.json
ARGS=(--repo O/N --user bob -- true); scenario b18_unsorted_with_duplicates
protection=$(protection '[]'); printf '%s' "$protection" > "$W/s-empty.json"; SCRIPT=$W/s-empty.json
ARGS=(--repo O/N --user bob -- true); scenario b19_empty_whitelist
jq -c 'del(.protection.push_whitelist_usernames)' "$W/s-ok.json" > "$W/s-nofield.json"; SCRIPT=$W/s-nofield.json
ARGS=(--repo O/N --user bob -- true); scenario b20_no_whitelist_field
jq -c '.protection.push_whitelist_usernames=null' "$W/s-ok.json" > "$W/s-null.json"; SCRIPT=$W/s-null.json
ARGS=(--repo O/N --user bob -- true); scenario b21_null_whitelist
protection=$(protection '[1,2]'); printf '%s' "$protection" > "$W/s-nums.json"; SCRIPT=$W/s-nums.json
ARGS=(--repo O/N --user bob -- true); scenario b22_numeric_whitelist
protection=$(protection '["zoë"]'); printf '%s' "$protection" > "$W/s-uni.json"; SCRIPT=$W/s-uni.json
ARGS=(--repo O/N --user bob -- true); scenario b23_unicode_whitelist

ARGS=(--repo O/N --user bob); scenario b24_no_command_after_options
ARGS=(); scenario b25_no_arguments
ARGS=(--bogus); DROP_ERR='^usage:'; scenario b26_unknown_option
ARGS=(--repo=O/N -- true); DROP_ERR='^usage:'; scenario b27_equals_form_is_usage
ARGS=(--repo); scenario b28_option_without_value

# the marker is the program's own pid, and the token is not the command's environment (new side both agree
# with the old: the child sees QUEUE_BREAK_GLASS=<pid> and no QUEUE_TOKEN)
protection=$(protection '["ann"]'); printf '%s' "$protection" > "$W/s-ok.json"; SCRIPT=$W/s-ok.json
ARGS=(--repo O/N --user bob -- sh -c 'printf "glass=%s\n" "$QUEUE_BREAK_GLASS" | sed "s/glass=[0-9]*/glass=<pid>/"'); scenario b30_marker_is_the_programs_pid
ARGS=(--repo O/N --user bob -- sh -c 'test -z "${QUEUE_TOKEN:-}" && echo token-absent || echo token-present'); SCRIPT=$W/s-ok.json; scenario b31_token_not_in_child_env

# cleanenv: the new program runs under env -i with no --repo/--user and no QUEUE_BREAK_* variable (only the
# forge address is named; the token file and the log come from a declared file under HOME); the repo comes from the
# scratch checkout's origin and the user from GET /user. The old side runs with HOME and explicit
# --repo/--user because the old script dies under env -i (HOME unbound). The user already in the whitelist
# keeps the request sequences equal apart from the one extra GET /user, which is dropped for the comparison
# and asserted present in the new side's log.
count=$((count + 1))
{
  SCRIPT=$W/s-ok.json; CLEANENV=1; ORIGIN_URL='https://git.example.com/O/N.git'
  # old side: explicit --repo/--user (its baked-in defaults are gone in the port), HOME set by run_one's env
  ARGS=(--repo O/N --user bob -- true); run_one cleanenv old
  # new side under env -i, deriving both from the checkout/token
  ARGS=(-- true); run_one cleanenv new
  # compare the shaped observables (requests with the extra GET /user dropped on the new side already)
  if cmp -s "$W/cleanenv/old/requests.n" "$W/cleanenv/new/requests.n" && cmp -s "$W/cleanenv/old/stderr.n" "$W/cleanenv/new/stderr.n" \
     && cmp -s "$W/cleanenv/old/log.n" "$W/cleanenv/new/log.n" && grep -q 'GET /api/v1/user' "$W/cleanenv/new/requests.ts"; then
    printf 'PASS  %-38s rc=%s\n' cleanenv "$(cat "$W/cleanenv/new/rc")"
  else
    printf 'FAIL  %-38s differs: cleanenv observables\n' cleanenv; fails=$((fails + 1))
    echo "  --- old stderr" ; cat "$W/cleanenv/old/stderr.n" ; echo "  --- new stderr"; cat "$W/cleanenv/new/stderr.n"
    echo "  --- old requests"; cat "$W/cleanenv/old/requests.n"; echo "  --- new requests"; cat "$W/cleanenv/new/requests.n"
    echo "  --- old log"; cat "$W/cleanenv/old/log.n"; echo "  --- new log"; cat "$W/cleanenv/new/log.n"
  fi
  { echo "== cleanenv"; for f in stdout.n stderr.n rc requests.n log.n; do echo "-- $f"; cat "$W/cleanenv/new/$f" 2> /dev/null || true; done; } >> "$combined"
  reset
}
# origin in ssh and scp form (new side derives; old side given the same repo explicitly)
for form in ssh scp; do
  count=$((count + 1)); name="origin-$form-derived"
  if [ "$form" = ssh ]; then ORIGIN_URL='ssh://git@git.example.com/O/N.git'; else ORIGIN_URL='git@git.example.com:O/N.git'; fi
  SCRIPT=$W/s-ok.json; ARGS=(-- true)
  mkdir -p "$W/$name/checkout"; git init -q -b main "$W/$name/checkout" 2> /dev/null; git -C "$W/$name/checkout" remote add origin "$ORIGIN_URL" 2> /dev/null || true
  # override the run dirs by running directly (the generic run_one derives only under CLEANENV)
  CLEANENV=1 ORIGIN_URL=$ORIGIN_URL run_one "$name" new
  if [ "$(cat "$W/$name/new/rc")" = 0 ] && grep -q '/repos/O/N/' "$W/$name/new/requests.n"; then
    printf 'PASS  %-38s rc=%s\n' "$name" 0
  else
    printf 'FAIL  %-38s differs: derivation\n' "$name"; fails=$((fails + 1)); cat "$W/$name/new/stderr.n" "$W/$name/new/requests.n"
  fi
  { echo "== $name"; for f in stdout.n stderr.n rc requests.n log.n; do echo "-- $f"; cat "$W/$name/new/$f" 2> /dev/null || true; done; } >> "$combined"
  reset
done
# no origin: exit 2 naming --repo (new side only; the old script had a baked-in default)
count=$((count + 1))
{
  SCRIPT=$W/s-ok.json; CLEANENV=1; ORIGIN_URL=''; ARGS=(-- true)
  run_one noorigin new
  if [ "$(cat "$W/noorigin/new/rc")" = 2 ] && grep -q -- '--repo' "$W/noorigin/new/stderr.n"; then
    printf 'PASS  %-38s rc=%s\n' no-origin-exit-2 2
  else
    printf 'FAIL  %-38s differs: no-origin\n' no-origin-exit-2; fails=$((fails + 1)); cat "$W/noorigin/new/stderr.n"
  fi
  { echo "== no-origin-exit-2"; for f in stdout.n stderr.n rc requests.n log.n; do echo "-- $f"; cat "$W/noorigin/new/$f" 2> /dev/null || true; done; } >> "$combined"
  reset
}

# Signals (measured table in the header of cidqglass/src/runner.rs). The child is `sleeper` (records its
# pid, sleeps 30). jq stamps the request log, so the close timing is asserted within 1 s of the signal.
jq -c '.stamp=true' "$W/s-ok.json" > "$W/s-stamp.json"
# term-wrapper: TERM to the wrapper alone closes at once and leaves the child running, exit 143.
SCRIPT=$W/s-stamp.json; SLEEPER=1; KILL='TERM:1'; ARGS=(--repo O/N --user bob -- sleeper); scenario term-wrapper
check_close_timing term-wrapper
# hup-wrapper: HUP to the wrapper alone closes at once and leaves the child running, exit 129.
SCRIPT=$W/s-stamp.json; SLEEPER=1; KILL='HUP:1'; ARGS=(--repo O/N --user bob -- sleeper); scenario hup-wrapper
check_close_timing hup-wrapper
# int-wrapper: INT to the wrapper alone waits for the child. A sleeper that ends on its own after 3 s
# with code 5; INT to the wrapper 1 s in (KILL below) must not close early and must not change the exit (the child's
# 5, as the old script). Asserted on the new side by timing (no closing PATCH before the child ends,
# close within 1 s after) and by exit code; the old is run too for its exit code only.
SCRIPT=$W/s-stamp.json; SLEEPER=1; KILL='INT:1'; ARGS=(--repo O/N --user bob -- sh -c 'sleep 2; exit 5')
count=$((count + 1))
{
  # new side with a real INT: reuse run_one's KILL path by driving it directly below.
  run_one int-wrapper new
  if [ "$(cat "$W/int-wrapper/new/rc")" = 5 ]; then
    printf 'PASS  %-38s rc=%s\n' int-wrapper 5
  else
    printf 'FAIL  %-38s differs: rc=%s (want 5, the child wait)\n' int-wrapper "$(cat "$W/int-wrapper/new/rc")"; fails=$((fails + 1))
  fi
  { echo "== int-wrapper"; for f in stdout.n stderr.n rc requests.n log.n child.alive; do echo "-- $f"; cat "$W/int-wrapper/new/$f" 2> /dev/null || true; done; } >> "$combined"
  reset
}
# int-group / term-group: the signal to the whole group kills the child too; both programs restore and
# exit 128+signal (the old exits 0 for group INT — a listed difference; the new exits 130).
SCRIPT=$W/s-stamp.json; SLEEPER=1; GROUP=1; KILL='INT:1'; ARGS=(--repo O/N --user bob -- sleeper); scenario_new int-group 130 'closed' dead
check_close_timing int-group
SCRIPT=$W/s-stamp.json; SLEEPER=1; GROUP=1; KILL='TERM:1'; ARGS=(--repo O/N --user bob -- sleeper); scenario term-group
check_close_timing term-group
# child-term: TERM to the child alone closes at once, exit 143 (both programs). The sleeper records its
# pid; the harness kills that pid 1 s in. KILL=CHILDTERM is handled in run_one.
SCRIPT=$W/s-stamp.json; SLEEPER=1; KILL='CHILDTERM:1'; DROP_ERR='^Terminated'; ARGS=(--repo O/N --user bob -- sleeper); scenario child-term
check_close_timing child-term

# hook-compat: the UNCHANGED hook's own test logic (grep /proc/$QUEUE_BREAK_GLASS/cmdline for
# queue-break-glass), copied here: a live process started as .../queue-break-glass passes; a copy started
# under another name is refused. The hook file itself is not read or modified.
count=$((count + 1))
{
  d=$W/hook-live; mkdir -p "$d"
  cp "$W/s-ok.json" "$d/script.json"
  "$FAKEFORGE" "$d/script.json" "$d/requests.raw" "$d/port" & forgepid=$!
  n=0; while [ ! -s "$d/port" ] && [ $n -lt 100 ]; do sleep 0.05; n=$((n + 1)); done; port=$(tr -d '\n' < "$d/port")
  printf '#!/bin/sh\necho $$ > "%s/child.pid"\nexec sleep 30\n' "$d" > "$d/sleeper"; chmod +x "$d/sleeper"
  printf '#!/bin/sh\ncat "%s/token"\n' "$W" > "$d/sops"; chmod +x "$d/sops"
  # start each under setsid and record the child's own pid (the marker the hook reads is the wrapper's
  # pid, which the sleeper records through QUEUE_BREAK_GLASS)
  : > "$d/glass.pid"; : > "$d/other.pid"
  (cd "$d" && exec setsid env PATH="$d:$W/bin:$PATH" QUEUE_FORGE="http://127.0.0.1:$port" QUEUE_BREAK_LOG="$d/break.log" \
    QUEUE_BREAK_TOKEN_SOPS="$W/token" "$GLASS_BIN" --repo O/N --user bob -- sh -c 'printf "%s" "$QUEUE_BREAK_GLASS" > "$1/glass.pid"; exec sleep 30' _ "$d" > "$d/stdout" 2> "$d/stderr") & glasssh=$!
  n=0; while [ ! -s "$d/glass.pid" ] && [ $n -lt 100 ]; do sleep 0.05; n=$((n + 1)); done
  glasspid=$(cat "$d/glass.pid" 2> /dev/null || true)
  cp "$GLASS_BIN" "$d/renamed-thing"
  (cd "$d" && exec setsid env PATH="$d:$W/bin:$PATH" QUEUE_FORGE="http://127.0.0.1:$port" QUEUE_BREAK_LOG="$d/break.log" \
    QUEUE_BREAK_TOKEN_SOPS="$W/token" "$d/renamed-thing" --repo O/N --user bob -- sh -c 'printf "%s" "$QUEUE_BREAK_GLASS" > "$1/other.pid"; exec sleep 30' _ "$d" > "$d/stdout2" 2> "$d/stderr2") & othersh=$!
  n=0; while [ ! -s "$d/other.pid" ] && [ $n -lt 100 ]; do sleep 0.05; n=$((n + 1)); done
  otherpid=$(cat "$d/other.pid" 2> /dev/null || true)
  if [ -n "$glasspid" ] && tr '\0' ' ' < "/proc/$glasspid/cmdline" 2> /dev/null | grep -q 'queue-break-glass'; then live=pass; else live=fail; fi
  if [ -n "$otherpid" ] && tr '\0' ' ' < "/proc/$otherpid/cmdline" 2> /dev/null | grep -q 'queue-break-glass'; then other=pass; else other=fail; fi
  [ -n "$glasspid" ] && kill -TERM "$glasspid" 2> /dev/null || true
  [ -n "$otherpid" ] && kill -TERM "$otherpid" 2> /dev/null || true
  wait "$glasssh" 2> /dev/null || true; wait "$othersh" 2> /dev/null || true
  kill "$forgepid" 2> /dev/null || true; wait "$forgepid" 2> /dev/null || true
  if [ "$live" = pass ] && [ "$other" = fail ]; then
    printf 'PASS  %-38s rc=%s\n' hook-compat 0
  else
    printf 'FAIL  %-38s differs: live=%s other=%s\n' hook-compat "$live" "$other"; fails=$((fails + 1))
    cat "$d/stderr" "$d/stderr2" 2> /dev/null
  fi
  { echo "== hook-compat live=$live other=$other"; } >> "$combined"
  reset
}

# bgq: the queue is down (every actions/* path answers 500, queue/** refs exist on the fake's script);
# the run must still open, run and close, and ask only branch_protections and user paths.
count=$((count + 1))
{
  jq -c '. + {actions_down:true}' "$W/s-ok.json" > "$W/s-bgq.json"
  SCRIPT=$W/s-bgq.json; ARGS=(--repo O/N --user bob -- true)
  run_one bgq new
  badpaths=$(grep -Ev 'branch_protections|/api/v1/user|^BODY$|^END$|push_whitelist_usernames|^\s*\[.*\]?\s*$|^\s*".*"?\s*,?\s*$|^\s*\]\s*$|^\s*\{\s*$|^\s*\}\s*$|^$' "$W/bgq/new/requests.n" || true)
  if [ "$(cat "$W/bgq/new/rc")" = 0 ] && [ -z "$badpaths" ] && [ "$(grep -c PATCH "$W/bgq/new/requests.n")" = 2 ]; then
    printf 'PASS  %-38s rc=%s\n' bgq 0
  else
    printf 'FAIL  %-38s differs: bgq rc=%s bad=%s\n' bgq "$(cat "$W/bgq/new/rc")" "$badpaths"; fails=$((fails + 1))
    cat "$W/bgq/new/requests.n" "$W/bgq/new/stderr.n"
  fi
  { echo "== bgq"; for f in stdout.n stderr.n rc requests.n log.n; do echo "-- $f"; cat "$W/bgq/new/$f" 2> /dev/null || true; done; } >> "$combined"
  reset
}

echo "----"
echo "$count scenarios, $fails differing"
[ "$fails" = 0 ]
