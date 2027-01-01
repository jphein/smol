#!/usr/bin/env python3
"""Generate ha/packages/smol_telemetry.yaml from ha/telemetry/ (#606, Part of #356).

The per-node sensor blocks used to be hand-copied for fixed ids, so every node that joined the
fleet after id 8 had no ota_death / mac_health sensor and the generated telemetry view (jphein/ha
#368) drew no tile for it. Now:

  ha/telemetry/nodes.txt                 which ids get which sensors (ota / diag), and the live fleet
  ha/telemetry/smol_telemetry.yaml.in    the static text, with `#@@each <cap>` .. `#@@end` blocks
                                         repeated per id that has <cap>, `@ID@` replaced by the id

  tools/build_telemetry_package.py          write the package
  tools/build_telemetry_package.py --check  exit 1 when the package differs from a fresh render
  tools/build_telemetry_package.py --fleet-gaps
                                            exit 1 when a `fleet:` id has no `diag` entry (a live
                                            node with no sensor: the inverse of a dead row)
"""
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
NODES = os.path.join(ROOT, "ha/telemetry/nodes.txt")
TMPL = os.path.join(ROOT, "ha/telemetry/smol_telemetry.yaml.in")
OUT = os.path.join(ROOT, "ha/packages/smol_telemetry.yaml")
CAPS = {"ota", "diag"}


def parse_nodes(path):
    fleet, caps = [], {}
    for n, line in enumerate(open(path, encoding="utf-8"), 1):
        line = line.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("fleet:"):
            fleet = [int(x) for x in line[6:].split()]
            continue
        f = line.split()
        if not f[0].isdigit() or not 0 < int(f[0]) < 256:
            raise SystemExit(f"{path}:{n}: bad node id {f[0]!r}")
        bad = set(f[1:]) - CAPS
        if bad or len(f) < 2:
            raise SystemExit(f"{path}:{n}: unknown or missing capability {sorted(bad)}")
        if int(f[0]) in caps:
            raise SystemExit(f"{path}:{n}: id {f[0]} listed twice")
        caps[int(f[0])] = set(f[1:])
    return fleet, caps


def render(caps, tmpl_text):
    out, i, lines = [], 0, tmpl_text.split("\n")
    while i < len(lines):
        l = lines[i]
        if l.startswith("#@@each "):
            cap = l.split()[1]
            j = i + 1
            while lines[j] != "#@@end":
                j += 1
            body = "\n".join(lines[i + 1 : j])
            for nid in sorted(k for k, v in caps.items() if cap in v):
                out.append(body.replace("@ID@", str(nid)))
            i = j + 1
            continue
        out.append(l)
        i += 1
    return "\n".join(out)


def fleet_gaps(fleet, caps):
    return [i for i in fleet if "diag" not in caps.get(i, set())]


def main(argv):
    fleet, caps = parse_nodes(NODES)
    gaps = fleet_gaps(fleet, caps)
    if "--fleet-gaps" in argv:
        for i in gaps:
            print(f"fleet member id{i} has no sensor in ha/telemetry/nodes.txt")
        return 1 if gaps else 0
    text = render(caps, open(TMPL, encoding="utf-8").read())
    if "--check" in argv:
        cur = open(OUT, encoding="utf-8").read() if os.path.exists(OUT) else ""
        if cur != text:
            print("ha/packages/smol_telemetry.yaml differs from a fresh render: run tools/build_telemetry_package.py")
            return 1
        print("ok: package matches template + nodes")
        return 0
    open(OUT, "w", encoding="utf-8").write(text)
    print(f"wrote {OUT} ({len(caps)} nodes)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
