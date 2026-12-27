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

Two workflows stay on Actions because they publish and do not gate: `release-targets.yml` (the
public nightly) and `pages.yml` (the site).

### The Xtensa toolchain on a gate host

serialhub has it (installed 2026-12-20). On a new host use the same pins as `release-targets.yml`:
espup 0.17.1, `espup install --toolchain-version 1.95.0.0 --targets esp32s3 --export-file
~/export-esp.sh`. Bump `XTENSA_PIN` in `tools/build_hand.sh`, this file and `release-targets.yml`
together.
