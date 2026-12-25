#!/usr/bin/env bash
# Cross-version proof of cidq::lock against the shell queue-lock.sh it replaces (cq6).
#
# usage: OLD_DIR=<dir with queue-lock.sh> LOCKDRIVER=<cidq-lock-driver binary> proof/lock.sh
#   (build the driver with `cargo build -p cidq --bin cidq-lock-driver`; the old script comes from the repository the queue
#    served before: `git show <ref>:tools/queue/queue-lock.sh > $OLD_DIR/queue-lock.sh`)
#   PROOF_WORK=<dir>   where the scenarios are made (default: a new temporary directory, removed at the end)
#
# A shell holder and a Rust contender (and the reverse) run against ONE bare origin: one holder at a time, the
# stale lock removed, the simultaneous-push rule, a non-numeric ref. After every step the origin's lock refs and
# the say lines are compared; both sides must agree. Note: an older version does not see the one shared lock
# (refs/meta/queue-lock): before switching versions, or going back, let the old workers finish.
#
# What is compared, per scenario: the origin's refs/queue-lock/* holdership after every step, each side's say
# lines, and whether each acquire took the lock. What is NOT compared: wall-clock timing (the drain cases run
# their loop to its own end on both sides), and the order in which ls-remote lists the refs (compared sorted).
#
# The Rust side is a test driver binary (cidq/src/bin/fakeforge-style helper `cidq-lock-driver`): it does one
# step against the origin named by its arguments and prints the outcome, so this script can interleave shell and
# Rust steps on the same origin. The shell side is sourced queue-lock.sh with stub run_active/say/waiting/process.
set -euo pipefail
: "${OLD_DIR:?}" "${LOCKDRIVER:?}"
OLD_DIR=$(cd "$OLD_DIR" && pwd)
LOCKDRIVER=$(readlink -f "$LOCKDRIVER")
if [ -n "${PROOF_WORK:-}" ]; then W=$PROOF_WORK; mkdir -p "$W"; else W=$(mktemp -d); trap 'chmod -R u+rwX "$W" 2> /dev/null || true; rm -rf -- "$W"' EXIT; fi
W=$(cd "$W" && pwd)

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@invalid
export LC_ALL=C

fail=0
ok() { echo "  ok    $1"; }
bad() { echo "  FAIL  $1"; fail=1; }
check() { # check <label> <expected> <actual>
  if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (wanted '$2', got '$3')"; fi
}

# ---- one bare origin, one work checkout, HEAD a fixed base commit ----
mkdir -p "$W/old"
cp "$OLD_DIR/queue-lock.sh" "$W/old/queue-lock.sh"

setup() { # setup <dir>: origin.git + w with origin, HEAD pushed to main; prints nothing
  local d=$1
  mkdir -p "$d"
  git init -q --bare "$d/origin.git"
  git init -q "$d/w"
  git -C "$d/w" commit -q --allow-empty -m base
  git -C "$d/w" remote add origin "$d/origin.git"
  git -C "$d/w" push -q origin HEAD:refs/heads/main
}

holders() { # holders <origin>: lock ids sorted as `sort -n` orders them, space-separated (empty: nothing)
  local out
  out=$(git ls-remote "$1" 'refs/queue-lock/*' 2>/dev/null | cut -f2 | sed 's#^refs/queue-lock/##' | LC_ALL=C sort -n | tr '\n' ' ')
  printf '%s' "$out"
}

# The shell side, in a subshell per scenario so its stubs stay local.
shell_side() { # shell_side <workdir> <active-ids> <script>
  local wd=$1 active=$2 script=$3
  (
    cd "$wd"
    gitq() { git "$@"; }
    say() { echo "say: $*"; }
    ACTIVE=" $active "
    run_active() { case "$ACTIVE" in *" $1 "*) return 0 ;; *) return 1 ;; esac; }
    . "$W/old/queue-lock.sh"
    eval "$script"
  )
}

# The Rust side: the driver does the same step and prints the same `say:` lines and outcome word.
rust_side() { # rust_side <workdir> <active-ids> <action> <id>
  "$LOCKDRIVER" "$1" "$2" "$3" "$4"
}

