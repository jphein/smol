#!/usr/bin/env python3
"""test_diag_deviceless.py — DIAG fields resolve from the firmware's DEVICE-LESS discovery entities (row 7279be48).

The firmware publishes DIAG configs with no device block on purpose (wifi.rs "NO `device` BLOCK"), so `own`
(device-attached rows) can never hold them and the VITALS history graphs used to resolve to nothing. These cases pin
what counts as firmware-authored (unique_id `smol_<id>_<key>_mirror`, mqtt, enabled, not a `restored` husk) and that
HEARTBEAT liveness still comes only from device-attached rows. Pure: no HA, no network.
Run: python3 test_diag_deviceless.py   (exit 0 = all pass)
"""
import importlib.util
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
FAILURES = []


def check(label, got, want):
    if got == want:
        print(f"  PASS  {label}")
    else:
        print(f"  FAIL  {label}\n          got:  {got}\n          want: {want}")
        FAILURES.append(label)


def load():
    spec = importlib.util.spec_from_file_location("bcr", os.path.join(HERE, "build_control_room.py"))
    m = importlib.util.module_from_spec(spec)
    os.environ.setdefault("HA_TOKEN", "unused-by-this-pure-test")  # the module reads it at import; nothing connects
    argv, sys.argv = sys.argv, ["test"]
    try:
        spec.loader.exec_module(m)
    finally:
        sys.argv = argv
    return m


def ent(eid, uid, device_id=None, platform="mqtt", disabled_by=None):
    return {"entity_id": eid, "unique_id": uid, "device_id": device_id, "platform": platform, "disabled_by": disabled_by}


def main():
    m = load()
    ents = [
        ent("sensor.smol_7_heap_free", "smol_7_heap_free_mirror"),
        ent("sensor.smol_7_uptime", "smol_7_uptime_mirror"),
        ent("sensor.smol_7_status", "smol7_status", device_id="dev7"),            # device-attached: not diag
        ent("sensor.smol_5_heap_free", "smol5_heap_free_luna"),                   # hand-made uid: not firmware
        ent("sensor.smol_5_uptime", "smol_5_uptime_mirror", platform="template"),  # not mqtt
        ent("sensor.smol_8_heap_free", "smol_8_heap_free_mirror", disabled_by="user"),
        ent("sensor.smol_8_uptime", "smol_8_uptime_mirror"),                      # restored husk (below)
        ent("sensor.smol_99_heap_free", "smol_99_heap_free_mirror"),              # node not in the fleet
        ent("sensor.smol_50_heap_free", "smol_50_heap_free_mirror"),
        {"entity_id": None, "unique_id": "smol_50_uptime_mirror", "platform": "mqtt"},   # malformed row
        "not a dict",
    ]
    st = {"sensor.smol_8_uptime": {"attributes": {"restored": True}},
          "sensor.smol_7_heap_free": {"state": "unavailable", "attributes": {}}}
    got = m.deviceless_diag(ents, st, {5, 7, 8, 50})
    check("only firmware-authored (mirror uid, mqtt, enabled, not restored) rows of fleet nodes",
          got, {7: ["sensor.smol_7_heap_free", "sensor.smol_7_uptime"], 50: ["sensor.smol_50_heap_free"]})

    fw = m.resolve_fw(7, ["sensor.smol_7_status"], got[7])
    check("DIAG heap_free/uptime resolve from the device-less rows",
          (fw["heap_free"], fw["uptime"]), ("sensor.smol_7_heap_free", "sensor.smol_7_uptime"))
    check("a DIAG field the node has not published stays None (no guessing)", fw["boot_slot"], None)
    check("HEARTBEAT still comes only from device-attached rows", fw["status"], "sensor.smol_7_status")

    fw = m.resolve_fw(7, ["sensor.smol_7_status"], ["sensor.smol_7_status_x", "sensor.smol_7_temp"])
    check("a device-less row can NEVER fill a HEARTBEAT field (liveness rule)", fw["temp"], None)

    fw = m.resolve_fw(8, ["sensor.smol_8_heap_free"], ["sensor.smol_8_zz_heap_free"])
    check("a device-attached DIAG row wins over a device-less one (recorder history)",
          fw["heap_free"], "sensor.smol_8_heap_free")

    fw = m.resolve_fw(7, ["sensor.smol_7_status"])
    check("without diag rows the old behaviour holds (None)", fw["heap_free"], None)

    print("ALL PASS" if not FAILURES else f"{len(FAILURES)} FAILED")
    return 1 if FAILURES else 0


if __name__ == "__main__":
    sys.exit(main())
