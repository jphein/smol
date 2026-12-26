#!/usr/bin/env bash
# test_check_discovery_entity_id.sh — proves tools/check_discovery_entity_id.py can FAIL (#322).
#
# The rule it guards is not a style preference: `object_id` does not pin an MQTT-discovered
# entity's id (measured on HA 2026.12.3: has_entity_name + object_id + device gave
# sensor.smol_254_throwaway_probe_temp), `default_entity_id` does. A checker that only ever
# passes is the same failure wearing a green badge, so every arm below MUTATES A COPY of wifi.rs
# into one specific broken shape and asserts the checker goes red FOR THE RIGHT REASON. A clean
# baseline must stay green, and a checker that cannot read its input must not pass.
#
# SAFETY: every arm works on a copy under mktemp; no git command, no write inside the repo.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CHK="$ROOT/tools/check_discovery_entity_id.py"
SRC="$ROOT/rust/clock/src/net/wifi.rs"
pass=0; fail=0
ok(){ pass=$((pass+1)); echo "ok   - $1"; }
no(){ fail=$((fail+1)); echo "FAIL - $1"; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# A fresh copy of the one source file, at the path the checker expects.
seed() {
  rm -rf "$work/tree"
  mkdir -p "$work/tree/rust/clock/src/net"
  cp "$SRC" "$work/tree/rust/clock/src/net/wifi.rs"
}
W() { echo "$work/tree/rust/clock/src/net/wifi.rs"; }

# expect <label> <want-rc> <want-text>: run the checker on the mutated tree.
expect() {
  local label="$1" want="$2" text="$3" out rc
  out="$(python3 -I "$CHK" "$work/tree" 2>&1)"; rc=$?
  if [ "$rc" -eq "$want" ] && printf '%s' "$out" | grep -q -- "$text"; then ok "$label"
  else no "$label (rc=$rc, wanted $want and '$text')"; printf '%s\n' "$out" | sed 's/^/        /' | head -6; fi
}

# 0. The real tree is clean.
seed
expect "baseline: the shipped wifi.rs is clean" 0 "all pinned with default_entity_id"

# 1. The pre-#322 shape: object_id everywhere. (This is what origin/main had before the fix.)
seed
sed -i 's/\\"default_entity_id\\":\\"sensor\./\\"object_id\\":\\"/g; s/\\"default_entity_id\\":\\"update\./\\"object_id\\":\\"/g' "$(W)"
expect "arm 1: object_id back on every device-block config" 1 "object-id"

# 2. object_id sneaks in NEXT TO a correct pin (the "belt and braces" edit that re-adds the folklore).
seed
sed -i 's/\\"default_entity_id\\":\\"sensor.smol_{}_uplink\\"/\\"object_id\\":\\"smol_{}_uplink\\",\\"default_entity_id\\":\\"sensor.smol_{}_uplink\\"/' "$(W)"
expect "arm 2: object_id alongside default_entity_id" 1 "object-id"

# 3. One config loses its pin entirely (uplink).
seed
sed -i 's/\\"default_entity_id\\":\\"sensor.smol_{}_uplink\\",//' "$(W)"
expect "arm 3: a config with no default_entity_id" 1 "no-pin"

# 4. The pin loses its domain prefix.
seed
sed -i 's/\\"default_entity_id\\":\\"sensor.smol_{}_uplink\\"/\\"default_entity_id\\":\\"smol_{}_uplink\\"/' "$(W)"
expect "arm 4: default_entity_id without a domain prefix" 1 "no-domain"

# 5. The pin does not embed the node id (every node would claim the same entity).
seed
sed -i 's/\\"default_entity_id\\":\\"sensor.smol_{}_uplink\\"/\\"default_entity_id\\":\\"sensor.smol_uplink\\"/' "$(W)"
expect "arm 5: a pin without the node id" 1 "no-id"

# 6. A fifth device-block config appears (copy of the uplink literal line under a new name).
seed
line="$(grep -n 'smol{}_uplk' "$(W)" | head -1 | cut -d: -f1)"
sed -n "${line}p" "$(W)" | sed 's/smol{}_uplk/smol{}_extra/' > "$work/extra.line"
sed -i "${line}r $work/extra.line" "$(W)"
expect "arm 6: roster grows without being declared" 1 "roster"

# 7. A config vanishes (the Update literal stops looking like a device-block config).
seed
sed -i '0,/\\"dev\\":{{\\"ids\\"/s//\\"xdev\\":{{\\"ids\\"/' "$(W)"
expect "arm 7: roster shrinks without being declared" 1 "roster"

# 8. Comments do not count: a pin that exists only in a comment is not a pin.
seed
sed -i 's/\\"default_entity_id\\":\\"sensor.smol_{}_uplink\\",//' "$(W)"
sed -i '1i // "default_entity_id":"sensor.smol_{}_uplink"' "$(W)"
expect "arm 8: a pin that lives only in a comment" 1 "no-pin"

# 9. Fail closed: no source file at all must not pass.
rm -rf "$work/tree"; mkdir -p "$work/tree"
expect "arm 9: unreadable input exits 2" 2 "cannot read"

echo "---"
echo "$pass ok, $fail failed"
[ "$fail" -eq 0 ]
