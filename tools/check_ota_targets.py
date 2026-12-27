#!/usr/bin/env python3
"""check_ota_targets.py — #610: the watch's OTA_TARGET ids and targets/*/target.toml are one list.

A signed update manifest may name its board as a 4th field, and the watch refuses one that names
another board. The firmware's own id is a string per board feature in
`targets/c6-watch/src/net/ota_http.rs`; the publisher's comes from the target's manifest. If the two
ever differ, a watch refuses its own updates, and the only way back is a cable.

`targets/<name>/target.toml` is the list. For each one with `gui_artifact = true`, the firmware must
have exactly one arm: `#[cfg(feature = "<gui_board>")] const OTA_TARGET: &str = "<name>";`, and no
other arms. The signed-manifest parser must be called once, with OTA_TARGET. An id is at most 9
characters: the widest manifest text (10-digit build and size, 64-hex digest, three bars) leaves
that much of ota-proto's 96-byte SIGNED_MSG_MAX.

Usage: check_ota_targets.py [ROOT]
Exit: 0 they agree · 1 they do not · 2 COULD NOT CHECK (nothing to read is never "nothing wrong").
"""

import re
import sys
import tomllib
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from rust_comments import strip_comments  # noqa: E402  (code only: a commented-out arm is no arm)

SRC = "targets/c6-watch/src/net/ota_http.rs"
PROTO = "targets/c6-watch/crates/ota-proto/src/lib.rs"
ARM = re.compile(r'#\[cfg\(feature = "([^"]+)"\)\]\s*const OTA_TARGET: &str = "([^"]*)";')
CALL = re.compile(r"\bparse_signed_manifest_body\(\s*([^,)]*)")
FIXED = 10 + 1 + 10 + 1 + 64 + 1  # build|size|sha256hex| at their widest


def cannot(msg: str) -> None:
    print(f"CANNOT CHECK: {msg}", file=sys.stderr)
    sys.exit(2)


def main() -> int:
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parent.parent
    try:
        src = strip_comments((root / SRC).read_text(encoding="utf-8"))
        proto = strip_comments((root / PROTO).read_text(encoding="utf-8"))
        manifests = {p: tomllib.loads(p.read_text(encoding="utf-8"))
                     for p in sorted(root.glob("targets/*/target.toml"))}
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as exc:
        cannot(str(exc))

    arms = ARM.findall(src)
    declared = len(re.findall(r"\bconst\s+OTA_TARGET\b", src))
    if not arms or len(arms) != declared:
        cannot(f"{SRC}: {declared} OTA_TARGET declarations, {len(arms)} in the form this reads")
    cap = re.search(r"const SIGNED_MSG_MAX: usize = (\d+);", proto)
    if not cap:
        cannot(f"{PROTO}: no SIGNED_MSG_MAX")
    longest = int(cap.group(1)) - FIXED

    calls = CALL.findall(src)
    if len(calls) != 1:
        cannot(f"{SRC}: {len(calls)} calls of parse_signed_manifest_body, expected 1")

    want: dict[str, str] = {}
    fails: list[str] = []
    if calls[0].strip() != "OTA_TARGET":
        fails.append(f"{SRC}: parse_signed_manifest_body is called with '{calls[0].strip()}', "
                     "not OTA_TARGET")
    for path, m in manifests.items():
        rel, name = path.relative_to(root), m.get("name")
        gui = m.get("gui_artifact", False)
        if not isinstance(gui, bool):  # release_targets.sh reads "true" as true; do not differ
            cannot(f"{rel}: gui_artifact is not a TOML true or false")
        if not gui:
            continue
        board = m.get("gui_board")
        if not (isinstance(name, str) and isinstance(board, str) and name and board):
            cannot(f"{rel}: gui_artifact = true without a name and a gui_board, both strings")
        if name != path.parent.name:
            fails.append(f"{rel}: name is '{name}', the folder is '{path.parent.name}'")
        if board in want:
            fails.append(f"{rel}: {board} is already the board of '{want[board]}'")
        want[board] = name
        if len(name.encode()) > longest or "|" in name:
            fails.append(f"{rel}: '{name}' does not fit a signed manifest "
                         f"(at most {longest} bytes, no '|')")
    if not want:
        cannot("no targets/*/target.toml has gui_artifact = true")

    got: dict[str, str] = {}
    for board, target in arms:
        if board in got:
            fails.append(f"{SRC}: two OTA_TARGET arms for {board}")
        got[board] = target
    for board in sorted(want.keys() | got.keys()):
        if want.get(board) != got.get(board):
            fails.append(f"{board}: target.toml says {want.get(board)!r}, "
                         f"OTA_TARGET says {got.get(board)!r}")

    for f in fails:
        print(f"FAIL {f}")
    if fails:
        print("A watch whose id differs from its manifest's refuses its own updates (#610).")
        return 1
    print(f"{len(want)} OTA target ids agree: " + ", ".join(sorted(want.values())))
    return 0


if __name__ == "__main__":
    sys.exit(main())
