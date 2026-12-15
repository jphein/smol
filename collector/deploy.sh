#!/usr/bin/env bash
# deploy.sh — put this repo's collector.py on the live host and PROVE the restarted process is serving it.
#
#   collector/deploy.sh [--dry-run]        # host: $COLLECTOR_HOST (default disks)
#
# Refuses a dirty collector/ (what is deployed must be a commit). Everything on the host happens in ONE ssh
# session holding ~/smol-collector/.deploy.lock (a second deploy is refused, exit 75, never interleaved):
#   the new file goes to a mktemp file and must match the repo's md5 and parse as Python before anything moves;
#   the old collector.py AND collector.hash are copied into backup-<stamp>-<pid>/ (a whole rollback: copy both
#   back and restart); the file is renamed into place; collector.hash = the last commit that touched collector/;
#   the user unit restarts; then /api/version is polled on the host until it reports that hash AND the pid
#   systemd now has as MainPID (a new one: the answer must come from the restarted process), within
#   $COLLECTOR_VERIFY_S seconds (default 20).
# Exit: 0 verified · 1 deployed but NOT verified (backup named) · 2 could not start (dirty tree, bad input,
# no ssh, md5 or syntax mismatch: nothing changed) · 75 another deploy holds the lock. Flow 903f9cf9.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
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
# deadline, an ssh host that cannot be read as an option.
[[ "$PORT" =~ ^[0-9]{1,5}$ ]] && [ "$PORT" -ge 1 ] && [ "$PORT" -le 65535 ] \
  || { echo "COLLECTOR_STATUS_PORT must be a port number (1-65535), not '$PORT'" >&2; exit 2; }
[[ "$VERIFY_S" =~ ^[0-9]{1,3}$ ]] && [ "$VERIFY_S" -ge 1 ] \
  || { echo "COLLECTOR_VERIFY_S must be 1-999 seconds, not '$VERIFY_S'" >&2; exit 2; }
[[ "$HOST" =~ ^[A-Za-z0-9][A-Za-z0-9._@-]*$ ]] || { echo "COLLECTOR_HOST '$HOST' is not a plain host name" >&2; exit 2; }
SSH=("${COLLECTOR_SSH:-ssh}" -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=2)

if [ -n "$(git status --porcelain -- collector/)" ]; then
  echo "refusing: collector/ has uncommitted changes; deploy a commit" >&2; exit 2
fi
HASH="$(git log -1 --format=%h --abbrev=7 -- collector/)"
[[ "$HASH" =~ ^[0-9a-f]{7,40}$ ]] || { echo "could not read the collector's commit" >&2; exit 2; }
LOCAL_MD5="$(md5sum < collector/collector.py | cut -d' ' -f1)"
[[ "$LOCAL_MD5" =~ ^[0-9a-f]{32}$ ]] || { echo "could not hash collector/collector.py" >&2; exit 2; }
LIVE_MD5="$(timeout 30 "${SSH[@]}" -n "$HOST" 'md5sum < "$HOME/smol-collector/collector.py" 2>/dev/null | cut -d" " -f1')" \
  || { echo "could not reach $HOST" >&2; exit 2; }
echo "host $HOST · commit $HASH · live md5 ${LIVE_MD5:-none} · repo md5 $LOCAL_MD5"
if [ "$DRY" -eq 1 ]; then echo "dry run: nothing copied, nothing restarted"; exit 0; fi

# The remote half, POSIX sh. Arguments: hash, md5, port, verify seconds (all validated above). It travels
# base64-encoded so no quoting layer can change it; collector.py travels on stdin.
read -r -d '' REMOTE <<'SH' || true
set -eu
hash=$1 md5=$2 port=$3 verify_s=$4
d="$HOME/smol-collector"; cd "$d"
exec 9>"$d/.deploy.lock"
flock -n 9 || { echo "another deploy holds $d/.deploy.lock" >&2; exit 75; }
t=$(mktemp "$d/.collector.py.XXXXXX")
trap 'rm -f "$t"' EXIT; trap 'rm -f "$t"; exit 2' HUP INT TERM
cat > "$t"
got=$(md5sum < "$t" | cut -d' ' -f1)
[ "$got" = "$md5" ] || { echo "transfer md5 $got != $md5: nothing changed" >&2; exit 2; }
python3 -c 'import ast, sys; ast.parse(open(sys.argv[1], encoding="utf-8").read())' "$t" \
  || { echo "the new collector.py does not parse: nothing changed" >&2; exit 2; }
bak=$(mktemp -d "$d/backup-$(date +%Y%m%d-%H%M%S)-XXXX") || { echo "could not make a backup dir: nothing changed" >&2; exit 2; }
for f in collector.py collector.hash; do
  [ ! -f "$f" ] || cp -p "$f" "$bak/" || { echo "could not back up $f: nothing changed" >&2; exit 2; }
done
old_pid=$(systemctl --user show -p MainPID --value smol-collector)
chmod 644 "$t"; mv -f "$t" collector.py
printf '%s\n' "$hash" > collector.hash.new; mv -f collector.hash.new collector.hash
echo "BACKUP $bak"
systemctl --user restart smol-collector
# Ask on the address the unit binds: a drop-in (ubox0, 2026-10-28) sets --status-host to the family-VLAN address,
# and then loopback answers nothing. Only a plain address or name is used.
a=$(systemctl --user show -p ExecStart smol-collector | grep -o -- '--status-host [^ ;]*' | tail -1 | cut -d' ' -f2)
case "$a" in ''|*[!0-9A-Za-z.:-]*) a=127.0.0.1 ;; esac
end=$(( $(date +%s) + verify_s )); last=nothing
while [ "$(date +%s)" -lt "$end" ]; do
  pid=$(systemctl --user show -p MainPID --value smol-collector)
  if v=$(curl -fsS -m 2 "http://$a:$port/api/version" 2>/dev/null); then
    last=$(printf '%s' "$v" | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d.get("hash",""), d.get("pid",""))' 2>/dev/null || echo unparsable)
    if [ "$last" = "$hash $pid" ] && [ "$pid" != 0 ] && [ "$pid" != "$old_pid" ]; then
      echo "VERIFIED /api/version reports $hash from pid $pid (MainPID; was $old_pid)"; exit 0
    fi
  fi
  sleep 1
done
echo "NOT VERIFIED within ${verify_s}s: /api/version said '$last', MainPID $pid (was $old_pid). Rollback: copy $bak/* back and restart" >&2
exit 1
SH
B64="$(printf '%s' "$REMOTE" | base64 -w0)"
rc=0
timeout $((VERIFY_S + 60)) "${SSH[@]}" "$HOST" \
  "sh -c \"\$(echo $B64 | base64 -d)\" deploy $HASH $LOCAL_MD5 $PORT $VERIFY_S" < collector/collector.py || rc=$?
case "$rc" in
  0) exit 0 ;;
  75) exit 75 ;;
  2) exit 2 ;;
  124) echo "NOT VERIFIED: the deploy session did not finish within $((VERIFY_S + 60)) s" >&2; exit 1 ;;
  255) echo "could not reach $HOST, or the session dropped (look for a backup-* dir there)" >&2; exit 1 ;;
  *) exit 1 ;;
esac
