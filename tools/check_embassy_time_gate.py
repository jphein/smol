#!/usr/bin/env python3
"""#514: pin the condition that keeps main.rs's `block_on(run(()))` safe.

THE DECISION. On the no-radio tier `main.rs` drives the ENTIRE superloop future under
`embassy_futures::block_on`, which polls with its own waker (a null-pointer `RawWakerVTable`).
Any `embassy_time::Timer` polled under that waker panics at `embassy-executor/src/raw/waker.rs:35`
("Found waker not created by the Embassy executor") — the brick-class panic the STEP T bench soak
found at `mode.rs:2488`, except here it would be every await in the program.

THE CONDITION IT RESTS ON. That site is safe for exactly one reason: `dep:embassy-time` sits in the
`wifi` feature list, so on the not(wifi) tier the timer queue is not compiled and a `Timer` is
unconstructible. That is a property of rust/clock/Cargo.toml, not of main.rs, and nothing connected
the two: moving `dep:embassy-time` to `hw` (or making it unconditional) is a sensible dependency
change in a different file, it compiles, and nothing fails.

WHAT THIS CHECKS (text only, zero build cost):
  1. main.rs still has `block_on(run(` outside comments. If it does not, the decision this arm
     guards has moved: exit 2, so the arm is deleted or re-pointed on purpose, never left green
     over nothing.
  2. Every `embassy-time` dependency declaration (by key or `package =`) is `optional = true`.
  3. Every feature that directly activates it (`dep:embassy-time`, `embassy-time`, or the non-weak
     `embassy-time/<feat>`) is `wifi` or a feature that transitively enables `wifi`.
  4. `wifi` itself still activates it (else the arm would be checking a name nothing uses).

WHAT IT DOES NOT CHECK: a NON-optional dependency that itself depends on embassy-time. Today the
reverse closure in the default tier is empty (`cargo tree -i embassy-time` on the default features
matches no package; under `wifi` it is clock + embassy-net, both wifi-gated). `cargo tree` is the
full instrument, but it needs the registry and so does not belong in a zero-cost arm.

Usage: tools/check_embassy_time_gate.py [repo-root]   (exit 0 ok, 1 violation, 2 malformed)
"""
import re
import sys
import tomllib
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent))
from rust_comments import strip_comments  # noqa: E402  (#426 — one implementation, imported)

DEP = "embassy-time"
GATE = "wifi"
BLOCK_ON_RE = re.compile(r"block_on\s*\(\s*run\s*\(")
REASON = (
    "`dep:embassy-time` has left the `wifi` feature. `main.rs`'s `block_on(run(()))` on the "
    "non-wifi tier is safe ONLY because the timer queue is not compiled there — with embassy-time "
    "available, any `Timer` reachable from `run()` panics at `waker.rs:35` over the entire "
    "superloop. Either keep it `wifi`-gated, or convert that entry point off `block_on` first."
)


def dep_tables(doc):
    yield "dependencies", doc.get("dependencies") or {}
    for cfg, t in (doc.get("target") or {}).items():
        yield f"target.{cfg}.dependencies", (t or {}).get("dependencies") or {}


def activates(entry, keys):
    if entry.startswith("dep:"):
        return entry[4:] in keys
    if "/" in entry:
        pkg = entry.split("/", 1)[0]
        return not pkg.endswith("?") and pkg in keys
    return entry in keys


def closure(name, features):
    seen, stack = set(), [name]
    while stack:
        f = stack.pop()
        if f in seen:
            continue
        seen.add(f)
        stack.extend(e for e in features.get(f, []) if e in features)
    return seen


def main(root):
    clock = Path(root) / "rust" / "clock"
    try:
        main_rs = (clock / "src" / "main.rs").read_text()
        doc = tomllib.loads((clock / "Cargo.toml").read_text())
    except (OSError, tomllib.TOMLDecodeError) as exc:
        print(f"embassy-time gate: cannot read the tree: {exc}")
        return 2

    if not BLOCK_ON_RE.search(strip_comments(main_rs)):
        print("embassy-time gate: main.rs no longer contains `block_on(run(` — the decision this "
              "arm guards has moved. If the entry point was converted off block_on, delete this "
              "arm (tools/gate.sh, #514); if it was renamed, re-point BLOCK_ON_RE.")
        return 2

    keys, errors = set(), []
    for where, table in dep_tables(doc):
        for key, spec in table.items():
            pkg = spec.get("package", key) if isinstance(spec, dict) else key
            if pkg != DEP:
                continue
            keys.add(key)
            if not (isinstance(spec, dict) and spec.get("optional") is True):
                errors.append(f"[{where}] {key} is not `optional = true` — it is compiled on every tier")
    if not keys:
        print(f"embassy-time gate: no `{DEP}` dependency found in rust/clock/Cargo.toml — the arm "
              "cannot see; if it was removed outright, delete this arm (#514)")
        return 2

    features = doc.get("features") or {}
    for feat, entries in features.items():
        hits = [e for e in entries if activates(e, keys)]
        if hits and GATE not in closure(feat, features):
            errors.append(f"feature `{feat}` activates {', '.join(hits)} without enabling `{GATE}`")

    if errors:
        for e in errors:
            print(f"embassy-time gate: {e}")
        print(REASON)
        return 1
    # After the violation scan, so "moved from wifi to hw" reports the hazard, not this.
    if not any(activates(e, keys) for e in features.get(GATE, [])):
        print(f"embassy-time gate: the `{GATE}` feature no longer lists `dep:{DEP}` — the arm is "
              "checking a name nothing activates; re-point it (#514)")
        return 2
    print(f"embassy-time gate: `{DEP}` is optional and activated only under `{GATE}`; "
          "main.rs's not(wifi) block_on(run(())) has no timer queue to register with")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).resolve().parent.parent))
