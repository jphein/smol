# smol — outside backends

Tiered backlog of every outside source or service this project talks to (rule: every project with outside sources keeps this file).
Status: live · planned · idea. Account/plan: what it needs. Caveats: rights/terms. Token: the credential the call needs (name the vault item or the kind, never a value). Token-less by: a route that needs no credential, or "unclear".

| tier | backend | what for | account / plan | caveats | status | Token | Token-less by |
|---|---|---|---|---|---|---|---|
| real API | Open-Meteo forecast API (api.open-meteo.com) | weather line on the ESP32-C6 watch | unclear (repo says no key) | TLS runs with no certificate validation (watch/watch.ino:129); rights/terms unclear; watch/ is a starter scaffold (watch/README.md:6) | live (targets/c6-watch/src/net/weather.rs:24) | none (no key) | no key (watch/README.md:109) |
| feed | time.cloudflare.com (NTP) | wall-clock time for the firmware | unclear | unclear | live (rust/clock/src/net/wifi.rs:57) | none | NTP, no credential named in repo |
| feed | GitHub Releases downloads (espflash, espup) | CI build toolchain only, not device runtime | unclear | runs in CI workflows only | live (.github/workflows/release-targets.yml:69, :118) | none | unauthenticated curl in the workflow |

## Where this came from

- Open-Meteo: `watch/watch.ino:122` (request URL), `watch/watch.ino:115` (docs link); `targets/c6-watch/src/net/weather.rs:3` and `:24` (HOST).
- No key: `watch/README.md:81` and `watch/README.md:109`.
- TLS without validation: `watch/watch.ino:126` and `watch/watch.ino:129`; `watch/README.md:157`.
- Starter scaffold: `watch/README.md:6`.
- NTP: `rust/clock/src/net/wifi.rs:57` (time.cloudflare.com anycast comment).
- GitHub Releases downloads: `.github/workflows/release-targets.yml:69` (espflash), `.github/workflows/release-targets.yml:118` (espup).

Skeleton written 2026-12-10 from the repo's own files only; unclear cells are for the owner.
