#!/usr/bin/env bash
# deploy.sh — put this repo's collector.py on the live host and PROVE the restarted process is serving it.
#
#   collector/deploy.sh [--dry-run]        # host: $COLLECTOR_HOST (default disks)
#
# Refuses a dirty collector/ (what is deployed must be a commit). Everything on the host happens in ONE ssh
# session holding ~/smol-collector/.deploy.lock (a second deploy is refused, exit 75, never interleaved):
#   the unit's ExecStart must run ~/smol-collector/collector.py (else nothing is touched);
#   the new file goes to a mktemp file and must match the repo's md5 and parse as Python before anything moves;
#   the old collector.py and collector.hash go into backup-<stamp>-XXXX/ with a rollback.sh that restores
#   exactly the old state (and removes the stamp when there was none); the file is renamed into place;
#   collector.hash = the last commit that touched collector/; the user unit restarts; then /api/version is
#   polled on the host until it reports that hash from systemd's NEW MainPID, whose command line runs that
#   collector.py, within $COLLECTOR_VERIFY_S seconds (default 20).
# Exit: 0 verified · 1 swapped but NOT verified (undo: sh <backup>/rollback.sh), or state unknown (ssh dropped,
# timeout) · 2 nothing changed (dirty tree, bad input, no ssh, md5/syntax/ExecStart mismatch, interrupted before
# the swap) · 75 another deploy holds the lock. Flow 903f9cf9.
set -euo pipefail
# Nothing has been sent until the deploy session starts, so any local failure before it is 2, never set -e's 1
# (xreview #592 r3 #4), and so is a signal (r4 #2). Both replaced just before that session.
trap 'echo "a local step failed before anything was sent: nothing changed" >&2; exit 2' ERR
trap 'echo "interrupted before anything was sent: nothing changed" >&2; exit 2' HUP INT TERM
cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 2
HOST="${COLLECTOR_HOST:-disks}"
PORT="${COLLECTOR_STATUS_PORT:-9998}"
VERIFY_S="${COLLECTOR_VERIFY_S:-20}"
DRY=0
case "$#:${1:-}" in
  0:) ;;
  1:--dry-run) DRY=1 ;;
  *) echo "usage: $0 [--dry-run]" >&2; exit 2 ;;
esac
# Every value that reaches the remote command line is validated here (xreview #592 r1 #1): decimal port and
# deadline, an ssh host that cannot be read as an option. No leading zero: 010 would be octal in $(( )) (r2 #5).
[[ "$PORT" =~ ^[1-9][0-9]{0,4}$ ]] && [ "$PORT" -le 65535 ] \
  || { echo "COLLECTOR_STATUS_PORT must be a port number (1-65535, no leading zero), not '$PORT'" >&2; exit 2; }
[[ "$VERIFY_S" =~ ^[1-9][0-9]{0,2}$ ]] \
  || { echo "COLLECTOR_VERIFY_S must be 1-999 seconds (no leading zero), not '$VERIFY_S'" >&2; exit 2; }
[[ "$HOST" =~ ^[A-Za-z0-9][A-Za-z0-9._@-]*$ ]] || { echo "COLLECTOR_HOST '$HOST' is not a plain host name" >&2; exit 2; }
SSH=("${COLLECTOR_SSH:-ssh}" -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=2)

# Each step checked by itself: a git status that fails prints nothing, which would read as a clean tree.
ST="$(git status --porcelain -- collector/)" || { echo "could not read the git status of collector/" >&2; exit 2; }
if [ -n "$ST" ]; then
  echo "refusing: collector/ has uncommitted changes; deploy a commit" >&2; exit 2
fi
HASH="$(git log -1 --format=%h --abbrev=7 -- collector/)" || { echo "could not read the collector's commit" >&2; exit 2; }
[[ "$HASH" =~ ^[0-9a-f]{7,40}$ ]] || { echo "could not read the collector's commit" >&2; exit 2; }
[ -f collector/collector.py ] && [ -r collector/collector.py ] || { echo "cannot read collector/collector.py" >&2; exit 2; }
LOCAL_MD5="$(md5sum < collector/collector.py | cut -d' ' -f1)" || { echo "could not hash collector/collector.py" >&2; exit 2; }
[[ "$LOCAL_MD5" =~ ^[0-9a-f]{32}$ ]] || { echo "could not hash collector/collector.py" >&2; exit 2; }
LIVE_MD5="$(timeout 30 "${SSH[@]}" -n "$HOST" 'md5sum < "$HOME/smol-collector/collector.py" 2>/dev/null | cut -d" " -f1')" \
  || { echo "could not reach $HOST" >&2; exit 2; }
