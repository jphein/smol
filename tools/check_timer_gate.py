#!/usr/bin/env python3
"""check_timer_gate.py — #514. Pin the condition that keeps main.rs's `block_on(run(()))` safe.

WHY
  On the non-`wifi` tier, `main.rs` drives the WHOLE superloop with `embassy_futures::block_on`,
  which supplies its own waker. Any `embassy_time::Timer` polled under it panics at
  `embassy-executor/src/raw/waker.rs:35` ("Found waker not created by the Embassy executor"):
  the brick-class panic found on the STEP T bench soak at `mode.rs:2488`.

  That site is safe today for one reason only: `embassy-time` is `wifi`-gated, so on a non-`wifi`
  tier the timer queue is not compiled and a `Timer` cannot be built. The safety is a property of
  a Cargo FEATURE LIST, not of main.rs, and nothing connected the two. Someone moving
  `dep:embassy-time` to a broader feature, or making it unconditional, makes a sensible
  dependency change in another file and nothing fails. This check is that connection.

WHAT IT CHECKS (text only, no cargo)
  1. `embassy-time` is an OPTIONAL dependency in every dependency table that names it
     ([dependencies], [target.*.dependencies]). A non-optional one is compiled on every tier.
  2. Every feature (and `default`) whose transitive closure activates embassy-time also has
     `wifi` in that closure. Activation = `dep:embassy-time`, `embassy-time/<feat>` (which
     enables the optional dep) or a bare `embassy-time`. `embassy-time?/<feat>` does NOT
     activate it (it only forwards a feature when something else did) and is not counted.

WHAT IT DOES NOT CHECK
  A DIFFERENT dependency pulling embassy-time in non-optionally (transitively). Today the
  crates that use it (esp-rtos, embassy-net) are themselves `wifi`-gated, which check 2 does not
  see. #514's census: esp-radio 0.18's src/ names embassy_time nowhere.

Usage: check_timer_gate.py [path/to/Cargo.toml]   (default: rust/clock/Cargo.toml in this repo)
Exit:  0 the gate holds · 1 it does not (the reason is printed) · 2 the file cannot be read
"""
import pathlib
import sys
import tomllib

DEP = "embassy-time"
GATE = "wifi"
WHY = (
    "`main.rs`'s `block_on(run(()))` on the non-wifi tier is safe ONLY because the timer queue is "
    "not compiled there; with embassy-time available, any `Timer` reachable from `run()` panics at "
    "`waker.rs:35` over the entire superloop. Either keep it `wifi`-gated, or convert that entry "
    "point off `block_on` first (#514)."
)


def dep_tables(doc):
    """Yield (label, table) for every dependency table in the manifest."""
    for key in ("dependencies", "build-dependencies"):
        if key in doc:
            yield key, doc[key]
    for tname, t in doc.get("target", {}).items():
        for key in ("dependencies", "build-dependencies"):
            if key in t:
                yield f"target.{tname}.{key}", t[key]


def activates(item):
    """True if a feature-list item turns the optional embassy-time dependency on."""
    if item == f"dep:{DEP}" or item == DEP:
        return True
    if item.startswith(f"{DEP}/"):
        return True
    return False  # `embassy-time?/x` forwards only; anything else names another feature or dep


def closure(features, name, seen=None):
    """All items reachable from feature `name`, following items that name other features."""
    seen = set() if seen is None else seen
    for item in features.get(name, []):
        if item in seen:
            continue
        seen.add(item)
        if item in features:
            closure(features, item, seen)
    return seen


def check(doc):
    problems = []
    named = False
    for label, table in dep_tables(doc):
        spec = table.get(DEP)
        if spec is None:
            continue
        named = True
        optional = isinstance(spec, dict) and spec.get("optional") is True
        if not optional:
            problems.append(f"`{DEP}` in [{label}] is not `optional = true`: it is compiled on every tier.")
    features = doc.get("features", {})
    for feat in sorted(features):
        reach = closure(features, feat)
        if any(activates(i) for i in reach) and feat != GATE and GATE not in reach:
            problems.append(f"feature `{feat}` enables `{DEP}` without enabling `{GATE}`.")
    return named, problems


def main(argv):
    if len(argv) > 1:
        path = pathlib.Path(argv[1])
    else:
        path = pathlib.Path(__file__).resolve().parent.parent / "rust/clock/Cargo.toml"
    try:
        doc = tomllib.loads(path.read_text())
    except (OSError, tomllib.TOMLDecodeError) as e:
        print(f"check_timer_gate: cannot read {path}: {e}", file=sys.stderr)
        return 2
    named, problems = check(doc)
    if not named:
        print(f"check_timer_gate: `{DEP}` is not a dependency of {path.name}; nothing to gate.")
        return 0
    if problems:
        print(f"`dep:{DEP}` has left the `{GATE}` feature:")
        for p in problems:
            print(f"  - {p}")
        print(WHY)
        return 1
    print(f"check_timer_gate: `{DEP}` is optional and enabled only under `{GATE}`.")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