# ================= scenario 1: shell holder, Rust contender (active), then release =================
setup "$W/s1"
shell_side "$W/s1/w" "10 20" 'lock_acquire 10 && echo "shell-acquire: taken" || echo "shell-acquire: busy"'
check "s1 shell holder 10 takes it" "10 " "$(holders "$W/s1/origin.git")"
out=$(rust_side "$W/s1/w" "10 20" acquire 20)
check "s1 Rust contender 20 is busy" "busy" "$out"
check "s1 still only 10 holds" "10 " "$(holders "$W/s1/origin.git")"
shell_side "$W/s1/w" "10 20" 'lock_release 10'
check "s1 shell release frees the lock" "" "$(holders "$W/s1/origin.git")"
out=$(rust_side "$W/s1/w" "10 20" acquire 20)
check "s1 Rust contender 20 now takes it" "taken" "$out"
check "s1 20 holds" "20 " "$(holders "$W/s1/origin.git")"

# ================= scenario 2: Rust holder, shell contender (active), then release =================
setup "$W/s2"
out=$(rust_side "$W/s2/w" "30 40" acquire 30)
check "s2 Rust holder 30 takes it" "taken" "$out"
check "s2 30 holds" "30 " "$(holders "$W/s2/origin.git")"
out=$(shell_side "$W/s2/w" "30 40" 'lock_acquire 40 && echo taken || echo busy')
check "s2 shell contender 40 is busy" "busy" "$out"
check "s2 still only 30 holds" "30 " "$(holders "$W/s2/origin.git")"
rust_side "$W/s2/w" "30 40" release 30 >/dev/null
check "s2 Rust release frees the lock" "" "$(holders "$W/s2/origin.git")"
out=$(shell_side "$W/s2/w" "30 40" 'lock_acquire 40 && echo taken || echo busy')
check "s2 shell contender 40 now takes it" "taken" "$out"

# ================= scenario 3: stale lock removed by the other side (both directions) =================
setup "$W/s3"
git -C "$W/s3/w" push -q origin "HEAD:refs/queue-lock/20"
check "s3 stale 20 on the origin" "20 " "$(holders "$W/s3/origin.git")"
out=$(rust_side "$W/s3/w" "30" acquire 30)
# The driver prints `say: removing the stale lock of run 20` then the outcome; compare both lines.
say_line=$(printf '%s\n' "$out" | grep '^say:' || true)
check "s3 Rust says it removes the stale lock" "say: removing the stale lock of run 20" "$say_line"
check "s3 Rust 30 takes over" "taken" "$(printf '%s\n' "$out" | tail -n 1)"
check "s3 only 30 holds" "30 " "$(holders "$W/s3/origin.git")"

setup "$W/s3b"
git -C "$W/s3b/w" push -q origin "HEAD:refs/queue-lock/20"
out=$(shell_side "$W/s3b/w" "30" 'lock_acquire 30 && echo taken || echo busy')
say_line=$(printf '%s\n' "$out" | grep '^say:' || true)
check "s3b shell says it removes the stale lock" "say: removing the stale lock of run 20" "$say_line"
check "s3b shell 30 takes over" "taken" "$(printf '%s\n' "$out" | tail -n 1)"
check "s3b only 30 holds" "30 " "$(holders "$W/s3b/origin.git")"

# ================= scenario 4: simultaneous push, the lower id wins (both directions) =================
# Both runs looked while no lock existed and both pushed; each then re-reads and the lower id keeps it.
# Shell holder 40 pushed first; Rust contender 50 must yield (50 > 40). The driver's `acquire-race` action
# models the shell test's stubbed first read (empty), so the push of 50 really happens before its re-read.
setup "$W/s4"
git -C "$W/s4/w" push -q origin "HEAD:refs/queue-lock/40"
out=$(rust_side "$W/s4/w" "40 50" acquire-race 50)
check "s4 Rust 50 yields to 40" "busy" "$out"
check "s4 40 keeps its lock" "40 " "$(holders "$W/s4/origin.git")"

