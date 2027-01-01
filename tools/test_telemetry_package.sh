#!/usr/bin/env bash
# test_telemetry_package.sh — #606: every live fleet member has telemetry sensors, and the checked-in
# package is what the generator renders. Observes each arm red (scratch copies; the repo is untouched).
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 2
G=tools/build_telemetry_package.py
pkg=ha/packages/smol_telemetry.yaml
pass=0; fail=0
ck() { if [ "$2" = "$3" ]; then pass=$((pass+1)); printf '  ok   %s\n' "$1"; else fail=$((fail+1)); printf '  FAIL %s (rc %s, want %s)\n' "$1" "$3" "$2"; fi; }
rc() { "$@" >/dev/null 2>&1; echo $?; }

ck "the package matches a fresh render"            0 "$(rc python3 $G --check)"
ck "no fleet member lacks a sensor"                0 "$(rc python3 $G --fleet-gaps)"

# the sensors themselves, read from the package text (not from the generator's own bookkeeping)
read -r -a fleet <<<"$(sed -n 's/^fleet:[[:space:]]*//p' ha/telemetry/nodes.txt | head -1)"
[ "${#fleet[@]}" -gt 0 ] || { echo "  FAIL no fleet: line in nodes.txt"; exit 1; }
for id in "${fleet[@]}"; do
  grep -q "unique_id: smol_${id}_mac_health" $pkg; ck "id$id has a mac_health sensor"  0 "$?"
  grep -q "unique_id: smol_${id}_mac_ok_mirror" $pkg; ck "id$id has the diag MAC mirrors" 0 "$?"
done
# ota sensors only for ids whose firmware can publish smol/<id>/ota/progress (clock tiers)
for id in 8 50 51; do
  grep -q "unique_id: smol_${id}_ota_death" $pkg; ck "id$id has an ota_death sensor" 0 "$?"
done
for id in 162 236; do
  grep -q "smol_${id}_ota" $pkg; ck "id$id (GUI flavor, no ota/progress publisher) has no ota sensor" 1 "$?"
done

# perturbation 1: a fleet member removed from the node list -> the gap check is red
tmp="$(mktemp -d -p "${TMPDIR:-$HOME/.cache}" telpkg.XXXXXX)" && [ -d "$tmp" ] || exit 2
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/tools" "$tmp/ha/telemetry" "$tmp/ha/packages"
cp $G "$tmp/tools/"; cp ha/telemetry/* "$tmp/ha/telemetry/"; cp $pkg "$tmp/ha/packages/"
sed -i '/^236 /d' "$tmp/ha/telemetry/nodes.txt"
ck "perturb: fleet id236 dropped from nodes.txt -> gap check red" 1 "$(rc python3 "$tmp/tools/$(basename $G)" --fleet-gaps)"
ck "perturb: ... and the package is then stale -> drift red"      1 "$(rc python3 "$tmp/tools/$(basename $G)" --check)"
# perturbation 2: hand edit of the generated package -> drift red
cp ha/telemetry/nodes.txt "$tmp/ha/telemetry/nodes.txt"; echo "# hand edit" >> "$tmp/ha/packages/smol_telemetry.yaml"
ck "perturb: hand edit of the package -> drift red"               1 "$(rc python3 "$tmp/tools/$(basename $G)" --check)"

printf '%s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
