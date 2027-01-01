#!/usr/bin/env python3
"""#322: every discovery config that carries a device block must PIN its entity_id with
`default_entity_id`, never rely on `object_id`.

Why a text checker, and why this one exists.

`object_id` in an MQTT discovery config does not pin the entity_id: with a device block, HA
builds the id from the DEVICE NAME and ignores it. That was measured on the live HA (2026.12.3,
2026-12-26, throwaway id smol_probe254, all cleaned up):

    has_entity_name + object_id            + device  -> sensor.smol_254_throwaway_probe_temp   (doubled)
    has_entity_name + default_entity_id    + device  -> sensor.smol_254_temp_b                 (pinned)
    the same two shapes for the `update` component    -> the same split

So a newly provisioned board gets `sensor.smol_191_draconic_dominion_temp` instead of
`sensor.smol_191_temp` unless the config says `default_entity_id`. The old comments in wifi.rs
claimed `object_id` "kills the doubling"; it never did, and the clean ids that existed survived by
registry stickiness (HA never re-derives an existing entity_id), which is why nothing looked wrong
on the one board anyone watched.

The discovery JSON is built inline in async fns, so there is no pure function a host test can call.
This checker reads the comment-stripped source instead, and covers the shapes a refactor could
bring back:

  1. object-id    a device-block config carries `object_id` (the folklore key)
  2. no-pin       a device-block config carries no `default_entity_id` at all
  3. no-domain    `default_entity_id` without a `sensor.` / `update.` / `binary_sensor.` prefix
                  (HA rejects or mis-reads an id with no domain; the prefix is part of the contract)
  4. no-id        the pinned id does not embed the node id placeholder (`smol_{}`), i.e. every
                  node would claim the same entity_id
  5. roster       the number of device-block configs differs from EXPECTED_CONFIGS, in BOTH
                  directions: adding a config without listing it fails, and so does deleting one
                  (a checker that finds nothing must not pass: 0 found is a failure)

It does NOT cover the DIAG family: those rows deliberately carry NO device block (#309), so their
entity_id comes from `name` and is deterministic.

Usage: check_discovery_entity_id.py [ROOT]      exit 0 clean, 1 a rule broke, 2 cannot read.
"""
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from rust_comments import strip_comments  # noqa: E402  (#426 one implementation, imported)

WIFI = "rust/clock/src/net/wifi.rs"

# The four configs that carry a device block today: the three typed telemetry rows share ONE
# format string (the telemetry loop), plus the gateway's own `uplink`, plus the Update entity for
# the gateway and the one for a relayed leaf. Declared here so a fifth is a conscious edit.
EXPECTED_CONFIGS = 4

LITERAL = re.compile(r'"(?:[^"\\\n]|\\.)*"')
DOMAIN = r"(?:sensor|update|binary_sensor)"


def configs(text: str):
    """String literals that look like a discovery config WITH a device block."""
    for m in LITERAL.finditer(text):
        lit = m.group(0)
        if ("unique_id" in lit or "uniq_id" in lit) and ('\\"device\\"' in lit or '\\"dev\\"' in lit):
            yield lit


def check(root: Path):
    src = root / WIFI
    try:
        text = strip_comments(src.read_text(encoding="utf-8", errors="replace"))
    except OSError as e:
        return 2, [f"cannot read {src}: {e}"]
    found = list(configs(text))
    errs = []
    for lit in found:
        head = lit[:90]
        if "object_id" in lit or "obj_id" in lit:
            errs.append(f"object-id: a device-block config carries object_id (HA ignores it): {head}")
        if "default_entity_id" not in lit:
            errs.append(f"no-pin: a device-block config has no default_entity_id: {head}")
            continue
        m = re.search(r'\\"default_entity_id\\":\\"([^"\\]*)\\"', lit)
        val = m.group(1) if m else ""
        if not re.match(rf"^{DOMAIN}\.", val):
            errs.append(f"no-domain: default_entity_id {val!r} has no sensor./update./binary_sensor. prefix: {head}")
        if "smol_{}" not in val:
            errs.append(f"no-id: default_entity_id {val!r} does not embed the node id (smol_{{}}): {head}")
    if len(found) != EXPECTED_CONFIGS:
        errs.append(
            f"roster: found {len(found)} device-block discovery configs, expected {EXPECTED_CONFIGS} "
            f"(update EXPECTED_CONFIGS in tools/check_discovery_entity_id.py if you added or removed one)"
        )
    return (1 if errs else 0), errs


def main(argv):
    root = Path(argv[1]) if len(argv) > 1 else Path(__file__).resolve().parent.parent
    rc, errs = check(root)
    if rc == 2:
        print("check_discovery_entity_id: " + errs[0], file=sys.stderr)
        return 2
    for e in errs:
        print("FAIL " + e)
    if rc == 0:
        print(f"check_discovery_entity_id: {EXPECTED_CONFIGS} device-block discovery configs, all pinned with default_entity_id")
    return rc


if __name__ == "__main__":
    sys.exit(main(sys.argv))