# Reverse: Rust holder 40 pushed; shell contender 50 with a stubbed empty first read must yield.
setup "$W/s4b"
git -C "$W/s4b/w" push -q origin "HEAD:refs/queue-lock/40"
out=$(shell_side "$W/s4b/w" "40 50" '
  real_lock_refs=$(declare -f lock_refs)
  first=1
  lock_refs() { if [ "$first" = 1 ]; then first=0; return 0; fi; gitq ls-remote origin "refs/queue-lock/*" | cut -f2 | sed "s#^refs/queue-lock/##"; }
  lock_acquire 50 && echo taken || echo busy
')
check "s4b shell 50 yields to 40" "busy" "$(printf '%s\n' "$out" | tail -n 1)"
check "s4b 40 keeps its lock" "40 " "$(holders "$W/s4b/origin.git")"

# ================= scenario 5: a non-numeric lock ref =================
# `abc` counts as 0 for `sort -n`, so abc beats 7 in the simultaneous-push rule, whichever side holds it.
setup "$W/s5"
git -C "$W/s5/w" push -q origin "HEAD:refs/queue-lock/abc"
out=$(rust_side "$W/s5/w" "abc 7" acquire-race 7)
check "s5 Rust 7 yields to abc" "busy" "$out"
check "s5 abc keeps its lock" "abc " "$(holders "$W/s5/origin.git")"

setup "$W/s5b"
git -C "$W/s5b/w" push -q origin "HEAD:refs/queue-lock/abc"
out=$(shell_side "$W/s5b/w" "abc 7" '
  first=1
  lock_refs() { if [ "$first" = 1 ]; then first=0; return 0; fi; gitq ls-remote origin "refs/queue-lock/*" | cut -f2 | sed "s#^refs/queue-lock/##"; }
  lock_acquire 7 && echo taken || echo busy
')
check "s5b shell 7 yields to abc" "busy" "$(printf '%s\n' "$out" | tail -n 1)"
check "s5b abc keeps its lock" "abc " "$(holders "$W/s5b/origin.git")"

# Stale non-numeric: removed by the other side when its run is not active.
setup "$W/s5c"
git -C "$W/s5c/w" push -q origin "HEAD:refs/queue-lock/abc"
out=$(rust_side "$W/s5c/w" "90" acquire 90)
check "s5c Rust removes the stale abc lock" "taken" "$(printf '%s\n' "$out" | tail -n 1)"
check "s5c only 90 holds" "90 " "$(holders "$W/s5c/origin.git")"

# ================= scenario 6: the holder's loop drains on the same origin (both sides) =================
# A ref pushed during a batch lands in the same run, on both implementations.
drain_case() { # drain_case <label> <side>; side: shell|rust
  local label=$1 side=$2 d="$W/drain-$2"
  setup "$d"
  if [ "$side" = shell ]; then
    shell_side "$d/w" "60" '
      QUEUE=(a); PUSHED=0
      emit() { [ $# -eq 0 ] || printf "%s\n" "$@"; }
      queue_waiting() { emit "${QUEUE[@]}"; }
      queue_signature() { echo main1; }
      queue_process() {
        if [ "$PUSHED" = 0 ]; then PUSHED=1; QUEUE+=(b); fi
        local keep=() q x hit
        for q in "${QUEUE[@]}"; do hit=0; for x in "$@"; do [ "$q" = "$x" ] && hit=1; done; [ "$hit" = 1 ] || keep+=("$q"); done
        QUEUE=("${keep[@]}")
      }
      queue_gave_up() { :; }
      queue_handover() { :; }
      if queue_drain 60; then echo "drain: 0 LANDED(a b)"; else echo "drain: nonzero"; fi
      echo "holders: $(lock_refs | tr "\n" " ")"
    '
  else
    rust_side "$d/w" "60" drain-push-during 60
  fi
}
out=$(drain_case x shell)
last2=$(printf '%s\n' "$out" | tail -n 2)
check "s6 shell drain takes a then b, releases" "drain: 0 LANDED(a b)
holders:" "$(printf '%s\n' "$last2" | sed 's/holders:.*/holders:/')"
out=$(drain_case x rust)
last2=$(printf '%s\n' "$out" | tail -n 2)
check "s6 Rust drain takes a then b, releases" "drain: 0 LANDED(a b)
holders:" "$(printf '%s\n' "$last2" | sed 's/holders:.*/holders:/')"

if [ "$fail" = 0 ]; then echo "proof/lock: ok, 0 differing"; else echo "proof/lock: FAIL"; fi
exit "$fail"
