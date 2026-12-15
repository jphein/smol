#!/usr/bin/env bash
# deploy.sh — put this repo's collector.py on the live host and PROVE it is the one serving.
#
#   collector/deploy.sh [--dry-run]        # host: $COLLECTOR_HOST (default disks)
#
# Refuses a dirty collector/ (what is deployed must be a commit). Backs the live file up as
# collector.py.bak-<stamp>, copies the new one in, writes collector.hash = the last commit that
# touched collector/, restarts the user unit, then polls /api/version until it reports that hash
# (exit 0) or 20 s pass (exit 1). Exit 2 = could not start (dirty tree, no ssh). Flow 903f9cf9.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
HOST="${COLLECTOR_HOST:-disks}"
DIR='~/smol-collector'
PORT="${COLLECTOR_STATUS_PORT:-9998}"
DRY=0
case "$#:${1:-}" in
  0:) ;;
  1:--dry-run) DRY=1 ;;
  *) echo "usage: $0 [--dry-run]" >&2; exit 2 ;;
esac

if [ -n "$(git status --porcelain -- collector/)" ]; then
  echo "refusing: collector/ has uncommitted changes; deploy a commit" >&2; exit 2
fi
HASH="$(git log -1 --format=%h --abbrev=7 -- collector/)"
[[ "$HASH" =~ ^[0-9a-f]{7,40}$ ]] || { echo "could not read the collector's commit" >&2; exit 2; }
LOCAL_MD5="$(md5sum collector/collector.py | cut -d' ' -f1)"
LIVE_MD5="$(ssh -n -o BatchMode=yes -o ConnectTimeout=10 "$HOST" "md5sum $DIR/collector.py 2>/dev/null | cut -d' ' -f1")" \
  || { echo "could not reach $HOST" >&2; exit 2; }
echo "host $HOST · commit $HASH · live md5 ${LIVE_MD5:-none} · repo md5 $LOCAL_MD5"
if [ "$DRY" -eq 1 ]; then echo "dry run: nothing copied, nothing restarted"; exit 0; fi

STAMP="$(date +%Y%m%d-%H%M%S)"
ssh -n -o BatchMode=yes "$HOST" "cd $DIR && { [ ! -f collector.py ] || cp -p collector.py collector.py.bak-$STAMP; }"
ssh -o BatchMode=yes "$HOST" "cat > $DIR/collector.py.new && mv $DIR/collector.py.new $DIR/collector.py" < collector/collector.py
ssh -n -o BatchMode=yes "$HOST" "printf '%s\n' $HASH > $DIR/collector.hash && systemctl --user restart smol-collector"
for _ in $(seq 1 20); do
  sleep 1
  # Ask on the address the unit really binds: a drop-in (ubox0, 2026-10-28) sets --status-host to the family-VLAN
  # address so status.realm.watch can probe it, and then loopback answers nothing. Loopback is the code's default.
  got="$(ssh -n -o BatchMode=yes "$HOST" "a=\$(systemctl --user show -p ExecStart smol-collector | grep -o -- '--status-host [^ ;]*' | tail -1 | cut -d' ' -f2); curl -s -m 2 http://\${a:-127.0.0.1}:$PORT/api/version" 2>/dev/null \
         | python3 -c 'import json,sys; print(json.load(sys.stdin).get("hash",""))' 2>/dev/null || true)"
  if [ "$got" = "$HASH" ]; then echo "live: /api/version reports $HASH (backup collector.py.bak-$STAMP)"; exit 0; fi
done
echo "NOT VERIFIED: /api/version did not report $HASH within 20 s (last: '${got:-nothing}'). Backup: $DIR/collector.py.bak-$STAMP" >&2
exit 1