echo "host $HOST · commit $HASH · live md5 ${LIVE_MD5:-none} · repo md5 $LOCAL_MD5"
if [ "$DRY" -eq 1 ]; then echo "dry run: nothing copied, nothing restarted"; exit 0; fi


# The remote half, POSIX sh, no `set -e`: every step is checked, and the exit code says whether the swap happened
# (xreview #592 r2 #3): 2 = nothing changed (before the swap, signals included) · 1 = swapped but not verified ·
# 0 = verified · 75 = locked. Arguments: hash, md5, port, verify seconds (validated above). It travels base64-
# encoded so no quoting layer can change it; collector.py travels on stdin.
read -r -d '' REMOTE <<'SH' || true
set -u
hash=$1 md5=$2 port=$3 verify_s=$4
d="$HOME/smol-collector"; swapped=0; renaming=0; t=
# Swapped, or stopped at the rename with the staging file gone (so the rename happened): 1. Otherwise 2 (r3 #2).
out() { echo "$1" >&2
  if [ "$swapped" = 1 ] || { [ "$renaming" = 1 ] && [ -n "$t" ] && [ ! -e "$t" ]; }; then exit 1; else exit 2; fi; }
trap 'rm -f "$t"' EXIT
trap 'out "interrupted"' HUP INT TERM
# The program must BE this collector.py: argv[0] itself, or argv[1] after a python3 named by its exact path
# (xreview #592 r3 #1, r4 #1: no name patterns, so no python3.wrapper). A path that is only an argument to
# some other script does not count. Words split on blanks, globs off.
runs_here() {
  set -f; set -- $1; set +f
  case "${1:-}" in
    "$d/collector.py") return 0 ;;
    python3|/usr/bin/python3|/bin/python3|/usr/local/bin/python3|/usr/bin/python3.[0-9]|/usr/bin/python3.[0-9][0-9])
      [ "${2:-}" = "$d/collector.py" ] ;;
    *) return 1 ;;
  esac
}
# rollback.sh and the command-line checks need a plain path: no blank, quote, $ or backtick (r4 #4)
case "$d" in *[!A-Za-z0-9/._-]*) out "$d holds a character outside [A-Za-z0-9/._-]: nothing changed" ;; esac
cd "$d" || out "no $d"
exec 9>"$d/.deploy.lock" || out "cannot open the lock"
flock -n 9 || { echo "another deploy holds $d/.deploy.lock" >&2; exit 75; }
# The unit must run THIS file, or a fresh hash beside it proves nothing (xreview #592 r2 #2).
ex=$(systemctl --user show -p ExecStart smol-collector) || out "cannot read smol-collector's ExecStart: nothing changed"
argv=$(printf '%s\n' "$ex" | sed -n 's/.*argv\[\]=\([^;]*\);.*/\1/p' | head -1)
runs_here "$argv" || out "smol-collector's ExecStart does not run $d/collector.py: nothing changed"
# systemd runs path=, not argv[0]: an @ prefix can make them differ (r4 #1)
xpath=$(printf '%s\n' "$ex" | sed -n 's/.*{ path=\([^ ;]*\) ;.*/\1/p' | head -1)
a0=$(set -f; set -- $argv; printf '%s' "${1:-}")
[ -n "$xpath" ] && [ "$xpath" = "$a0" ] || out "smol-collector's ExecStart runs '$xpath' as '$a0': nothing changed"
# rollback.sh copies regular files back; a symlink or anything else would come back different (r4 #3)
for f in collector.py collector.hash; do
  if [ -L "$f" ] || { [ -e "$f" ] && [ ! -f "$f" ]; }; then out "$d/$f is not a regular file: nothing changed"; fi
done
t=$(mktemp "$d/.collector.py.XXXXXX") || out "mktemp failed: nothing changed"
cat > "$t" || out "transfer failed: nothing changed"
got=$(md5sum < "$t" | cut -d' ' -f1)
[ "$got" = "$md5" ] || out "transfer md5 $got != $md5: nothing changed"
python3 -c 'import ast, sys; ast.parse(open(sys.argv[1], encoding="utf-8").read())' "$t" \
  || out "the new collector.py does not parse: nothing changed"
bak=$(mktemp -d "$d/backup-$(date +%Y%m%d-%H%M%S)-XXXX") || out "could not make a backup dir: nothing changed"
for f in collector.py collector.hash; do
  [ ! -f "$f" ] || cp -p "$f" "$bak/" || out "could not back up $f: nothing changed"
