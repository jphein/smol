# smol relay collector

> **RETIRED on disks, 2026-12-15 09:31 PST** (Sen's go, Flow 172771ca). smol v2 sends telemetry over MQTT
> (`ha/README.md`), so no firmware sends UDP here. From at least 2026-12-01 every datagram the collector logged
> was a TP-Link Kasa discovery broadcast (`{"system":{"get_sysinfo":{}}}`, XOR "autokey") to the same
> port, 9999, never relay telemetry. Retired as follows: the `smol-collector` user unit is stopped and disabled;
> `collector.jsonl` and `collector.jsonl.1` were moved to `*.archived-20261215` and kept; `collector.py`, its
> `collector.hash` (08408d4, smol#592) and the unit file stay in `~/smol-collector/`. **Rollback:**
> `ssh disks 'systemctl --user enable --now smol-collector'`. The code below stays as the v1 fallback.

The LAN-side receiver for smol's **ESP-NOW → internet relay bridge** (issue #3).
A smol **gateway** node (in WiFi range) reassembles a far **leaf** node's short
telemetry and, on a periodic *flush burst*, UDP-sends it here. This turns the
mesh's "touches the internet" capability into something you can actually watch.

**Stdlib-only Python 3** — no `pip`, no venv. Copy `collector.py` to any homelab
host with `python3` and run it.

## Wire format (what the firmware sends)

Each UDP datagram is **one relayed message**:

```
NNN <telemetry>
```

- `NNN` — the leaf's **3-digit zero-padded** node id (`007`, `042`, …). This is
  exactly what the firmware emits — `rust/clock/src/net/wifi.rs::run_udp_flush`
  builds `dg[0..3]` from the u8 src id, then a space, then the payload.
- `<telemetry>` — up to **256 bytes** of short text (the leaf's sensor line +
  last peer/label). Max datagram = `4 + 256 = 260` bytes.

Default port **9999** = the firmware's `RELAY_COLLECTOR_PORT` placeholder
(`RELAY_COLLECTOR_IP:PORT` default `10.0.11.1:9999`).

## Run

```
python3 collector.py                       # listen on 0.0.0.0:9999 -> ./collector.jsonl
python3 collector.py --port 9999 --status-port 9998
python3 collector.py --jsonl /var/log/smol/collector.jsonl
```

Flags:
- `--host` (default `0.0.0.0`) — UDP bind address (all interfaces).
- `--port` (default `9999`) — UDP port = the firmware's `RELAY_COLLECTOR_PORT`.
- `--jsonl` (default `./collector.jsonl`) — output path.
- `--max-bytes` (default `10485760` = 10 MB) — **rotate** the JSONL to `.1` when a
  line would push it past this size (single backup, atomically overwriting the old
  `.1`; bounds disk to ~2× the cap). `0` disables rotation.
- `--status-port` (default off) — serve the read-only status HTTP on this port.
- `--status-host` (default `127.0.0.1`) — status-page bind address. **Localhost by
  default** — decoupled from `--host` so the UDP listener stays public while the
  status page stays private. Pass `--status-host 0.0.0.0` for a LAN-visible page.

Every datagram is appended to the JSONL file (one JSON object per line) and logged
to stdout. Malformed / non-UTF-8 datagrams are captured raw with `parsed: null` —
the listener never crashes on bad input. The JSONL rotates at `--max-bytes`, so
long-running deploys stay bounded (current + one `.1` backup).

```json
{"recv_iso":"2026-07-07T17:20:01.123+00:00","src_ip":"10.0.11.124","src_port":50123,"raw":"007 chip 21C batt 3.9V","parsed":{"node_id":7,"telemetry":"chip 21C batt 3.9V"}}
```

## Status endpoint (optional, `--status-port`)

A tiny read-only HTTP server (stdlib) on a separate thread:

- `GET /` → `{service, uptime, started, count, messages:[…last 50…]}`
- `GET /api/version` → the realm-sigil `/api/version` contract shape.

**Binds to `127.0.0.1` by default** (decoupled from the UDP `--host`). So on a
deployed host you view it locally — `ssh disks 'curl -s localhost:9998/ | python3
-m json.tool'` — and it is *not* exposed on the LAN unless you pass
`--status-host 0.0.0.0` (or a specific interface IP). The UDP relay listener is
unaffected and stays public. (`/api/version`'s git hash is resolved once at startup
and cached — no per-request subprocess.)

> **realm-sigil note:** CLAUDE.md mandates the realm-sigil version contract for
> HTTP surfaces. The canonical helper
> (`~/Projects/sigil.realm.watch/python/realm_sigil`) needs its full `REALMS`
> wordlist, which we deliberately **do not vendor** here (to stay stdlib-only /
> pip-free). `collector.py` inlines a **minimal** `version_dict` that conforms to
> the contract shape and produces a deterministic name from a *small* embedded
> realm — marked `"sigil": "inline-minimal"` in the payload so it's honest about
> not being canonical. Deploy alongside real realm-sigil for the canonical name.

## Smoke test (no hardware needed)

```
python3 collector.py --status-port 9998 &      # terminal 1
printf '007 chip 21C batt 3.9V' | nc -u -w1 localhost 9999   # terminal 2
tail -n1 collector.jsonl                        # see the row
curl -s localhost:9998/ | python3 -m json.tool  # see it in the status feed
```

(`nc -u -w1` sends one datagram and exits after 1s. On some distros use `ncat -u`.)

## Tests

```
python3 -m unittest discover collector          # from the repo root
cd collector && python3 -m unittest -v          # from here
```

Covers: the `NNN <telemetry>` parser (valid + every malformed case), JSONL row
shape (parsed & malformed), a **real UDP loopback** (send → JSONL row), and the
status endpoint JSON shapes (`/` and `/api/version`, plus a 404).

## Deploy to a homelab host

Pick a host that's reachable from the AP the gateway associates to (e.g.
`familiar` or `disks`), then point the firmware's `RELAY_COLLECTOR_IP` at it.

```
# on katana
scp collector/collector.py collector/smol-collector.service familiar:/tmp/

# on the host (familiar / disks)
mkdir -p ~/smol-collector && mv /tmp/collector.py ~/smol-collector/
sudo mv /tmp/smol-collector.service /etc/systemd/system/
#   edit WorkingDirectory / ExecStart paths in the unit if not ~/smol-collector
sudo systemctl daemon-reload
sudo systemctl enable --now smol-collector
systemctl status smol-collector
journalctl -u smol-collector -f            # watch datagrams arrive
```

Open the UDP port if a firewall is in the way (e.g. `9999/udp`). The status port
binds localhost by default (view via `ssh <host> curl localhost:<status-port>`);
only pass `--status-host 0.0.0.0` if you truly want it LAN-visible.

**Live deploy (retired 2026-12-15, see the top):** ran on **disks** as a *user* service (`~/.config/systemd/user/
smol-collector.service`, linger enabled → survives reboot, no sudo) at
`10.0.11.117:9999`. Redeploy with `collector/deploy.sh` (from a clean checkout; `--dry-run` first).
It works in one ssh session and holds `~/smol-collector/.deploy.lock` for all of it:
1. It refuses a transfer that fails the md5 check or doesn't parse.
2. It copies the old `collector.py` and `collector.hash` into `backup-<stamp>-XXXX/`. To roll back, copy both back and restart.
3. It moves the new file into place and writes `collector.hash` (the last commit that touched `collector/`).
4. It restarts the user service.
5. It exits 0 only when `/api/version` reports that hash from the pid that systemd now has as MainPID.

Exit codes: 1 = deployed but not verified · 2 = nothing changed · 75 = another deploy is running.

A copied file has no git beside it, so without the stamp the hash read `dev` (Flow 903f9cf9: realm-sigil coverage needs a real commit). `collector/test_deploy.sh` runs every exit against a fake host.

## Honesty / security

- **No auth, no TLS.** This mirrors the firmware's plain-UDP reality — ESP-NOW
  itself is unauthenticated and the relay is LAN-trusted telemetry. Any host that
  can reach the UDP port can inject a datagram with any node id. Run it **only on
  a trusted LAN**; do not expose the port to the internet.
- **The firmware's collector IP is a compile-time constant** (`RELAY_COLLECTOR_IP`
  / `RELAY_COLLECTOR_PORT` in `rust/clock/src/net/wifi.rs`, now `10.0.11.117:9999`
  = disks, live as of `7b57216`). Change it + reflash the gateway if you move the
  collector.
- This is **short-telemetry** relay, not bulk transfer or browsing (250 B ESP-NOW
  MTU; see `docs/protocol.md` and `scratch/smol/nebula-espnow-gateway.md`).
