# smol: notes for agents

Start with `ONBOARDING.md`, which covers the build, the tiers, the board files and the gate.
Status lives in issue #148, and `tools/status_check.sh` re-tests its claims.

## The merge gate

GitHub Actions are off as a gate on jphein repos (JP 2026-12-15). A PR merges on this gate, run on
**serialhub** through the heavy-job queue (`~/Projects/dreamteam/scripts/heavy-run.sh --who <lane>`),
in a fresh clone checked out at the PR head:

1. `SMOL_GATE_SLOW=1 tools/gate.sh` runs host, fw and excl, plus the OTA-verify suite (#533,
   about 400 s), which a plain `gate.sh` skips.
   A heavy job holds its slot for one hour at most, and a loaded host can need longer. Then run the
   arms as separate jobs at the same head: `SMOL_GATE_SLOW=1 tools/gate.sh host`, `tools/gate.sh fw`
   and `tools/gate.sh excl`, with a clone of its own for each job that runs at the same time.
   Together they are what `all` runs, and all three must be green.
2. `. ~/export-esp.sh && tools/gate.sh hand` compiles every `[hand_build]` row (the S3 gateway
   and station) with the pinned Xtensa fork. `tools/build_hand.sh` refuses any other `esp` release
   (`XTENSA_PIN`).

The evidence on the PR is both runs' last lines: `gate rc=0 at <time> head <full sha>`. Both must be
at the head that merges.

The steps the retired workflows ran, and where each one runs now:

| Retired workflow, job | Runs now in |
|---|---|
| `fw-gate.yml` host verifier suites | `tools/gate.sh` (`host`) |
| `fw-gate.yml` tiers + clippy + stack floor | `tools/gate.sh` (`fw`) |
| `fw-gate.yml` tier exclusions (#351) | `tools/gate.sh` (`excl`) |
| `fw-gate.yml` OTA-verify suite (#533) | `SMOL_GATE_SLOW=1 tools/gate.sh` |
| `fw-gate.yml` hand builds (#548), incl. the toolchain pin assertion | `tools/gate.sh hand` (pin: `tools/build_hand.sh`, held by `tools/test_build_hand.sh` case 5) |
| `xtensa-spike.yml` (a runner-provisioning spike, not a gate) | retired with Actions; the S3 builds in `tools/gate.sh hand` |
| `status-check.yml` (weekly #148 re-test) | `tools/status_check.sh` by hand after any #148 edit (DOC-UPKEEP step 3) |

Two more workflows published and did not gate: `release-targets.yml` (the public nightly) and `pages.yml`
(the site). Both jobs run from a lane host since 2027-01-01 (Flow 0d3d5064). The workflows are deleted (#634)
and Actions is off on this repo, so a workflow file added here does nothing.

### Publishing from a host

| Was | Now |
|---|---|
| `release-targets.yml` (nightly 07:47 UTC) | `tools/release_host.sh` through heavy-run, timer `tools/host/smol-nightly.{service,timer}` |
| `pages.yml` (on push touching `site/`) | `tools/publish_pages.sh --if-changed`, timer `tools/host/smol-pages.{service,timer}` (hourly :17) |

`release_host.sh` runs only at the path the Actions runner built at, because the image depends on it;
`tools/host/at_canonical.sh` binds the clone there for one run, in a mount namespace of its own (passwordless
sudo; nothing to unmount). By hand: `tools/host/at_canonical.sh bash tools/release_host.sh --stage-only DIR`.
Otherwise it is the workflow's runner, nothing more: the same three target groups through
`tools/release_targets.sh`, the GUI credential selftest (on an archive copy), and the unchanged
`tools/publish_nightly.sh` (same names, same SHA256SUMS manifests). Main only, clean tree, pinned
toolchains (espflash 4.7.0, the Rust release `rust-toolchain.toml` pins, `rustc +esp` at `XTENSA_PIN`), else exit 2 before
any build. `--stage-only DIR` tries a build from any ref without publishing. Tests:
`tools/test_release_host.sh`.

`publish_pages.sh` commits `site/` of origin's main (the committed blobs, no attributes applied), the stamped `version.json` and
an empty `.nojekyll` to `gh-pages` with git plumbing; Pages serves branch `gh-pages`, path `/`. Without
`.nojekyll` a branch site needs Actions for its Jekyll build. With it the push deploys while Actions is off
(read back 2027-01-01: live about 10 s after the push). Tests: `tools/test_publish_pages.sh`.

Host setup (serialhub, once): espflash 4.7.0 from its release zip, sha256 checked, into `~/.cargo/bin`;
`git clone` the repo to `~/srv/wt/smol-nightly` and `~/srv/wt/smol-pages` (the latter with
`user.name`/`user.email` in its git config); copy `tools/host/smol-*` to `~/.config/systemd/user/`,
`systemctl --user daemon-reload`, enable both timers. Proof lines: the nightly's
`SHA256SUMS-<date>-g<hash>` on the `nightly` release naming main's hash, and
`https://jphein.github.io/smol/version.json` naming the same hash after the Pages source is switched to
`gh-pages`.

### The Xtensa toolchain on a gate host

serialhub has it (installed 2026-12-20). On a new host use these pins:
espup 0.17.1, `espup install --toolchain-version 1.95.0.0 --targets esp32s3 --export-file
~/export-esp.sh`. Bump `XTENSA_PIN` in `tools/build_hand.sh` and this file
together.