done
# A whole rollback, including the case with no earlier stamp: then the new stamp must go (r2 #4).
{ echo "#!/bin/sh"; echo "# restore the collector as it was before $hash, then restart it"
  echo "set -e"; echo "cd \"$d\""
  # no earlier collector.py: the rollback removes the new one (r3 #3)
  if [ -f collector.py ]; then echo "cp -p \"$bak/collector.py\" collector.py"; else echo "rm -f collector.py"; fi
  if [ -f collector.hash ]; then echo "cp -p \"$bak/collector.hash\" collector.hash"; else echo "rm -f collector.hash"; fi
  echo "systemctl --user restart smol-collector"; } > "$bak/rollback.sh" && chmod 700 "$bak/rollback.sh" \
  || out "could not write $bak/rollback.sh: nothing changed"
old_pid=$(systemctl --user show -p MainPID --value smol-collector) || out "cannot read MainPID: nothing changed"
chmod 644 "$t" || out "chmod failed: nothing changed"
renaming=1
mv -f "$t" collector.py || { renaming=0; out "mv failed: nothing changed"; }
swapped=1
echo "BACKUP $bak (undo: sh $bak/rollback.sh)"
printf '%s\n' "$hash" > collector.hash.new && mv -f collector.hash.new collector.hash || out "could not write collector.hash"
systemctl --user restart smol-collector || out "restart failed. Undo: sh $bak/rollback.sh"
# Ask on the address the unit binds: a drop-in (ubox0, 2026-10-28) sets --status-host to the family-VLAN address,
# and then loopback answers nothing. Only a plain address or name is used.
a=$(systemctl --user show -p ExecStart smol-collector | grep -o -- '--status-host [^ ;]*' | tail -1 | cut -d' ' -f2)
case "$a" in ''|*[!0-9A-Za-z.:-]*) a=127.0.0.1 ;; esac
end=$(( $(date +%s) + verify_s )); last=nothing; pid=0
while [ "$(date +%s)" -lt "$end" ]; do
  pid=$(systemctl --user show -p MainPID --value smol-collector)
  if v=$(curl -fsS -m 2 "http://$a:$port/api/version" 2>/dev/null); then
    last=$(printf '%s' "$v" | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d.get("hash",""), d.get("pid",""))' 2>/dev/null || echo unparsable)
    # the hash, from systemd's NEW MainPID, whose command line runs this directory's collector.py
    if [ "$last" = "$hash $pid" ] && [ "$pid" != 0 ] && [ "$pid" != "$old_pid" ]; then
      if runs_here "$(ps -o args= -p "$pid" 2>/dev/null)"; then
        echo "VERIFIED /api/version reports $hash from pid $pid running $d/collector.py (was pid $old_pid)"; exit 0
      fi
      last="$last (pid $pid is not running $d/collector.py)"
    fi
  fi
  sleep 1
done
out "NOT VERIFIED within ${verify_s}s: /api/version said '$last', MainPID $pid (was $old_pid). Undo: sh $bak/rollback.sh"
SH
B64="$(printf '%s' "$REMOTE" | base64 -w0)" && [ -n "$B64" ] || { echo "could not encode the deploy script: nothing changed" >&2; exit 2; }
trap - ERR   # from here a failure is the session's: its exit code says what changed
trap 'echo "STATE UNKNOWN: interrupted during the deploy session; look for a backup-* dir on $HOST" >&2; exit 1' HUP INT TERM
rc=0
# Decode first and refuse an empty result: `sh -c ""` exits 0, which would read as a verified deploy (r2 #1).
timeout $((VERIFY_S + 60)) "${SSH[@]}" "$HOST" \
  "s=\$(echo $B64 | base64 -d) && [ -n \"\$s\" ] || { echo 'cannot decode the deploy script on the host: nothing changed' >&2; exit 2; }; exec sh -c \"\$s\" deploy $HASH $LOCAL_MD5 $PORT $VERIFY_S" \
  < collector/collector.py || rc=$?
case "$rc" in
  0|1|2|75) exit "$rc" ;;
  124) echo "STATE UNKNOWN: the deploy session did not finish within $((VERIFY_S + 60)) s; look for a backup-* dir on $HOST" >&2; exit 1 ;;
  *) echo "STATE UNKNOWN: ssh exit $rc (unreachable, or the session dropped); look for a backup-* dir on $HOST" >&2; exit 1 ;;
esac
