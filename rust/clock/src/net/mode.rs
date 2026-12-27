//! Phase 3 — ESP-NOW peer messaging + honest WiFi <-> ESP-NOW switching.
//!
//! ======================================================================
//! THE SINGLE-RADIO CONSTRAINT (this is the whole point of this module)
//! ======================================================================
//!
//! The ESP32-C3 has exactly ONE 2.4 GHz radio and one PHY. It can be tuned to
//! exactly ONE channel at any instant. WiFi (infrastructure STA) and ESP-NOW
//! are NOT two independent radios — they are two ways of using the same PHY.
//! Consequences we cannot engineer away:
//!
//!   * While associated to an AP, the radio MUST sit on that AP's channel.
//!     ESP-NOW frames can still be TX/RX'd, but only on that same channel, so
//!     every ESP-NOW peer must already be on the AP's channel.
//!
//!   * ESP-NOW itself is connectionless and channel-specific: a receiver only
//!     hears frames sent on the channel it is currently tuned to.
//!
//! There are therefore exactly two honest ways to run both:
//!
//!   (a) COEXIST  — stay associated to the AP and pin ESP-NOW to the AP's
//!                  channel. Pro: WiFi (NTP/weather) stays available. Con: all
//!                  peers must discover and match the AP's channel, which can
//!                  change (e.g. band steering), and DTIM power-save adds RX
//!                  latency for ESP-NOW.
//!
//!   (b) TIME-SHARE — bring WiFi up in a short BURST (associate, NTP, weather),
//!                  then DROP the WiFi association and pin the radio to a FIXED,
//!                  well-known ESP-NOW channel that all peers agree on. Pro:
//!                  deterministic ESP-NOW channel, lower power. Con: no WiFi
//!                  while in ESP-NOW mode; re-syncing time means another burst.
//!
//! `RadioManager::switch()` implements BOTH, selected by `Mode`. `main` uses
//! the TIME-SHARE strategy by default (WiFi burst for NTP, then ESP-NOW on a
//! fixed channel) because it needs no channel discovery between peers.
//!
//! Because esp-wifi's `Interfaces` hands out BOTH the WiFi `sta` device and the
//! `esp_now` handle from the SAME radio init, "switching" here does not tear
//! the radio down; it (a) chooses which stack we actively service and (b) sets
//! the PHY channel accordingly. Dropping the STA `WifiDevice` + calling
//! `controller.stop()` is what actually frees the airtime for TIME-SHARE mode.

extern crate alloc;

use esp_hal::{
    // #335 P1.2: SoftwareInterruptControl / TimerGroup are gone from this module —
    // `esp_rtos::start` and the peripherals it consumes moved to `main`.
    rng::Rng,
    time::Instant,
};
use embassy_futures::block_on;
// #397 STEP B2: the bounded announce send. `select` races the send future against a deadline.
//
// ⚠️ #513: the deadline is an `embassy_time::Timer`, which is safe ONLY because
// `tx_announce_bounded` is `async` and `.await`ed inside the executor task. Never put it back
// under `block_on` — see that fn for the #503 panic a foreign waker produces.
use embassy_futures::select::{select, Either};
use esp_radio::{
    esp_now::{EspNow, EspNowWifiInterface, PeerInfo, BROADCAST_ADDRESS},
    wifi::{scan::ScanConfig, sta::StationConfig, Config, WifiController},
};

use crate::led::LedState;
use crate::net::WifiPeripherals;
// #278/#269: the ELECT frame + the announce/follow machinery. Imported as a MODULE rather than
// glob-imported: its names (`weight`, `Decision`, `Phase`, `Follow`) are generic enough to collide
// with this file's vocabulary, and `mesh_elect::` at the call site is what tells a reader that the
// thing being handled is the CHANNEL plane, not the gateway election in `net::election`. Those two
// are separate concerns that share the word "elect" (see `net::mesh_elect`'s header).
use crate::net::mesh_elect;
// #13: the relay-family wire codec + ASCII field helpers live in the PURE, host-testable
// `net::wire` module (extracted from here, byte-identical). Glob-imported so every call site
// below (encode_relay, parse_relay[2], *relayack*, encode_dl, write_u5/u10, parse_id/u5/u10,
// the *_PREFIX / RELAY_CHUNK / BATT_PAYLOAD_MAX consts, …) stays unqualified.
use crate::net::wire::*;

/// Fixed ESP-NOW channel used in TIME-SHARE mode. All smol units must agree on
/// this value (1..=13). 6 is a common, low-congestion default.
#[cfg(not(feature = "coexist-soak"))]
const ESP_NOW_FIXED_CHANNEL: u8 = 6;
/// COEXIST SOAK (#23 PART 1): pin the mesh to the test gateway's AP channel
/// (north-bedroom = ch1) so the leaf (`set_channel`) and the gateway (rides the AP
/// channel via association) agree — the coexist precondition (mesh ch == AP ch).
#[cfg(feature = "coexist-soak")]
const ESP_NOW_FIXED_CHANNEL: u8 = 1;

/// #548: the Tapstone gateway's optional fixed channel, from `SMOL_TS_CHANNEL` at build time
/// (`None` = find the mesh by its HELLOs, see the HELLO arm of `service`). A bad value is a build
/// failure, not a gateway that silently scans.
#[cfg(feature = "tapstone-gw")]
const TS_PINNED_CHANNEL: Option<u8> = match option_env!("SMOL_TS_CHANNEL") {
    Some(s) => Some(ts_parse_channel(s)),
    None => None,
};

#[cfg(feature = "tapstone-gw")]
const fn ts_parse_channel(s: &str) -> u8 {
    let b = s.as_bytes();
    assert!(!b.is_empty() && b.len() <= 2, "SMOL_TS_CHANNEL must be a channel number 1..=13");
    let mut n = 0u8;
    let mut i = 0;
    while i < b.len() {
        assert!(b[i].is_ascii_digit(), "SMOL_TS_CHANNEL must be decimal");
        n = n * 10 + (b[i] - b'0');
        i += 1;
    }
    assert!(n >= 1 && n <= 13, "SMOL_TS_CHANNEL must be 1..=13");
    n
}

// #548: the gateway codec's size constants are typed in a host-includable file that cannot name
// `wire`, so they are tied to wire's here, where the target compiler evaluates them.
#[cfg(feature = "tapstone-gw")]
const _: () = {
    assert!(crate::net::ts_lines::TX_FRAME_MAX == ESP_NOW_MTU - MAC_TRAILER_LEN);
    assert!(crate::net::ts_lines::TRAILER_LEN == MAC_TRAILER_LEN);
};

// =========================================================================
// Peer handshake protocol (drives the blue status LED).
// =========================================================================
//
// ESP-NOW is connectionless: sending a broadcast tells you NOTHING about who
// (if anyone) received it. To honestly distinguish "I can hear a peer" from
// "a peer and I have a working two-way link", we run a tiny explicit handshake
// on top of ESP-NOW broadcasts:
//
//   * Every unit periodically BROADCASTS a HELLO beacon carrying its own id.
//   * When unit B hears unit A's HELLO, B learns A exists (A is "detected") and
//     replies with a *unicast* ACK echoing A's id ("I, B, heard you, A").
//   * When A receives an ACK carrying A's own id, A now has proof the frame it
//     sent was received by someone AND that someone is talking back — i.e. the
//     link is bidirectional. A is "connected".
//
// Mapping to LED states (see crate::led):
//   * heard a HELLO within PEER_STALE_MS, but no fresh ACK-for-us  -> Detected
//   * received an ACK addressed to our id within PEER_STALE_MS      -> Connected
//   * neither within PEER_STALE_MS                                  -> Idle (off)
//
// Everything is edge-free and timestamp-based: we just remember the monotonic
// time of the last relevant event and compare against `now` each tick, so a
// peer going away naturally decays Connected -> Detected -> Idle as its frames
// stop arriving. No allocation, no fixed peer table — one remote peer is enough
// to light the LED, which matches the "is anyone out there / are we linked"
// question the LED answers.

/// A frame is considered "recent" for this long. Beyond it the corresponding
/// LED state decays (Connected/Detected -> lower). ~3 s per the spec: long
/// enough to ride over a couple of missed beacons, short enough that unplugging
/// the peer visibly drops the LED within a few seconds.
const PEER_STALE_MS: u64 = 3_000;

/// Wire tags. Kept as short ASCII prefixes so payloads stay tiny and are
/// human-readable in a serial sniffer. `SMOLv1` namespaces us off other
/// ESP-NOW traffic on the channel.
const HELLO_PREFIX: &[u8] = b"SMOLv1 HELLO "; // + 3-digit id
const ACK_PREFIX: &[u8] = b"SMOLv1 ACK "; // + 3-digit id (the id being acked)
/// BENCH beacon tag: `"SMOLv1 BEACON "` + 3-digit id + `" "` + 5-digit seq +
/// `" "` + 5-digit echo_seq (the last seq we heard FROM the peer). Sent only by
/// BENCH mode, on top of the normal HELLO/ACK handshake, so the LED path is
/// untouched. See [`RadioManager::broadcast_beacon`].
const BEACON_PREFIX: &[u8] = b"SMOLv1 BEACON "; // + "NNN SSSSS EEEEE"
/// Mesh time-sync tag: `"SMOLv1 TIME "` + 3-digit id + `" "` + 10-digit Unix
/// time + `" "` + 10-digit `synced_at`. 10 digits spans the full u32 range
/// (max 4_294_967_295), fixed-width and sniffer-readable — the same discipline
/// as BEACON. A *separate* frame from HELLO on purpose: the LED handshake wire
/// format is hardware-verified and must not change. Broadcast on the same ~2 s
/// tick as HELLO (see `main`). See [`RadioManager::broadcast_time`].
///
/// SECURITY: ESP-NOW here is unauthenticated and unencrypted, so ANY device on
/// the channel can inject a TIME frame with an arbitrary, far-future
/// `synced_at` and thereby hijack every mesh clock. Acceptable for a hobby mesh
/// on a private fixed channel; harden with a signed payload or an ESP-NOW LMK
/// if it ever matters. Documented, not defended.
const TIME_PREFIX: &[u8] = b"SMOLv1 TIME "; // + "NNN UUUUUUUUUU SSSSSSSSSS"
// #13/#124: the RELAY / RELAYACK / UP2 / RELAYACK2 wire TAGS + their whole codec live in the
// pure, host-testable `net::wire` module (glob-imported above — RELAY carries a leaf-telemetry
// fragment; RELAYACK the gateway's fragment-bitmap; UP2 the #124 generic uplink ENVELOPE that
// wraps ANY inner frame from a stranded leaf (subsumes the retired RELAY2), RELAYACK2 the
// flooded-back ACK — NEW tags an old firmware classifies to None → no flag-day). The
// `*_FRAME_MAX`/`ESP_NOW_MTU` buffer-size consts size call-site stack buffers in this module.
/// Max RELAYACK2 frame length ("SMOLv1 RELAYACK2 " + "TTT MMMMM BBB H" = 32); rounded up.
const RELAYACK2_FRAME_MAX: usize = 40;
/// Battery-downlink tag: the 12-B `"SMOLv1 BATT "` (trailing space, mirroring TIME)
/// then the VERBATIM `smol/display/batt` payload INCLUDING its `BATT|` marker
/// (e.g. `SMOLv1 BATT BATT|48V 52.8V|HV 391.9V|d 43mV`). NO length byte — the
/// payload is the rest of the frame (len − 12), so frame payload and `BattCache`
/// contents are byte-identical (one memcpy each way; see the pinned byte-layout).
///
/// Only a GATEWAY broadcasts this (the single source, fresh from HA via MQTT);
/// leaves are receive-only and never re-broadcast — unlike TIME, which every node
/// re-broadcasts. BATT carries no freshness field, so leaf re-broadcast could
/// propagate a stale payload or loop; single-hop gateway → neighbour leaves is
/// the safe, intended shape. Same threat model as every SMOLv1 frame (unauthed).
const BATT_PREFIX: &[u8] = b"SMOLv1 BATT "; // + verbatim "BATT|l1|l2|l3"
// `BATT_PAYLOAD_MAX` (≤ 96 B, matches BattCache/GridCache) lives in `net::wire` (glob-imported) —
// the codec's `encode_dl` truncates to it, and this module's trackers/buffers size to it.

/// Grid-downlink tag (issue #16): the exact TWIN of [`BATT_PREFIX`] — the 12-B
/// `"SMOLv1 GRID "` (trailing space) then the VERBATIM `smol/display/grid` payload
/// INCLUDING its `GRID|` marker (e.g. `SMOLv1 GRID GRID|963W|L1 177W|L2 786W`). NO
/// length byte; same gateway-only single-hop rule as BATT (no freshness field, so
/// leaves never re-broadcast). `"SMOLv1 GRID "` diverges from `"SMOLv1 BATT "` at
/// byte 7 (0-indexed), so `strip_prefix` never confuses the two.
const GRID_PREFIX: &[u8] = b"SMOLv1 GRID "; // + verbatim "GRID|l1|l2|l3"
/// Max GRID payload retained/echoed — matches `GridCache` (LOCKED ≤ 96 B).
const GRID_PAYLOAD_MAX: usize = 96;

// #13 Stage B: the BATT2 / GRID2 downlink-freshness TAGS + their `encode_dl`/`parse_dl` codec
// live in `net::wire` (glob-imported) — a 10-digit monotonic `dl_seq` (gateway unix-of-last-
// value-change, TIME `synced_at`-style strict-newer) prepended to the verbatim BATT|/GRID|
// payload so a relay re-floods only strictly-newer data. v1 `BATT`/`GRID` (above) stay here for
// the back-compat receive path. `DL_FRAME_MAX` (this module's emit-buffer size) stays here.
/// Max BATT2/GRID2 frame on the wire: 13-B prefix + 10-digit `dl_seq` + space + ≤96-B payload
/// = ≤120; 128 leaves headroom. Sizes the emit stack buffer.
const DL_FRAME_MAX: usize = 128;

/// #21/#56 leaf-relay config-downlink tag: `"SMOLv1 CFG "` (11 B, trailing space) then
/// `"NNN"` (3-ASCII zero-padded TARGET leaf id), then a 1-byte config `KEY` (#56), then
/// the VERBATIM value for that channel (empty = clear). Diverges from HELLO/BATT/GRID/
/// TIME/OTA at byte 7 (`'C'`), so `strip_prefix` never confuses them. Single-hop gateway
/// → leaf (leaves never re-broadcast).
///
/// **#56 keyed channel:** ONE relay carries N per-node config types — the KEY dispatches:
/// `S` = default screen (#21; the ONLY channel #56 ships) · `L` = blue-LED mode (#48) ·
/// `U` = display units (#43) · `P` = plugin-enable mask (#55). A leaf applies only the keys
/// in [`CFG_APPLY_KEYS`]; a key its firmware predates is DROPPED (forward-compat, the #46
/// clamp discipline — never mis-applied). Back-compat: a key-less frame (id only, empty
/// tail) is read as an empty-value clear on the SCREEN key, matching the pre-#56 wire.
///
/// **HARD BOUNDARY (oracle R-P3, §0 of the #21 design):** the SCREEN key carries screen
/// config ONLY — never OTA/url/install. It's a low-blast, reversible, escapable command
/// (long-press → Menu is universal), so a forged frame's worst case is a valid screen or an
/// ignore — never code exec, never a brick. Each key's value is bounded by `CFG_VALUE_MAX`;
/// the leaf validates the screen value with the strict/panic-free `parse_default_screen`.
const CFG_PREFIX: &[u8] = b"SMOLv1 CFG "; // + "NNN" + KEY + verbatim "<value>"
/// #56 keyed CFG: the config keys THIS build knows how to APPLY on a leaf. #56 ships only
/// the screen key; #48/#43/#55 each add their letter here alongside a `main` dispatch arm
/// (a `take_cfg_offer(key)` + apply) and a gateway fill site in `mqtt_session`. Sized `[_; N]`
/// (not `&[u8]`) so [`CfgTracker`] can allocate exactly one `.bss` buffer slot per key.
/// An inbound key not listed is dropped at [`CfgTracker::set`] (never buffered/applied).
const CFG_APPLY_KEYS: [u8; 16] = [
    crate::net::wifi::CFG_KEY_SCREEN,
    crate::net::wifi::CFG_KEY_LED,
    crate::net::wifi::CFG_KEY_UNITS,
    crate::net::wifi::CFG_KEY_PLUGINS,
    crate::net::wifi::CFG_KEY_CUSTOM, // #45 custom-screen layout (cached + relayed like S/L/U/P)
    // #142: RETIRED (no WiFi slot to switch). Kept in the array so a retained pre-#142 value is
    // still consumed and drained rather than lingering in the tracker — see CFG_KEY_NET's doc.
    crate::net::wifi::CFG_KEY_NET,
    crate::net::wifi::CFG_KEY_BROKER, // #100 Stage 2 broker-leg override (cached + relayed; edge-triggered reboot)
    crate::net::wifi::CFG_KEY_OTA, // #100 Stage 3 OTA-host override (cached + relayed; applied WITHOUT reboot)
    // #52 remote reboot: R IS a buffered/applied key (a leaf takes it via take_cfg_offer(R)) but
    // is NEVER put in cfg_cache/broadcast_cached_configs — the one-shot relay uses broadcast_config
    // directly. The anti-reboot-loop invariant: R rides the CFG wire + apply path, not the cache.
    crate::net::wifi::CFG_KEY_REBOOT,
    // #71 on-demand WiFi scan: W — same COMMAND discipline as R (buffered/applied via take_cfg_offer(W),
    // NEVER cached — a cached scan = periodic off-channel excursion, the coexist hazard). One-shot relay.
    crate::net::wifi::CFG_KEY_SCAN,
    // #72 IO registry pin-map: G — cached + relayed like S/L/U/P/Y. Present UNCONDITIONALLY (not
    // `io`-gated) so the leaf-apply slot + relay path exist without splitting this array per-feature;
    // the config PLUMBING (subscribe/fill/apply) is `io`-gated, so a non-io build never feeds it →
    // the slot is inert (one CfgTracker slot, ~66 B .bss). A leaf takes it via take_cfg_offer(G).
    crate::net::wifi::CFG_KEY_IO,
    // #72 IO output states: g — same unconditional-slot rationale as G above (the config
    // PLUMBING is `io`-gated; a non-io build's slot is inert). Leaf takes it via take_cfg_offer(g).
    crate::net::wifi::CFG_KEY_IO_SET,
    // #197 herald NOTIFY: M — a COMMAND like R/W (buffered/applied via take_cfg_offer(M), NEVER
    // cached: a cached toast would re-show on every boot). One-shot; the leaf toasts + auto-dismisses.
    crate::net::wifi::CFG_KEY_NOTIFY,
    // #gateway-election all-nodes-WiFi DEBUG flag: A — cached + relayed like U/N (a leaf takes it via
    // take_cfg_offer(A) → sets debug_wifi_all). Fleet-global; the crown relays the retained value to
    // every leaf so a node can enable its own WiFi bursts without first reaching the broker.
    crate::net::wifi::CFG_KEY_WIFI_ALL,
    // #303 Bard story prompt: T — cached + relayed like S/L/U/P/Y (a leaf takes it via
    // take_cfg_offer(T) → bard::set_prompt, which VALIDATES against the model vocabulary and
    // keeps the old prompt on refusal). Present UNCONDITIONALLY, same rationale as G/g above:
    // one inert CfgTracker slot (~66 B .bss) beats splitting this array per-feature; the config
    // PLUMBING (subscribe/fill/apply) is `bard`-gated so a non-bard build never feeds it.
    crate::net::wifi::CFG_KEY_TALE,
    // #302 Bard delivery: V — the reveal pace + inf/page mode. Cached + relayed exactly like T
    // above, and present unconditionally for the same reason (one inert CfgTracker slot beats a
    // per-feature array); a leaf takes it via take_cfg_offer(V) → bard::set_delivery, which clamps
    // the speed and keeps the previous setting if the value is malformed.
    crate::net::wifi::CFG_KEY_DELIVERY,
];
/// #50b leaf-status UPLINK tag: `"SMOLv1 STAT "` (12 B, trailing space) then `"NNN"`
/// (3-ASCII zero-padded SENDER leaf id) then the verbatim live `<AppKind>:<page>` value
/// (empty = none). Mirror of `CFG` but UPLINK (leaf → gateway): a leaf with no MQTT
/// broadcasts its live render-state; the GATEWAY caches it (`stat_cache`) and republishes
/// it as retained `smol/<id>/status`. Diverges from `SNK` at byte 8 (`'T'` vs `'N'`) so
/// `strip_prefix` never confuses them. Single-hop (the gateway never re-broadcasts a leaf
/// STAT → no flood/loop). Same unauthed, low-blast threat model as CFG: worst case a stray
/// frame yields a bad screen STRING on a status topic — never code exec, self-corrected
/// next cadence. Value bounded by `CFG_VALUE_MAX`.
const STAT_PREFIX: &[u8] = b"SMOLv1 STAT "; // + "NNN" + verbatim "<AppKind>:<page>|<build>"

/// #70/#49 observability UPLINK tag: `"SMOLv1 DIAG "` (12 B, trailing space) then `"NNN"`
/// (3-ASCII zero-padded SENDER id) then the verbatim key=val DIAG record. Exact mirror of
/// `STAT` but a SEPARATE frame (the DIAG value is ~130 B, far past STAT's 16 B `CFG_VALUE_MAX`)
/// with its own gateway cache (`diag_cache`) → retained `smol/<id>/diag`. Diverges from STAT at
/// byte 7 (`'D'` vs `'S'`), so `strip_prefix` never confuses them. Same unauthed, low-blast
/// threat model: worst case a stray frame yields a bad diag string, self-corrected next cadence.
/// Value bounded by `RELAY_VALUE_MAX`.
const DIAG_PREFIX: &[u8] = b"SMOLv1 DIAG "; // + "NNN" + verbatim "up=.. bt=.. rr=.. …"

/// #382: the CONTINUATION of a leaf DIAG that did not fit one frame — `"SMOLv1 DIAGC "` + `"NNN"`
/// (sender id) + one ASCII part digit + the next slice of the record, starting ON A FIELD BOUNDARY.
///
/// Why a second frame at all. Measured across 64 relayed records (2026-07-28 → 08-26): **not one
/// leaf DIAG has ever arrived complete**. 43 % of the record is dropped, the loss is growing
/// 2.6 B/day, and what goes first is the entire PROTECTED tail — `mo=`/`mf=`/`mfk=`, the #190
/// counters that are unsheddable against the MQTT cliff and destroyed every time by this one. Two
/// ceilings, one name: a field can be protected against the 495 B publish budget and reliably
/// destroyed by the 218 B relay cut.
///
/// Why N-part rather than a two-part split. Two parts is 436 B of capacity against a 389 B record
/// growing 2.6 B/day — **~18 days of headroom**, i.e. a fix that expires before it is a year old.
/// Any FIXED part count has an expiry date; the part digit does not.
///
/// PART A IS BYTE-IDENTICAL to what a leaf sends today, `|cut=` and all. That is the whole
/// compatibility story: HA, the crown relay and every existing parser see exactly what they see
/// now, so there is no flag day and no rolled-fleet dependency — which `docs/protocol.md`'s OTA2
/// migration table shows is the expensive kind of change. A receiver that does not know `DIAGC`
/// ignores it exactly as it ignores any unknown frame.
///
/// Byte 7 disambiguates from `SCAN`/`STAT`/`DIAG` the same way those disambiguate from each other;
/// `DIAGC` shares `DIAG`'s first 12 bytes, so ORDER MATTERS at the parse site — `DIAGC` must be
/// tried FIRST or `strip_prefix(DIAG_PREFIX)` swallows it and yields a record whose first bytes are
/// `C<part>`. That is asserted below rather than left to whoever edits the parser next.
const DIAGC_PREFIX: &[u8] = b"SMOLv1 DIAGC "; // + "NNN" + "<part>" + the next field-boundary slice

/// The DIAGC parse arm must precede the DIAG arm. `DIAG_PREFIX` is a strict prefix of
/// `DIAGC_PREFIX`, so a parser that tries DIAG first matches every continuation as a malformed
/// DIAG. This proves the hazard EXISTS at compile time; `parse_frame`'s ordering is what avoids it,
/// and `experiments/relay_compat` exercises it.
const _: () = assert!(
    DIAGC_PREFIX.len() > DIAG_PREFIX.len(),
    "DIAGC_PREFIX must extend DIAG_PREFIX — if that stops being true the parse-order note below is \
     no longer describing a real hazard and should be re-derived, not deleted"
);

/// Bytes of DIAG payload an MQTT publish can carry: the 512 B `pkt` buffer in `wifi.rs`, less the
/// PUBLISH fixed header + 2 B topic-length prefix, less the longest topic (`smol/255/diag`).
///
/// This is a CLIFF, not a truncation: `encode_publish` returns `None` when the payload will not fit,
/// so the publish is skipped and the record does not go out AT ALL. With no board on USB, DIAG is the
/// fleet's only observability channel — so an over-budget record makes a healthy board look dead, and
/// we would be debugging a phantom outage caused by a field that grew 33 bytes.
#[cfg(feature = "espnow")]
const DIAG_BUDGET: usize = 512 - 4 - "smol/255/diag".len();

/// TYPE-PROVABLE worst case of the record's UNSHEDDABLE core: the fixed positional block plus the
/// three fields `diag_record` appends unconditionally. Each term is a maximum decimal width implied by
/// a field's TYPE (u8→3, u16→5, u32→10) or the longest member of a fixed string set — so this is a
/// bound, not an observation, and it cannot be flattered by a board being in a mild state.
///
/// The three terms of `DIAG_CORE_MAX`, in order:
///
///   `literal`     the format-string literal (keys, `|` separators, `DIAG|` prefix)
///   `positional`  the positional values at type-max width, after the u32 `up=` narrowing
///   `tail`        the PROTECTED appends (`DIAG-TAIL` below) — unconditional, so inside the bound
///
/// **Every number lives on ONE machine-checked line and nowhere else in this block.** Everything
/// else here declares an INPUT; this declares the READ-OUT, because the read-out is what drifted.
/// `check_diag_budget.py` re-derives all six and fails the build on disagreement, printing the
/// corrected line — so this is a fact a machine keeps true, not a comment somebody remembered:
///
/// DIAG-DERIVED: literal=167 positional=237 tail=84 core=488 budget=495 margin=7
///
/// ⚠️ **`margin` is the budget for any new field — take it from that line and nowhere else.** For
/// three weeks this block said **31 B** while the truth was 22, and that gap was not cosmetic: it
/// was a WRONG AFFORDANCE. #471 needs a 30 B three-way `mac_fail` split. Against 31 it fits with a
/// byte to spare, passes review *against this very doc block*, and lands the core 8 B past a CLIFF
/// that publishes NOTHING — a whole fleet of healthy boards going silent, which is the exact
/// outcome `DIAG_CORE_MAX` exists to make impossible. Against the real 22 it does not fit, and
/// #471 takes the 15 B two-way split instead. Same feature, opposite design, decided entirely by
/// which number the designer read.
///
/// How it drifted is worth keeping, because it is not carelessness and it will recur wherever a
/// checker's coverage stops short of what a human reads: `fef377d` (#323) widened `ota=11`→`ota=20`
/// and the second term 228→237. It updated both **because this checker refused the build until it
/// did** — and left the prose two lines above alone, because nothing asked. The drift resumed at
/// precisely the checker's coverage boundary, in the very next commit to touch the constant, one
/// day after the checker landed to stop exactly this. A number in prose is a copy of mutable state
/// with no invalidation channel; the repair is not to correct the copy but to give it a channel.
///
/// Two hand-sums were wrong in OPPOSITE directions, which is why nothing had visibly broken:
///   * the positional term read **220** against a type-provable **228** — `rst=` counted at
///     `brownout` (8) when `deep-sleep` (10) is the longest token, and `led=`'s mode counted below
///     `status` (6). 8 B of the bound did not exist.
///   * the tail read **19 + 38 + 28 = 85** against an attributable **69**, and its labels did not
///     match its numbers (the "19" was `brst`, which actually needs 21; the "38" was
///     `blrev` + `apch`, which need 11 + 9). 16 B of margin was being hoarded by a typo.
///
/// A bound that is hand-summed drifts silently in BOTH directions — the unsafe one makes the record
/// unpublishable, the safe one makes a legitimate field look unaffordable (it nearly sank #323). So
/// both blocks are DECLARED here and proved against the real source by `tools/check_diag_budget.py`
/// (run in `tools/gate.sh` beside `check_shed_order.py`, same principle: put the fact where a
/// machine checks it). `tools/test_diag_budget.sh` proves that checker can fail.
///
/// DIAG-WIDTHS: slot=3 rst=10 boot=10 ota=20 up=10 heap=10 hmin=10 btn=5 btnl=5 fok=10 ffl=10
/// DIAG-WIDTHS: vok=5 vfl=5 loss=3 rtt=10 rx=10 tx=10 led=6:3 tage=10 tsrc=4 net=1:2 brk=5 otah=4
/// DIAG-WIDTHS: fwd=10 dedup=10 ttl=10 hop=3 dlseq=10 dfwd=10 etx=3
///
/// Each `DIAG-TAIL` entry is keyed by the FIRST key of its `rec.push_str`, matching
/// `check_shed_order.py`'s convention, and is the whole append (literal + values):
///   `mo`    = `|mo=` + `|mf=` + `|mfk=` (13) + 3×u32 (30) = 43  ·  `apch` = `|apch=` (6) + u8 (3) = 9
///   `blrev` = `|blrev=` (7) + longest token `wifi` (4) = 11
///   `brst`  = `|brst=` + 2×`:` (8) + 2×u16 (10) + `brst_kind as char` (2 — a u8 ≥ 128 casts to a
///             2-byte UTF-8 scalar, so 1 would be an under-count) + the `+` clamp flag (1) = 21
///
/// DIAG-TAIL: mo=43 apch=9 blrev=11 brst=21
///
/// The assertion below is the whole point: it proves the record can NEVER be unpublishable, because
/// the core always fits and everything else is appended only while there is room (see the shed list
/// in `diag_record`). The cliff stops being reachable rather than being watched for.
///
/// ⚠️ If you add a positional field, add its width to the DIAG-WIDTHS declaration above — the gate
/// fails until you do, naming the field. The build then breaks if the core stops fitting, which is
/// the intended failure: a compile error instead of a fleet going quiet.
///
/// ⚠️ A field appended with a bare `push_str` and NOT counted here defeats this whole mechanism: the
/// assertion still passes and the record silently crosses `DIAG_BUDGET` at runtime, which makes a
/// healthy board look dead. #190's `mo=/mf=` is counted (it is the `mo=28` DIAG-TAIL entry). #181's ledger fields
/// are deliberately NOT counted because they go through `room_for` and shed instead (they would need
/// 33 B on a leaf and 86 B on the crown — both past the remaining margin, which is exactly why they
/// must be sheddable and not protected).
#[cfg(feature = "espnow")]
const DIAG_CORE_MAX: usize = 167 + 237 + 84;

#[cfg(feature = "espnow")]
const _: () = assert!(
    DIAG_CORE_MAX <= DIAG_BUDGET,
    "the DIAG record's unsheddable core no longer fits one MQTT publish — shed a positional field \
     (see the shed list in diag_record); do NOT raise the pkt buffer without re-deriving both bounds"
);

// The ESP-NOW frame a leaf DIAG rides must FIT: 12 B prefix + 3 B id + the value bound, against
// the ~250 B ESP-NOW payload ceiling. Asserted at COMPILE TIME because the obvious repair for the
// truncation above — "just raise RELAY_VALUE_MAX" — silently overflows the frame instead, and that
// failure would present as frames vanishing rather than as a build error.
//
// Note what this does NOT prove: that the record FITS. The record is a runtime-formatted string of
// variable-width decimals, so its length is not a compile-time value and no assertion here can
// bound it. Making it statically provable would mean fixed-width fields — a bigger change, and an
// HA-contract one. Until then the runtime `|cut=` marker above is the instrument.
const _: () = assert!(
    DIAG_PREFIX.len() + 3 + crate::net::wifi::RELAY_VALUE_MAX <= 250,
    "leaf DIAG frame exceeds the ESP-NOW payload ceiling — lower RELAY_VALUE_MAX"
);

/// #382: a continuation frame carries 1 extra byte of header (the part digit) over a DIAG frame, so
/// its value ceiling is one lower. Derived rather than written down, because the previous constant
/// of this kind was hand-summed and drifted (#306).
const CONT_VALUE_MAX: usize = ESP_NOW_MTU - MAC_TRAILER_LEN - DIAGC_PREFIX.len() - 3 - 1;

/// #382: how many continuation frames a leaf will emit per DIAG cadence.
///
/// THE ONE KNOB. It bounds airtime, and — together with the crown-side buffer — it is the whole
/// cost of this feature. Measured at 1: a 250 B frame per leaf per 60 s cadence is 2,192 us of
/// airtime in the WORST case (1 Mbps DSSS, long preamble), 15,344 us/min across the fleet, a
/// 0.0256 % duty cycle. For scale, one leaf mesh-OTA moves ~1 MB through the same radio, so a
/// continuation is 0.024 % of a single transfer.
///
/// Why 1 and not "enough for the whole record": the crown cannot store more than it can publish,
/// and its `RelayCache` entry is sized to ONE frame. Raising this without raising that produces
/// frames nobody keeps — airtime spent on data that is dropped at the receiver, which is strictly
/// worse than not sending it. Raise them together, and see the .bss cost recorded on #382 (a full
/// 448 B/entry reassembly buffer is +2,592 B, ~30 % of the C3's remaining stack headroom, because
/// esp-hal takes .bss out of .stack — measured, not assumed).
const DIAG_CONT_PARTS: u8 = 1;

/// Width of the `|cut=<n>` marker at its widest ("|cut=999"). Hoisted to module scope by #382:
/// it is no longer a detail of `broadcast_diag` but a term in the compile-time pairing between the
/// sender's continuation budget and the crown's cache, and a constant that two places depend on
/// should not live inside one of them.
const CUT_TAG_MAX: usize = 8;

/// #382: what ONE continuation may carry — the DECLARED part-B budget.
///
/// **Derived from what the crown can KEEP, not from what the frame can HOLD**, and the difference
/// is a real bug I shipped in the first draft: the frame allows `CONT_VALUE_MAX` (224 B), the crown
/// can only append `DIAG_CACHE_VALUE_MAX − OBS_VALUE_MAX` (134 B) after part A, so a full-frame
/// continuation was silently TRUNCATED at the receiver — positional loss reintroduced at the exact
/// place this change exists to remove it, and invisible because the frame was well-formed.
///
/// Bounding the SENDER by the receiver's budget is the byte-granularity form of the rule that
/// governs `DIAG_CONT_PARTS`: never emit what the other end cannot keep. Airtime spent on data that
/// is dropped on arrival is strictly worse than not sending it, because it also looks like it
/// worked.
///
/// 134 B comfortably holds the declared set this carries — the PROTECTED tail (`mo= mf= mfk= apch=
/// blrev= brst=`, 84 B declared in `DIAG-TAIL`) plus `elect=` and the trailing positional fields
/// that fall past part A's cut.
const CONT_DECLARED_MAX: usize = crate::net::wifi::DIAG_CACHE_VALUE_MAX - OBS_VALUE_MAX;

/// #382 THE PAIRING, ENFORCED. `DIAG_CONT_PARTS` and the crown's buffer are two halves of one
/// decision, and this is what stops them drifting: raise the parts count without raising
/// `DIAG_CACHE_VALUE_MAX` and the build FAILS rather than the fleet quietly emitting frames whose
/// tails nobody stores.
///
/// The part-A/part-B slot skew that would otherwise worry here is impossible BY CONSTRUCTION: a
/// continuation is appended into part A's own cache entry, not held in a parallel array, so there
/// is no second slot to run out of. One `RELAY_CACHE_CAP`, one entry, one record.
const _: () = assert!(
    OBS_VALUE_MAX + (DIAG_CONT_PARTS as usize) * CONT_DECLARED_MAX
        <= crate::net::wifi::DIAG_CACHE_VALUE_MAX + CUT_TAG_MAX,
    "DIAG_CONT_PARTS exceeds what the crown's diag_cache can hold — raise DIAG_CACHE_VALUE_MAX with \
     it, or the extra parts are airtime spent on bytes the receiver drops (see #382)"
);

const _: () = assert!(
    DIAGC_PREFIX.len() + 3 + 1 + CONT_VALUE_MAX + MAC_TRAILER_LEN <= ESP_NOW_MTU,
    "leaf DIAG CONTINUATION frame exceeds the ESP-NOW payload ceiling once the #190 group-MAC \
     trailer is appended — the obvious repair (raise CONT_VALUE_MAX) is the one that overflows the \
     frame silently, so it is refused here at compile time"
);

/// #71 observability UPLINK tag: `"SMOLv1 SCAN "` (12 B, trailing space) then `"NNN"` (SENDER id)
/// then the verbatim one-shot WiFi-scan record. Exact twin of `DIAG` (own gateway cache
/// `scan_cache` → retained `smol/<id>/scan`) but produced ON-DEMAND (a `W` command), never
/// periodically. Diverges from DIAG at byte 9 (`'C'` vs `'I'`) + STAT at byte 8, so `strip_prefix`
/// never confuses them. Value bounded by `RELAY_VALUE_MAX`.
const SCAN_PREFIX: &[u8] = b"SMOLv1 SCAN "; // + "NNN" + verbatim "<ssid>,<bssid3>,<ch>,<rssi>|…"

/// #190: enforce policy for the group-MAC (Fork B / B1). `false` = OBSERVE release: append the MAC
/// on TX, verify on RX, count `mac_ok`/`mac_fail`, but SOFT-ACCEPT un-MAC'd / bad-MAC frames so a
/// mixed fleet never partitions (design §7.1). Flip to `true` in a later ENFORCE release once the
/// observe soak shows `mac_fail≈0` steady-state on a quiet fleet — then a frame that fails the MAC
/// is DROPPED before the parser. The failure mode of enforce is "drops some frames," never a
/// hardware-layer deafness (the MAC is an appended field, not ESP-NOW encryption). HW-held into v345.
const MAC_ENFORCE: bool = false;

// #471: the compile-time half of the `mfk=` guarantee. `group_epoch_is_unambiguous` explains WHY
// (a legacy un-MAC'd frame's payload byte must never be able to claim our epoch); this is where the
// real secret is checked against it. It lives here rather than in `net/wire.rs` because that module
// is deliberately secrets-free so host verifiers can `#[path]`-include it standalone — putting the
// assert there broke `relay_compat` with `cannot find 'secrets' in 'crate'`, which is exactly the
// #367 "a verifier includes a firmware source" coupling this repo already guards.
//
// A rotation into printable ASCII is now a BUILD FAILURE rather than a fleet-wide false alarm on
// the one counter somebody would page on.
#[cfg(feature = "espnow")]
const _: () = assert!(
    crate::net::wire::group_epoch_is_unambiguous(crate::secrets::GROUP_KEY_EPOCH),
    "GROUP_KEY_EPOCH must not be 0 or printable ASCII (0x20..=0x7E): SMOLv1 payloads ARE ASCII, so \
     such an epoch lets legacy un-MAC'd frames land in BadTag/`mfk=` and impersonate a forgery. \
     Pick the next value below 0x20 (design §4.1 / #471)."
);

/// Const-eval all-zero test for [`crate::secrets::GROUP_KEY`], used by the #336 guard below. A plain
/// `KEY != [0u8; 32]` will not do: array `PartialEq` is not const-callable, and `[0u8; 32]` is an
/// expression rather than a pattern — so the two obvious one-liners are respectively a const-eval
/// error and a `matches!` type error. An explicit loop is const-evaluable and says the same thing.
#[cfg(feature = "espnow")]
const fn group_key_is_all_zero(k: &[u8; 32]) -> bool {
    let mut i = 0;
    while i < k.len() {
        if k[i] != 0 {
            return false;
        }
        i += 1;
    }
    true
}

/// #336: refuse to BUILD a fleet on the published zero key.
///
/// `secrets.rs.example` ships `GROUP_KEY = [0u8; 32]`, and the repo is PUBLIC — so a build from an
/// unedited example authenticates every frame on a key anybody can read. What makes that worse than
/// an ordinary footgun is that #190's own rollout gate cannot see it: with a zero key `mac_ok` climbs
/// and `mac_fail` falls to 0 exactly as they would on a properly-keyed fleet, so the observe→enforce
/// check (§7.1) green-lights the insecure state. The gate is structurally blind, so the guard has to
/// live at compile time instead — an all-zero key is now a build failure, not a silent deployment.
///
/// This is deliberately NOT in `wire.rs`: `experiments/mac_verify` `#[path]`-includes that file for
/// its host tests and has no `secrets` module, so the check belongs here at the firmware seam.
///
/// The key stays BAKED into the image (JP's ruling, matching the threat model): a staged OTA artifact
/// therefore IS the fleet credential. Accepted — a LAN/physical adversary already holds the boards.
#[cfg(feature = "espnow")]
const _: () = assert!(
    !group_key_is_all_zero(&crate::secrets::GROUP_KEY),
    "GROUP_KEY is the all-zero key from secrets.rs.example — the repo is PUBLIC, so this fleet would \
     authenticate on a published key AND #190's mac_fail gate could not tell. Generate a real one \
     (`openssl rand -hex 32`) into the git-ignored src/secrets.rs and give the WHOLE fleet the same key."
);

/// #190: max observability-record value (`DIAG`/`SCAN`) that fits a plain single-hop frame ONCE the
/// group-MAC trailer is appended at `send_to`: `MTU − MAC_TRAILER_LEN − prefix(12) − id(3)`. Below
/// the pre-auth `RELAY_VALUE_MAX` (232) by exactly `MAC_TRAILER_LEN`, so `frame + trailer ≤ ESP_NOW_MTU`
/// (design §4.1 budget). `DIAG_PREFIX.len() == SCAN_PREFIX.len() == 12`. The record tail (cfg=/io=,
/// appended last) is what truncates — key-parsed by HA, so a lost tail field degrades gracefully.
const OBS_VALUE_MAX: usize = ESP_NOW_MTU - MAC_TRAILER_LEN - DIAG_PREFIX.len() - 3;

/// #71: max APs in one scan record (strongest-RSSI first) — bounds the record under
/// `RELAY_VALUE_MAX` and keeps the mesh frame small.
const SCAN_MAX_APS: usize = 5;
/// #71: max SSID chars kept per AP (SSIDs are free-form up to 32 B; truncate for the record).
const SCAN_SSID_MAX: usize = 12;

/// #71: format the strongest scanned APs as a `SCAN`-record value for `smol/<id>/scan`:
/// literal `SCAN` first field, then up to `SCAN_MAX_APS` `|`-separated groups
/// `<ssid>,<bssid-3oct-hex>,<ch>,<rssi>`. SSIDs are truncated to `SCAN_SSID_MAX` and have `|`/`,`
/// stripped (they're free-form → keep the record parseable); BSSIDs are truncated to 3 octets
/// (PUBLIC-repo topic — a full BSSID is a privacy leak). `|none` when the scan found nothing.
/// Panic-free (heap `String`); the caller bounds it to `RELAY_VALUE_MAX` at broadcast/publish.
fn format_scan_record(aps: &[esp_radio::wifi::ap::AccessPointInfo]) -> alloc::string::String {
    use core::fmt::Write;
    let mut s = alloc::string::String::from("SCAN");
    for ap in aps.iter().take(SCAN_MAX_APS) {
        let mut ssid = alloc::string::String::new();
        for c in ap.ssid.as_str().chars().take(SCAN_SSID_MAX) {
            ssid.push(if c == '|' || c == ',' { '_' } else { c });
        }
        let b = ap.bssid;
        let _ = write!(
            s,
            "|{},{:02x}{:02x}{:02x},{},{}",
            ssid, b[0], b[1], b[2], ap.channel, ap.signal_strength
        );
    }
    if aps.is_empty() {
        s.push_str("|none");
    }
    s
}

// #40 leaf-mesh-OTA GATEWAY relay tuning (blocking maintenance op; hardware-tunable — see
// lucid-40-build-handoff.md). The relay monopolizes the radio for its duration by design.
/// Wait for a leaf OTAN after (re)sending a window before resending it (ms).
const GW_OTAN_WAIT_MS: u64 = 800;
/// Max retransmit rounds per window before aborting the relay (R2 spoof/DoS bound).
const GW_WINDOW_ROUNDS_MAX: u32 = 16;
/// Tier-2 confirm window (ms) — MUST exceed the leaf self-test window (`LEAF_SELFTEST_
/// WINDOW_MS` ≈ 60 s) + a STAT cadence (~10 s) so a late self-test rollback is observed
/// before the gateway declares Confirmed.
const GW_CONFIRM_TIMEOUT_MS: u64 = 120_000;
/// #237 crown-delegate serve deadline: a holder's full serve (pre-arm + wake + windowed relay +
/// Tier-2 confirm) can run several minutes and ALWAYS ends with an `ODON` (OK or a failure code);
/// this backstops the ONLY no-ODON case — holder death mid-serve → the crown falls back to the #40
/// gateway fetch. Set WELL ABOVE the holder's worst-case serve (≈8 min) so a live serve is never
/// pre-empted into a double-source (§5.3). Normal path returns on the ODON long before this.
const CROWN_DELEGATE_DEADLINE_MS: u64 = 12 * 60_000;
/// #40: max consecutive TRANSIENT (mac-unknown / fetch / relay / timeout) relay attempts
/// for one retained install before the gateway gives up + clears it — bounds the auto-retry
/// so a persistently-failing leaf can't loop the (mesh-deaf) relay every flush forever.
const LEAF_OTA_MAX_RETRIES: u8 = 3;
/// #195: max consecutive failed SELF-fetch bursts for one staged build before `main` STOPS
/// auto-re-triggering the fetch — bounds the mesh-deaf hammer a broken-downstream crown
/// otherwise sustains (the #204 blackout: id7's canary hit 24 retries before self-terminating).
/// Mirrors `LEAF_OTA_MAX_RETRIES` (the relay's post-handoff cap). Unlike a doomed-image relay,
/// a self-fetch failure is a GATEWAY-LOCAL link problem (#134 class), so hitting this cap
/// SUPPRESSES the re-trigger but does NOT clear the retained arm — a #204 self-heal, a post-shed
/// relay via a healthy successor crown, a NEW staged build, or a reboot all resume it.
const SELF_OTA_MAX_RETRIES: u8 = 3;
/// One-window relay readback buffer (off the stack, in `.bss`). Alias-safe: a gateway
/// relays to ONE leaf at a time (serial canary), and never runs a leaf receive session.
static mut GW_OTA_WINDOW: [u8; crate::ota_mesh::WINDOW_BYTES] =
    [0u8; crate::ota_mesh::WINDOW_BYTES];

use crate::mesh_snake::snake_core::{self, SnkFrame};

// #57 Mesh Familiar: the FAM frame codec + the always-on holder/arbitration/
// migration state machine live in `crate::familiar`; RadioManager owns a `FamState`
// beside the roster it elects from (wisp §7 "holder/election = infra"). This module
// only buffers inbound FAM frames + broadcasts, exactly as it does for SNK.
use crate::familiar::{encode_fam, parse_fam, FamFrame, FamState, FAM_FRAME_LEN, FAM_PREFIX};

/// Depth of the decoded MMO-snake RX ring. A full 16-peer broadcast burst plus
/// background traffic can land between two 20 ms `service()` calls; 8 covers a
/// realistic burst and, like the ESP-NOW hardware queue, DROPS OLDEST on
/// overflow — which the game's absolute-state + staleness tolerates by design.
const SNK_RX_RING: usize = 8;

/// A tiny FIFO of decoded [`SnkFrame`]s buffered by `service()` for `main` to
/// drain into the game's `PeerTable` each subtick. Keeps `mode.rs` free of game
/// state (mirrors the `TimeTracker`/`take_time_offer` split). All `Copy`, fixed
/// size → `.bss`, no heap.
struct SnkInbox {
    buf: [Option<SnkFrame>; SNK_RX_RING],
    head: usize,
    tail: usize,
    len: usize,
}

impl SnkInbox {
    const fn new() -> Self {
        Self { buf: [None; SNK_RX_RING], head: 0, tail: 0, len: 0 }
    }

    /// Push a frame; drop the OLDEST if full (matches the RX-queue policy).
    fn push(&mut self, f: SnkFrame) {
        self.buf[self.head] = Some(f);
        self.head = (self.head + 1) % SNK_RX_RING;
        if self.len < SNK_RX_RING {
            self.len += 1;
        } else {
            self.tail = (self.tail + 1) % SNK_RX_RING; // overwrote the tail
        }
    }

    /// Pop the oldest buffered frame, or `None` if empty.
    fn pop(&mut self) -> Option<SnkFrame> {
        if self.len == 0 {
            return None;
        }
        let f = self.buf[self.tail].take();
        self.tail = (self.tail + 1) % SNK_RX_RING;
        self.len -= 1;
        f
    }
}

/// #57: depth of the decoded FAM RX ring. FAM is a LOW-rate frame (one holder
/// beats ~1.5 s), so a handful of slots absorbs any realistic burst; like the SNK
/// inbox it DROPS OLDEST on overflow — the familiar's absolute-state + seq
/// arbitration tolerate a dropped beat by design (the next beat re-converges).
const FAM_RX_RING: usize = 4;

/// #57: a tiny FIFO of decoded [`FamFrame`]s (+ their RX RSSI, needed by the
/// orphan-takeover weighting) buffered by `service()` for [`RadioManager::fam_tick`]
/// to drain into the [`FamState`]. Mirrors [`SnkInbox`]: all `Copy`, fixed size →
/// `.bss`, no heap, drop-oldest on overflow.
struct FamInbox {
    buf: [Option<(FamFrame, i32)>; FAM_RX_RING],
    head: usize,
    tail: usize,
    len: usize,
}

impl FamInbox {
    const fn new() -> Self {
        Self { buf: [None; FAM_RX_RING], head: 0, tail: 0, len: 0 }
    }

    /// Push a frame (+ its RSSI); drop the OLDEST if full.
    fn push(&mut self, f: FamFrame, rssi: i32) {
        self.buf[self.head] = Some((f, rssi));
        self.head = (self.head + 1) % FAM_RX_RING;
        if self.len < FAM_RX_RING {
            self.len += 1;
        } else {
            self.tail = (self.tail + 1) % FAM_RX_RING;
        }
    }

    /// Pop the oldest buffered `(frame, rssi)`, or `None` if empty.
    fn pop(&mut self) -> Option<(FamFrame, i32)> {
        if self.len == 0 {
            return None;
        }
        let f = self.buf[self.tail].take();
        self.tail = (self.tail + 1) % FAM_RX_RING;
        self.len -= 1;
        f
    }
}

/// Parsed inbound frame. The `'a` borrows the RX buffer for `Relay`'s payload
/// chunk (copied out immediately in `service`); every other variant carries only
/// copied scalars, so `'a` is used by exactly one variant — which is allowed.
enum Frame<'a> {
    /// An MMO Mesh Snake state snapshot (issue #5): the decoded 18 B SMOLv1 SNK
    /// frame. Scalar-only (no borrow).
    Snk(SnkFrame),
    /// A peer HELLO beacon (LED handshake); carries the sender's id.
    Hello(u8),
    /// An acknowledgement (LED handshake); carries the id of the unit acked.
    Ack(u8),
    /// A BENCH beacon: (sender_id, sender_seq, echo_seq). `echo_seq` is the last
    /// of OUR seqs the sender had heard when it sent this — an echo_seq that
    /// matches a seq we recently sent lets us compute round-trip time.
    Beacon { seq: u32, echo: u32 },
    /// A mesh time offer: the sender's logical `id` (for adoption provenance +
    /// the roster; already on the wire, now retained), its current Unix-time
    /// estimate, plus the `synced_at` that time descends from (the Unix instant
    /// of the peer's last authoritative NTP sync; 0 = never synced). `main`
    /// adopts it iff `synced_at` is strictly newer than ours — see
    /// `main::should_adopt`.
    Time { id: u8, unix: u32, synced_at: u32 },
    /// One fragment of a leaf's relay-uplink telemetry: sender id, per-source
    /// rolling `msgid`, fragment index/count, and up to `RELAY_CHUNK` payload
    /// bytes. `chunk` borrows the RX buffer. See the "Relay bridge" section.
    Relay {
        src_id: u8,
        msgid: u16,
        frag: u8,
        count: u8,
        chunk: &'a [u8],
    },
    /// A gateway's acknowledgement of a relay message: the `msgid` and the u8
    /// bitmap of fragments received so far, so the leaf resends only the gaps.
    RelayAck { msgid: u16, bitmap: u8 },
    /// #124 UP2 generic uplink envelope from a STRANDED leaf: the true `origin` id (stamped by the
    /// source, survives forwarding — unlike `src_mac`, the last relay), the envelope's own
    /// `env_msgid` (per-origin rolling — the FLOOD-DEDUP key, distinct from any inner RELAY msgid),
    /// a hop-limit `hop` (decremented per forward, dropped at ≤ 1 by a non-gateway), and the verbatim
    /// `inner` SMOLv1 frame (RELAY/STAT/DIAG/SCAN — `inner` borrows the RX buffer). The gateway
    /// unwraps + re-dispatches `inner`. Emitted only by an escalated leaf + re-broadcast by relays.
    Up2 {
        origin: u8,
        env_msgid: u16,
        hop: u8,
        inner: &'a [u8],
    },
    /// #13 multi-hop: the gateway's flooded-back ACK for a `Relay2` message (R1,
    /// table-free) — `target` = the origin leaf to ACK, `msgid` + `bitmap` as `RelayAck`,
    /// plus a `hop` limit so relays flood it back the same 2-hop distance. Loop-safety
    /// rides the hop decrement (MAX_HOP=2), not a seen-set.
    RelayAck2 { target: u8, msgid: u16, bitmap: u8, hop: u8 },
    /// A battery-downlink payload from a gateway: the verbatim `BATT|…` bytes
    /// (`payload` borrows the RX buffer; copied into `BattTracker` in `service`).
    Batt(&'a [u8]),
    /// A grid-downlink payload from a gateway (issue #16): the verbatim `GRID|…`
    /// bytes (twin of `Batt`; copied into `GridTracker` in `service`).
    Grid(&'a [u8]),
    /// #13 Stage B: a battery downlink carrying a monotonic freshness `seq` (the gateway's
    /// unix-second of the last value change). A node adopts + re-floods only a STRICTLY-NEWER
    /// `seq`; `payload` is the verbatim `BATT|…` bytes (borrows the RX buffer).
    Batt2 { seq: u32, payload: &'a [u8] },
    /// #13 Stage B: the grid twin of [`Frame::Batt2`].
    Grid2 { seq: u32, payload: &'a [u8] },
    /// #21/#56 leaf-relay: a gateway's keyed CONFIG downlink — `target` leaf id, the config
    /// channel `key` (`S`=screen/…), + the verbatim `value` bytes (`value` borrows the RX
    /// buffer; the leaf buffers it per-key in `CfgTracker` in `service` IFF `target ==
    /// self.id` AND the key is one it applies). Screen config ONLY on the `S` key.
    Cfg { target: u8, key: u8, value: &'a [u8] },
    /// #50b leaf-status uplink: a leaf's live screen readback — `src` sender leaf id +
    /// the verbatim `<AppKind>:<page>` `value` bytes (`value` borrows the RX buffer; the
    /// GATEWAY caches it in `stat_cache` in `service`, keyed by `src`). Twin of `Cfg` but
    /// UPLINK — republished as retained `smol/<src>/status`.
    Stat { src: u8, value: &'a [u8] },
    /// #70/#49 observability uplink: a node's compact key=val DIAG record — `src` sender id +
    /// the verbatim record bytes (borrow the RX buffer; the GATEWAY caches it in `diag_cache`,
    /// keyed by `src`). Twin of `Stat` but a bigger value → retained `smol/<src>/diag`.
    Diag { src: u8, value: &'a [u8] },
    /// #382: the next field-boundary slice of a leaf DIAG that did not fit one frame. `part` is
    /// 1-based (part 0 is the DIAG frame itself), so a receiver can tell "the first continuation"
    /// from "a continuation I have no part A for" without keeping a sequence number.
    DiagCont { src: u8, part: u8, value: &'a [u8] },
    /// #71 observability uplink: a node's one-shot WiFi-scan record. Twin of `Diag` (own cache
    /// `scan_cache`) → retained `smol/<src>/scan`.
    Scan { src: u8, value: &'a [u8] },
    /// #57 Mesh Familiar: a decoded FAM frame (heartbeat / handoff / call). Scalar-only
    /// (no borrow) — buffered into the [`FamInbox`] for [`RadioManager::fam_tick`] to ingest.
    Fam(FamFrame),
    /// #278/#269: the crown's `SMOLv1 ELECT` announcement of the mesh rendezvous channel — a
    /// decoded, fully length- and digit-checked [`mesh_elect::wire::ElectFrame`]. Scalar-only
    /// (the fixed 61 B record is copied out by the parser, so nothing borrows the RX buffer).
    ///
    /// This is an ANNOUNCEMENT of a derived value, not a ballot: nothing here votes. See
    /// `net::mesh_elect`'s header for why the channel is a consequence of the gateway election
    /// rather than an election of its own.
    Elect(mesh_elect::wire::ElectFrame),
}

/// #70/#49 observability: a node's own live diag counters, folded into the retained DIAG record
/// each cadence. `Copy` (lives inline in `RadioManager`). All monotonic-since-boot except the
/// min-heap watermark. Cheap to maintain; no heap, no flash.
#[derive(Clone, Copy)]
struct DiagCounters {
    /// Lowest free-heap reading observed since boot (leak/pressure watermark). `u32::MAX` until
    /// the first sample so `min()` latches the true low-water on the first `diag_sample_heap`.
    heap_min: u32,
    /// #479: the board's OWN cell voltage in mV (sensors.rs divider ADC), pushed by `main` on
    /// the telemetry cadence via `set_batt_mv`. 0 = no sample yet — the `bv=` append gates on
    /// it, so a DIAG composed before the first telemetry tick simply omits the field rather
    /// than publishing a zero. cfg'd to the chips whose divider is a BOARD fact (the S3's
    /// onboard 200K/200K): a C3's GPIO4 floats without a hand-wired divider, and a floating
    /// pin must not become an HA voltage entity.
    #[cfg(feature = "esp32s3")]
    batt_mv: u16,
    /// #367: scans DEFERRED because free heap was below `budget::SCAN_HEAP_FLOOR_BYTES`
    /// (monotonic, saturating). Non-zero means the unbounded `scan_async` collect is genuinely
    /// pressing on this board's heap — the signal that the latent bug became live here.
    scan_skip: u16,
    /// BOOT-button SHORT-press count (monotonic, wraps). HA fires a `press` event on each change.
    btn: u16,
    /// BOOT-button LONG-press count (monotonic, wraps). HA fires a `long-press` event on change.
    btnl: u16,
    /// #49 flush ok/fail (GATEWAY): MQTT bursts that reached CONNACK vs failed/timed-out. Proves
    /// the #9 flush-win on hardware (was UART0-only). Leaf-side these stay 0 (a leaf never flushes).
    /// (OTA verify ok/fail is read live from `OtaLeafSession`, not mirrored here.)
    flush_ok: u32,
    flush_fail: u32,
    /// #13 multi-hop mesh counters (surfaced in the DIAG record; the rig scores P2/P3 off them).
    /// `fwd` = inbound UPLINK `RELAY2` frames this node re-broadcast — this is the C0 byte-identical
    /// invariant: `fwd == 0` on every node across a normal all-hear window (a non-stranded leaf never
    /// emits RELAY2, so nobody forwards). `dedup` = `RELAY2` frames dropped as already-seen
    /// `(origin,msgid,frag)`; `ttl` = `RELAY2` frames dropped for an exhausted hop budget. All stay 0
    /// in the single-hop / all-hear case.
    ///
    /// `dfwd` (SEPARATE) = DOWNLINK `BATT2`/`GRID2` re-floods — nonzero BY DESIGN (Stage B's
    /// strictly-newer downlink flood re-broadcasts each new value once, like `TIME`). Kept distinct
    /// from `fwd` so the uplink invariant stays machine-checkable — do NOT fold it into `fwd`.
    fwd: u32,
    dedup: u32,
    ttl: u32,
    dfwd: u32,
    /// #153 WORST app-service gap seen in a WiFi burst since the last DIAG publish, in ms, with the
    /// burst duration that produced it and a one-byte kind tag (`f` flush · `n` ntp · `r` re-election;
    /// 0 = nothing measured yet, which keeps the DIAG string byte-identical until a burst happens).
    ///
    /// A MAX-since-report, not a sample: the DIAG cadence is 60 s and a burst is seconds, so an
    /// instantaneous reading would almost always miss the event JP feels. Reset by `diag_record`,
    /// which for every board is called exactly once per publish (leaf → mesh broadcast, gateway →
    /// MQTT flush; `main` gates the former on `!is_gateway`, so the two are mutually exclusive).
    ///
    /// `u16` ms saturates at 65.5 s. The instrumented bursts are seconds and an OTA (minutes) is
    /// deliberately not measured, so a saturated reading means something has gone very wrong — which
    /// is itself the right thing to send.
    brst_gap: u16,
    brst_ms: u16,
    brst_kind: u8,
    /// True when `brst_gap` or `brst_ms` hit the `u16` ceiling — surfaced as a `+` on the kind so a
    /// saturated reading cannot be mistaken for an exact one.
    brst_clamped: bool,
    /// #190 group-MAC (Fork B / B1) observe counters, mirroring ota_mesh's `verify_ok`/`verify_fail`.
    /// `mac_ok` = inbound frames whose truncated HMAC-SHA256 verified against the group key; `mac_fail`
    /// = frames with no valid MAC (legacy un-MAC'd during the observe rollout, wrong key/epoch, or a
    /// forgery). Surfaced as `mo=`/`mf=` in DIAG. The observe-phase watch: `mac_ok` should climb
    /// fleet-wide and `mac_fail` fall to ≈0 once every board is MAC'ing — the gate for the enforce flip
    /// (design §7.1). Bumped BOTH on a leaf and a gateway (every node verifies what it hears).
    mac_ok: u32,
    mac_fail: u32,
    /// #471: `mac_fail` restricted to frames that CLAIMED an accepted epoch and failed the tag.
    /// Surfaced as `mfk=`. Expected ZERO on a healthy fleet — that is the whole point of splitting
    /// it out of `mac_fail`, which is expected non-zero forever.
    mac_fail_keyed: u32,
    /// #13 MESH-TEST rig ONLY: count of inbound frames dropped by the deaf-list (surfaced as
    /// `ddrops=` in DIAG). A production build has no deaf-list, so this field doesn't exist.
    #[cfg(feature = "mesh-test")]
    ddrops: u32,
}

impl DiagCounters {
    const fn new() -> Self {
        Self {
            heap_min: u32::MAX,
            #[cfg(feature = "esp32s3")]
            batt_mv: 0,
            scan_skip: 0,
            btn: 0,
            btnl: 0,
            flush_ok: 0,
            flush_fail: 0,
            fwd: 0,
            dedup: 0,
            ttl: 0,
            dfwd: 0,
            brst_gap: 0,
            brst_ms: 0,
            brst_kind: 0,
            brst_clamped: false,
            mac_ok: 0,
            mac_fail: 0,
            mac_fail_keyed: 0,
            #[cfg(feature = "mesh-test")]
            ddrops: 0,
        }
    }
}

/// #74 obs wave-2: node state that lives in `main` (the LED mode + the clock), pushed into the
/// RadioManager each cadence via `set_diag_extra` so BOTH diag builders (the leaf broadcast + the
/// gateway flush) read one stored copy — `main` owns these, RadioManager only mirrors them for the
/// DIAG record. `Copy`. Folds `led`/`tage`/`tsrc` onto the record (rtt/rx/tx come from `bench`).
#[derive(Clone, Copy)]
struct DiagExtra {
    /// #74 item 6: commanded LED mode wire token ("status"/"on"/"off").
    led_mode: &'static str,
    /// #74 item 6: the LED's actual lit state right now (mode `Status` resolves via link state).
    led_on: bool,
    /// #74 item 8: seconds since the last time-sync (`(now - anchor)/1000`).
    tage_s: u32,
    /// #74 item 8: time source token ("ntp"/"mesh"/"none") — maps `TimeSource`.
    tsrc: &'static str,
    /// #74 item 3 (stage-2): the node's APPLIED-config string for HA config-drift — the compact
    /// `<screen>:<page>,<led>,<mask4hexU>,<units>` (e.g. `Grid:1,status,0000,F24`), built in `main`
    /// from live_screen/led/plugin_mask/units and mirrored here. Fixed buffer (Copy-safe, no heap);
    /// `cfg_len == 0` = not populated (wifi-only build: `main` only sets it on the espnow path) →
    /// `diag_record` OMITS the `cfg=` field rather than emit a misleading default.
    cfg: [u8; DIAG_CFG_MAX],
    cfg_len: u8,
}

/// Max bytes of the DIAG `cfg=` applied-config string (Copy buffer in [`DiagExtra`]). Worst real
/// content is `WledRemote:255,status,FFFF,C12` ≈ 30 B; 40 leaves headroom for any future field.
const DIAG_CFG_MAX: usize = 40;

impl DiagExtra {
    const fn new() -> Self {
        Self {
            led_mode: "status",
            led_on: false,
            tage_s: 0,
            tsrc: "none",
            cfg: [0; DIAG_CFG_MAX],
            cfg_len: 0,
        }
    }
}

/// #72 io registry: max bytes of the `io=` DIAG field (≤ 5 inputs × `<pin>:<count>,` ≈ 45 B).
#[cfg(feature = "io")]
const IO_DIAG_MAX: usize = 48;

/// Tracks the two timestamps that define the peer link state. Monotonic ms
/// (`Instant::now().duration_since_epoch().as_millis()`); 0 = "never seen".
struct PeerTracker {
    /// Last time we heard ANY peer HELLO (proves we can hear a peer).
    last_hello_ms: u64,
    /// Last time we received an ACK addressed to OUR id (proves a peer heard
    /// us -> the link is bidirectional).
    last_ack_for_us_ms: u64,
}

impl PeerTracker {
    const fn new() -> Self {
        Self {
            last_hello_ms: 0,
            last_ack_for_us_ms: 0,
        }
    }

    /// Fresh iff seen and within the staleness window at `now_ms`.
    #[inline]
    fn fresh(stamp_ms: u64, now_ms: u64) -> bool {
        stamp_ms != 0 && now_ms.saturating_sub(stamp_ms) <= PEER_STALE_MS
    }

    /// Collapse the two timestamps into the current [`LedState`] peer state.
    /// Connected takes priority (bidirectional proof implies we also heard the
    /// peer), then Detected, else Idle.
    fn state(&self, now_ms: u64) -> LedState {
        if Self::fresh(self.last_ack_for_us_ms, now_ms) {
            LedState::Connected
        } else if Self::fresh(self.last_hello_ms, now_ms) {
            LedState::PeerDetected
        } else {
            LedState::Idle
        }
    }
}

// =========================================================================
// Mesh time sync (inherited absolute sync-timestamp — see main::should_adopt).
// =========================================================================
//
// Each node tracks `synced_at` = the Unix time at which its own clock was last
// set AUTHORITATIVELY (NTP at boot, or inherited on adoption). It advertises
// `(current_unix_estimate, synced_at)` in a TIME frame and adopts a peer's
// offer IFF `peer.synced_at > my.synced_at` (strict), inheriting the peer's
// `synced_at` rather than "now". Freshness therefore travels WITH the time, so
// no chain of adoptions can inflate a `synced_at` beyond the origin NTP node's
// — the mesh converges and stops swapping (loop-free). A never-synced node
// (`synced_at == 0`) adopts from anyone real; two never-synced nodes ignore
// each other (0 is not strictly > 0), so free-runners never fight.
//
// This tracker only BUFFERS the best (freshest) offer heard since `main` last
// took it; the adopt DECISION and the clock re-anchor live in `main`, keeping
// this module free of clock-representation knowledge (the single-radio realities
// documented at the top of the file are already enough for one module to own).

/// Buffers the freshest peer TIME offer seen since the last
/// [`RadioManager::take_time_offer`]. Mirrors the small-tracker pattern of
/// [`PeerTracker`]/[`BenchTracker`].
struct TimeTracker {
    /// The peer's advertised current-time estimate (Unix seconds) from the best
    /// offer buffered so far.
    best_unix: u32,
    /// That offer's `synced_at` — the freshness key the adopt decision compares.
    best_synced_at: u32,
    /// The logical id of the peer that sent the best offer (for adoption
    /// provenance: the `Adopted(source_id)` shown on Bench's own-status line).
    /// The id is already on the TIME wire; the parser now retains it (no format
    /// change). 0 until an offer is buffered.
    best_id: u8,
    /// Whether an un-taken offer is currently buffered.
    have: bool,
}

impl TimeTracker {
    const fn new() -> Self {
        Self {
            best_unix: 0,
            best_synced_at: 0,
            best_id: 0,
            have: false,
        }
    }
}

/// Buffers the most-recent inbound SMOLv1 BATT payload (verbatim `BATT|…` bytes)
/// until `main` takes it via [`RadioManager::take_batt_offer`] and stores it into
/// its `BattCache`. Mirrors [`TimeTracker`]: `service()` only BUFFERS what arrives;
/// `main` owns the cache write (this module never touches `BattCache`, keeping the
/// clean radio/plugin split). Fixed `.bss` buffer, no heap.
struct BattTracker {
    buf: [u8; BATT_PAYLOAD_MAX],
    len: usize,
    have: bool,
    /// #13 Stage B: the freshness `seq` of the last-adopted BATT2 (0 = none / v1 BATT only). A
    /// higher `seq` is strictly newer; drives the strict-newer adopt + relay re-flood decision.
    dl_seq: u32,
}

impl BattTracker {
    const fn new() -> Self {
        Self { buf: [0; BATT_PAYLOAD_MAX], len: 0, have: false, dl_seq: 0 }
    }

    /// Buffer a freshly-received payload (truncated to capacity; ≤ 96 B by spec).
    fn set(&mut self, payload: &[u8]) {
        let n = payload.len().min(BATT_PAYLOAD_MAX);
        self.buf[..n].copy_from_slice(&payload[..n]);
        self.len = n;
        self.have = true;
    }

    /// #13 Stage B: adopt a BATT2 payload IFF its `seq` is STRICTLY NEWER than the last adopted
    /// (the `TIME` strict-newer template). Returns true if adopted → the caller re-floods it.
    /// A first sight always adopts (so a stranded leaf catches up); a same/older `seq` is a
    /// replay/echo → dropped (bounds the flood, no loop).
    fn set_fresh(&mut self, payload: &[u8], seq: u32) -> bool {
        if self.have && seq <= self.dl_seq {
            return false;
        }
        self.set(payload);
        self.dl_seq = seq;
        true
    }
}

/// A `Copy` snapshot of a buffered BATT payload handed to `main` by
/// [`RadioManager::take_batt_offer`]. `buf[..len]` is the verbatim `BATT|…` bytes.
#[derive(Clone, Copy)]
pub struct BattOffer {
    pub buf: [u8; BATT_PAYLOAD_MAX],
    pub len: usize,
}

/// Buffers the most-recent inbound SMOLv1 GRID payload — the exact TWIN of
/// [`BattTracker`] (issue #16). `service()` only BUFFERS; `main` takes it via
/// [`RadioManager::take_grid_offer`] and writes its `GridCache`. Fixed `.bss`
/// buffer, no heap.
struct GridTracker {
    buf: [u8; GRID_PAYLOAD_MAX],
    len: usize,
    have: bool,
    /// #13 Stage B: freshness `seq` of the last-adopted GRID2 (twin of `BattTracker::dl_seq`).
    dl_seq: u32,
}

impl GridTracker {
    const fn new() -> Self {
        Self { buf: [0; GRID_PAYLOAD_MAX], len: 0, have: false, dl_seq: 0 }
    }

    /// Buffer a freshly-received payload (truncated to capacity; ≤ 96 B by spec).
    fn set(&mut self, payload: &[u8]) {
        let n = payload.len().min(GRID_PAYLOAD_MAX);
        self.buf[..n].copy_from_slice(&payload[..n]);
        self.len = n;
        self.have = true;
    }

    /// #13 Stage B: strict-newer adopt + re-flood decision (twin of `BattTracker::set_fresh`).
    fn set_fresh(&mut self, payload: &[u8], seq: u32) -> bool {
        if self.have && seq <= self.dl_seq {
            return false;
        }
        self.set(payload);
        self.dl_seq = seq;
        true
    }
}

/// A `Copy` snapshot of a buffered GRID payload handed to `main` by
/// [`RadioManager::take_grid_offer`]. `buf[..len]` is the verbatim `GRID|…` bytes.
#[derive(Clone, Copy)]
pub struct GridOffer {
    pub buf: [u8; GRID_PAYLOAD_MAX],
    pub len: usize,
}

/// #13 Stage B GATEWAY-origin state for ONE downlink channel (BATT2 or GRID2): the last payload
/// broadcast + the freshness `seq` assigned to it. `broadcast_batt`/`broadcast_grid` bump `seq`
/// to the gateway's current unix-second ONLY when the payload CHANGES, so an unchanged periodic
/// re-broadcast keeps the same `seq` (relays don't re-flood it) while a genuine new value floods
/// once. Fixed `.bss`, no heap. Only a gateway writes it (a leaf never originates downlink).
struct DlOrigin {
    seq: u32,
    last: [u8; BATT_PAYLOAD_MAX], // BATT_PAYLOAD_MAX == GRID_PAYLOAD_MAX (96); reused for both
    len: usize,
}

impl DlOrigin {
    const fn new() -> Self {
        Self { seq: 0, last: [0; BATT_PAYLOAD_MAX], len: 0 }
    }

    /// The freshness `seq` to stamp on `payload`. On a CHANGE, bump to `now_unix` but never below
    /// `seq+1` — so the seq is strictly monotonic across changes even if the clock is unsynced
    /// (small `now_unix`) or two changes land in the same second, yet tracks wall-time so it
    /// survives a gateway reboot (a post-reboot `now_unix` outranks any pre-reboot seq a leaf holds).
    fn seq_for(&mut self, payload: &[u8], now_unix: u32) -> u32 {
        let n = payload.len().min(BATT_PAYLOAD_MAX);
        let changed = n != self.len || self.last[..n] != payload[..n];
        if changed {
            self.seq = now_unix.max(self.seq.saturating_add(1));
            self.last[..n].copy_from_slice(&payload[..n]);
            self.len = n;
        }
        self.seq
    }
}

/// #21/#56 leaf-relay: buffers the most-recent inbound `SMOLv1 CFG` value that targeted
/// THIS leaf, held in ONE `.bss` slot PER config key (#56) so keyed frames arriving in the
/// same relay burst (the gateway broadcasts every cached key back-to-back) don't clobber
/// each other. The `service()` arm target-filters on `self.id` before buffering (a config
/// for another leaf never lands here) and `set` key-filters on [`CFG_APPLY_KEYS`] (an
/// unapplied key is dropped). `main` takes a channel via [`RadioManager::take_cfg_offer`]
/// and runs the bytes through that channel's validator (screen → `parse_default_screen`).
/// Fixed `.bss`, no heap. Twin of [`BattTracker`], generalised to N keyed slots.
struct CfgTracker {
    vals: [[u8; crate::net::wifi::CFG_VALUE_MAX]; CFG_APPLY_KEYS.len()],
    lens: [u8; CFG_APPLY_KEYS.len()],
    have: [bool; CFG_APPLY_KEYS.len()],
}

impl CfgTracker {
    const fn new() -> Self {
        Self {
            vals: [[0; crate::net::wifi::CFG_VALUE_MAX]; CFG_APPLY_KEYS.len()],
            lens: [0; CFG_APPLY_KEYS.len()],
            have: [false; CFG_APPLY_KEYS.len()],
        }
    }

    /// The `.bss` slot for `key`, or `None` if this build doesn't apply that key.
    fn slot(key: u8) -> Option<usize> {
        CFG_APPLY_KEYS.iter().position(|&k| k == key)
    }

    /// Buffer a freshly-received value under its `key` (truncated to capacity); returns
    /// `true` if buffered. A `key` not in [`CFG_APPLY_KEYS`] is DROPPED and returns `false`
    /// (#56 forward-compat — a newer gateway may relay a config channel this firmware
    /// predates; ignore it rather than mis-apply, per the #46 clamp discipline).
    fn set(&mut self, key: u8, value: &[u8]) -> bool {
        match Self::slot(key) {
            Some(i) => {
                let n = value.len().min(crate::net::wifi::CFG_VALUE_MAX);
                self.vals[i][..n].copy_from_slice(&value[..n]);
                self.lens[i] = n as u8;
                self.have[i] = true;
                true
            }
            None => false,
        }
    }

    /// Take (clear) the buffered value for `key`, or `None` if none pending / unapplied key.
    fn take(&mut self, key: u8) -> Option<CfgOffer> {
        let i = Self::slot(key)?;
        if self.have[i] {
            self.have[i] = false;
            Some(CfgOffer { buf: self.vals[i], len: self.lens[i] as usize })
        } else {
            None
        }
    }
}

/// A `Copy` snapshot of one keyed CFG channel's buffered value, handed to `main` by
/// [`RadioManager::take_cfg_offer`]. For the screen key, `buf[..len]` is the verbatim
/// `<AppKind>:<page>` value (empty = clear → board default) that `main` parses via
/// `parse_default_screen`; other keys (#48/#43/#55) interpret their own value grammar.
#[derive(Clone, Copy)]
pub struct CfgOffer {
    pub buf: [u8; crate::net::wifi::CFG_VALUE_MAX],
    pub len: usize,
}

// =========================================================================
// Per-peer Roster (Bench mesh-view — scratch/smol/bench-mesh-view-spec.md).
// =========================================================================
//
// A MAC-keyed link/identity table populated ADDITIVELY beside the aggregate
// `PeerTracker`, from the SAME `service()` arms. It RETAINS per-peer what already
// flows through `service()` (id, MAC, rssi, synced_at, last-heard/ack) so Bench
// can show "who is on the mesh." It NEVER feeds the blue LED — `peer_led_state`
// still reads only `PeerTracker`, so the hardware-verified handshake→LED path is
// byte-identical. Zero new wire frames: pure retention of data already arriving.
//
// Keyed on the MAC because it is the ONLY id on EVERY frame — an ACK carries the
// *acked* id (ours), not the sender's, so only `src_address` attributes "this
// peer acked us." The logical id is learned from id-bearing frames (HELLO / SNK /
// TIME) and drives the displayed noun.

/// Per-peer table capacity. Matches the snake `PEER_CAP` and the realistic mesh N.
const ROSTER_CAP: usize = 16;
/// Bench "recently seen" window — deliberately longer than the LED's
/// `PEER_STALE_MS` (3 s) so a node lingers on the list ~30 s after going quiet.
const ROSTER_STALE_MS: u64 = 30_000;
/// #28: the ESP-NOW *hardware* peer-table cap. `ESP_NOW_MAX_TOTAL_PEER_NUM` = 20 on the
/// ESP32-C3 (esp-wifi-sys), and it INCLUDES the broadcast peer. esp-wifi never auto-evicts and
/// `add_peer` silently `Err`s once full — so without our own bound the table grows monotonically
/// (every heard MAC is added, never removed) and the mesh ceilings at ~20 nodes: the 20th+ node's
/// unicast (ACK / RELAYACK / OTAN) can never register. We LRU-evict before `add_peer` (see
/// `ensure_peer`). Kept as `i32` to match `PeerCount::total_count` from esp-wifi.
const ESP_NOW_PEER_CAP: i32 = 20;

/// One tracked peer, keyed by MAC. `Copy` so the table lives in `.bss` (no heap).
#[derive(Clone, Copy)]
struct Node {
    used: bool,
    mac: [u8; 6],
    id: u8,
    id_known: bool,
    last_heard_ms: u64,
    last_ack_ms: u64,
    rssi: i32,
    synced_at: u32,
    /// #164 per-peer link quality: a reach shift-register of HELLO reception → an ETX-style
    /// cost (`lq.cost()`, 0 = perfect … 255 = unheard). The RSSI above is signal *strength*;
    /// this is delivery *quality* — the complementary axis #155/#165 consume. Advanced once per
    /// HELLO cadence by [`Roster::sample_link_quality`], fed by [`Roster::mark_hello`].
    lq: crate::net::etx::LinkQuality,
    /// #164 sampling latch: set true when a HELLO from this peer is heard, read+cleared each
    /// HELLO interval by [`Roster::sample_link_quality`]. Separates "heard a HELLO since the
    /// last sample" (the ETX input) from `last_heard_ms` (freshened by ANY frame).
    hello_seen: bool,
}

impl Node {
    const EMPTY: Self = Self {
        used: false,
        mac: [0; 6],
        id: 0,
        id_known: false,
        last_heard_ms: 0,
        last_ack_ms: 0,
        rssi: 0,
        synced_at: 0,
        lq: crate::net::etx::LinkQuality::new(),
        hello_seen: false,
    };
}

/// Fixed-cap MAC-keyed peer table (~34 B × 16 ≈ 0.5 KB, fixed, no heap). Fed
/// additively from `service()`; read by Bench via [`RadioManager::roster`].
struct Roster {
    nodes: [Node; ROSTER_CAP],
}

impl Roster {
    const fn new() -> Self {
        Self { nodes: [Node::EMPTY; ROSTER_CAP] }
    }

    /// #40: the MAC last heard for a KNOWN leaf `id` (learned from its HELLOs), for the
    /// unicast OTA relay. `None` if that id hasn't been heard yet.
    fn mac_for_id(&self, id: u8) -> Option<[u8; 6]> {
        for n in &self.nodes {
            if n.used && n.id_known && n.id == id {
                return Some(n.mac);
            }
        }
        None
    }

    /// #161: the KNOWN logical id last learned for `mac` (inverse of [`mac_for_id`]), for the
    /// on-board OTA screen's "from <noun>" source line. `None` if that MAC isn't in the roster
    /// or hasn't announced an id yet — the screen then falls back to "from mesh".
    #[cfg(feature = "espnow")]
    fn id_for_mac(&self, mac: [u8; 6]) -> Option<u8> {
        for n in &self.nodes {
            if n.used && n.id_known && n.mac == mac {
                return Some(n.id);
            }
        }
        None
    }

    /// #28: eviction value-key for a MAC — LOWER is LESS valuable (evicted first). Orders by
    /// usability (`id_known` — a MAC we can't place in HA / can't relay to is worthless), then
    /// liveness (`connected` = a fresh ACK within `PEER_STALE_MS`), then signal (`rssi`), then
    /// age (`last_heard_ms`). `None` when the MAC isn't in the roster at all — i.e. a HW peer the
    /// roster has already dropped (a ghost), which `ensure_peer` treats as the first to evict.
    fn value_key_for_mac(&self, mac: [u8; 6], now: u64) -> Option<(bool, bool, i32, u64)> {
        for n in &self.nodes {
            if n.used && n.mac == mac {
                return Some((
                    n.id_known,
                    PeerTracker::fresh(n.last_ack_ms, now),
                    n.rssi,
                    n.last_heard_ms,
                ));
            }
        }
        None
    }

    /// Find the slot for `mac`: existing match, else a free slot, else evict the
    /// oldest-heard (bounded — a new MAC past capacity drops the stalest).
    fn slot(&mut self, mac: [u8; 6]) -> usize {
        if let Some(i) = self.nodes[..ROSTER_CAP]
            .iter()
            .position(|n| n.used && n.mac == mac)
        {
            return i;
        }
        if let Some(i) = self.nodes[..ROSTER_CAP].iter().position(|n| !n.used) {
            self.nodes[i] = Node::EMPTY;
            self.nodes[i].used = true;
            self.nodes[i].mac = mac;
            return i;
        }
        let mut victim = 0;
        let mut oldest = u64::MAX;
        for (i, n) in self.nodes[..ROSTER_CAP].iter().enumerate() {
            if n.last_heard_ms < oldest {
                oldest = n.last_heard_ms;
                victim = i;
            }
        }
        log::warn!("smol: roster full ({}); evicting oldest peer", ROSTER_CAP);
        self.nodes[victim] = Node::EMPTY;
        self.nodes[victim].used = true;
        self.nodes[victim].mac = mac;
        victim
    }

    /// Record any frame heard from `mac` (freshens last-heard + rssi; learns the
    /// logical id when the frame carried one).
    fn heard(&mut self, mac: [u8; 6], id: Option<u8>, rssi: i32, now: u64) {
        let i = self.slot(mac);
        let n = &mut self.nodes[i];
        n.last_heard_ms = now;
        n.rssi = rssi;
        if let Some(id) = id {
            n.id = id;
            n.id_known = true;
        }
    }

    /// Record an ACK addressed to US from `mac` (per-peer "connected").
    fn acked(&mut self, mac: [u8; 6], now: u64) {
        let i = self.slot(mac);
        self.nodes[i].last_ack_ms = now;
    }

    /// Record a TIME frame from `mac`: its `synced_at` + freshen heard/rssi/id.
    fn synced(&mut self, mac: [u8; 6], id: Option<u8>, synced_at: u32, rssi: i32, now: u64) {
        let i = self.slot(mac);
        let n = &mut self.nodes[i];
        n.last_heard_ms = now;
        n.rssi = rssi;
        n.synced_at = synced_at;
        if let Some(id) = id {
            n.id = id;
            n.id_known = true;
        }
    }

    /// #164: note that a HELLO was heard from `mac` this interval (the ETX input). Called from
    /// the HELLO service arm ONLY — non-HELLO frames freshen `last_heard_ms`/liveness but do NOT
    /// feed ETX, so the metric measures a peer's periodic-beacon reception ratio (babeld's
    /// Hello-based rxcost), not traffic volume. The flag is consumed by `sample_link_quality`.
    fn mark_hello(&mut self, mac: [u8; 6]) {
        let i = self.slot(mac);
        self.nodes[i].hello_seen = true;
    }

    /// #164: advance every peer's link-quality register by one HELLO interval — call once per
    /// HELLO cadence (~2 s, the `broadcast_hello` tick), regardless of whether WE broadcast (a
    /// HELLO-silent/abdicated board still hears peers and must keep scoring them). For each live
    /// peer: `lq.tick(hello_seen)` then clear the latch, so a heard interval shifts a `1` into the
    /// register and a missed one decays it. Peers not marked this interval decay toward INFINITY.
    fn sample_link_quality(&mut self) {
        for n in self.nodes.iter_mut() {
            if n.used {
                n.lq.tick(n.hello_seen);
                n.hello_seen = false;
            }
        }
    }

    /// #164: the WORST (highest) link cost among fresh peers — this node's headline drag signal
    /// for the DIAG record. `INFINITY` when no fresh peer exists (isolated). **worst, not best,
    /// by design** (morpheus-155's #155 review): the channel-drag disease is *asymmetric* — a
    /// dragged leaf can still have one good peer, so a `min` (best-link) aggregate would report a
    /// healthy number and HIDE the drag. `max` surfaces "some link of mine is bad." It reads the
    /// per-peer `etx` off the same [`RosterView`] that #155/#165 (and Bench) consume via
    /// [`RadioManager::roster`] — and that per-peer surface is the PRECISE path: an options-1/2
    /// channel policy should read the leaf→crown link specifically (peer id == the elected owner),
    /// which `max` only approximates. Keeping the per-peer field the load-bearing primitive.
    fn worst_link_cost(&self, now: u64) -> u8 {
        let view = self.view(now);
        if view.count == 0 {
            return crate::net::etx::INFINITY; // isolated: no fresh peer heard
        }
        let mut worst = 0u8;
        for n in &view.nodes[..view.count] {
            if n.etx > worst {
                worst = n.etx;
            }
        }
        worst
    }

    /// Snapshot the fresh peers (heard within `ROSTER_STALE_MS`), strongest-RSSI
    /// first, into a `Copy` [`RosterView`] Bench renders with no live radio borrow.
    fn view(&self, now: u64) -> RosterView {
        let mut out = [NodeView::EMPTY; ROSTER_CAP];
        let mut count = 0;
        for n in self.nodes.iter() {
            if !n.used || now.saturating_sub(n.last_heard_ms) > ROSTER_STALE_MS {
                continue;
            }
            out[count] = NodeView {
                id: n.id,
                id_known: n.id_known,
                rssi: n.rssi,
                age_s: (now.saturating_sub(n.last_heard_ms) / 1000) as u32,
                has_mesh_time: n.synced_at != 0,
                connected: PeerTracker::fresh(n.last_ack_ms, now),
                etx: n.lq.cost(), // #164 per-peer link cost (0 = perfect … 255 = unheard)
            };
            count += 1;
        }
        // Insertion sort the populated prefix by RSSI descending (nearest first).
        // ≤16 elements, no_std-safe, no alloc.
        for i in 1..count {
            let mut j = i;
            while j > 0 && out[j].rssi > out[j - 1].rssi {
                out.swap(j, j - 1);
                j -= 1;
            }
        }
        RosterView { nodes: out, count }
    }
}

/// A `Copy` per-peer snapshot for the Bench UI (no live borrow of the radio).
#[derive(Clone, Copy)]
pub struct NodeView {
    /// Logical id (drives the noun); meaningful only when `id_known`.
    pub id: u8,
    /// Whether an id-bearing frame has been heard from this peer yet.
    pub id_known: bool,
    /// Most-recent frame RSSI (dBm).
    pub rssi: i32,
    /// Seconds since we last heard this peer.
    pub age_s: u32,
    /// True once a TIME frame with a real `synced_at` has been heard (the `*`).
    pub has_mesh_time: bool,
    /// True if a fresh ACK addressed to us has been heard from this peer (the
    /// same `PEER_STALE_MS` freshness the LED uses, but per-peer).
    pub connected: bool,
    /// #164 ETX-style link cost from HELLO-reception history: 0 = perfect, higher = lossier,
    /// 255 = unheard in the window. Complements `rssi` (strength) with delivery *quality*.
    pub etx: u8,
}

impl NodeView {
    const EMPTY: Self = Self {
        id: 0,
        id_known: false,
        rssi: 0,
        age_s: 0,
        has_mesh_time: false,
        connected: false,
        etx: crate::net::etx::INFINITY,
    };
}

/// A `Copy` roster snapshot: `nodes[..count]` are the fresh peers, RSSI desc.
#[derive(Clone, Copy)]
pub struct RosterView {
    pub nodes: [NodeView; ROSTER_CAP],
    pub count: usize,
}

/// #57: the `RosterView.nodes` array length, exposed so the familiar's wander
/// candidate buffer can be sized to match without hard-coding 16.
pub const ROSTER_VIEW_CAP: usize = ROSTER_CAP;

/// #27: a bounded `core::fmt::Write` sink over a caller-owned `&mut [u8]`. Writes
/// TRUNCATE (never panic) once the buffer is full — so any serializer built on it
/// is total. `len` = committed bytes (always ≤ `buf.len()`); `overflow` latches
/// true if a `write_str` couldn't fit in full, letting the caller roll `len` back
/// to a clean boundary and drop the offending item rather than emit a half-record.
struct SliceWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
    overflow: bool,
}

impl core::fmt::Write for SliceWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = self.buf.len().saturating_sub(self.len);
        if s.len() > room {
            self.overflow = true;
        }
        let n = s.len().min(room);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

// =========================================================================
// BENCH link statistics (ESP-NOW mesh test — see src/bench.rs).
// =========================================================================
//
// BENCH mode adds a periodic BEACON on top of the HELLO/ACK handshake. Each
// BEACON carries our own incrementing `seq` and an `echo` = the highest seq we
// have heard FROM the peer. RTT is measured by remembering, in a tiny ring, the
// send time of each of our recent seqs; when a peer BEACON echoes one of them
// back, RTT = now − send_time[echoed_seq]. TX/RX rates and packet-loss are
// derived from counters + the peer's observed seq gaps. All of this is passive
// bookkeeping updated inside `service()`/`broadcast_beacon()`; the clock/LED
// path never touches it.

/// How many recent outbound BEACON seqs we remember send-times for, to match an
/// echoed seq back to its send time for RTT. Power of two for cheap masking; 32
/// beacons at a few Hz covers several seconds of in-flight seqs.
const RTT_RING: usize = 32;

/// Rolling BENCH counters/gauges owned by [`RadioManager`]. Snapshotted into a
/// [`BenchStats`] for the UI via [`RadioManager::bench_stats`].
struct BenchTracker {
    /// Our next outbound BEACON sequence number (monotonic, wraps naturally).
    tx_seq: u32,
    /// Send time (monotonic ms) of each recent seq, indexed by `seq % RTT_RING`.
    /// 0 = slot unused/expired.
    send_time: [u64; RTT_RING],
    /// Total BEACONs we've transmitted (for TX/sec).
    tx_count: u32,
    /// Total peer BEACONs we've received (for RX/sec).
    rx_count: u32,
    /// Highest peer seq seen so far (for gap/loss detection); `None` until first.
    peer_last_seq: Option<u32>,
    /// Count of peer seqs we inferred missing (gaps in the peer's seq stream).
    lost_count: u32,
    /// Most recent RTT sample in ms (from an echoed seq), if any.
    last_rtt_ms: Option<u32>,
    /// Most recent RSSI (dBm) from a peer BEACON's RX control info, if any.
    last_rssi: Option<i32>,
    /// Window start (ms) + counts at window start, for per-second rates.
    rate_window_start_ms: u64,
    tx_at_window: u32,
    rx_at_window: u32,
    /// Latest computed rates (updated once per rate window).
    tx_per_s: u32,
    rx_per_s: u32,
}

impl BenchTracker {
    const fn new() -> Self {
        Self {
            tx_seq: 0,
            send_time: [0; RTT_RING],
            tx_count: 0,
            rx_count: 0,
            peer_last_seq: None,
            lost_count: 0,
            last_rtt_ms: None,
            last_rssi: None,
            rate_window_start_ms: 0,
            tx_at_window: 0,
            rx_at_window: 0,
            tx_per_s: 0,
            rx_per_s: 0,
        }
    }

    /// Recompute per-second TX/RX rates roughly once per second.
    fn tick_rates(&mut self, now_ms: u64) {
        if self.rate_window_start_ms == 0 {
            self.rate_window_start_ms = now_ms;
            self.tx_at_window = self.tx_count;
            self.rx_at_window = self.rx_count;
            return;
        }
        let elapsed = now_ms.saturating_sub(self.rate_window_start_ms);
        if elapsed >= 1000 {
            // Scale to a per-second figure over the (≈1 s) window.
            self.tx_per_s =
                ((self.tx_count.wrapping_sub(self.tx_at_window)) as u64 * 1000 / elapsed) as u32;
            self.rx_per_s =
                ((self.rx_count.wrapping_sub(self.rx_at_window)) as u64 * 1000 / elapsed) as u32;
            self.rate_window_start_ms = now_ms;
            self.tx_at_window = self.tx_count;
            self.rx_at_window = self.rx_count;
        }
    }

    /// Packet-loss percent = lost / (received + lost), 0 if nothing seen yet.
    fn loss_pct(&self) -> u8 {
        let denom = self.rx_count + self.lost_count;
        if denom == 0 {
            0
        } else {
            ((self.lost_count as u64 * 100) / denom as u64) as u8
        }
    }
}

/// Immutable snapshot of the BENCH link stats for the UI (see `src/bench.rs`).
/// FPS is measured by the render loop, not here, so it is added by the caller.
#[derive(Clone, Copy)]
pub struct BenchStats {
    /// BEACON transmissions per second (our outbound rate).
    pub tx_per_s: u32,
    /// Peer BEACONs received per second (inbound rate).
    pub rx_per_s: u32,
    /// Latest round-trip time in ms (from an echoed seq), or `None`.
    pub rtt_ms: Option<u32>,
    /// Estimated packet-loss percent from peer seq gaps (0..100).
    pub loss_pct: u8,
    /// Latest peer RSSI in dBm, or `None` if no BEACON heard yet.
    pub rssi: Option<i32>,
    /// Current peer link state (Idle / PeerDetected / Connected).
    pub link: LedState,
}

// =========================================================================
// Relay bridge (ESP-NOW -> internet telemetry, single hop).
// =========================================================================
//
// Spec: scratch/smol/relay-bridge-spec.md; feasibility: nebula-espnow-gateway.md.
//
// A LEAF (no WiFi at boot) periodically fragments its short telemetry into
// `SMOLv1 RELAY` frames and BROADCASTS them. A GATEWAY (associated at boot)
// reassembles keyed by (src MAC, msgid), unicasts a `SMOLv1 RELAYACK` bitmap so
// the leaf retransmits only missing fragments (bounded to RELAY_MAX_TRIES),
// buffers completed messages, and every RELAY_FLUSH_INTERVAL_MS runs a WiFi burst
// — an MQTT session to the HA broker (`run_mqtt_burst`: publish telemetry +
// retained discovery, receive the retained downlink) — then returns to ESP-NOW ch6.
//
// SINGLE-RADIO AIRTIME COST: a flush burst tunes the one PHY to the AP's channel,
// so the mesh is DEAF on ch6 for the ~seconds it lasts (the documented one-radio
// trade-off — see the module header). Flushes are tens of seconds apart and
// telemetry is loss-tolerant, so this is acceptable; retransmit rides over it.
//
// HONESTY (compile-verified only): the flush uses the PROVEN TIME-SHARE burst
// (disconnect -> associate -> MQTT -> re-pin ch6), the same pattern boot NTP uses,
// NOT true concurrent COEXIST. Per Nebula, STA-associated + ESP-NOW RX
// reliability / DTIM latency under real COEXIST is UNVERIFIED on this board, so we
// deliberately pause RX during the burst rather than depend on it.
//
// SECURITY: like every SMOLv1 frame, RELAY is unauthenticated + unencrypted — any
// on-channel device can inject telemetry attributed to any src id, or spoof a
// RELAYACK. Fine for a hobby mesh; sign or LMK-encrypt if it ever matters.
//
// OUT OF SCOPE this run (documented stubs, NOT implemented):
//   * PER-LEAF DOWNLINK (broker -> one leaf): the v2 BATT downlink covers the
//     broadcast display case (retained `smol/display/batt` -> gateway-only
//     `SMOLv1 BATT` broadcast, single-hop). Addressed unicast payloads back to a
//     specific leaf would still need a poll/queue + unicast fragmentation; the
//     hooks exist (`service` has the leaf MAC, `send_to` unicasts) but the
//     queue/protocol is unspecified, so it stays deferred.
//   * MULTI-HOP (leaf -> relay -> ... -> gateway): needs a next-hop/TTL routing
//     header + a loop-prevention seen-set + a shared-channel invariant across
//     every node (+200-400 LOC). This is single-hop uplink only.

// `RELAY_CHUNK` (64 B max telemetry payload per fragment) lives in `net::wire` (glob-imported) —
// the codec truncates chunks to it, and this module's reassembly/tx offsets index by it.
/// Max fragments per message. Kept <= 8 so the received-fragment bitmap is a
/// single `u8`; => max reassembled telemetry = CHUNK * FRAGS bytes.
const RELAY_MAX_FRAGS: usize = 4;
/// Max reassembled message length (bytes) = 256. A leaf truncates telemetry to
/// this (documented) — this is SHORT-telemetry relay, not bulk transfer.
const RELAY_MAX_MSG: usize = RELAY_CHUNK * RELAY_MAX_FRAGS;
/// Max RELAYACK frame length ("SMOLv1 RELAYACK " + "MMMMM BBB" = 25); rounded up.
const RELAYACK_FRAME_MAX: usize = 32;
/// Concurrent (src_mac, msgid) reassemblies a gateway tracks. Bounded table.
const REASSEMBLY_SLOTS: usize = 3;
/// Completed messages a gateway buffers between flushes. Bounded queue.
const GATEWAY_QUEUE: usize = 4;
/// Leaf retransmit ceiling per message (telemetry is loss-tolerant).
const RELAY_MAX_TRIES: u8 = 3;
/// Drop a partial reassembly whose newest fragment is older than this.
const RELAY_STALE_MS: u64 = 10_000;
/// Leaf re-emits fresh telemetry this often.
const RELAY_EMIT_INTERVAL_MS: u64 = 15_000;
/// Leaf waits this long for a fuller RELAYACK before retransmitting the gaps.
const RELAY_RETX_MS: u64 = 2_000;
/// #13 un-latch Gate A: a latched (stranded) leaf only fires an `H=1` direct probe while
/// the elected owner's HELLO is being heard THIS recently — proof the downlink is back.
/// ~3× the ~2 s HELLO cadence, so one dropped HELLO doesn't falsely read as "still
/// stranded", but a genuinely deaf leaf never wastes probe airtime.
const RELAY_DOWNLINK_FRESH_MS: u64 = 6_000;
/// Gateway flushes its queue this often (if non-empty), or at once when full.
const RELAY_FLUSH_INTERVAL_MS: u64 = 30_000;
/// After this many CONSECUTIVE failed flushes, shed the OLDEST queued message on
/// every further failure. Bounds queue staleness AND lets a gateway stuck against
/// a dead AP drain to empty → `relay_ready_to_flush` goes false → the blocking
/// bursts STOP (finding 1c). A couple of transient failures are tolerated first.
const FLUSH_FAILS_BEFORE_DROP: u8 = 2;
/// R-DEMOTE (oracle audit-#1): after this many CONSECUTIVE failed flushes the AP is
/// GENUINELY gone (R-CONNECT would have recovered a mere roam within seconds), so the
/// gateway relinquishes ownership — `is_gateway=false` + drop to leaf-scan — and (with the
/// #51 A1 silence gate) stops HELLOing, letting a reachable board take over. Set above
/// `FLUSH_FAILS_BEFORE_DROP` so a transient broker blip never flap-demotes.
/// #51 speed-up: 3 (≈`FLUSH_FAILS_BEFORE_DEMOTE` × RELAY_FLUSH_INTERVAL_MS ≈ 90 s of
/// sustained no-AP) — still safely past a transient blip / roam (R-CONNECT recovers those in
/// seconds), but ~60 s snappier than the prior 5 for the powered-uplink-loss (R4) failover.
const FLUSH_FAILS_BEFORE_DEMOTE: u8 = 3;

/// #204 2b: consecutive downstream-dry gateway flushes (`crown_deaf_streak`) before the crown
/// self-heal attempts its first ch6-preferred REASSOCIATE. 4 × RELAY_FLUSH_INTERVAL_MS ≈ 2 min — a
/// confident, not-jumpy signal (a healthy crown gets its own retained MC back every flush, so 4
/// consecutive misses is real, not a transient blip).
const DEAF_REASSOC_N: u8 = 4;
/// #204 2b: ch6-reassoc cycles that fail to restore downstream before the crown SHEDS (abdicates)
/// so a healthy board takes over. 2 cycles ≈ 4-5 min total — if two ch6-reassocs don't heal it, the
/// fabric/AP is the problem, not the association, so hand off the crown rather than churn.
const DEAF_SHED_M: u8 = 2;

/// #204 2b/F1: the got_mc-miss streak at which a crown SHEDS on small-frame evidence ALONE — when no
/// explicit bulk-fetch corroboration is available (e.g. a relay-only crown with no self-OTA in flight).
/// ~8 × RELAY_FLUSH_INTERVAL_MS ≈ 4 min of continuous downstream-dry flushes AFTER the reassoc rung is
/// exhausted. A got_mc miss is itself bulk-dead proof (small unicast dead ⇒ bulk dead), so this is a
/// valid — if deliberately conservative — shed path; a live bulk-fetch failure sheds sooner.
const DEAF_SHED_DEEP_STREAK: u8 = 8;

/// #217 rung-2: crown-assumption + pre-fetch AP-quality floor. A crown that associates to an AP
/// weaker than this proactively ch6-reassocs to a stronger one BEFORE committing as gateway and
/// BEFORE a self-OTA fetch. Evidence: the #204 pcap deaf AP was rssi -82 — the crown went
/// unicast-RX-deaf within ~1 ms of its own GET TX. -75 leaves headroom above that and sits between
/// the reelect rssi buckets (-65 / -78). PROACTIVE (preempt) vs rung-1's REACTIVE detect→heal.
const CROWN_AP_RSSI_MIN: i8 = -75;
/// Recently-completed `(src_mac, msgid)` memory. A lost RELAYACK makes a leaf
/// retransmit an ALREADY-complete message; we must re-ACK it but NOT re-enqueue
/// (else duplicate UDP delivery — finding 3). Ring of the last few completions.
const DONE_RING: usize = 4;

/// Low `count` bits set — the "all fragments received" mask. `count` is validated
/// 1..=RELAY_MAX_FRAGS (<= 8) before this is used, so the shift never overflows.
#[inline]
fn frag_mask(count: u8) -> u8 {
    if count >= 8 {
        0xFF
    } else {
        (1u8 << count) - 1
    }
}

/// True once every fragment `0..count` of a message has been received.
#[inline]
fn all_received(got: u8, count: u8) -> bool {
    got & frag_mask(count) == frag_mask(count)
}

/// One in-progress gateway reassembly, keyed by (src_mac, msgid). `Copy` only so
/// the fixed-size table can be array-initialised in a `const fn`.
#[derive(Clone, Copy)]
struct ReasmSlot {
    used: bool,
    src_mac: [u8; 6],
    src_id: u8,
    msgid: u16,
    count: u8,
    got: u8,          // received-fragment bitmap
    total_len: usize, // set once the FINAL fragment arrives; 0 until then
    last_ms: u64,     // newest-fragment time, for staleness eviction
    buf: [u8; RELAY_MAX_MSG],
}

impl ReasmSlot {
    const fn new() -> Self {
        Self {
            used: false,
            src_mac: [0; 6],
            src_id: 0,
            msgid: 0,
            count: 0,
            got: 0,
            total_len: 0,
            last_ms: 0,
            buf: [0; RELAY_MAX_MSG],
        }
    }
}

/// One completed message buffered for the next uplink flush.
#[derive(Clone, Copy)]
struct GwMsg {
    used: bool,
    src_id: u8,
    len: usize,
    enq_ms: u64, // enqueue time, so the queue can shed its OLDEST (finding 1c)
    buf: [u8; RELAY_MAX_MSG],
}

impl GwMsg {
    const fn new() -> Self {
        Self {
            used: false,
            src_id: 0,
            len: 0,
            enq_ms: 0,
            buf: [0; RELAY_MAX_MSG],
        }
    }
}

/// A leaf's single outstanding outbound message (its own telemetry), retained so
/// it can retransmit whichever fragments the gateway's RELAYACK still shows as
/// missing. One at a time — a fresh emit supersedes the previous.
#[derive(Clone, Copy)]
struct RelayTx {
    active: bool,
    msgid: u16,
    count: u8,
    acked: u8, // fragments the gateway has confirmed (from RELAYACK / RELAYACK2)
    tries: u8,
    total_len: usize,
    last_ms: u64,
    /// #13: the hop-limit this message was ORIGINATED at (chosen once per emit from the
    /// `HopLatch`): `1` ⇒ plain `RELAY` (the byte-identical single-hop / probe case),
    /// `MAX_HOP` ⇒ `RELAY2`. Retransmits re-encode with the SAME framing so a message's
    /// gaps stay on the wire form it started on.
    hop: u8,
    buf: [u8; RELAY_MAX_MSG],
}

impl RelayTx {
    const fn new() -> Self {
        Self {
            active: false,
            msgid: 0,
            count: 0,
            acked: 0,
            tries: 0,
            total_len: 0,
            last_ms: 0,
            hop: 1,
            buf: [0; RELAY_MAX_MSG],
        }
    }
}

/// All relay-bridge state. A node is a leaf OR a gateway (decided at boot from
/// whether the NTP burst associated); it carries both roles' fixed-capacity state
/// but only exercises one. Nothing here grows on the heap.
struct Relay {
    is_gateway: bool,
    // --- leaf (uplink source) ---
    next_msgid: u16,
    tx: RelayTx,
    last_emit_ms: u64,
    // --- gateway (reassemble + buffer + flush) ---
    reasm: [ReasmSlot; REASSEMBLY_SLOTS],
    queue: [GwMsg; GATEWAY_QUEUE],
    last_flush_ms: u64,
    /// Consecutive failed flushes; past `FLUSH_FAILS_BEFORE_DROP` we shed the
    /// queue's oldest each failure so a dead-AP gateway drains + stops re-bursting.
    flush_fails: u8,
    /// #146 CLAIM guard (abdicate-on-flush-fail latch): set when this board R-DEMOTES on
    /// sustained flush failure (its WiFi uplink is PROVEN unable to complete a broker flush),
    /// cleared only when a flush actually SUCCEEDS or this board adopts a live FOREIGN owner
    /// (the mesh is healthy again). While set, the election resolver refuses to (re)claim the
    /// crown — even this board's own stale retained `MC` record — so a marginal/RF-impaired
    /// owner that can squeak a tiny election-burst CONNACK through (but never a full flush)
    /// can NO LONGER perpetually re-grab its frozen `MC` after every R-DEMOTE (which reset
    /// `flush_fails` and dragged the mesh across channels — issue #146). Leaf participation
    /// stays fully intact; only the CLAIM is suppressed, so the H1/H2 machinery elects a
    /// flush-capable board off the abdicated owner's frozen seq.
    flush_fail_latch: bool,
    /// #204 2a: consecutive gateway flushes that CONNECTED (`ok`) but received NONE of this crown's
    /// own retained downstream (MC/batt/grid) — the crown dead-unicast-RX signal (distinct from
    /// `flush_fails`, which counts flushes that never CONNECTED). ++ on a connected downstream-dry
    /// flush, reset to 0 on any downstream received. Rung-1 2b escalates (reassoc → shed) on a streak.
    crown_deaf_streak: u8,
    /// #204 2b: ch6-preferred reassociation cycles attempted for the current deaf episode (bounded;
    /// past M the crown is shed). Reset alongside `crown_deaf_streak` on recovery. 0 in 2a (no actions).
    reassoc_cycles: u8,
    /// #204 2b: crown-deaf ABDICATION latch — set when this board shed the crown because repeated
    /// ch6-reassocs failed to restore downstream RX. DISTINCT from `flush_fail_latch`: a deaf crown's
    /// UPLINK is fine (it flushes), it's RX-deaf, so it is NOT flush-incapable in the R-DEMOTE sense —
    /// but it must still stop (re)claiming so a healthy board takes over. OR'd into the resolver's
    /// `flush_incapable` claim-guard input; lifted when a FOREIGN owner crowns OR the 5-min floor
    /// expires (whichever first — the ping-pong damper, since a shed board heals as a leaf and would
    /// otherwise re-claim + re-deafen).
    deaf_shed: bool,
    /// #204 2b: `now_ms()` at the last deaf-shed — the 5-min re-claim-backoff floor references it.
    deaf_shed_ms: u64,
    /// #204 2b/F1: latched TRUE when a SELF-fetch failed at a bulk-RECEIVE stage during the current
    /// deaf episode (explicit bulk-inbound proof). Gates the aggressive SHED so a partial-heal crown
    /// (small frames pass, bulk dies) is shed on real bulk evidence, not a lucky small-frame streak.
    /// Cleared on a full heal or a shed.
    deaf_bulk_seen: bool,
    /// Recently-completed `(src_mac, msgid)` ring — dedup post-completion
    /// retransmits so a message is never enqueued (UDP-delivered) twice (finding 3).
    done: [Option<([u8; 6], u16)>; DONE_RING],
    done_cursor: usize,
    /// #13 relay-role: the `(origin, env_msgid, 0)` loop/dup guard for FORWARDING inbound `UP2`
    /// envelopes (#124: keyed on the envelope msgid; each UP2 is one atomic frame so `frag`=0). Only
    /// a NON-gateway consults it (the gateway reassembles + dedups via its own `reasm`/`done`, so it
    /// never marks a frame "seen" — else a lost-ACK retransmit would be dropped before it could be
    /// re-ACKed). See `net/flood.rs`.
    seen: crate::net::flood::SeenSet,
    /// #13 leaf-role: the single-hop⇄multi-hop escalation state machine. Stays inert
    /// (single-hop, byte-identical) until this leaf's telemetry goes fully un-ACKed
    /// (`relay_retransmit` exhaust / supersession) — then it latches `UP2` at `MAX_HOP` and probes
    /// its way back down. See `net/flood.rs`.
    latch: crate::net::flood::HopLatch,
    /// #124 leaf-role: the envelope's own per-origin rolling msgid — bumped once per `UP2` emitted
    /// (each inner frame / RELAY fragment gets a unique one), the FLOOD-DEDUP key. DISTINCT from the
    /// inner RELAY `msgid` (`tx.msgid`), which stays the reassembly/RELAYACK2 key. Wraps like `next_msgid`.
    up_env_msgid: u16,
    /// #126 leaf-role: the latched-leaf channel-parking state machine. Inert until the leaf latches
    /// multi-hop; then it parks on the channel that drew a relay-echo/`RELAYACK2` instead of blind-
    /// hopping (raising the ~1/3 channel-coincidence throughput). See `net/flood.rs`.
    park: crate::net::flood::ChannelPark,
}

impl Relay {
    const fn new() -> Self {
        Self {
            is_gateway: false,
            next_msgid: 0,
            tx: RelayTx::new(),
            last_emit_ms: 0,
            reasm: [ReasmSlot::new(); REASSEMBLY_SLOTS],
            queue: [GwMsg::new(); GATEWAY_QUEUE],
            last_flush_ms: 0,
            flush_fails: 0,
            flush_fail_latch: false, // #146: no abdication yet
            crown_deaf_streak: 0, // #204 2a: crown dead-downstream detector
            reassoc_cycles: 0, // #204 2a/2b: reassoc attempts for the current deaf episode
            deaf_shed: false, // #204 2b: crown-deaf abdication latch
            deaf_shed_ms: 0, // #204 2b: timestamp of the last deaf-shed (5-min backoff floor)
            deaf_bulk_seen: false, // #204 2b/F1: explicit bulk-inbound-failure proof for the shed gate
            done: [None; DONE_RING],
            done_cursor: 0,
            seen: crate::net::flood::SeenSet::new(),
            latch: crate::net::flood::HopLatch::new(),
            up_env_msgid: 0,
            park: crate::net::flood::ChannelPark::new(),
        }
    }

    /// Gateway: accept one inbound fragment; returns (current bitmap, complete).
    /// `chunk` is copied in immediately (no borrow kept). On completion the
    /// assembled message is moved into the flush queue and the slot is freed.
    fn accept(
        &mut self,
        src_mac: [u8; 6],
        hdr: (u8, u16, u8, u8),
        chunk: &[u8],
        now: u64,
    ) -> (u8, bool) {
        // `hdr` = (src_id, msgid, frag, count) straight off the RELAY frame —
        // bundled into a tuple to keep the argument count reasonable.
        let (src_id, msgid, frag, count) = hdr;
        // Reject anything outside our caps; a bad frame just reads as "nothing".
        if count == 0
            || count as usize > RELAY_MAX_FRAGS
            || frag >= count
            || chunk.len() > RELAY_CHUNK
        {
            return (0, false);
        }
        // Finding 3: if we ALREADY completed this (src_mac, msgid), the leaf is
        // retransmitting because its RELAYACK was lost. Re-ACK it as complete (so
        // it stops) but do NOT re-reassemble/enqueue — that would UDP-deliver the
        // same telemetry twice and burn a queue slot.
        if self.recently_done(&src_mac, msgid) {
            return (frag_mask(count), true);
        }
        let Some(idx) = self.slot_for(&src_mac, msgid, now) else {
            // Table full of fresh (non-stale) other messages: drop (bounded).
            return (0, false);
        };
        {
            let s = &mut self.reasm[idx];
            s.src_id = src_id;
            s.count = count;
            let off = frag as usize * RELAY_CHUNK;
            let end = off + chunk.len();
            s.buf[off..end].copy_from_slice(chunk);
            s.got |= 1u8 << frag;
            if frag == count - 1 {
                s.total_len = end; // the final fragment fixes the message length
            }
            s.last_ms = now;
        }
        let (got, complete, total_len) = {
            let s = &self.reasm[idx];
            (s.got, all_received(s.got, s.count), s.total_len)
        };
        if complete {
            self.enqueue(idx, total_len, now);
            self.reasm[idx].used = false; // free the slot
            self.mark_done(src_mac, msgid); // remember it → dedup late retransmits
        }
        (got, complete)
    }

    /// Find the slot for (src_mac, msgid): an existing match, else a free slot,
    /// else the stalest slot to evict. `None` only if every slot holds a fresh
    /// (non-stale) different message — then the fragment is dropped.
    fn slot_for(&mut self, src_mac: &[u8; 6], msgid: u16, now: u64) -> Option<usize> {
        for (i, s) in self.reasm.iter().enumerate() {
            if s.used && s.msgid == msgid && &s.src_mac == src_mac {
                return Some(i);
            }
        }
        let mut victim: Option<usize> = None;
        let mut oldest = u64::MAX;
        for (i, s) in self.reasm.iter().enumerate() {
            if !s.used {
                victim = Some(i);
                break;
            }
            if now.saturating_sub(s.last_ms) >= RELAY_STALE_MS && s.last_ms < oldest {
                oldest = s.last_ms;
                victim = Some(i);
            }
        }
        let i = victim?;
        self.reasm[i] = ReasmSlot::new();
        self.reasm[i].used = true;
        self.reasm[i].src_mac = *src_mac;
        self.reasm[i].msgid = msgid;
        Some(i)
    }

    /// Move a completed reassembly into a free flush-queue slot (drop if full —
    /// bounded, loss-tolerant). Copies the buffer out first to avoid aliasing the
    /// reasm and queue arrays at once.
    fn enqueue(&mut self, reasm_idx: usize, total_len: usize, now: u64) {
        let len = total_len.min(RELAY_MAX_MSG);
        let src_id = self.reasm[reasm_idx].src_id;
        let src_buf = self.reasm[reasm_idx].buf; // [u8; RELAY_MAX_MSG] is Copy
        let Some(qi) = self.queue.iter().position(|q| !q.used) else {
            log::warn!("smol: relay queue full; dropping a reassembled telemetry msg");
            return;
        };
        let q = &mut self.queue[qi];
        q.used = true;
        q.src_id = src_id;
        q.len = len;
        q.enq_ms = now;
        q.buf[..len].copy_from_slice(&src_buf[..len]);
    }

    /// Finding 3: is `(src_mac, msgid)` in the recently-completed ring?
    fn recently_done(&self, src_mac: &[u8; 6], msgid: u16) -> bool {
        self.done.contains(&Some((*src_mac, msgid)))
    }

    /// Record a completed `(src_mac, msgid)` in the ring (evicting the oldest entry).
    fn mark_done(&mut self, src_mac: [u8; 6], msgid: u16) {
        self.done[self.done_cursor] = Some((src_mac, msgid));
        self.done_cursor = (self.done_cursor + 1) % DONE_RING;
    }

    /// Finding 1c: shed the OLDEST buffered message so a gateway stuck against a
    /// dead AP bounds queue staleness and eventually drains to empty. No-op if
    /// the queue is already empty.
    fn drop_oldest(&mut self) {
        let mut victim: Option<usize> = None;
        let mut oldest = u64::MAX;
        for (i, q) in self.queue.iter().enumerate() {
            if q.used && q.enq_ms <= oldest {
                oldest = q.enq_ms;
                victim = Some(i);
            }
        }
        if let Some(i) = victim {
            self.queue[i].used = false;
        }
    }

    /// Leaf: stage a fresh telemetry message for (fragmented) broadcast; returns
    /// the fragment count to send (0 if empty). Truncates to RELAY_MAX_MSG.
    fn stage_tx(&mut self, telemetry: &[u8], now: u64) -> u8 {
        let len = telemetry.len().min(RELAY_MAX_MSG);
        if len == 0 {
            return 0;
        }
        let count = len.div_ceil(RELAY_CHUNK) as u8; // 1..=RELAY_MAX_FRAGS
        self.tx = RelayTx::new();
        self.tx.active = true;
        self.tx.msgid = self.next_msgid;
        self.next_msgid = self.next_msgid.wrapping_add(1);
        self.tx.count = count;
        self.tx.total_len = len;
        self.tx.tries = 1;
        self.tx.last_ms = now;
        self.tx.buf[..len].copy_from_slice(&telemetry[..len]);
        count
    }

    /// Leaf: fold in a gateway's cumulative RELAYACK bitmap; deactivate once every
    /// fragment is confirmed. No-op unless it matches our outstanding message.
    fn apply_ack(&mut self, msgid: u16, bitmap: u8) {
        if self.tx.active && self.tx.msgid == msgid {
            self.tx.acked |= bitmap;
            if all_received(self.tx.acked, self.tx.count) {
                self.tx.active = false;
            }
        }
    }
}

/// Which stack the single radio is currently servicing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Associated to an AP; WiFi (NTP/weather) available. If ESP-NOW is used in
    /// this mode it is pinned to the AP's channel (COEXIST strategy).
    WifiSta,
    /// WiFi association dropped; radio pinned to `ESP_NOW_FIXED_CHANNEL` for
    /// deterministic peer messaging (TIME-SHARE strategy).
    EspNow,
}

/// Owns the one radio for its whole lifetime and exposes the ESP-NOW handle.
///
/// The `EspWifiController` and `WifiController` are kept alive for `'static`
/// (leaked once at construction) so the radio stays initialised for the life
/// of the program — we never re-run `esp_wifi::init`, which is both expensive
/// and, per esp-wifi's docs, must happen exactly once.
pub struct RadioManager {
    controller: WifiController<'static>,
    /// #68/#76 SELF-MAC: our own STA/ESP-NOW MAC, captured once at `new()`. `service()` drops
    /// inbound frames whose `src` equals this — the esp-wifi RX path can loop our own broadcasts
    /// back, which otherwise self-rosters us (roster anomaly #1) and pollutes PEERS.
    self_mac: [u8; 6],
    esp_now: EspNow<'static>,
    /// The WiFi STA device, handed out once by esp-wifi's `Interfaces`. Held as
    /// an `Option` and BORROWED (never dropped) so it survives the boot NTP burst
    /// and is available again for periodic relay flushes (`flush_telemetry`). The
    /// smoltcp stack is built/dropped inside each burst, so between bursts this is
    /// just an idle handle that doesn't contend with ESP-NOW on ch6.
    /// #335 STEP T: the ONE embassy-net stack, brought up in `new` and pumped by `net_task`.
    /// Was `Option<SmolWifiDevice>`; the `Option` is gone because the stack is constructed
    /// unconditionally in `new` and never torn down — every `None => false` arm it used to
    /// force was dead weight describing a state this type cannot be in. `Stack` is `Copy`,
    /// which also retires the disjoint-borrow dance the old `&mut *sta` needed.
    stack: embassy_net::Stack<'static>,
    /// Kept for the SNTP ephemeral-port seed during the burst.
    rng: Rng,
    mode: Mode,
    /// Our short device id, embedded in HELLO beacons and matched against the
    /// id carried by inbound ACKs to detect a bidirectional link.
    id: u8,
    /// tapstone#132 (c): MATCH frames for the shrine station, from the RX drain and from
    /// `ts_send`'s local delivery (the arena on this board's USB addressing this node).
    #[cfg(feature = "tapstone-station")]
    pub ts_inbox: crate::tapstone_station::Inbox,
    /// Handshake state driving the blue LED (see the protocol comment above).
    peers: PeerTracker,
    /// BENCH link statistics (only exercised while in BENCH mode).
    bench: BenchTracker,
    /// Freshest pending mesh time offer (see the mesh-time section above).
    time: TimeTracker,
    /// Relay-bridge state (leaf uplink + gateway reassembly/flush; bounded).
    relay: Relay,
    /// Decoded MMO-snake frames buffered for `main` to drain (issue #5).
    snk: SnkInbox,
    /// Per-peer link/identity table for the Bench mesh-view (issue #8). Fed
    /// additively from `service()` beside `peers`; never feeds the LED.
    roster: Roster,
    /// Most-recent inbound SMOLv1 BATT payload, buffered for `main` to store into
    /// its `BattCache` (leaves receive the gateway's HA battery downlink here).
    batt: BattTracker,
    /// Twin of `batt` (issue #16): most-recent inbound SMOLv1 GRID payload, buffered
    /// for `main` to store into its `GridCache`.
    grid: GridTracker,
    /// #13 Stage B: GATEWAY-origin freshness state for the BATT2/GRID2 downlink — assigns the
    /// monotonic `dl_seq` (bumped only on a value change) so relays re-flood strictly-newer data.
    /// Inert on a leaf (a leaf never originates downlink; it adopts via the trackers above).
    dl_batt: DlOrigin,
    dl_grid: DlOrigin,
    /// #21/#56 leaf-relay (LEAF side): most-recent inbound `SMOLv1 CFG` value PER config
    /// key that targeted THIS leaf, buffered for `main` to apply via `take_cfg_offer(key)`.
    cfg: CfgTracker,
    /// #21/#56 leaf-relay (GATEWAY side): per-(leaf, key) config cache, filled from the
    /// MQTT wildcard during a flush and re-broadcast as keyed `SMOLv1 CFG` frames on the
    /// ~10 s cadence. Lives here so it persists across bursts (a (re)joined leaf converges
    /// without HA re-publishing). #56 fills only the screen key. Unused on a leaf.
    cfg_cache: crate::net::wifi::CfgCache,
    /// #21/#56 ANTI-STARVATION: where the last relay tick stopped in `cfg_cache`. Persists
    /// across ticks so the ~10 s relay walks the cache ROUND-ROBIN instead of restarting at
    /// slot 0 — without it, the entries at the tail of an append-ordered cache (i.e. every
    /// config published most recently) were the ones a truncated burst dropped, every time.
    cfg_relay_cursor: crate::net::cfgsched::RelayCursor,
    /// #50b leaf-status uplink (GATEWAY side): per-leaf live `<screen>:<page>` cache,
    /// filled by the `SMOLv1 STAT` service arm from leaf uplinks (leaves have no MQTT) and
    /// republished as retained `smol/<leaf>/status` on each gateway flush. Twin of
    /// `cfg_cache` but UPLINK-sourced. Unused on a leaf (never flushes/publishes). REUSES
    /// `CfgCache` as a single-channel map — pinned to one fixed key so its (id, key) upsert
    /// behaves id-keyed (`Batt:3` fits `CFG_VALUE_MAX`); the key column is inert here.
    stat_cache: crate::net::wifi::CfgCache,
    /// #70/#49 observability (GATEWAY side): per-node relayed DIAG record cache, filled by the
    /// `SMOLv1 DIAG` service arm from node uplinks and republished as retained `smol/<id>/diag`
    /// on each flush (F6 freshness-gated). Twin of `stat_cache` but a bigger value. Unused leaf-side.
    diag_cache: crate::net::wifi::RelayCache<{ crate::net::wifi::DIAG_CACHE_VALUE_MAX }>,
    /// #71 observability (GATEWAY side): per-node relayed one-shot WiFi-scan cache, twin of
    /// `diag_cache` → retained `smol/<id>/scan`. Unused leaf-side.
    scan_cache: crate::net::wifi::RelayCache,
    /// #71: this GATEWAY's OWN pending scan record — set by `run_scan` when the gateway self-scans
    /// (its own `W`), consumed by the next flush (published to `smol/<id>/scan`, then cleared —
    /// one-shot; retained MQTT holds it). `None` when no gateway self-scan is pending. Leaf-side a
    /// scan is relayed via `broadcast_scan` instead, so this stays `None`.
    own_scan: Option<alloc::string::String>,
    /// #70/#49 observability: this node's own live diag counters (min-heap watermark + BOOT-button
    /// press counters; #49 adds flush/verify counters). Folded into the DIAG record each cadence.
    diag: DiagCounters,
    /// #74 obs wave-2: node state mirrored from `main` (LED mode + time-sync) for the DIAG record.
    diag_extra: DiagExtra,
    /// #181 mesh-ledger: this node's L1 hash-chain (own provenance) + the crown's L2 head-set for the
    /// signed tree-head (L3). The on-device ed25519 signing key (if any) is loaded from NVS at
    /// construction — see [`crate::ota::resolve_ledger_key`]. Surfaced in the DIAG record each cadence.
    ledger: crate::net::ledger_link::LedgerLink,
    /// #72 io registry: this node's compact `io=<pin>:<count>,…` DIAG field (bound-input press
    /// counters), pushed from `main` via `set_diag_io` each diag-sample tick. Fixed buffer, no heap.
    #[cfg(feature = "io")]
    diag_io: [u8; IO_DIAG_MAX],
    #[cfg(feature = "io")]
    diag_io_len: usize,
    /// #40 leaf-mesh-OTA: the LEAF receive state machine (verify-sig → signed-bounds →
    /// window reassembly → readback verify → activate). Idle except during a transfer.
    /// Unused on a gateway (which drives the RELAY side via `run_leaf_ota_relay`).
    ota_leaf: crate::ota_mesh::OtaLeafSession,
    /// #25 WLED: monotonic WiZmote sequence, ++ per emitted button. Wraps safely
    /// (reboot-to-0 is panic-safe; WLED's per-remote dedup may drop the first few
    /// post-reboot presses until it re-exceeds the pre-reboot value — accepted MVP).
    #[cfg(feature = "wled")]
    wled_seq: u32,
    /// #23: the elected mesh owner's id (the single coexist gateway). Set at boot from
    /// the broker election; a leaf scans for THIS id's HELLO to find the mesh channel.
    elected_owner: u8,
    /// #gateway-election reliability: the elected owner's MC channel (`<ch>`; 0 = unknown). Recorded
    /// from the election each burst. A CO-CHANNEL-capable leaf REFUSES to leaf-lock to an owner whose
    /// channel is a KNOWN off-channel (!= mesh) — so it keeps re-electing until the co-channel SEIZE
    /// fires reliably (fixes the racy ~2/3 seize where a happy leaf-lock stopped the recovery bursts).
    elected_owner_channel: u8,
    /// #23 leaf scan-discovery state (stage 2): locked onto the owner's channel, the
    /// current 1/6/11 scan index, last channel-hop time, last time the owner was heard.
    scan_locked: bool,
    scan_idx: usize,
    last_scan_hop_ms: u64,
    last_owner_heard_ms: u64,
    /// #114 H1: has this leaf heard a HELLO from its CURRENT `elected_owner` since adopting it?
    /// Reset on every owner change, set in the HELLO arm. Distinguishes a NEVER-heard dead owner
    /// (a forged / phantom retained `MC` — the #114 crown-handover standoff) from a heard-then-died
    /// owner. A never-heard dead owner has no live board to stagger against, so recovery takes it
    /// over PROMPTLY (id-only tiebreak, skipping the RSSI backoff meant for a possibly-live vacated
    /// owner); a heard-then-died owner keeps the RSSI-weighted stagger. Best-effort: the HARD safety
    /// gate is still the FROZEN-seq test (a live owner's seq advances every ≤30 s flush), so a stale
    /// value only changes WHICH backoff is used — never causes a false takeover of a live owner.
    owner_hello_seen: bool,
    /// #29: the gateway's operating ESP-NOW channel, LEARNED from the `rx_control` of received
    /// frames (in `service`) — 0 until the first frame is heard. Published in the retained
    /// `MC|owner|<ch>|seq` election record (via `current_channel`) so a re-electing / roaming leaf
    /// can pre-tune to it instead of scanning 1/6/11 (issue #29, producer half). ADVISORY — a leaf
    /// still HELLO-scans when it is 0/stale/absent (the proven fallback). Sourced from `rx_control`,
    /// NOT the deliberately-sidestepped `esp_wifi_get_channel`.
    learned_channel: u8,
    /// #278/#269 CROWN half: the announce schedule for the mesh channel. Only a gateway ever
    /// advances it (a leaf carries an idle one — 16 B is not worth a `cfg` split that would then
    /// need re-testing per tier). Pure state; the radio work is in [`RadioManager::elect_tick`].
    elect_announcer: mesh_elect::Announcer,
    /// #278/#269 LEAF half: the best channel decision heard so far, plus its freshness.
    ///
    /// Maintained REGARDLESS of `crate::net::election::FOLLOW_ENABLED` — observing and acting are separate,
    /// and observing is the whole value of the observe-only landing: the fleet reports what it
    /// *would* have done, against a real crown, before anything moves.
    elect_follower: mesh_elect::Follower,
    /// #13 MESH-TEST rig ONLY: MACs this board pretends it cannot hear. `service()` drops any
    /// inbound frame from a listed source before it touches the roster/parse — a deterministic,
    /// reproducible stand-in for physical RF attenuation that forces a 2-hop topology. Seeded
    /// once from the per-board `board::DEAF_MACS`. Empty = normal. A production build has neither
    /// this field nor the hook, so it can never be made deaf. See the `mesh-test` cargo feature.
    #[cfg(feature = "mesh-test")]
    deaf: [Option<[u8; 6]>; 4],
    /// #23 fix (oracle #1/#2): persistent staleness observation of the retained `MC`
    /// record — the last owner id + seq seen and when that pair was FIRST seen. A seq
    /// frozen past `MC_STALE_MS` marks the owner DEAD (takeover-able). Seeded into the
    /// per-burst `MeshElect` and read back so staleness accrues ACROSS bursts.
    mc_seen_owner: u8,
    mc_seen_seq: u32,
    mc_seen_ms: u64,
    /// #23 fix (oracle #1): last time a LEAF opened a recovery re-election burst — the
    /// retry throttle so a partitioned leaf can't thrash the radio re-associating.
    last_reelect_ms: u64,
    /// #6 OTA: a gated retained announce surfaced by a burst (boot or gateway flush),
    /// pending `main`'s `take_ota_offer` → fetch. `None` when nothing is pending.
    ota_offer: Option<crate::ota::Announce>,
    /// #40: the LAST raw (ungated) `smol/ota/staged` announce this gateway drained,
    /// PERSISTED across flushes. A leaf-OTA install pairs with THIS (not a session-local
    /// capture), so the pair is independent of whether the staged retained was re-drained
    /// in the SAME flush that consumed the install — closing the "install consumed but
    /// relay never armed" race (the staged and install are separate retained topics with
    /// independent drain timing). Persists the current staged image for every leaf relay.
    staged_raw: Option<crate::ota::Announce>,
    /// #40 headless observability + clear/retry: the LAST leaf-OTA attempt's `(leaf_id,
    /// phase, clear_install, retry_n)`, set by `main` after `run_leaf_ota_relay`, PUBLISHED to
    /// `smol/<leaf>/ota/diag` on the gateway's next burst and used to drive the install
    /// clear (terminal/exhausted) vs retry (transient). `None` when nothing is pending.
    /// The phase is stored as the rendered `&'static str` (not the espnow-only enum) so the
    /// shared `wifi::mqtt_session` signature stays buildable in the wifi-only profile. `retry_n`
    /// (#134) is the current consecutive-failure count for this outcome class — surfaced in the
    /// retained payload (`fetch-failed retry=3`) so a stuck fetch is visible headlessly. #237: the
    /// trailing `u8` is the serve SOURCE id — 0 = the gateway/crown (a #40 seed fetch or a
    /// fallback), else the peer HOLDER that served it — surfaced as `src=` (spec §8.1 item 8).
    leaf_ota_diag: Option<(u8, &'static str, bool, u8, u8)>,
    /// #139-followup/#147: on a failed SELF-fetch, `(chunk_k, chunk_n, retries, stalls, where)`
    /// buffered by `run_ota_update` → formatted + published retained to `smol/<id>/ota/diag` on the
    /// next gateway flush (fleet-visible failure diag; release images are serial-silent). `where` is
    /// the `wifi::ota_fail::*` code for the exact stage that died. Consumed once (set to `None` after
    /// publish), mirroring `leaf_ota_diag`.
    ota_self_fail: Option<(u32, u32, u32, u32, u32)>,
    /// #40 #1 DECOUPLE: true while a leaf-OTA relay is pending/in-flight (armed until its
    /// outcome is terminal or the retry cap is hit). While set, the gateway SUPPRESSES its own
    /// self-OTA (`do_install`) so a relay is never interrupted by the gateway rebooting into a
    /// fresh build mid-session (and the two OTAs never collide/thrash the fleet).
    leaf_ota_pending: bool,
    /// #329 B3: trusted flushes since a leaf install was last seen, while `leaf_ota_pending` is set
    /// (untrusted ones neither count nor reset). `otagate::latch_after_flush` releases the latch
    /// when it reaches its limit.
    leaf_ota_quiet: u8,
    /// #3 (self-OTA-first, multi-leaf gap): true while ANY leaf still holds a retained OTA install,
    /// as observed by the last TRUSTED gateway flush. Distinct from the per-session
    /// `leaf_ota_pending` (which a terminal `record_leaf_ota` clears the instant ONE leaf resolves):
    /// this stays latched across the terminal→next-flush gap until a completed flush sees ZERO
    /// installs. `main` gates the gateway's self-OTA on `!leaf_installs_outstanding()` TOO, so the
    /// gateway can't self-OTA (rebooting) in that gap — starving a second leaf + inverting the order.
    /// The gateway updates itself LAST, only once every leaf's install has cleared.
    leaf_installs_outstanding: bool,
    /// #237 peer-relay HOLDER state: a crown-delegated serve accepted via ODEL, recorded in the RX
    /// drain (`handle_arb_frame`) and consumed by main.rs (the serve blocks, so it can't run in the
    /// drain). One at a time — a second ODEL while set is ignored (holder single-session).
    pending_serve: Option<crate::ota_mesh::PendingServe>,
    /// #237: highest ODEL `term` (= the crown's MC seq) ever seen — reject a stale/dethroned crown's
    /// ODEL (term < this), the §5.3 split-brain guard.
    highest_arb_term: u16,
    /// #237 CROWN baton (§8.2): `(leaf_id, build)` of the leaf this crown LAST confirmed healthy on
    /// a serve. It is, by definition, a valid SOURCE for the next target on the same build → the
    /// crown delegates the next serve to it (`baton_holder_for`) instead of a WiFi bulk fetch. The
    /// FIRST target of a build has no baton → the crown seeds it the #40 way, then the baton passes
    /// down the canary sequence. Reset implicitly by a build change (`baton_holder_for` build match).
    last_confirmed_holder: Option<(u8, u32)>,
    /// #40 #3 STICKY MAC: `(leaf_id, mac)` captured the moment an armed leaf became addressable,
    /// held for the whole install session (cleared on a terminal `record_leaf_ota`). The roster
    /// is a bounded 16-slot LRU that EVICTS this leaf while the mesh-deaf relay stops hearing it
    /// → `mac_for_id` reverts to None (canary `mac-unknown` churn); this cache survives eviction.
    leaf_ota_mac: Option<(u8, [u8; 6])>,
    /// #40 #3 RELAY RX-DIAG (instrumentation): from the last `run_leaf_ota_relay` —
    /// `(leaf_id, rx_frames_from_leaf, valid_otan, last_window_reached, total_windows)`.
    /// Published to retained `smol/<leaf>/ota/relaydiag` on the next flush so a headless
    /// `relay-failed` says WHETHER the leaf NAK'd at all (valid_otan>0) and HOW FAR it got
    /// (last_wb/total): rx=0 → gateway heard nothing from the leaf (leaf offline / OTAD not
    /// landing); rx>0,otan=0 → leaf alive but never NAK'd this session; otan>0,last_wb<total →
    /// chunk-loss stall. `last_wb` is in chunk units (matches `total = om::total_chunks`).
    /// Carries the leaf's `LDBG` self-report too (captured during the relay) — see `RelayDiag`.
    leaf_relay_rx: Option<crate::net::wifi::RelayDiag>,
    /// #40: consecutive POST-HANDOFF transient relay attempts (`RelayFailed`/`Timeout`/`Aborted`)
    /// for the current install — caps the auto-retry so a persistently-failing (doomed) IMAGE can't
    /// loop the mesh-deaf relay. Does NOT count pre-relay failures (see `leaf_ota_fetch_retries`).
    leaf_ota_retries: u8,
    /// #134: consecutive PRE-RELAY failures (`FetchFailed`/`MacUnknown` — the feed never handed off
    /// to the leaf) for the current install. Counted for the retained `ota/diag` retry number ONLY —
    /// it NEVER burns the order (a gateway-local fetch failure says nothing about the leaf/image, so
    /// the install survives for the next attempt / the next crown). Reset on a terminal outcome.
    leaf_ota_fetch_retries: u8,
    /// #195: consecutive failed SELF-fetch bursts for `self_ota_fail_build`. Build-scoped so a NEW
    /// staged target starts fresh; `main` skips the re-trigger once it reaches `SELF_OTA_MAX_RETRIES`
    /// (see `self_ota_fetch_capped`). RAM-only → a reboot clears it. Mirrors `leaf_ota_retries`.
    self_ota_fail_streak: u8,
    /// #195: the build number `self_ota_fail_streak` is counted against. A `note_self_ota_failed`
    /// for a DIFFERENT build resets the streak to 1 (a new target deserves its own N attempts).
    self_ota_fail_build: u32,
    /// #21 node-manager: the parsed default-screen command surfaced by a burst,
    /// pending `main`'s `take_config_offer` → apply. `None` when nothing is pending.
    config_offer: Option<crate::app::DefaultScreen>,
    /// #33 HA Update entity: a retained `install` command was seen on a burst, pending
    /// `main`'s `take_install_request` → AND-gate the fetch. One-shot (cleared on take).
    install_requested: bool,
    /// #51 A1 — SILENT-UNTIL-RELOCK: set true when this board ABDICATES (R-DEMOTE: its
    /// uplink died) so `broadcast_hello` goes quiet. Leaves lock strictly on the OWNER's
    /// HELLO (`peer_id == elected_owner`), so a demoted ex-owner that kept HELLOing would
    /// pin them forever and block re-election (issue #51/#31). Cleared when we re-lock a
    /// new owner's HELLO or win a fresh election — then normal 2 Hz HELLO resumes.
    silent_until_relock: bool,
    /// #51 B — last RSSI-to-AP (dBm, signed) captured after a successful association.
    /// Seeded into the recovery `MeshElect` so the strongest-uplink survivor wins the
    /// re-election. Weak default until the first burst measures it.
    my_rssi_to_ap: i8,
    /// #217 rung-3: the channel of the currently-associated AP (the channel the co-channel
    /// selector last PINNED, or the fallback AP's channel). 0 = unknown (fresh SSID-only assoc that
    /// esp-wifi chose) → treated as off-channel so the first pre-fetch runs the co-channel scan.
    /// `off-channel` ⇔ `my_ap_channel != ESP_NOW_FIXED_CHANNEL`.
    my_ap_channel: u8,
    /// #gateway-election ALL-NODES-WiFi DEBUG flag (from the retained `smol/config/wifi_all`, key
    /// `A`, relayed to leaves). When true, THIS node runs its own periodic WiFi telemetry burst even
    /// as a leaf (`relay_ready_to_flush` ungate — the debug flush claim-SUPPRESSES so it never
    /// perturbs the crown election) and may self-fetch OTA on its own install command. DEBUG lever,
    /// default false (normal operation = crown-only WiFi).
    debug_wifi_all: bool,
    /// #gateway-election LAYER 3 (fetch-quiet): true while THIS node is running an OTA self-fetch
    /// (`run_ota_update`). Suppresses this node's own downlink RE-FLOOD so its ESP-NOW TX never
    /// competes with the co-channel WiFi bulk-RX. NOTE: `run_ota_fetch` itself does ZERO mesh TX and
    /// the fetch's tick doesn't service the mesh, so a crown is ALREADY TX-silent during its blocking
    /// fetch — the real RX-starvation is the FLEET's reflood storm from an election split-brain
    /// (multiple GRID2 origins → climbing seq defeats the strict-newer dedup), which the LAYER 2
    /// single-stable-co-channel-crown fix removes. This flag is the belt-and-suspenders that also
    /// covers a debug (all-nodes-WiFi) LEAF self-fetch. Default false → zero behavior change.
    ota_fetching: bool,
    /// #217 rung-3: crown coexist state (Normal = co-channel + OTA-enabled; Degraded = off-channel
    /// but MQTT/mesh KEPT ALIVE + OTA disabled; Shed = abdicated). Drives the OTA-enable gate + the
    /// never-crownless strand-guard (`net::coexist::crown_next_state`).
    crown_state: crate::net::coexist::CrownState,
    /// #217 rung-3 strand-guard: shed→reclaim cycles with no co-channel AP available. At
    /// `SHED_RECLAIM_MAX` the crown LATCHES `Degraded` rather than shed-loop into a crownless gap.
    shed_reclaims: u8,
    /// #57 Mesh Familiar: the ALWAYS-ON living-creature state machine (holder /
    /// heartbeat / seq-arbitration / handoff / RSSI-weighted orphan-takeover). Lives
    /// here beside the `roster` it elects from; ticked every main loop by `fam_tick`
    /// so the pet stays alive even when its screen isn't the active plugin (wisp §7).
    fam: FamState,
    /// #57: decoded inbound FAM frames (+ RSSI) buffered by `service()` for `fam_tick`
    /// to drain into `fam`. Bounded, drop-oldest — mirror of `snk`.
    fam_inbox: FamInbox,
}

/// Monotonic milliseconds since boot — the single time base for both the
/// handshake staleness checks and the LED blink phase.
#[inline]
pub fn now_ms() -> u64 {
    Instant::now().duration_since_epoch().as_millis()
}

/// #397 / #335 STEP B (part 1 of 2): retire a `SendWaiter` **without** waiting for the TX-done
/// callback. Three of smol's five raw-send sites call this; the other two need the outcome and are
/// handled separately (see below).
///
/// ── THE HANG THIS REMOVES ─────────────────────────────────────────────────────────────────────
/// `esp-radio-0.18.0/src/esp_now/mod.rs`:
///   * `SendWaiter::wait()` (582-598) — `mem::forget(self)` then
///     `while !ESP_NOW_SEND_CB_INVOKED.load(Acquire) {}`. A bare spin: no timeout, no yield.
///   * `impl Drop for SendWaiter` (600-606) — **the same bare spin.**
///
/// So a lost TX-done completion does not fail, it pins the CPU until the watchdog resets the board.
/// And because `Drop` spins too, *dropping* the waiter is not an escape — which is why the
/// pre-announce site, which discarded the returned `Result` outright, was a hang wearing
/// fire-and-forget's clothes.
///
/// ⚠️ Phrasing note, because it cost a gate run: this comment deliberately does NOT spell the raw
/// send call in `receiver.method(` form. `tools/check_elect_send_path.py` counts that pattern
/// WITHOUT stripping comments, so prose describing a send is counted as a send and attributed to
/// whatever fn precedes it (here `now_ms`, which is how this was found). The checker gains a
/// comment-stripping pass in STEP B part 2, where it is already being edited; until then, describe
/// these call sites in words rather than in code.
///
/// `mem::forget` skips BOTH spins, and it is the only way out from outside the crate. `SendWaiter`
/// is `PhantomData` — a ZST — so forgetting it leaks nothing; the only thing "leaked" is the
/// obligation to observe the callback.
///
/// ── WHY NOT THE 30 ms POLL THE PLAN ASKED FOR ─────────────────────────────────────────────────
/// PHASE3-PLAN §3.4 spec'd "`mem::forget` the waiter, then poll `ESP_NOW_SEND_CB_INVOKED` against a
/// 30 ms deadline". **That cannot be written.** `ESP_NOW_SEND_CB_INVOKED` is a private static
/// (`mod.rs:55` — no `pub`, no accessor), so nothing outside esp-radio can read it. There is no
/// bounded *observation* of the sync path available to us at all: it is spin forever, or don't look.
/// These three sites already threw the status away (`let _ = waiter.wait()`), so not looking costs
/// exactly the information they were already discarding, and buys the removal of an unbounded spin.
///
/// ── WHAT THIS DELIBERATELY GIVES UP, STATED SO IT IS NOT REDISCOVERED ─────────────────────────
/// `SendWaiter::Drop`'s spin exists to "prevent the lock on `EspNowSender` getting unlocked before a
/// callback is invoked" — i.e. to stop a second send being issued while one is outstanding. We are
/// knowingly declining that serialisation. Two things make it acceptable and one bounds the fallout:
///   1. esp-radio itself clears the completion flag immediately before issuing each send
///      (`mod.rs:560` sync, `mod.rs:964` async), so a stale callback that lands *before* the next
///      send is erased rather than misread.
///   2. These three sites never read a status, so a misattributed completion changes nothing here.
///   3. It is NOT free for everyone: a late callback can still be misread by the *next* site that
///      does read one. That is why the two OTA-announce sites (`otam_ok`) are excluded from this
///      helper and get a bounded `send_async` + a third `otam_to` counter in STEP B part 2 — a
///      timeout there is neither a success nor a confirmed failure, and collapsing it into either
///      would corrupt the only evidence smol has that the announce reached the air.
#[cfg(feature = "espnow")]
#[inline]
fn abandon_tx(waiter: esp_radio::esp_now::SendWaiter<'_>) {
    core::mem::forget(waiter);
}

/// #397 / #335 STEP B (part 2 of 2): how long an OTA-announce send may take before we stop
/// believing its completion. The watch's proven value (`smol_mesh.rs:182`, `TX_WAIT_MS = 30`),
/// which fixed real UI deaf-windows on hardware.
///
/// Not tunable per site on purpose: the two announce sites are the same send of the same frame
/// under the same radio conditions, and two deadlines would be two behaviours to reason about.
///
/// #513: an `embassy_time::Duration` again. #503 made it an `esp_hal` one to keep the deadline off
/// embassy-time's timer queue while the race sat under `block_on`; the race is now awaited under
/// the executor's own task waker, so that queue is where it belongs. Value unchanged.
#[cfg(feature = "espnow")]
const TX_WAIT: embassy_time::Duration = embassy_time::Duration::from_millis(30);

/// #397 STEP B2: set when a send's completion was still outstanding at `TX_WAIT`, i.e. we walked
/// away from a callback that may still land.
///
/// ── WHY A FLAG AND NOT A DRAIN (PHASE3-PLAN §3.3 amended) ─────────────────────────────────────
/// §3.3 spec'd this flag as a trigger to "bounded-drain `ESP_NOW_SEND_CB_INVOKED` before issuing".
/// That is both impossible (the flag is private to esp-radio) and unnecessary: esp-radio already
/// clears it immediately before every send, on both paths — `mod.rs:560` (sync) and `mod.rs:964`
/// (`SendFuture::poll`'s first poll). A stale completion landing *before* the next send is already
/// erased.
///
/// What is left is the case no drain could fix: a completion landing *after* the next send has
/// cleared the flag and issued, so that send reads the PREVIOUS send's `ESP_NOW_SEND_STATUS` as its
/// own. Fixing that needs a generation counter inside esp-radio (§3.3 considered and rejected it as
/// upstream). So instead of pretending to prevent it, this flag makes it VISIBLE: the next
/// evidence-bearing send records its result as untrusted rather than as proof of egress.
///
/// ── WHY IT IS SET ONLY ON TIMEOUT, WHICH IS A SENSITIVITY DECISION ────────────────────────────
/// `abandon_tx`'s three sites also walk away from completions, and in principle one of those could
/// land late too. They deliberately do NOT set this flag. Setting it there would mean the
/// pre-announce site — which fires every 120 ms during the same relay — tainted essentially every
/// announce, and a taint that is always on carries no information: the instrument would report
/// "untrusted" forever and §3.2(ii)'s evidence would be lost to the mitigation rather than to the
/// bug. A timeout is the case we can actually DETECT (a completion provably later than `TX_WAIT`),
/// and it is the case §3.3 names. The `abandon_tx` residual stays what B1 recorded it as: real,
/// un-observable from here, and bounded by esp-radio's clear-before-send.
/// ── WHY `portable_atomic` AND NOT `core::sync::atomic` ────────────────────────────────────────
/// `riscv32imc` has **no atomic read-modify-write instructions** (no `A` extension), so core's
/// `AtomicBool` on this target offers only `load`/`store` — `swap` does not exist and the build
/// fails with "no method named `swap` found for struct `Atomic<T>`". A take-and-clear needs RMW.
/// `portable-atomic` polyfills it (a critical section under `unsafe-assume-single-core`, which
/// esp-sync/esp-radio-rtos-driver already enable in this graph), and #391 added the explicit
/// `portable-atomic` dep line for exactly this: "so the code Phase 1 writes can name the crate".
/// Load-then-store would also work here — only the superloop task touches this flag, the ESP-NOW
/// callback touches esp-radio's own globals — but a non-atomic take-and-clear is a trap for the next
/// reader once P1.4/P1.5 spawn tasks, and the polyfill costs nothing this graph is not already paying.
#[cfg(feature = "espnow")]
static TX_ABANDONED: portable_atomic::AtomicBool = portable_atomic::AtomicBool::new(false);

/// #397 STEP B2: the outcome of a bounded announce send. Three states, not two, because
/// PHASE3-PLAN §3.2(ii) is explicit that under a bounded scheme **a timeout is neither a success
/// nor a confirmed failure**, and collapsing it into either corrupts the only evidence smol has
/// that the OTA announce reached the air (`[[suspect-the-instrument-first]]`).
#[cfg(feature = "espnow")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TxOutcome {
    /// The callback landed inside `TX_WAIT` and reported success, with no outstanding completion
    /// that could have been misattributed. The only outcome that counts as proof of egress.
    Confirmed,
    /// The callback reported failure inside the deadline. A confirmed NON-egress: honest evidence,
    /// just negative — so it inflates neither counter.
    Failed,
    /// Either the deadline passed with no callback, or a callback arrived while a previous send's
    /// completion was still outstanding (so it may have been that one's). Not egress evidence
    /// either way.
    Unproven,
}

impl RadioManager {
    /// #397 STEP B2: broadcast one OTA announce, bounded at [`TX_WAIT`].
    ///
    /// Replaces `esp_now.send(..)` + `waiter.wait()` at the two sites whose result feeds `otam_ok`.
    /// The sync waiter cannot be bounded from outside esp-radio at all — both `wait()` and `Drop`
    /// spin on a private static (see `abandon_tx`) — so the outcome is obtained the only way that
    /// admits a deadline: race the async send against a timer.
    ///
    /// Dropping the loser is safe here, and that is a load-bearing detail rather than an
    /// assumption: `SendFuture` has **no `Drop` impl** in esp-radio 0.18 (only `SendWaiter` and
    /// `EspNowRc` do), so the abandoned future does not spin the way an abandoned waiter would.
    /// What it *does* violate is `send_async`'s doc contract ("the returned future must not be
    /// dropped before it's ready to avoid getting wrong status for sendings") — which is exactly
    /// what [`TX_ABANDONED`] exists to surface rather than hide.
    #[cfg(feature = "espnow")]
    async fn tx_announce_bounded(&mut self, frame: &[u8]) -> TxOutcome {
        use portable_atomic::Ordering;
        // Take-and-clear: a taint describes the NEXT reading, once.
        let tainted = TX_ABANDONED.swap(false, Ordering::AcqRel);
        // Bind the address first — `&BROADCAST_ADDRESS` inside the future-building expression
        // would be a temporary whose lifetime ends before the race below is awaited.
        let dst = BROADCAST_ADDRESS;
        let outcome = {
            let fut = self.esp_now.send_async(&dst, frame);
            // 🔴 #503 / #513 — WHY THIS IS AWAITED, AND MUST NEVER GO BACK UNDER `block_on`.
            //
            // `block_on` builds its own waker over a null pointer (embassy-futures
            // `block_on.rs:6`), so the waker it polls with is NOT an Embassy task waker. An
            // `embassy_time::Timer`, on first poll, hands its waker to embassy-time's timer
            // queue, which calls `task_from_waker` — and that PANICS on a foreign waker
            // (embassy-executor `raw/waker.rs:35`), because this tree does not enable
            // embassy-time's `generic-queue` escape hatch (`Cargo.toml`: features = ["log"]).
            // It was LATENT because `select` polls A first and returns without polling B when A
            // is already `Ready` (embassy-futures `select.rs:64-67`), so it fired only when
            // `send_async` was genuinely PENDING — the post-OTA-relay announce, where the fleet
            // bench killed a crown at `staged+VERIFIED` + one announce.
            //
            // #503 hotfixed that with an `esp_hal::Instant` poll-loop spun by `block_on`, because
            // `run_leaf_ota_relay` was still sync. Since #335 STEP T it is `async` and awaited from
            // `run()` — the task `#[esp_rtos::main]` spawns — so this fn is `async` too and the
            // race is AWAITED: the `Timer` is polled with a real embassy-executor task waker, and
            // the panic is unreachable by construction rather than tolerated (all `generic-queue`
            // would do is make a foreign waker work). The wait now yields instead of spinning.
            // `TX_WAIT`'s value, the `Unproven`/`Confirmed`/`Failed` arms and the `TX_ABANDONED`
            // take-and-clear are unchanged, and the loser is still simply dropped with `select`'s
            // output — safe for the no-`Drop`-impl reason in this fn's doc, whoever drops it.
            select(fut, embassy_time::Timer::after(TX_WAIT)).await
        };
        match outcome {
            Either::First(Ok(())) => {
                if tainted {
                    // The completion we just read may belong to the send we abandoned earlier:
                    // esp-radio's globals carry no generation, so the two are indistinguishable.
                    TxOutcome::Unproven
                } else {
                    TxOutcome::Confirmed
                }
            }
            Either::First(Err(_)) => TxOutcome::Failed,
            Either::Second(()) => {
                // We are walking away from an in-flight completion. Say so, so the NEXT reading
                // knows not to trust itself.
                TX_ABANDONED.store(true, Ordering::Release);
                TxOutcome::Unproven
            }
        }
    }
}

impl RadioManager {
    /// Initialise the radio once. Starts in `WifiSta` mode so the caller can do
    /// an NTP burst before switching to ESP-NOW.
    ///
    /// STATION-CONSUMER-SITES: mode.rs::RadioManager::new:1, wifi.rs::try_time_sync:1
    /// STATION-STACK-SITES: net.rs::bring_up_stack:1
    /// STATION-CONSUMER-GUARD: wifi.rs::try_time_sync | net.rs | pub use wifi::try_time_sync; | all(feature = "wifi", not(feature = "espnow"))
    /// STATION-CONSUMER-GUARD: mode.rs::RadioManager::new | net.rs | pub mod mode; | feature = "espnow"
    ///
    /// #335 STEP G, ARRIVED AT BY STEP T. Every function that brings up a consumer of the STA
    /// transport, with its COUNT, checked in both directions by
    /// `tools/check_station_consumers.py`. There are two, they are in different files, and that
    /// is exactly what made this dangerous enough to need a gate — so the roster is ONE
    /// declaration, file-qualified, rather than a per-file note that can be half-updated.
    ///
    /// WHY A GATE AND NOT A COMMENT: `esp_radio::wifi::Interface` is `Copy`. So
    /// `embassy_net::new(interfaces.station, ..)` does NOT consume the handle, and TWO stacks
    /// over the same interface can be live at once. It compiles clean, and then both pop
    /// `data_queue_rx()` — which is keyed by `InterfaceType` alone — so frames are stolen
    /// nondeterministically. No error, no panic.
    ///
    /// #335 STEP T CHANGED WHAT THIS ROSTER COUNTS, and the change is the step's proof of
    /// arrival. Pre-T the danger was a `Stack` co-existing with a `SmolWifiDevice`, so the
    /// roster counted `SmolWifiDevice::new` and `STATION-STACK-SITES` was declared EMPTY to
    /// force the first `embassy_net::new` to land deliberately. That device no longer exists —
    /// `net/radio_dev.rs` is deleted — so the pre-T roster now counts a pattern with zero
    /// occurrences, which the checker (rightly) refuses to pass on. The live invariant is now:
    ///
    ///   * `STATION-STACK-SITES` — `embassy_net::new` appears EXACTLY ONCE, inside the shared
    ///     `net::bring_up_stack`. Two `Stack`s over one `Copy` interface is the same frame-theft
    ///     shape, so this is the arm that still has teeth.
    ///   * `STATION-CONSUMER-SITES` — the two functions that CALL that helper, unchanged in
    ///     content and still one per radio tier.
    ///
    /// ⚠️ THE GUARDS ARE NOT ON THESE FUNCTIONS. Neither `try_time_sync` nor `RadioManager::new`
    /// carries a `#[cfg]`, and `mod wifi` is compiled on EVERY radio tier — so on an espnow tier
    /// both call sites are *compiled*. What makes them mutually exclusive is REACHABILITY, one
    /// level up in `net.rs`: the `try_time_sync` re-export and `pub mod mode` are the real gates.
    /// Hence each `STATION-CONSUMER-GUARD` names the gate FILE and the gated ITEM, pipe-separated
    /// (a cfg predicate contains commas and `=`, never a pipe). The checker compares those cfg
    /// strings LITERALLY and fails closed on any edit; it does not attempt cfg algebra, so it
    /// detects "a guard moved" and makes no claim beyond that.
    /// Written into `slot` (the `StaticCell` in `build_radio`), not returned by value: by value,
    /// the 20 KB struct was copied through the caller's frame too (measured: `build_radio` at
    /// 35,680 B, against 24,128 B this way, where only the literal's own temporary remains).
    pub fn new(
        slot: &'static mut core::mem::MaybeUninit<Self>,
        p: WifiPeripherals,
        id: u8,
        spawner: embassy_executor::Spawner,
    ) -> Option<&'static mut Self> {
        // esp-wifi needs a heap; use the single shared region (see net::init_heap).
        super::init_heap();

        // #233/#335 P1.2: the esp-rtos scheduler that backs esp-radio's os-adapter must be running
        // BEFORE wifi::new. It is — `main` calls `esp_rtos::start` once, immediately before
        // dispatching here, which is the same instant in boot at which this function used to
        // call it itself.
        // `Rng` is a `Copy` handle (not entropy itself); kept for the SNTP ephemeral-port seed
        // and, via `bring_up_stack`, for the DR-M3 per-boot stack seed.
        let mut rng = Rng::new();
        // 0.18: WIFI is 'static → wifi::new returns an owned 'static controller + interfaces
        // (no EspWifiController Box::leak). STA mode derives from the Config::Station set in
        // associate(); the old explicit set_mode(WifiMode::Sta) is gone in 0.18.
        let (mut controller, interfaces) =
            esp_radio::wifi::new(p.wifi, super::radio_controller_config()).ok()?;
        // #233: esp-radio 0.18 has no controller.start(); `set_config` is what STARTS the
        // WiFi driver. ESP-NOW rides the STA interface and needs the driver started even on a
        // leaf that never associates, so start it here in STA mode with an empty config.
        // associate() later re-configs with real creds + connect_async().
        controller
            .set_config(&Config::Station(StationConfig::default()))
            .ok()?;
        // #139: assert PowerSaveMode::None at RADIO INIT — the esp-wifi/IDF default is
        // WIFI_PS_MIN_MODEM (the STA sleeps between DTIMs; the AP then buffers UNICAST at DTIM and
        // drops it on marginal links → the re-ARP-after-reply / forwarded-NTP-never-arrives /
        // TX-fine-RX-deaf class). This is the baseline; `switch()` re-asserts after each connect()
        // (which resets ps to the default), and the post-is_connected() sites stay belt-and-
        // suspenders. Shared by every espnow association (NTP/MQTT/OTA/re-election). See nebula
        // finding 2 (scratch/smol-ha-batt/nebula-c3-wifi-research.md).
        let _ = controller.set_power_saving(esp_radio::wifi::PowerSaveMode::None);
        crate::net::assert_max_tx_power(); // #141: 8.5 dBm clamp, right after driver start

        // #68/#76 SELF-MAC: capture our STA MAC (ESP-NOW rides the STA interface) so service()
        // can DROP frames from our own address. The esp-wifi RX queue can deliver our own
        // broadcasts back to us; with no self-filter the gateway rosters ITSELF (constant-RSSI,
        // age-0, flags-3 self-entry — roster anomaly #1) and wastes an eviction-immune slot.
        let self_mac = interfaces.station.mac_address();

        // #335 STEP T: the ONE embassy-net bring-up for this tier. It CONSUMES
        // `interfaces.station`, which is exactly why `self_mac` is read on the line above —
        // the helper takes the interface by value so that ordering is enforced by the type
        // system rather than by this comment (#68/#76).
        let stack = super::bring_up_stack(spawner, interfaces.station, &mut rng);

        Some(slot.write(Self {
            controller,
            self_mac,
            #[cfg(feature = "tapstone-station")]
            ts_inbox: crate::tapstone_station::Inbox::new(),
            esp_now: interfaces.esp_now,
            stack,
            rng,
            mode: Mode::WifiSta,
            id,
            peers: PeerTracker::new(),
            bench: BenchTracker::new(),
            time: TimeTracker::new(),
            relay: Relay::new(),
            snk: SnkInbox::new(),
            roster: Roster::new(),
            batt: BattTracker::new(),
            grid: GridTracker::new(),
            dl_batt: DlOrigin::new(),
            dl_grid: DlOrigin::new(),
            cfg: CfgTracker::new(),
            cfg_cache: crate::net::wifi::CfgCache::new(),
            cfg_relay_cursor: crate::net::cfgsched::RelayCursor::new(),
            stat_cache: crate::net::wifi::CfgCache::new(),
            diag_cache: crate::net::wifi::RelayCache::new(),
            scan_cache: crate::net::wifi::RelayCache::new(),
            own_scan: None,
            diag: DiagCounters::new(),
            diag_extra: DiagExtra::new(),
            // #181: load the on-device ed25519 signing key from NVS (None ⇒ verify-only / unsigned
            // anchor). resolve_ledger_key NEVER generates a key — provisioning is a deliberate
            // USB-touch act (feature `ledger-provision`); the OTA image only ever reads.
            ledger: {
                let mut l = crate::net::ledger_link::LedgerLink::new();
                l.set_signing_key(crate::ota::resolve_ledger_key());
                l
            },
            #[cfg(feature = "io")]
            diag_io: [0u8; IO_DIAG_MAX],
            #[cfg(feature = "io")]
            diag_io_len: 0,
            ota_leaf: crate::ota_mesh::OtaLeafSession::new(),
            #[cfg(feature = "wled")]
            wled_seq: 0,
            elected_owner: id,
            elected_owner_channel: 0, // #gateway-election reliability: set from the election each burst
            scan_locked: false,
            scan_idx: 0,
            learned_channel: 0, // #29: unknown until the first frame is heard
            elect_announcer: mesh_elect::Announcer::new(), // #278: idle until a channel is known
            elect_follower: mesh_elect::Follower::new(),   // #278: bootstrap decision until heard
            #[cfg(feature = "mesh-test")]
            deaf: crate::board::DEAF_MACS, // #13 rig: baked per-board deaf-list (empty in prod)

            last_scan_hop_ms: 0,
            last_owner_heard_ms: 0,
            owner_hello_seen: false,
            mc_seen_owner: 0,
            mc_seen_seq: 0,
            mc_seen_ms: 0,
            last_reelect_ms: 0,
            ota_offer: None,
            staged_raw: None,
            leaf_ota_diag: None,
            ota_self_fail: None,
            leaf_ota_retries: 0,
            leaf_ota_fetch_retries: 0,
            self_ota_fail_streak: 0,
            self_ota_fail_build: 0,
            leaf_ota_pending: false,
            leaf_ota_quiet: 0,
            leaf_installs_outstanding: false,
            pending_serve: None,
            highest_arb_term: 0,
            last_confirmed_holder: None,
            leaf_ota_mac: None,
            leaf_relay_rx: None,
            config_offer: None,
            install_requested: false,
            silent_until_relock: false,
            my_rssi_to_ap: -99,
            my_ap_channel: 0, // #217 rung-3: unknown until a co-channel scan pins it
            debug_wifi_all: false, // #gateway-election: all-nodes-WiFi debug flag, default OFF
            ota_fetching: false, // #gateway-election LAYER 3: fetch-quiet flag, default OFF
            crown_state: crate::net::coexist::CrownState::Normal, // #217 rung-3
            shed_reclaims: 0, // #217 rung-3 strand-guard
            // #57: seed the familiar with our id (heartbeat phase + arbitration id).
            // No creature exists until one is heard or first-birthed on a cold mesh.
            fam: FamState::new(id),
            fam_inbox: FamInbox::new(),
        }))
    }

    /// #23 stage 2 leaf channel-discovery. Call every subtick from `main`. A LEAF (not
    /// the elected gateway) that hasn't LOCKED onto the owner's HELLO hops the ESP-NOW
    /// channel across 1/6/11 on a dwell; once the owner is heard (see the HELLO arm in
    /// `service`) it locks. If the owner then goes silent past `SCAN_SILENCE_MS` (a
    /// roam), it unlocks + resumes scanning. Gateways never scan (they ride their AP
    /// channel via the live association).
    pub fn leaf_scan_tick(&mut self, now: u64) {
        // #278: the probe plan is now RANKED and seeded from the last announcement we accepted —
        // best guess first, then the rendezvous, then the common APs, then the rest of the band.
        // With `FOLLOW_ENABLED` off it returns `[1, 6, 11]` verbatim (host-asserted, not claimed),
        // so this hop loop is byte-identical to the historical blind scan until the flag flips.
        let (plan, plan_len) = self.scan_plan();
        let candidates = &plan[..plan_len];
        const DWELL_MS: u64 = 1500; // listen this long per candidate before hopping
        const SCAN_SILENCE_MS: u64 = 6000; // owner silence → assume roam → re-scan
        if self.relay.is_gateway {
            return; // gateway owns its channel via association; never scans
        }
        // #548: a Tapstone gateway built with `SMOL_TS_CHANNEL=<n>` sits on that channel and never
        // hops, for a table with no crown to find (or a bench that wants one fixed channel).
        #[cfg(feature = "tapstone-gw")]
        if let Some(ch) = TS_PINNED_CHANNEL {
            if !self.scan_locked {
                let _ = self.esp_now.set_channel(ch);
                self.scan_locked = true;
                log::info!("smol #548: tapstone gateway pinned to ch{} (SMOL_TS_CHANNEL)", ch);
            }
            return;
        }
        // #3b (regression fix): while ACTIVELY receiving a mesh-OTA, HOLD the channel — do NOT
        // unlock/hop. The transfer runs on ESP_NOW_FIXED_CHANNEL and hopping mid-transfer drops
        // chunks. NARROW + bounded: true only during a live session (`is_active`); with no OTA in
        // flight this is a no-op and normal membership behaves EXACTLY as before. (60ff390 made
        // the hold UNCONDITIONAL and broke basic mesh join — id8 couldn't re-acquire the gateway
        // after routine beacon loss the way id9/pre-#40 does. This restores that path and scopes
        // the hold to only when it's actually needed.)
        if self.ota_leaf.is_active() {
            let _ = self.esp_now.set_channel(ESP_NOW_FIXED_CHANNEL);
            return;
        }
        // RESTORED old behavior: unlock + re-scan on owner-silence. A leaf MUST re-acquire the
        // gateway after routine beacon loss to keep mesh membership. The fetch-drift is handled
        // narrowly instead: (i) receiving an OTA frame locks the leaf to ch6 (`handle_ota_frame`),
        // (ii) the gateway's OTAM wake-burst lets a hopping leaf catch the first announce.
        if self.scan_locked && now.saturating_sub(self.last_owner_heard_ms) > SCAN_SILENCE_MS {
            self.scan_locked = false;
            log::info!("smol: leaf lost gateway id{} — re-scanning", self.elected_owner);
        }
        // #278 PROBATION: the same unlock, for the failure mode a monotonic epoch invites. A node
        // that persists a high epoch out-ranks every later announcement forever, so a fleet that
        // adopted it can be wedged onto a dead channel with no way back — `supersedes` is doing
        // exactly what it was asked to. Probation is the exit: once the adopted epoch has gone
        // quiet past `PROBATION_MS` we stop treating it as authoritative and walk the ladder again.
        //
        // Deliberately a SEPARATE arm from the owner-silence one above, on a separate clock: an
        // owner can be alive and HELLOing on a channel whose ELECT epoch is long dead, and a dead
        // epoch can outlive several owners. Folding them would let either mask the other.
        if self.scan_locked && self.elect_follower.probation_expired(now) {
            self.scan_locked = false;
            log::info!(
                "smol #278: ELECT epoch {} silent past probation — re-scanning from the ladder",
                self.elect_follower.decision().epoch
            );
        }
        if self.scan_locked {
            return;
        }
        // #126 channel parking: a LATCHED leaf (stranded — never locked an owner) delegates its
        // channel choice to ChannelPark, which parks on the channel that drew a relay-echo/RELAYACK2
        // instead of blind-hopping (raising the ~1/3 channel-coincidence throughput). It hunts the
        // SAME candidates when bootstrapping / after a park goes stale, so a not-yet-signalled latched
        // leaf behaves like today's blind scan. `poll` returns Some only on an actual change, so we
        // re-tune the radio exactly as sparsely as the round-robin did (never mid-dwell).
        if self.relay.latch.latched() {
            if let Some(ch) = self.relay.park.poll(now, candidates) {
                let _ = self.esp_now.set_channel(ch);
                log::info!(
                    "smol #126: latched-leaf channel {} ({})",
                    ch,
                    if self.relay.park.parked() == Some(ch) { "parked" } else { "hunting" }
                );
            }
            return;
        }
        // NOT latched → the ordinary blind scan for our owner. Forget any stale park so a future
        // latch re-bootstraps from a clean hunt.
        self.relay.park.reset();
        if now.saturating_sub(self.last_scan_hop_ms) >= DWELL_MS {
            // `plan_len` is never 0 (the ladder always yields at least the rendezvous), but modulo
            // a zero length would panic, and a panic in the leaf recovery path bricks membership
            // for a board that is already lost. Guard it rather than reason about it.
            if candidates.is_empty() {
                return;
            }
            self.scan_idx = (self.scan_idx + 1) % candidates.len();
            let ch = candidates[self.scan_idx];
            let _ = self.esp_now.set_channel(ch);
            self.last_scan_hop_ms = now;
        }
    }

    /// #23 fix (oracle #1 dead-owner wedge): a LEAF that has lost its owner's HELLO for
    /// a PROLONGED period re-opens the broker election. This is the ONLY runtime path
    /// that lets a dead lowest-id owner be taken over — leaves never flush, so without
    /// it a fleet whose lowest-id owner dies can never self-heal (it just ghost-scans
    /// the dead id forever). Call every subtick from `main` (cheap: it early-returns
    /// unless a leaf has been owner-silent past `REELECT_SILENCE_MS`, throttled by
    /// `REELECT_RETRY_MS`). Re-associates, runs an election-only MQTT burst (no
    /// telemetry), applies the result to the LIVE role:
    ///   * WON (a stale/dead owner taken over, or the topic empty) → become GATEWAY,
    ///     stay WiFi-associated (mesh rides the AP channel);
    ///   * adopted a LIVE owner (possibly a NEW lower id) → stay leaf, drop back to
    ///     ESP-NOW, re-scan for it. A live owner the leaf simply can't hear is NEVER
    ///     taken over — the takeover fires only on a FROZEN `MC` seq (owner truly dead).
    ///
    /// Returns true iff a re-election burst actually ran.
    pub async fn maybe_leaf_reelect(
        &mut self,
        batt: &mut crate::batt::BattCache,
        grid: &mut crate::grid::GridCache,
        now: u64,
        tick: &mut dyn FnMut() -> bool,
    ) -> bool {
        // #324: the silence gate MUST clear the worst-case flush (invariant 2 of the 07-14
        // timing derivation, scratch/smol-ha-batt/122-b1-derivation.md §2). It was a bare
        // 15_000 — EQUAL to RELAY_FLUSH_BUDGET — so a crown whose re-assoc flush ran to the
        // budget edge was HELLO-silent for exactly this gate, and every leaf then ran a
        // recovery burst it didn't need. The burst is not free: it re-associates
        // (`switch(Mode::WifiSta)` below), which is the measured ~14 s leaf app-freeze
        // (`brst=14088:13949:r`), paid fleet-wide for an owner that was never dead. The #136
        // floor already stops the TAKEOVER in that window; this stops the burst itself.
        // Derived, not written, same as #136: budget + 2 missed HELLOs (~2 s cadence) + 1 s
        // slack = 20 s, so a future budget tune cannot silently re-create the equality.
        // Cost: genuinely-dead-crown detection slows 15 s → 20 s — still well inside
        // RECOVERY_STALE_MS (35 s) and the #136 takeover floor (45 s).
        // (#51's original reasoning — a merely-roamed live owner is re-locked by
        // leaf_scan_tick's 6 s re-scan long before this gate — still holds at 20 s.)
        const REELECT_SILENCE_MS: u64 =
            crate::net::wifi::RELAY_FLUSH_BUDGET.as_secs() * 1000 + 2 * 2_000 + 1_000;
        // Retry every 10 s — MUST be < RSSI_BUCKET_STEP_MS (15 s) so a weaker board gets a
        // burst (reads the winner's retained MC → adopts) before its own claim window.
        const REELECT_RETRY_MS: u64 = 10_000; // min gap between recovery bursts
        if self.relay.is_gateway {
            return false; // a gateway re-decides on its own flush; only leaves recover here
        }
        // #548: the Tapstone gateway never re-elects — a recovery burst is a WiFi association
        // (~14 s mesh-deaf, the measured `brst=14088`), and it must never become the crown.
        if cfg!(feature = "tapstone-gw") {
            return false;
        }
        // #3b: a leaf with a LIVE mesh-OTA session must NOT re-elect — re-election re-associates
        // to WiFi (off-ch6) and took id8 OFFLINE mid-relay. While armed, the gateway is merely
        // fetching (off-ch6, transiently silent), NOT dead; the leaf holds ch6 and waits for the
        // OTAD. The session's own deadline/stall (ota_mesh) bounds a genuinely-abandoned relay.
        if self.ota_leaf.is_active() {
            return false;
        }
        let silent = now.saturating_sub(self.last_owner_heard_ms) >= REELECT_SILENCE_MS;
        let retry_ok = now.saturating_sub(self.last_reelect_ms) >= REELECT_RETRY_MS;
        if !(silent && retry_ok) {
            return false;
        }
        self.last_reelect_ms = now;
        log::info!(
            "smol: leaf owner id{} silent {}ms — re-opening broker election",
            self.elected_owner,
            now.saturating_sub(self.last_owner_heard_ms)
        );
        // Re-associate + run an election-ONLY burst (empty telemetry list).
        let _ = self.switch(Mode::WifiSta);
        let id = self.id;
        // #204 2b: 5-min floor lift of the deaf-shed backoff (KNOB3 second arm). A board shed for
        // crown deafness stays leaf-only (deaf_shed OR'd into the resolver's flush_incapable below)
        // until EITHER a foreign owner crowns (lifted at the adopt-live-owner site) OR this floor
        // expires — so a fleet with no other capable gateway is never permanently stranded crownless.
        if self.relay.deaf_shed && now.saturating_sub(self.relay.deaf_shed_ms) > 300_000 {
            self.relay.deaf_shed = false;
        }
        let mut elect = crate::net::wifi::MeshElect::new(id);
        elect.now_ms = now;
        // #51: this is a LEAF RECOVERY election → select the WiFi-strength rule (sticky live
        // owner + RSSI-weighted dead-owner takeover on the shorter RECOVERY_STALE_MS window).
        // Seed our last-measured RSSI-to-AP so the strongest-uplink survivor wins; node-id
        // only breaks exact-signal ties.
        elect.recovery = true;
        elect.my_rssi = self.my_rssi_to_ap;
        elect.my_channel = self.learned_channel; // #29: seed the MC record's <ch> (0 until learned)
        // #gateway-election: seed the best-gateway fitness signals. co_channel (my AP == the fixed
        // mesh channel) is the DOMINANT default-weighted input; co_channel_known fail-opens the
        // empty-MC deferral until the channel is learned. (#269 removed the `ntp_holder` input —
        // it was never wireable into a signal: `my_synced_at` is set by mesh ADOPTION so it is
        // uniformly true, and own-NTP is gateway-only so it is pure incumbency.)
        elect.co_channel = self.my_ap_channel == ESP_NOW_FIXED_CHANNEL;
        elect.co_channel_known = self.my_ap_channel != 0;
        elect.mesh_channel = ESP_NOW_FIXED_CHANNEL; // LAYER 2: detect an off-channel owner in the MC
        elect.seen_owner = self.mc_seen_owner;
        elect.seen_seq = self.mc_seen_seq;
        elect.seen_ms = self.mc_seen_ms;
        // #114 H1: tell the resolver whether we've EVER heard this owner's HELLO. A dead owner we
        // never heard (a forged/phantom retained MC — the standoff) is taken over promptly instead
        // of waiting the RSSI backoff (which exists to stagger takeover of a possibly-live owner).
        elect.owner_never_heard = !self.owner_hello_seen;
        // #136: seed the heard-path takeover floor = the worst-case gap between a LIVE owner's
        // OBSERVED MC seq advances (one flush interval + a slow/failed flush bounded by the flush
        // budget). Computed here (espnow tier, where both constants live) so the wifi-tier resolver
        // honors it without a cross-cfg dependency. Keeps a budget-edge re-assoc flush from being
        // mistaken for a dead owner (issue #136); tracks #122 B1's flush interval automatically.
        // `as_secs()*1000` (not `as_millis() as u64`): as_secs() is u64-native (no cast) and the
        // budget is defined in whole seconds, so it's exact — and clippy-clean under -D warnings.
        elect.recovery_stale_floor_ms =
            RELAY_FLUSH_INTERVAL_MS + crate::net::wifi::RELAY_FLUSH_BUDGET.as_secs() * 1000;
        // #146 CLAIM guard: if we abdicated on sustained flush failure, tell the resolver to
        // participate as LEAF ONLY — never (re)claim the crown, not even our own stale retained
        // `MC`. This is what makes R-DEMOTE STICK: without it, this very recovery burst would
        // re-read `MC|<self>|…` (frozen seq) and re-grab ownership on a CONNACK that a tiny
        // election publish can pass but a full flush cannot — the #146 churn/channel-drag loop.
        // #204 2b: OR-in the crown-deaf abdication — a board shed for downstream deafness (now a
        // leaf, re-competing via THIS recovery burst) must also refuse to re-claim until it heals or
        // hands off. Two independent latches (flush_fail_latch, deaf_shed) → two independent lift
        // conditions → ONE resolver effect (claim suppressed).
        elect.flush_incapable = self.relay.flush_fail_latch || self.relay.deaf_shed;
        // #6 OTA / #21 config / #33 install: a leaf's recovery burst can also surface these.
        let mut ota_offer: Option<crate::ota::Announce> = None;
        let mut config_offer: Option<crate::app::DefaultScreen> = None;
        let mut _gw_own = crate::net::wifi::GwOwnCfg::new(); // #48: recovery burst never captures gateway-own cfg
        let mut _reset_req = crate::net::wifi::ResetReq::new(); // #52: recovery burst issues no reboots
        let mut _scan_req = crate::net::wifi::ScanReq::new(); // #71: recovery burst issues no scans
        let mut _notify_req = crate::net::wifi::NotifyReq::new(); // #197: recovery burst issues no toasts
        let mut install_requested = false;
        let mut _leaf_install_seen = false; // #40 #1: a leaf's recovery burst is not a gateway relay
        let mut _leaf_flip_confirmed = false; // #329 B1: no flip sweep off-gateway (stat_cache=None)
        let reached = {
            {
                let empty: [(u8, &[u8]); 0] = [];
                crate::net::wifi::run_mqtt_burst(
                    &mut self.controller,
                    self.stack,
                    self.rng,
                    id,
                    &empty,
                    batt,
                    grid,
                    &mut elect,
                    &mut ota_offer,
                    &mut config_offer,
                    &mut _gw_own,
                    &mut _reset_req,
                    &mut install_requested,
                    &mut _leaf_install_seen, // #40 #1: leaf recovery burst — never a gateway relay
                    &mut _leaf_flip_confirmed, // #329 B1: no flip sweep off-gateway (stat_cache=None)
                    0, // #329 F2: recovery burst is not a gateway relay (cfg_cache=None) → no armdiag
                    &[], // #27: election-only recovery burst publishes no peers (leaf/v1)
            &[], // #50: recovery burst publishes no live-screen status
                    None, // #21: a leaf's recovery burst is not a gateway relay
                    None, // #50b: recovery burst republishes no cached leaf status
                    &[], // #70/#49: recovery burst publishes no own diag
                    None, // #70/#49: recovery burst republishes no cached diag
                    &[], // #71: recovery burst publishes no own scan
                    None, // #71: recovery burst republishes no cached scan
                    &mut _scan_req, // #71: recovery burst subscribes no cmd/scan (cfg_cache=None)
                    &mut _notify_req, // #197: recovery burst subscribes no notify (cfg_cache=None)
                    &mut None, // #40: a leaf's recovery burst never relays a leaf OTA
                    &mut None, // #40: recovery burst carries no persistent staged
                    &mut None, // #40: recovery burst publishes no relay diag
                    &mut None, // #3: recovery burst publishes no relay RX-diag
                    &mut None, // #139-followup: a leaf recovery burst is never a self-OTA fetch
                    tick,
                ).await
            }
        };
        if ota_offer.is_some() {
            self.ota_offer = ota_offer;
        }
        if config_offer.is_some() {
            self.config_offer = config_offer;
        }
        if install_requested {
            self.install_requested = true;
        }
        if !reached {
            // Broker unreachable (AP down / off our scan channel): do NOT claim on a
            // failed read — fall back to ESP-NOW + keep scanning; retry after the gap.
            let _ = self.switch(Mode::EspNow);
            log::info!("smol: leaf re-election — broker unreachable, still scanning");
            return true;
        }
        // #51 B: we're still associated here (pre-EspNow-switch) → capture a fresh
        // RSSI-to-AP for the NEXT recovery election's strength comparison.
        if let Ok(r) = self.controller.rssi() {
            self.my_rssi_to_ap = r.clamp(-127, 0) as i8;
        }
        // #217 rung-3: refresh the REAL associated AP channel at this stable association point so
        // `off_channel` (my_ap_channel != mesh) drives the pre-fetch 2B co-channel gate + DIAG
        // accurately — no boot-time reassoc needed.
        if let Some((ap_ch, _, _)) = crate::net::current_ap_info() {
            self.my_ap_channel = ap_ch;
        }
        // Persist the refreshed staleness observation (so takeover accrues across bursts).
        self.mc_seen_owner = elect.seen_owner;
        self.mc_seen_seq = elect.seen_seq;
        self.mc_seen_ms = elect.seen_ms;
        // #114 H1: a CHANGED owner must re-prove itself by HELLO before we trust it as heard.
        if elect.owner_id != self.elected_owner {
            self.owner_hello_seen = false;
        }
        self.elected_owner = elect.owner_id;
        self.elected_owner_channel = elect.owner_channel; // #gateway-election reliability (leaf-lock guard)
        self.scan_locked = false;
        if elect.i_am_owner {
            // Took over a dead/stale owner (or empty topic): become the coexist GATEWAY.
            self.relay.is_gateway = true;
            // #51 A1: we own the mesh now → resume HELLO (leaves lock on the owner's HELLO).
            self.silent_until_relock = false;
            // #51 A2: freshly-elected grace — clear the fail counter so a single transient
            // flush miss can't immediately re-demote us (the mandatory anti-flap window).
            self.relay.flush_fails = 0;
            log::info!("smol: leaf re-election WON — now GATEWAY (owner id{})", id);
            // switch() already left us in WifiSta — stay associated (coexist gateway).
        } else {
            // A LIVE owner holds the mesh (possibly a new lower id): stay leaf, re-scan.
            self.relay.is_gateway = false;
            // #146 CLAIM guard clear: adopting a LIVE FOREIGN owner means the mesh is healthy
            // again under a flush-capable board (it proved its uplink by publishing a fresh MC).
            // Lift the abdication latch so we may compete normally if that owner later dies —
            // the RSSI-weighted recovery stagger then de-prioritizes a weak-uplink survivor, and
            // if we win again but still can't flush, R-DEMOTE simply re-latches us. Guarded on a
            // DIFFERENT, ALIVE owner so our own suppressed self-record (owner_id == id) never
            // clears the latch (that would re-open the loop).
            if elect.owner_id != id && elect.owner_alive {
                self.relay.flush_fail_latch = false;
                // #204 2b KNOB3 (first arm): a FOREIGN owner crowned = the goal state after a deaf-
                // shed → lift the deaf-shed backoff so we compete normally again. Independent bool
                // from flush_fail_latch; this is the fast lift, the 5-min floor is the no-other-
                // gateway fallback.
                self.relay.deaf_shed = false;
            }
            // #51 speed-up: grace-reset the owner-silence clock ONLY for a GENUINELY LIVE
            // owner (give the scan time to re-lock it). A dead-but-inside-our-backoff owner
            // (owner_alive == false) gets NO reset, so the next recovery burst fires on
            // cadence and the deferred takeover isn't pushed out an extra window.
            if elect.owner_alive {
                self.last_owner_heard_ms = now;
            }
            let _ = self.switch(Mode::EspNow);
            log::info!(
                "smol: leaf re-election → owner id{} ({})",
                self.elected_owner,
                if elect.owner_alive { "live — re-scanning" } else { "dead — deferring takeover" }
            );
        }
        true
    }

    /// Run the real WiFi -> DHCP -> SNTP burst using the STA device, driving the
    /// caller's `tick` closure throughout (the `espnow` build fast-blinks the blue
    /// LED so "WiFi/NTP in progress" is visible).
    ///
    /// Returns `(reached_dhcp, synced)`: `reached_dhcp` is true once the burst
    /// ASSOCIATED + got a DHCP lease (proven before SNTP runs) — this decides the
    /// relay GATEWAY role (N3c: decoupled from NTP, so an SNTP outage can't demote
    /// a node with a working LAN uplink); `synced` is the SNTP Unix time or `None`.
    ///
    /// We BORROW the STA device (not `take()`+drop) so a gateway can re-associate
    /// for periodic relay flushes (`flush_telemetry`); the smoltcp interface is
    /// built + dropped INSIDE `run_ntp_burst`, so no live stack contends with
    /// ESP-NOW between bursts.
    #[allow(clippy::too_many_arguments)] // +ota/config/install offer out-params (#6/#21/#33)
    #[cfg_attr(feature = "tapstone-gw", allow(dead_code))] // #548: the gateway never bursts
    pub async fn burst_ntp(
        &mut self,
        batt: &mut crate::batt::BattCache,
        grid: &mut crate::grid::GridCache,
        elect: &mut crate::net::wifi::MeshElect,
        ota_offer: &mut Option<crate::ota::Announce>,
        config_offer: &mut Option<crate::app::DefaultScreen>,
        install_requested: &mut bool,
        tick: &mut dyn FnMut() -> bool,
        // #89 Stage 1: paint the live boot clock on each prologue yield (forwarded to
        // `run_ntp_burst`; not called during the still-blocking MQTT tail).
        render: &mut dyn FnMut(),
    ) -> (bool, Option<u32>) {
        // Disjoint field borrows: &mut self.controller, Copy of stack/rng/id.
        // `batt` is a caller-owned &mut (main's cache), disjoint from every self
        // field — the boot burst's MQTT downlink fills it (see wifi::run_ntp_burst).
        // #335 STEP T: the `let Some(sta) = .. else { return (false, None) }` bail is gone
        // with the `Option` — `stack` is always live (see the field).
        let id = self.id;
        let mut reached_dhcp = false;
        let synced = crate::net::wifi::run_ntp_burst(
            &mut self.controller,
            self.stack,
            self.rng,
            tick,
            render,
            &mut reached_dhcp,
            id,
            batt,
            grid,
            elect,
            ota_offer,
            config_offer,
            install_requested,
        ).await;
        (reached_dhcp, synced)
    }

    /// #192: run a periodic NTP RE-SYNC burst (SNTP-only, NO MQTT tail) on the shared stack,
    /// reusing the boot prologue. Called from the main loop on the GATEWAY when
    /// `my_synced_at` goes stale (> `NTP_RESYNC_AGE_S`). Returns the fresh Unix time, or `None`
    /// on failure/abort. Does NOT tear the coexist association (`ntp_assoc` returns straight
    /// away when already connected). `rng` and `stack` are `Copy`, disjoint from
    /// `self.controller`. Leaves never call this (mesh time adoption refreshes their freshness).
    pub async fn resync_ntp(&mut self, tick: &mut dyn FnMut() -> bool) -> Option<u32> {
        crate::net::wifi::run_ntp_resync(&mut self.controller, self.stack, self.rng, tick).await
    }

    /// Current radio mode. Part of the public API (a caller may inspect which
    /// stack is live before choosing to broadcast); not used by `main` today.
    #[allow(dead_code)]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Switch which stack the single radio services.
    ///
    /// * `Mode::WifiSta`  -> COEXIST: keep/So resume WiFi. ESP-NOW, if used,
    ///   rides the AP's current channel (we read it and pin ESP-NOW to it).
    /// * `Mode::EspNow`   -> TIME-SHARE: drop the WiFi association to free the
    ///   air, then pin the PHY to `ESP_NOW_FIXED_CHANNEL`.
    pub fn switch(&mut self, mode: Mode) -> Result<(), ()> {
        if self.mode == mode {
            return Ok(());
        }
        // #548: the Tapstone gateway never associates. This is the backstop under the entry-point
        // guards (`start`, `maybe_leaf_reelect`, `set_debug_wifi_all`): any path that still asks
        // for STA is refused here, so the radio never leaves the mesh channel for an AP. A crown
        // is chosen over the broker, so a board that never associates can never be the crown.
        #[cfg(feature = "tapstone-gw")]
        if mode == Mode::WifiSta {
            log::warn!("smol #548: tapstone gateway refuses WiFi STA (WiFi is off by design)");
            return Err(());
        }
        match mode {
            Mode::EspNow => {
                // TIME-SHARE: relinquish the AP association so nothing else
                // steers the channel, then pin the fixed ESP-NOW channel.
                let _ = block_on(self.controller.disconnect_async());
                // Keep the MAC/PHY powered (do NOT stop the controller) so the
                // esp_now handle stays valid; just retune the channel.
                self.esp_now
                    .set_channel(ESP_NOW_FIXED_CHANNEL)
                    .map_err(|_| ())?;
                log::info!(
                    "smol: radio -> ESP-NOW (time-share) on ch {}",
                    ESP_NOW_FIXED_CHANNEL
                );
            }
            Mode::WifiSta => {
                // COEXIST: come back to the AP. Re-associating retunes the PHY
                // to the AP's channel automatically; ESP-NOW then coexists on
                // that channel. (Caller must have valid credentials set.)
                let _ = block_on(self.controller.connect_async());
                // #139: connect() resets power-save to the WIFI_PS_MIN_MODEM default, so the
                // association/auth handshake that follows would otherwise run under modem-sleep
                // (unicast-deaf window). Re-assert None NOW — before the handshake completes — not
                // only after the downstream is_connected() gates (MQTT flush / OTA fetch).
                let _ = self
                    .controller
                    .set_power_saving(esp_radio::wifi::PowerSaveMode::None);
                crate::net::assert_max_tx_power(); // #141
                log::info!("smol: radio -> WiFi STA (coexist)");
            }
        }
        self.mode = mode;
        Ok(())
    }

    /// Broadcast one HELLO beacon carrying our id: `"SMOLv1 HELLO NNN"`.
    ///
    /// This is the periodic "I'm here" advertisement other units listen for.
    /// Safe in either radio mode; in `WifiSta` it rides the AP channel, in
    /// `EspNow` the fixed one. Called by `main` a few times per second.
    pub fn broadcast_hello(&mut self) {
        // #51 A1: an abdicated board (uplink died → R-DEMOTE) stays HELLO-silent until it
        // re-locks a new owner. Leaves pin on the OWNER's HELLO, so a demoted ex-owner that
        // kept HELLOing would block them from ever re-electing (the #51/#31 wedge). TIME and
        // other frames are unaffected — only HELLO drives the owner-silence clock.
        if self.silent_until_relock {
            return;
        }
        let mut msg = [0u8; 16];
        let len = encode_id_frame(HELLO_PREFIX, self.id, &mut msg);
        self.send_to(&BROADCAST_ADDRESS, &msg[..len]);
    }

    // ── #278/#269 the ELECT announcement path ─────────────────────────────────────────────────

    /// The mesh channel as a DERIVED value (#269): wherever this crown's single radio actually is.
    ///
    /// Preference order is "measured, then commanded, then historical", which is the order of how
    /// much each one can be wrong by. `learned_channel` is `rx_control`'s view — what peers are
    /// genuinely reaching us on. `my_ap_channel` is what we last *asked* the STA for, true a moment
    /// sooner but a moment less reliable. `ESP_NOW_FIXED_CHANNEL` is the historical constant, and
    /// falling back to it means a crown that has heard nothing announces the rendezvous, which is
    /// exactly where a fleet with no other information should meet.
    fn elect_channel(&self) -> u8 {
        for ch in [self.learned_channel, self.my_ap_channel] {
            if mesh_elect::ch_index(ch).is_some() {
                return ch;
            }
        }
        ESP_NOW_FIXED_CHANNEL
    }

    /// Broadcast one `SMOLv1 ELECT` announcement of the current decision.
    ///
    /// The `w[13]` weight vector is filled in HONESTLY, which here means mostly zeros. smol does not
    /// run per-channel scans on the announce path (that would cost the association — see the module
    /// header), so the only channel we can truthfully weigh is the one our own AP is on. Every other
    /// slot is a measured zero, not a guess. The watch still runs its own election over these
    /// observations in observe-only mode, and feeding it invented numbers would be worse than
    /// feeding it few.
    fn broadcast_elect(&mut self) {
        // Same abdication rule as HELLO: a demoted ex-crown must not keep asserting a channel
        // decision any more than it keeps asserting its presence.
        if self.silent_until_relock {
            return;
        }
        let mut w = [0u8; mesh_elect::N_CHANNELS];
        if let Some(ix) = mesh_elect::ch_index(self.my_ap_channel) {
            // `weight` saturates at both ends and returns 0 below USABLE_MIN_DBM, so an unusable AP
            // contributes nothing rather than a small lie.
            w[ix] = mesh_elect::weight(self.my_rssi_to_ap) as u8;
        }
        let d = self.elect_announcer.decision(self.id);
        let f = mesh_elect::wire::ElectFrame {
            node_id: self.id,
            epoch: d.epoch,
            channel: d.channel,
            gateway: d.gateway,
            w,
        };
        let Some(sealed) = mesh_elect::SealedElect::seal(&f) else {
            // Unreachable via `Announcer::decide`, which range-checks before it ever stores a
            // channel. Refuse loudly rather than silently: an out-of-range announcement acted on by
            // a following fleet tunes every leaf to nothing.
            log::warn!("smol #278: refusing to announce ch{} — out of range", d.channel);
            return;
        };
        // The ONLY way a sealed frame reaches the air. `emit` consumes it, and `SealedElect` has no
        // byte accessor, so there is no second path to take by accident.
        sealed.emit(self, &BROADCAST_ADDRESS);
    }

    /// Drive the crown's announcement schedule. Call every subtick from `main` (cheap: a leaf
    /// early-returns on the first line).
    ///
    /// Announcing is ON by default; only *acting* on an announcement is behind
    /// `crate::net::election::FOLLOW_ENABLED`. That asymmetry is the point of the observe-only landing — a
    /// frame nobody emits cannot be proven on hardware, and #278's flip criterion is evidence from
    /// a real fleet, not a code review.
    pub fn elect_tick(&mut self, now: u64) {
        if !self.relay.is_gateway {
            return; // the mesh channel is the CROWN's channel; a leaf has nothing to announce
        }
        let ch = self.elect_channel();
        // SETTLE-gated, unlike the reassoc path below: this reads an OBSERVED value every subtick,
        // and an AP that oscillates would otherwise burn one epoch per oscillation. Since epoch is
        // the total order, that would not merely be noisy — every announcement would out-rank the
        // last and `supersedes` would stop meaning anything.
        if self.elect_announcer.observe_channel(ch, now) {
            log::info!(
                "smol #278: mesh channel decision → ch{} epoch {} (announcing before the move)",
                ch,
                self.elect_announcer.epoch()
            );
        }
        // The pre/post BURSTS around an actual retune are fired inline by `reassoc_ch6_prefer`,
        // which is the only place that knows a move is about to happen and is still reachable on
        // the old channel. This tick covers the steady state: one repeat per beacon interval, so a
        // leaf that boots, wakes, or finally lands on the right channel learns the current decision
        // without waiting for a migration that may never come.
        if self.elect_announcer.due(now) || self.elect_announcer.beacon_due(now) {
            self.broadcast_elect();
        }
    }

    /// The ordered channel-probe plan a leaf walks to re-find the mesh, seeded from the last
    /// announcement it accepted.
    ///
    /// Single source of truth for BOTH `leaf_scan_tick` (which hops it) and `current_channel`
    /// (which reports where in it we are). Those two carried separate `[1, 6, 11]` literals joined
    /// by a `// must match the scan plan above` comment — a prose contract between two constants,
    /// which is the shape that rots. Now there is one plan and no claim to keep true.
    fn scan_plan(&self) -> ([u8; mesh_elect::RECOVERY_MAX], usize) {
        mesh_elect::recovery_ladder(
            self.elect_follower.decision().channel,
            crate::net::election::FOLLOW_ENABLED,
        )
    }

    /// #164: advance every peer's link-quality (ETX) register by one HELLO interval. Call once
    /// per HELLO tick from `main` (alongside `broadcast_hello`), UNCONDITIONALLY — a HELLO-silent
    /// board (abdicated) still hears peers and must keep scoring them, so this is deliberately
    /// separate from `broadcast_hello`'s `silent_until_relock` early-return. Delegates to the
    /// pure `Roster` sampler; the metric math lives in `net/etx.rs` (host-tested).
    pub fn sample_link_quality(&mut self) {
        self.roster.sample_link_quality();
    }

    /// Broadcast one BENCH BEACON carrying our id, our next seq, and the highest
    /// peer seq we've heard (the echo). Called by BENCH mode a few times/sec IN
    /// ADDITION to the normal HELLO; unused in the other modes. Records the send
    /// time so a peer echoing this seq back lets us measure RTT.
    pub fn broadcast_beacon(&mut self) {
        let seq = self.bench.tx_seq;
        let echo = self.bench.peer_last_seq.unwrap_or(0);
        // Remember when we sent this seq (for RTT when it's echoed back). Use a
        // non-zero clamp so a genuine "sent at t=0" still reads as "used".
        let now = now_ms();
        self.bench.send_time[(seq as usize) & (RTT_RING - 1)] = now.max(1);
        self.bench.tx_seq = self.bench.tx_seq.wrapping_add(1);
        self.bench.tx_count = self.bench.tx_count.wrapping_add(1);

        let mut msg = [0u8; 32];
        let len = encode_beacon(self.id, seq, echo, &mut msg);
        self.send_to(&BROADCAST_ADDRESS, &msg[..len]);
    }

    /// Coexist-soak (#23 PART 1) loss snapshot `(tx, rx, lost, loss_pct)` — `main`
    /// reads it around each flush to bucket during-flush vs idle ESP-NOW RX loss.
    #[cfg(feature = "coexist-soak")]
    pub fn soak_counts(&self) -> (u32, u32, u32, u8) {
        (
            self.bench.tx_count,
            self.bench.rx_count,
            self.bench.lost_count,
            self.bench.loss_pct(),
        )
    }

    /// Coexist-soak periodic report to serial (the measurer reads this off the log):
    /// cumulative BEACON tx/rx, inferred seq-gap losses, loss %, last RTT + RSSI.
    #[cfg(feature = "coexist-soak")]
    pub fn soak_report(&self) {
        log::info!(
            "smol: SOAK role={} tx={} rx={} lost={} loss={}% rtt={:?}ms rssi={:?}",
            if self.relay.is_gateway { "GW" } else { "leaf" },
            self.bench.tx_count,
            self.bench.rx_count,
            self.bench.lost_count,
            self.bench.loss_pct(),
            self.bench.last_rtt_ms,
            self.bench.last_rssi,
        );
    }

    // --- Mesh time sync (see the TimeTracker section + main::should_adopt) ---

    /// Broadcast one TIME frame: our current Unix-time estimate + the `synced_at`
    /// it descends from. `main` calls this on the SAME ~2 s tick as HELLO so a
    /// peer whose sync is older can adopt ours. Fixed-width ASCII like BEACON;
    /// safe in either radio mode (rides whichever channel is currently tuned).
    pub fn broadcast_time(&mut self, unix: u32, synced_at: u32) {
        // 37 bytes on the wire; 40 leaves the same small headroom BEACON uses.
        let mut msg = [0u8; 40];
        let len = encode_time(self.id, unix, synced_at, &mut msg);
        self.send_to(&BROADCAST_ADDRESS, &msg[..len]);
    }

    // --- Battery downlink relay (see the BATT_PREFIX + BattTracker sections) ---

    /// #13 Stage B: broadcast the battery downlink as a `SMOLv1 BATT2` frame — the tag + a
    /// 10-digit freshness `dl_seq` + the verbatim `BATT|…` `payload` (byte-for-byte the gateway's
    /// `BattCache`). GATEWAY-ONLY — `main` calls this on a slow cadence while `is_gateway` + the
    /// cache is non-empty, passing the gateway's current `now_unix`. The `dl_seq` is bumped only
    /// when the payload CHANGES (see [`DlOrigin::seq_for`]), so an unchanged periodic re-broadcast
    /// isn't re-flooded by relays while a genuine new value floods to stranded leaves once.
    /// (Supersedes the v1 single-hop `BATT` send; leaves still PARSE v1 `BATT` from an old gateway.)
    pub fn broadcast_batt(&mut self, payload: &[u8], now_unix: u32) {
        let seq = self.dl_batt.seq_for(payload, now_unix);
        let mut msg = [0u8; DL_FRAME_MAX];
        let len = encode_dl(BATT2_PREFIX, seq, payload, &mut msg);
        self.send_to(&BROADCAST_ADDRESS, &msg[..len]);
    }

    /// Take the buffered inbound BATT payload (if any), clearing it. `main` stores
    /// the bytes into its `BattCache`; mirrors [`take_time_offer`]'s pull pattern.
    ///
    /// [`take_time_offer`]: RadioManager::take_time_offer
    pub fn take_batt_offer(&mut self) -> Option<BattOffer> {
        if self.batt.have {
            self.batt.have = false;
            Some(BattOffer { buf: self.batt.buf, len: self.batt.len })
        } else {
            None
        }
    }

    /// #13 Stage B: broadcast the grid downlink as a `SMOLv1 GRID2` frame — the exact TWIN of
    /// [`broadcast_batt`] (issue #16): tag + 10-digit `dl_seq` + verbatim `GRID|…` payload, seq
    /// bumped only on a value change. GATEWAY-ONLY.
    ///
    /// [`broadcast_batt`]: RadioManager::broadcast_batt
    pub fn broadcast_grid(&mut self, payload: &[u8], now_unix: u32) {
        let seq = self.dl_grid.seq_for(payload, now_unix);
        let mut msg = [0u8; DL_FRAME_MAX];
        let len = encode_dl(GRID2_PREFIX, seq, payload, &mut msg);
        self.send_to(&BROADCAST_ADDRESS, &msg[..len]);
    }

    /// Take the buffered inbound GRID payload (if any), clearing it. Twin of
    /// [`take_batt_offer`]; `main` stores the bytes into its `GridCache`.
    ///
    /// [`take_batt_offer`]: RadioManager::take_batt_offer
    pub fn take_grid_offer(&mut self) -> Option<GridOffer> {
        if self.grid.have {
            self.grid.have = false;
            Some(GridOffer { buf: self.grid.buf, len: self.grid.len })
        } else {
            None
        }
    }

    /// #21/#56 leaf-relay: broadcast one targeted keyed `SMOLv1 CFG` frame — tag + 3-ASCII
    /// zero-padded `target_id` + the 1-byte config `key` (#56) + the verbatim `value`.
    /// Mirror of [`broadcast_batt`]: fixed frame → `send_to(&BROADCAST_ADDRESS, ..)`
    /// (fire-and-forget). Every leaf hears it; only the `target` acts, and only if it
    /// applies `key` (leaf-side target + key filter). Value truncated to `CFG_VALUE_MAX`;
    /// empty value = clear that key.
    ///
    /// [`broadcast_batt`]: RadioManager::broadcast_batt
    pub fn broadcast_config(&mut self, target_id: u8, key: u8, value: &[u8]) {
        let base = CFG_PREFIX.len();
        let mut msg = [0u8; CFG_PREFIX.len() + 3 + 1 + crate::net::wifi::CFG_VALUE_MAX];
        msg[..base].copy_from_slice(CFG_PREFIX);
        // 3-ASCII zero-padded target id (matches `parse_id`; u8 ⇒ each digit 0–9).
        msg[base] = b'0' + target_id / 100;
        msg[base + 1] = b'0' + (target_id / 10) % 10;
        msg[base + 2] = b'0' + target_id % 10;
        msg[base + 3] = key; // #56: config channel key (S=screen / L=led / U=units / P=plugins)
        let n = value.len().min(crate::net::wifi::CFG_VALUE_MAX);
        msg[base + 4..base + 4 + n].copy_from_slice(&value[..n]);
        self.send_to(&BROADCAST_ADDRESS, &msg[..base + 4 + n]);
    }

    /// #50b leaf-status uplink: a LEAF broadcasts its OWN live `<screen>:<page>` as a
    /// `SMOLv1 STAT` frame (own id + verbatim value). Mirror of [`broadcast_config`] but
    /// UPLINK — the id is OURS (the sender), not a target. Fire-and-forget broadcast; the
    /// gateway caches it and republishes retained `smol/<id>/status`. Value truncated to
    /// `CFG_VALUE_MAX`. `main` gates the call on `!is_gateway` + the ~10 s cadence.
    ///
    /// [`broadcast_config`]: RadioManager::broadcast_config
    pub fn broadcast_stat(&mut self, value: &[u8]) {
        let base = STAT_PREFIX.len();
        let mut msg = [0u8; STAT_PREFIX.len() + 3 + crate::net::wifi::CFG_VALUE_MAX];
        msg[..base].copy_from_slice(STAT_PREFIX);
        // 3-ASCII zero-padded OWN id (matches `parse_id`; u8 ⇒ each digit 0–9).
        let own = self.id;
        msg[base] = b'0' + own / 100;
        msg[base + 1] = b'0' + (own / 10) % 10;
        msg[base + 2] = b'0' + own % 10;
        let n = value.len().min(crate::net::wifi::CFG_VALUE_MAX);
        msg[base + 3..base + 3 + n].copy_from_slice(&value[..n]);
        self.send_to(&BROADCAST_ADDRESS, &msg[..base + 3 + n]);
        self.relay_wrap_observability(&msg[..base + 3 + n]);
    }

    /// #70/#49: broadcast this node's compact key=val DIAG record as a `SMOLv1 DIAG` frame —
    /// mirror of [`broadcast_stat`] but a bigger value (`RELAY_VALUE_MAX`). Fire-and-forget; the
    /// gateway caches it (`diag_cache`) and republishes retained `smol/<id>/diag`. `main` gates on
    /// the ~60 s diag cadence (a BOOT-button press expedites one). Value truncated to the cap.
    ///
    /// [`broadcast_stat`]: RadioManager::broadcast_stat
    pub fn broadcast_diag(&mut self, value: &[u8]) {
        let base = DIAG_PREFIX.len();
        let mut msg = [0u8; DIAG_PREFIX.len() + 3 + crate::net::wifi::RELAY_VALUE_MAX];
        msg[..base].copy_from_slice(DIAG_PREFIX);
        let own = self.id;
        msg[base] = b'0' + own / 100;
        msg[base + 1] = b'0' + (own / 10) % 10;
        msg[base + 2] = b'0' + own % 10;
        // A LEAF's DIAG rides one ESP-NOW frame, so the value cap is a HARD bound — and this
        // truncation used to be silent (`value.len().min(RELAY_VALUE_MAX)`). It is no longer
        // hypothetical: the record has grown past the cap, so every leaf has been dropping its trailing
        // fields, which is exactly where the newest and most wanted ones live (`cc`, `cdeaf`, `apch`,
        // `blrev`, `brst` — and the tail of the positional block with them). Measured on a realistic
        // leaf record: 307 B offered, 232 sent, 75 B gone with no signal of any kind.
        //
        // #190 makes this WORSE, and deliberately so: the group-MAC trailer `send_to` appends costs 9 B
        // of the same frame, so the cap drops `RELAY_VALUE_MAX`(232) → `OBS_VALUE_MAX`(226) and the
        // field-boundary room with it (226 − 8 = 218). On that same 307 B record the loss grows
        // 75 → ~89 B. That is the price of authenticating the frame, paid where it is VISIBLE (`cut=`)
        // rather than silently — which is the whole point of the tag. Shedding a field, or the #306
        // two-part DIAG framing, is how the loss comes back down; a silent `min()` is not.
        //
        // So say so, on the wire and on the serial line. `|cut=<bytes>` costs 8 B of the very budget
        // that is short, which is the correct trade: a reader that cannot see the field it wants must
        // at least be able to tell that it was cut rather than never sent. The crown is unaffected (it
        // self-publishes the full record over MQTT), which is precisely why this hid for so long — the
        // one board anybody looks at is the one that is fine.
        // #190: `OBS_VALUE_MAX`, not `RELAY_VALUE_MAX` — the frame must still fit the MTU *after*
        // `send_to` appends the 9 B group-MAC trailer. Worst case is exact, both branches: cut path
        // 12+3+218+8 = 241, uncut path 12+3+226 = 241, +9 trailer = 250 = `ESP_NOW_MTU`.
        let cap = OBS_VALUE_MAX;
        let n = if value.len() > cap {
            // Cut on a FIELD BOUNDARY, not at the byte the cap lands on. The raw cap fell mid-value
            // (measured: `…|dlseq=` with its digits gone), so every leaf has been delivering a record
            // whose LAST FIELD IS CORRUPT — worse than short, because a positional parse cannot tell a
            // truncated value from a real one. Backing up to the last `|` yields a record that is
            // merely SHORTER and still well-formed, which every existing receiver already handles:
            // `cfg=`/`io=`/`ap=` are conditional fields, so a reader must already tolerate absence.
            //
            // This is independent of any framing change and stays correct under one: a part B that
            // begins on a field boundary needs no partial-field stitching.
            let room = cap - CUT_TAG_MAX;
            match value[..room].iter().rposition(|&b| b == b'|') {
                Some(i) => i,
                // No separator at all in that span — not a DIAG record shape. Fall back to the raw
                // cut rather than sending nothing; `|cut=` still reports the deficit.
                None => room,
            }
        } else {
            value.len()
        };
        msg[base + 3..base + 3 + n].copy_from_slice(&value[..n]);
        let mut end = base + 3 + n;
        if value.len() > cap {
            let dropped = value.len() - n;
            let tag = alloc::format!("|cut={}", dropped.min(999));
            let t = tag.len().min(CUT_TAG_MAX);
            msg[end..end + t].copy_from_slice(&tag.as_bytes()[..t]);
            end += t;
            log::warn!(
                "smol #74: leaf DIAG TRUNCATED — {} of {} B dropped (cap {}); trailing fields are not reaching HA",
                dropped,
                value.len(),
                cap
            );
        }
        self.send_to(&BROADCAST_ADDRESS, &msg[..end]);
        self.relay_wrap_observability(&msg[..end]);

        // ── #382: CONTINUATIONS ────────────────────────────────────────────────────────────────
        // Everything above is unchanged, deliberately: part A is byte-identical to what a leaf has
        // always sent, `|cut=` included. Every existing receiver keeps working with no flag day and
        // no rolled-fleet dependency — the expensive kind of change, per `protocol.md`'s OTA2
        // migration table. What follows is PURELY ADDITIVE: a receiver that does not know `DIAGC`
        // ignores these exactly as it ignores any unknown frame, and is left in today's state.
        //
        // Measured justification (64 relayed records, 2026-07-28 → 08-26): NOT ONE leaf DIAG has
        // ever arrived complete. 43 % dropped, growing 2.6 B/day, and the first thing lost is the
        // PROTECTED tail — `mo=`/`mf=`/`mfk=`, unsheddable against the MQTT cliff and destroyed
        // every single time by this one. Two ceilings, one word.
        if value.len() > n {
            let mut off = n;
            let mut part: u8 = 1;
            while off < value.len() && part <= DIAG_CONT_PARTS {
                let remain = value.len() - off;
                // Cut on a FIELD BOUNDARY for the same reason part A does: a positional parse
                // cannot tell a truncated value from a real one, so a short-but-well-formed slice
                // is strictly better than a corrupt one. A continuation that begins on a boundary
                // also needs no partial-field stitching at the receiver — which is the property
                // that lets the crown APPEND rather than reassemble.
                // The window is the SMALLER of what the frame holds and what the crown keeps —
                // see `CONT_DECLARED_MAX`. Using the frame limit alone silently truncates at the
                // receiver, which is the failure this whole change exists to end.
                let window = CONT_VALUE_MAX.min(CONT_DECLARED_MAX);
                let take = if remain > window {
                    match value[off..off + window].iter().rposition(|&b| b == b'|') {
                        // `rposition` is relative to the slice; +0 keeps the boundary `|` at the
                        // START of the NEXT part, so every part begins with a separator exactly
                        // like part A's own fields do.
                        Some(i) if i > 0 => i,
                        // No separator in the whole window (or one at index 0, which would make no
                        // progress and loop forever). Fall back to the raw cut: a malformed tail
                        // beats a hang, and this is unreachable for a real DIAG record.
                        _ => window,
                    }
                } else {
                    remain
                };
                let cbase = DIAGC_PREFIX.len();
                let mut cmsg = [0u8; DIAGC_PREFIX.len() + 3 + 1 + CONT_VALUE_MAX];
                cmsg[..cbase].copy_from_slice(DIAGC_PREFIX);
                cmsg[cbase] = b'0' + own / 100;
                cmsg[cbase + 1] = b'0' + (own / 10) % 10;
                cmsg[cbase + 2] = b'0' + own % 10;
                cmsg[cbase + 3] = b'0' + part;
                let cend = cbase + 4 + take;
                cmsg[cbase + 4..cend].copy_from_slice(&value[off..off + take]);
                self.send_to(&BROADCAST_ADDRESS, &cmsg[..cend]);
                self.relay_wrap_observability(&cmsg[..cend]);
                off += take;
                part += 1;
            }
            if off < value.len() {
                // The parts budget ran out before the record did. Say so on the serial line rather
                // than leaving a silent short record — the ENTIRE point of `|cut=` was that a
                // reader who cannot see a field must at least know it was cut, and that property
                // must survive the fix for it.
                log::warn!(
                    "smol #382: DIAG still short by {} B after {} continuation(s) — raise DIAG_CONT_PARTS or shed a field",
                    value.len() - off,
                    DIAG_CONT_PARTS
                );
            }
        }
    }


    /// #71: broadcast this node's one-shot WiFi-scan record as a `SMOLv1 SCAN` frame — twin of
    /// [`broadcast_diag`]. Leaf path: the gateway caches it (`scan_cache`) + republishes retained
    /// `smol/<id>/scan`. Value truncated to `RELAY_VALUE_MAX`.
    ///
    /// [`broadcast_diag`]: RadioManager::broadcast_diag
    pub fn broadcast_scan(&mut self, value: &[u8]) {
        let base = SCAN_PREFIX.len();
        let mut msg = [0u8; SCAN_PREFIX.len() + 3 + crate::net::wifi::RELAY_VALUE_MAX];
        msg[..base].copy_from_slice(SCAN_PREFIX);
        let own = self.id;
        msg[base] = b'0' + own / 100;
        msg[base + 1] = b'0' + (own / 10) % 10;
        msg[base + 2] = b'0' + own % 10;
        // #190: clamp to OBS_VALUE_MAX (see broadcast_diag) so frame + group-MAC trailer ≤ ESP_NOW_MTU.
        let n = value.len().min(OBS_VALUE_MAX);
        msg[base + 3..base + 3 + n].copy_from_slice(&value[..n]);
        self.send_to(&BROADCAST_ADDRESS, &msg[..base + 3 + n]);
        self.relay_wrap_observability(&msg[..base + 3 + n]);
    }

    /// #124 Stage 2 (observability closure) — when this leaf is LATCHED (multi-hop, gateway out of
    /// direct earshot), ALSO emit `frame` (a fully-built plain STAT/DIAG/SCAN) wrapped in a UP2
    /// envelope so a relay floods our /stat /diag /scan to the gateway. Closes the P1 gap: a
    /// stranded leaf that can't RELAY-uplink was previously observability-DARK (STAT/DIAG/SCAN are
    /// plain broadcasts, never forwarded). No-op on a gateway or when NOT latched — so a healthy
    /// leaf's on-air behaviour is BYTE-IDENTICAL (only the plain broadcast, no UP2). The inner is
    /// clamped at a FIELD BOUNDARY (last `|` ≤ [`UP2_INNER_MAX`]) so an over-budget DIAG/SCAN record
    /// truncates its tail cleanly (never mid `key=val`); STAT (≤ 79 B) never clamps. Each wrap gets a
    /// fresh envelope msgid (the flood-dedup key; fire-and-forget — no inner ACK). `frame` is a local
    /// buffer in the caller, so no borrow of `self` is held across the `&mut self` send.
    fn relay_wrap_observability(&mut self, frame: &[u8]) {
        if self.relay.is_gateway || !self.relay.latch.latched() {
            return;
        }
        let env_msgid = self.relay.up_env_msgid;
        self.relay.up_env_msgid = self.relay.up_env_msgid.wrapping_add(1);
        let ilen = clamp_inner_field_boundary(frame, UP2_INNER_MAX);
        let mut fb = [0u8; ESP_NOW_MTU];
        let len = encode_up2(self.id, env_msgid, crate::net::flood::MAX_HOP, &frame[..ilen], &mut fb);
        self.send_to(&BROADCAST_ADDRESS, &fb[..len]);
    }

    /// #71: run ONE on-demand WiFi AP scan (triggered by applying the `W` command) → publish the
    /// strongest APs to `smol/<id>/scan`.
    ///
    /// ⚠️ COEXIST (the #71 caveat, the 2026-07-11 lesson): a scan takes the SINGLE radio OFF the
    /// mesh channel for its duration — a mesh-deaf blip. So it is ON-DEMAND ONLY, NEVER periodic,
    /// and HARD-SKIPPED while a mesh-OTA transfer is live. After the scan the ESP-NOW channel is
    /// re-pinned (the scan hopped the PHY across 1/6/11). Record = up to `SCAN_MAX_APS`
    /// `<ssid>,<bssid-3oct>,<ch>,<rssi>` groups `|`-joined, strongest-RSSI first; BSSIDs are
    /// truncated to 3 octets (this is a PUBLIC-repo-documented topic — a full BSSID is a privacy
    /// leak, per nebula's #71 note). Role: a GATEWAY stashes it in `own_scan` (its next flush
    /// publishes it — the gateway has MQTT); a LEAF broadcasts it (the gateway republishes).
    ///
    /// ⚠️ HW-CANARY-GATED: the scan radio-path + channel-restore cannot be verified without
    /// hardware — canary ONE node before any fleet-wide use (same discipline as OTA).
    pub fn run_scan(&mut self) {
        // COEXIST hard gate: never leave the mesh channel while a mesh-OTA transfer is live.
        if self.ota_leaf.is_active() {
            log::info!("smol #71: scan skipped — mesh-OTA session active (coexist)");
            return;
        }
        // #367 HEAP GATE: `scan_async` collects one AccessPointInfo per visible AP and the bound
        // cannot be restored in esp-radio 0.18 (see the call site). Returning here DEFERS — it
        // touches no state, so the caller's normal cadence retries on a later tick once heap
        // recovers. Deliberately placed after the OTA gate: both are "not now", and OTA is the
        // cheaper test.
        if !self.scan_heap_ok() {
            return;
        }
        let ch_before = self.current_channel();
        // scan_n = scan_with_config_sync_max(Default, N): a synchronous full-band scan capped at N
        // results. We cap generously then keep the strongest few, so a busy band still yields the
        // most-relevant APs.
        let record = match block_on(
            self.controller
                // ⚠️ #367: `.with_max(16)` DOES NOT BOUND THE ALLOCATION. It is accepted and
                // silently DISCARDED by esp-radio 0.18. Kept only because it is the documented
                // intent and costs nothing if a future version starts honouring it.
                //
                // Why it does nothing (esp-radio-0.18.0, verified in source):
                //   - `scan_async` collects internally at `wifi/mod.rs:2828` via
                //     `ScanResults::new(self)?.collect::<Vec<_>>()`.
                //   - `ScanResults::new(_controller)` (`wifi/scan.rs:138`) takes the CONTROLLER
                //     only — the `ScanConfig` never reaches it. It sets `remaining = bss_total`
                //     (the full driver AP count) and the iterator walks every one.
                //   - So one `AccessPointInfo` is heap-allocated per AP the radio can see.
                // Upstream: esp-hal#5583 (opened 2026-05-19, closed 2026-05-28) — the fix is NOT
                // in 0.18.0. A matched-set bump is the real fix (#233's thesis: never piecemeal).
                //
                // DO NOT "fix" this with either obvious repair — both are dead ends:
                //   1. `.take(16)` on the RETURNED value cannot help: `scan_async` returns an
                //      already-collected `Vec`, so the allocation happened inside the callee
                //      before we see a byte. It bounds our copy, never the peak.
                //   2. Driving the scan ourselves to use the public `ScanResults` iterator is
                //      UNREACHABLE: `wifi_start_scan` is `pub(crate)` (`wifi/mod.rs:1090`) and
                //      `EVENT_CHANNEL` is private. `scan_async` is the crate's ONLY public scan
                //      entry point.
                //
                // Measured magnitude (so the risk is sized, not feared): `AccessPointInfo` is
                // 47 B on this target; the heap is 96 KB (`net.rs`). 150 BSSIDs ≈ 7 KB steady,
                // ~14 KB if the Vec doubles while growing. Real, density-dependent, and invisible
                // on a 3-AP bench — but not the tens-of-KB spike an earlier estimate suggested.
                .scan_async(&ScanConfig::default().with_max(16)),
        ) {
            Ok(mut aps) => {
                // Strongest RSSI first (descending → Reverse of the ascending key).
                aps.sort_by_key(|a| core::cmp::Reverse(a.signal_strength));
                // #367 RETAINED-COPY BOUND — deliberately NOT an OOM guard. The peak allocation
                // already happened inside `scan_async` (see the note above); this cannot undo it.
                // What it DOES do is bound everything downstream of here — the record we format,
                // publish and relay — to the 16 strongest, which is the behaviour the old
                // esp-wifi `scan_n(16)` gave callers. Truncating AFTER the sort keeps the
                // strongest 16 rather than an arbitrary 16.
                aps.truncate(16);
                format_scan_record(&aps)
            }
            Err(_) => alloc::string::String::from("SCAN|err"),
        };
        // Re-pin the mesh channel (the scan hopped the PHY off it). Prefer the pre-scan locked
        // channel; fall back to the fixed ESP-NOW channel if we were unlocked (0 = scanning).
        let restore = if ch_before != 0 { ch_before } else { ESP_NOW_FIXED_CHANNEL };
        let _ = self.esp_now.set_channel(restore);
        if self.relay.is_gateway {
            self.own_scan = Some(record); // the next flush publishes smol/<id>/scan (then clears it)
        } else {
            self.broadcast_scan(record.as_bytes()); // relay → gateway caches + republishes
        }
    }

    /// #204 2b rung-1: crown dead-downstream self-heal — REASSOCIATE, ch6-preferred. The crown-role
    /// coexist unicast-RX deafness (#26/#204) is chronic when the crown's AP is not co-channel with
    /// the ESP-NOW mesh (ch6). A full-band scan picks the strongest ch6 BSSID and pins the STA to it
    /// (the known-good co-channel coexist config — retire-the-burst-coexist); with no ch6 AP in range
    /// it falls back to the strongest overall, else a plain reconnect on the baked creds — never a
    /// hard ch6 pin that could leave the board with NO association (worse than deaf). GATEWAY-only +
    /// rare (deaf-streak ≥ DEAF_REASSOC_N), disruptive (the scan hops the PHY off-mesh briefly) but
    /// bounded. Stays in WifiSta (does NOT tear down to ESP-NOW): the crown keeps its role and
    /// re-measures downstream on the next flush; #155 channel-follow re-advertises the new channel.
    /// ⚠️ HW-CANARY-GATED: the scan + reassociate radio path — and whether ESP-NOW coexist follows
    /// the new STA channel — cannot be verified without hardware (same discipline as `run_scan`/OTA).
    /// #367: deliberately NOT heap-gated, unlike `run_scan`. This returns a `CrownApDecision`, and
    /// at the time the only "skip" value available was `NoAp` — which the caller cannot distinguish
    /// from "no usable AP exists" and would act on by shedding the crown. Trading a possible
    /// allocation spike for a spurious crown shed was a bad trade: the shed is certain, the spike
    /// is not. That note ended: *"If this path ever needs guarding, give the decision an explicit
    /// `Deferred` variant first — do NOT reuse `NoAp`."*
    ///
    /// ✅ **#335 DISCHARGED IT.** [`CrownApDecision::Deferred`] exists, `crown_next_state` treats it
    /// as a no-op, and the two skip-shaped returns in this function now use it. So the precondition
    /// #367 named is satisfied and **heap-gating this path is unblocked** — but deliberately NOT
    /// done here, because that is a behaviour change with its own risk budget and this commit is a
    /// vocabulary change. Whoever takes it: the gate is `may_scan`, and its "DEFER, NEVER ABANDON"
    /// contract is now expressible in the return type.
    async fn reassoc_ch6_prefer(&mut self) -> crate::net::coexist::CrownApDecision {
        use crate::net::coexist::{select_crown_ap, ApView, CrownApDecision};
        // COEXIST hard gate: never leave the mesh channel mid mesh-OTA transfer (mirrors run_scan).
        // #335: `Deferred`, not `NoAp`. This is a DECLINED LOOK — no scan ran — and it returns
        // EARLY, before the stay-put guard below, so whatever it says reaches `crown_next_state`
        // unfiltered. As `NoAp` that was the shed ladder being fed "there is no AP" by a gate whose
        // only claim is "not right now", for the whole duration of every mesh-OTA relay. The retry
        // is untouched (the caller re-enters on a later tick), which is `Deferred`'s contract.
        if self.ota_leaf.is_active() {
            return CrownApDecision::Deferred;
        }
        let net = &crate::secrets::WIFI_NETWORK;
        // #217 rung-3: incumbent view for the ≥6 dB hysteresis (live rssi via `rssi()` — nebula
        // caveat 3 — at the channel we last pinned; bssid is immaterial to the channel+rssi compare).
        let cur = if self.my_ap_channel != 0 {
            self.controller
                .rssi()
                .ok()
                .map(|r| ApView { bssid: [0; 6], channel: self.my_ap_channel, rssi: r.clamp(-127, 0) as i8 })
        } else {
            None
        };
        // Full scan (needs co-channel AND off-channel visibility so `select_crown_ap` can decide
        // co-channel vs the strand fallback in ONE pass). Filter to our SSID; feed the pure selector.
        let decision = match block_on(
            self.controller
                // ⚠️ #367: `.with_max(16)` DOES NOT BOUND THE ALLOCATION. It is accepted and
                // silently DISCARDED by esp-radio 0.18. Kept only because it is the documented
                // intent and costs nothing if a future version starts honouring it.
                //
                // Why it does nothing (esp-radio-0.18.0, verified in source):
                //   - `scan_async` collects internally at `wifi/mod.rs:2828` via
                //     `ScanResults::new(self)?.collect::<Vec<_>>()`.
                //   - `ScanResults::new(_controller)` (`wifi/scan.rs:138`) takes the CONTROLLER
                //     only — the `ScanConfig` never reaches it. It sets `remaining = bss_total`
                //     (the full driver AP count) and the iterator walks every one.
                //   - So one `AccessPointInfo` is heap-allocated per AP the radio can see.
                // Upstream: esp-hal#5583 (opened 2026-05-19, closed 2026-05-28) — the fix is NOT
                // in 0.18.0. A matched-set bump is the real fix (#233's thesis: never piecemeal).
                //
                // DO NOT "fix" this with either obvious repair — both are dead ends:
                //   1. `.take(16)` on the RETURNED value cannot help: `scan_async` returns an
                //      already-collected `Vec`, so the allocation happened inside the callee
                //      before we see a byte. It bounds our copy, never the peak.
                //   2. Driving the scan ourselves to use the public `ScanResults` iterator is
                //      UNREACHABLE: `wifi_start_scan` is `pub(crate)` (`wifi/mod.rs:1090`) and
                //      `EVENT_CHANNEL` is private. `scan_async` is the crate's ONLY public scan
                //      entry point.
                //
                // Measured magnitude (so the risk is sized, not feared): `AccessPointInfo` is
                // 47 B on this target; the heap is 96 KB (`net.rs`). 150 BSSIDs ≈ 7 KB steady,
                // ~14 KB if the Vec doubles while growing. Real, density-dependent, and invisible
                // on a 3-AP bench — but not the tens-of-KB spike an earlier estimate suggested.
                .scan_async(&ScanConfig::default().with_max(16)),
        ) {
            Ok(aps) => {
                // #367: NO `truncate` here, unlike the scan-record path above — deliberate.
                // `select_crown_ap` takes a `max_by_key` over these views, so dropping any entry
                // risks discarding the very AP it exists to find. `views` is already bounded far
                // below the raw AP count by the SSID filter below (only our own network), so an
                // arbitrary cap would trade correctness for memory we do not need back here.
                let mut views: alloc::vec::Vec<ApView> = alloc::vec::Vec::new();
                for a in aps.iter() {
                    if a.ssid.as_str() == net.ssid {
                        views.push(ApView { bssid: a.bssid, channel: a.channel, rssi: a.signal_strength });
                    }
                }
                select_crown_ap(&views, ESP_NOW_FIXED_CHANNEL, cur)
            }
            // #335: a scan that FAILED is not a scan that found nothing. As `NoAp` this spent a
            // radio error as evidence about the RF environment; `Deferred` says only that the
            // question went unanswered, and the next tick asks again.
            Err(_) => CrownApDecision::Deferred,
        };
        // #gateway-election issue 2: a transient scan that MISSED our co-channel incumbent must NOT
        // reassociate us to a WORSE off-channel AP. HW bug: after a fetch-leg-deaf fail, this reassoc
        // jumped id7 from a62bb0 ch6 -63 to a ch11 -78 AP → off-channel → MC|7|11 → retries then
        // failed OFF-channel. If we are CURRENTLY co-channel and the selector only found an
        // off-channel fallback / no AP (the co-channel AP just wasn't in THIS scan), STAY PUT: return
        // a co-channel decision WITHOUT disconnecting, so note_crown_ap keeps us Normal on the good
        // ch6 AP and the next attempt re-scans + re-picks. A genuine CoChannel decision proceeds below.
        if self.my_ap_channel == ESP_NOW_FIXED_CHANNEL
            && !matches!(decision, CrownApDecision::CoChannel { .. })
        {
            log::info!(
                "smol #gateway-election: reassoc scan missed co-channel ({:?}) — STAYING on current ch{} AP (no off-channel downgrade)",
                decision,
                self.my_ap_channel
            );
            return CrownApDecision::CoChannel { bssid: [0u8; 6], ch: ESP_NOW_FIXED_CHANNEL };
        }
        // Pin the chosen AP (bssid + channel). A vanished pinned BSSID is recovered by the #195
        // retry re-scan (connect is async — no synchronous fail here); select_crown_ap then re-picks.
        let (bssid, chan): (Option<[u8; 6]>, Option<u8>) = match decision {
            CrownApDecision::CoChannel { bssid, ch }
            | CrownApDecision::OffChannelFallback { bssid, ch } => (Some(bssid), Some(ch)),
            // Nothing to pin in either case, for different reasons: `NoAp` looked and found none,
            // `Deferred` never looked. Named separately rather than merged so the distinction
            // survives the next edit.
            CrownApDecision::NoAp | CrownApDecision::Deferred => (None, None),
        };
        // #278/#269 ANNOUNCE BEFORE THE MOVE. This is the last instant the crown is still reachable
        // by the fleet it is about to leave: `disconnect_async` is on the next line. 802.11 solves
        // this with a Channel Switch Announcement in the beacon and ESP-WIFI-MESH propagates CSA
        // elements the same way; this is that mechanism on an ESP-NOW carrier.
        //
        // Inline and blocking, mirroring `run_crown_delegate`'s ODEL burst — the in-repo precedent
        // for "unacked frames that must not be missed, fired immediately before a disruptive
        // action". A tick-driven burst cannot work here: the reassociation below is synchronous, so
        // the main loop will not run again until the move is already over.
        //
        // Cost is `ANNOUNCE_BURST × ANNOUNCE_GAP_MS` = 600 ms, on a path that already blocks for a
        // 16-AP `scan_async` plus a disconnect and a connect. It is NOT gated on FOLLOW_ENABLED:
        // announcing is safe for a fleet that ignores announcements, and a frame nobody emits
        // cannot be proven on hardware — which is what #278's flip criterion asks for.
        if let Some(new_ch) = chan {
            if self.elect_announcer.decide(new_ch, now_ms()) {
                log::warn!(
                    "smol #278: crown moving to ch{} — announcing epoch {} before the switch",
                    new_ch,
                    self.elect_announcer.epoch()
                );
                // #335 STEP T / R6: this was a BARE `while` over a wall-clock gate — no
                // timeout, no yield, no `tick()` — burning ~600 ms
                // (`ANNOUNCE_BURST × ANNOUNCE_GAP_MS`) of pure CPU spin. The inline
                // rationale above says "a tick-driven burst cannot work here: the
                // reassociation below is synchronous, so the main loop will not run again
                // until the move is already over."
                //
                // STEP T lets this await rather than spin — but NOT because the reassociation
                // became asynchronous. `block_on(disconnect_async())` / `block_on(connect_async())`
                // below keep it synchronous from the EXECUTOR's view, which is the only view that
                // rationale was ever about; removing them is STEP C's. Awaiting is safe for the
                // OPPOSITE reason to the old rationale: `run()` stays SUSPENDED across this await,
                // so the mesh loop cannot re-enter.
                //
                // ⚠️ This is the ONE deliberate behavioural timing change in STEP T. The
                // announce CADENCE is unchanged (`due()` still gates each frame at
                // `ANNOUNCE_GAP_MS`) and so is the total window. What changes is that `net_task`
                // keeps pumping the stack through the gaps and ~600 ms of CPU is no longer burned.
                //
                // The mesh RX path is NOT serviced during the gaps either way: `r.service()` lives
                // in `run()` (main.rs), and `run()` is suspended right here. Pre-T it was a spin,
                // post-T it is a suspend — unserviced in both. **The deaf window is NARROWED, not
                // CLOSED**, and that distinction is the whole reason this comment is worded
                // carefully: a reader who takes "the mesh runs during the burst" as a property
                // will conclude deaf windows are solved, and build on a guarantee that is not here.
                while !self.elect_announcer.clear_to_move() {
                    let t = now_ms();
                    if self.elect_announcer.due(t) {
                        self.broadcast_elect();
                    }
                    embassy_time::Timer::after(embassy_time::Duration::from_millis(
                        mesh_elect::ANNOUNCE_GAP_MS,
                    ))
                    .await;
                }
            }
        }
        let _ = block_on(self.controller.disconnect_async());
        // #233: StationConfig has private fields — build via BuilderLite setters. 0.18's
        // with_bssid/with_channel take the INNER value (wrapping in Some), so only call them
        // when we actually have a bssid / channel; otherwise leave the defaults (None).
        let mut sta_cfg = StationConfig::default()
            .with_ssid(net.ssid)
            .with_password(net.pass.into());
        if let Some(b) = bssid {
            sta_cfg = sta_cfg.with_bssid(b);
        }
        if let Some(c) = chan {
            sta_cfg = sta_cfg.with_channel(c);
        }
        let _ = self.controller.set_config(&Config::Station(sta_cfg));
        let _ = block_on(self.controller.connect_async());
        // Track the resulting channel so `off-channel` (!= ESP_NOW_FIXED_CHANNEL) is detectable
        // pre-fetch without a live controller query (0 = NoAp → still off-channel → retry next arm).
        self.my_ap_channel = match decision {
            CrownApDecision::CoChannel { ch, .. } | CrownApDecision::OffChannelFallback { ch, .. } => ch,
            CrownApDecision::NoAp => 0,
            // #335: KEEP THE PREVIOUS BELIEF. `0` here would mean "we know we are off-channel",
            // and a deferral knows nothing — writing 0 would erase a still-valid channel on the
            // strength of a scan that never ran, and `my_ap_channel` gates the stay-put guard
            // above, so the erasure would disarm the very protection that stops a transient miss
            // downgrading a healthy co-channel crown.
            //
            // This arm was found by the COMPILER, not by review: removing the `_` wildcards in
            // `crown_next_state` surfaced a third consumer of this enum that a wildcard here had
            // been quietly absorbing. That is the argument for exhaustive matches, in one commit.
            CrownApDecision::Deferred => self.my_ap_channel,
        };
        log::warn!(
            "smol #217r3: crown reassoc → co_channel={} ap_ch={} mesh_ch={}",
            matches!(decision, CrownApDecision::CoChannel { .. }),
            self.my_ap_channel,
            ESP_NOW_FIXED_CHANNEL
        );
        // #278/#269 ANNOUNCE AFTER THE MOVE, from the new channel, at the SAME epoch.
        //
        // Announcing only before would strand anyone who was asleep or parked on another channel;
        // announcing only after guarantees a window where the crown is deaf to its own fleet. Both,
        // asymmetric, is the shape ESP-WIFI-MESH ships — and IDF is explicit that even then the
        // migration is not atomic ("a temporary channel discrepancy"), which is why the
        // migration-window guard in `note_crown_ap` stays.
        //
        // Same epoch on both bursts is stronger than ordering them: a pre-move frame that arrives
        // late is byte-identical to a post-move one, so there is nothing for it to override.
        if matches!(self.elect_announcer.phase(), mesh_elect::Phase::Pre) {
            self.elect_announcer.moved(now_ms());
            // #335 STEP T / R6: the post-move twin of the spin above — same change, same
            // reasoning, same unchanged cadence.
            while !self.elect_announcer.settled() {
                let t = now_ms();
                if self.elect_announcer.due(t) {
                    self.broadcast_elect();
                }
                embassy_time::Timer::after(embassy_time::Duration::from_millis(
                    mesh_elect::ANNOUNCE_GAP_MS,
                ))
                .await;
            }
        }
        decision
    }

    /// #217 rung-3 strand-guard bookkeeping: folds a `reassoc_ch6_prefer` decision into the crown
    /// state via the pure `crown_next_state`. Co-channel resets the reclaim counter and marks
    /// `Normal`; otherwise it increments reclaims and walks the guard from `Shed`, latching
    /// `Degraded` at `SHED_RECLAIM_MAX` (serve off-channel, OTA off, MQTT/mesh alive, never crownless).
    fn note_crown_ap(&mut self, decision: crate::net::coexist::CrownApDecision) {
        // ── #269 ROT-DETECTOR (deliberate, do not "simplify") ──────────────────────────────────
        // The `better_successor_cc: false` disposition below is justified by a design that has NOT
        // LANDED: #269's channel-follows-the-crown derivation. If #269 ships differently, or is
        // deferred, that justification silently evaporates and nothing would say so — the exact
        // failure mode #371 catalogues, with the sign flipped (an intention DROPPED on the strength
        // of a future guarantee).
        //
        // So the dependency is encoded as something that FAILS rather than rots — but read the
        // coverage note below before trusting it, because it is PARTIAL and silence here is NOT
        // proof that the disposition still holds.
        //
        // FIRES on two shapes: `ESP_NOW_FIXED_CHANNEL` removed (unresolved name), or made non-const
        // (illegal in a const expression). Either way the build stops here and the message says what
        // is being re-decided.
        //
        // ⚠️ DOES NOT FIRE on the most likely shape: the const KEPT, still non-zero, REPURPOSED from
        // "the mesh channel" to "the rendezvous default". That is precisely what the reference
        // design does — the watch keeps `mesh_elect::RENDEZVOUS_CHANNEL` and `MESH_CHANNEL` as
        // consts, documented as "the RENDEZVOUS default … not a pin" — and it is what smol's own
        // port does too (`net::mesh_elect::RENDEZVOUS_CHANNEL`, tier 2 of the recovery ladder). In
        // that world the elected channel becomes a runtime value BESIDE this const, this assertion
        // stays true forever, and it never fires in the case it exists to catch.
        //
        // A compile-time assert cannot detect "the constant survived but its MEANING changed";
        // meaning is not a compile-time property. The complementary trigger is therefore human: a
        // closing-checklist item on #269 itself, which cannot be closed without someone reading it.
        // Keep both. Do not read a green build as evidence this decision was re-made.
        const _: () = assert!(
            ESP_NOW_FIXED_CHANNEL != 0,
            "smol #269: the mesh channel is no longer a compile-time constant — re-derive \
             `better_successor_cc` in `note_crown_ap` (net/mode.rs) against the design that landed. \
             Its `false` was justified by 'co-channel by construction makes this path rare', which \
             is a judgement about #269, not a structural guarantee. NOTE this assert only covers \
             removal/non-const, NOT the const being kept and repurposed as the rendezvous default — \
             see the #269 closing checklist. Do not delete it without making that decision."
        );
        use crate::net::coexist::{crown_next_state, CrownApDecision, CrownCtx, CrownState};
        if matches!(decision, CrownApDecision::CoChannel { .. }) {
            self.shed_reclaims = 0;
            self.crown_state = CrownState::Normal;
        } else {
            self.shed_reclaims = self.shed_reclaims.saturating_add(1);
            // The reassoc already TRIED and failed to reach co-channel, so evaluate from `Shed` with
            // `reassoc_exhausted`. Tier-1 stays crown-in-place, which holds the never-crownless
            // invariant (safety) — yielding is an optimization, not a safety requirement.
            //
            // `better_successor_cc` (yield to a cc=1 peer) stays FALSE, and the reason changed in
            // #269 — do not read the old "needs the HELLO `cc` bit" note as a TODO inviting a wire
            // change. Under #269 the mesh channel DERIVES from the elected crown's AP channel, so
            // a crown is co-channel by construction and this failure path becomes rare.
            //
            // ⚠️ RARE IS NOT UNREACHABLE, and the distinction is the whole disposition. This branch
            // exists precisely for the case where that construction FAILED — no usable AP in range,
            // the AP changed channel or died, the crown at range edge, or the mid-migration window
            // before the fleet has adopted the new channel. It therefore fires exactly when the
            // fleet is already degraded, which is the worst moment to have removed a recovery.
            // The call is "rare enough that a new wire field is not worth it" — a JUDGEMENT, not a
            // structural guarantee. Re-derive it, do not inherit it.
            //
            // And the judgement has precedent on its side, which is a better rationale than
            // "optimization deferred": the two shipping systems with this architecture DISAGREE on
            // eager replacement, and the closest cousin says never. ESP-WIFI-MESH will not yield
            // while the root is alive AT ALL — even RSSI degraded to near-disconnection does not
            // trigger a switch; healing comes from children detecting root DEATH, not from the root
            // grading itself. batman-adv does allow replacement, but only past a tuned margin
            // (`gw_sel_class`, default 20 of ~255 TQ ≈ 8%). NEITHER does a raw comparison. Both
            // price incumbent stability above optimality — so declining to add a wire field for a
            // yield-while-alive optimization is the conservative reading of both, not a shortcut.
            //
            // Corollary for the incumbent-retention bar when it lands: it must mean "cannot do the
            // job" (the #146 flush-incapable latch shape, matching ESP-MESH's "breaks down"), NOT
            // "slower than ideal". An eager bar re-imports the flap this whole design avoids.
            //
            // The disposition rests on a design that DOES NOT EXIST YET, so it is pinned by the
            // `const _` rot-detector above `note_crown_ap` rather than left to prose: #269 removes
            // `ESP_NOW_FIXED_CHANNEL`, and when it does, that assertion stops compiling and drags
            // the next reader to exactly this decision.
            let ctx = CrownCtx { reassoc_exhausted: true, better_successor_cc: false };
            self.crown_state = crown_next_state(CrownState::Shed, decision, self.shed_reclaims, ctx);
        }
    }

    /// #367: may a scan start right now? `false` ⇒ free heap is below
    /// [`crate::budget::SCAN_HEAP_FLOOR_BYTES`], so `scan_async`'s unbounded per-AP collect could
    /// exhaust the heap and panic-reboot (the bound cannot be restored in esp-radio 0.18 — see the
    /// note at the call site).
    ///
    /// **DEFER, NEVER ABANDON.** Callers must leave whatever drives the retry untouched so the
    /// scan happens on a later tick. A skipped-and-forgotten scan on the #269 recovery path would
    /// convert "reboot" into "stranded, silently, while still looking alive" — which is worse,
    /// because a reboot at least re-enters discovery.
    ///
    /// Trips are COUNTED (`diag.scan_skip`) so this is observable in the dense environment where
    /// it fires. A guard that degrades silently is indistinguishable from dead code, and we would
    /// have no way to tell whether it ever protected anything.
    fn scan_heap_ok(&mut self) -> bool {
        let free = esp_alloc::HEAP.free() as u32;
        if free < crate::budget::SCAN_HEAP_FLOOR_BYTES {
            self.diag.scan_skip = self.diag.scan_skip.saturating_add(1);
            log::warn!(
                "smol #367: scan DEFERRED — free heap {} B < floor {} B (skips={})",
                free,
                crate::budget::SCAN_HEAP_FLOOR_BYTES,
                self.diag.scan_skip
            );
            return false;
        }
        true
    }

    /// #70: sample the live free-heap and lower the min-heap watermark. Cheap (one `HEAP.free()`);
    /// `main` calls it on the ~10 s tick so the watermark tracks leak/pressure at finer resolution
    /// than the slow diag publish cadence.
    pub fn diag_sample_heap(&mut self) {
        let free = esp_alloc::HEAP.free() as u32;
        if free < self.diag.heap_min {
            self.diag.heap_min = free;
        }
    }

    /// #70: record a BOOT-button press (`long` = long-press). Bumps the monotonic press counter
    /// that rides the DIAG record — HA fires a distinct press / long-press event on each increment.
    pub fn note_button(&mut self, long: bool) {
        if long {
            self.diag.btnl = self.diag.btnl.wrapping_add(1);
        } else {
            self.diag.btn = self.diag.btn.wrapping_add(1);
        }
    }

    /// #153: record what a WiFi burst did to the UI — the longest stretch with no app service, and
    /// the burst duration that produced it. Keeps the WORST since the last DIAG publish (see
    /// `DiagCounters::brst_gap`), so a 60 s record reports the peak rather than the last burst.
    ///
    /// This is the serial-free half of the burst probe. With every board wall-powered and no USB, the
    /// `log::info!` line in `main` is unreadable in the field — the repo's own lore, learned the hard
    /// way: release images are serial-silent, so soak instrumentation belongs in DIAG/MQTT.
    pub fn note_burst(&mut self, gap_ms: u32, burst_ms: u32, kind: u8) {
        // A `u16` saturates at 65,535 ms, and a clamped value is otherwise INDISTINGUISHABLE from a
        // real one — the same failure as `cc=0` meaning both "off-channel" and "cannot tell". So mark
        // it: the kind char gains a `+` suffix meaning "a value hit the ceiling, the true value is
        // unknown and larger". 1 byte, and every existing parser still reads the kind from the first
        // character. `brst=65535:65535:o+` is then honestly "at least 65.5 s", not "exactly".
        let clamped = gap_ms > u16::MAX as u32 || burst_ms > u16::MAX as u32;
        let gap = gap_ms.min(u16::MAX as u32) as u16;
        // Strictly greater: the FIRST burst to reach a given peak keeps its own duration, so the pair
        // always describes ONE real burst rather than a mix of two.
        if gap > self.diag.brst_gap || self.diag.brst_kind == 0 {
            self.diag.brst_gap = gap;
            self.diag.brst_ms = burst_ms.min(u16::MAX as u32) as u16;
            self.diag.brst_kind = kind;
            self.diag.brst_clamped = clamped;
        }
    }

    /// #49: record an MQTT flush outcome (`ok` = reached CONNACK). The flush-success rate proves
    /// the #9 flush-win on hardware (was UART0-only). Gateway-only in practice (leaves never flush).
    pub fn note_flush(&mut self, ok: bool) {
        if ok {
            self.diag.flush_ok = self.diag.flush_ok.saturating_add(1);
        } else {
            self.diag.flush_fail = self.diag.flush_fail.saturating_add(1);
        }
    }

    /// #74: mirror `main`-owned node state (LED mode + its lit state, time-sync age + source) into
    /// the RadioManager so the DIAG record can fold in `led`/`tage`/`tsrc`. `main` calls this on the
    /// ~10 s diag-sample tick; both diag builders (leaf broadcast + gateway flush) read the copy.
    pub fn set_diag_extra(
        &mut self,
        led_mode: &'static str,
        led_on: bool,
        tage_s: u32,
        tsrc: &'static str,
        cfg: &[u8],
    ) {
        // #74 stage-2: copy the applied-config string into the fixed Copy buffer (clamped). An empty
        // `cfg` (never set by `main`) keeps `cfg_len == 0`, so `diag_record` omits the `cfg=` field.
        let n = cfg.len().min(DIAG_CFG_MAX);
        let mut buf = [0u8; DIAG_CFG_MAX];
        buf[..n].copy_from_slice(&cfg[..n]);
        self.diag_extra = DiagExtra {
            led_mode,
            led_on,
            tage_s,
            tsrc,
            cfg: buf,
            cfg_len: n as u8,
        };
    }

    /// #72: mirror `main`-built `io=` DIAG field (bound-input press counters `<pin>:<count>,…`)
    /// into the RadioManager so BOTH diag builders (leaf broadcast + gateway flush) fold it in.
    /// `main` calls this on the ~10 s diag-sample tick. Truncated to [`IO_DIAG_MAX`].
    #[cfg(feature = "io")]
    pub fn set_diag_io(&mut self, s: &[u8]) {
        let n = s.len().min(IO_DIAG_MAX);
        self.diag_io[..n].copy_from_slice(&s[..n]);
        self.diag_io_len = n;
    }

    /// #479: latest cell-voltage sample (mV) from the board's divider ADC — `main` pushes it on
    /// the telemetry cadence; `diag_record` appends it as `bv=` (sheddable tail, offered first =
    /// shed last: it is the #511 primary-purpose measurement). See the field's doc for why only
    /// divider-is-a-board-fact chips emit it.
    #[cfg(feature = "esp32s3")]
    pub fn set_batt_mv(&mut self, mv: u16) {
        self.diag.batt_mv = mv;
    }

    /// #70/#49: build this node's compact DIAG record for retained `smol/<id>/diag`. Format matches
    /// luna's DEPLOYED HA parser (PR #81): literal `DIAG` first field, then `key=value` pairs
    /// PIPE-separated, order-independent, forward-compatible (HA picks by key, unknown keys ignored,
    /// missing → safe default). ONE record carries the whole signal set — HA parses it package-side,
    /// NO per-signal MQTT discovery (no entity doubling).
    ///
    /// Keys: `slot`=running OTA slot (0/1, 255=unknown), `rst`=reset reason (luna's enum + `panic`),
    /// `boot`=boot count, `ota`=last OTA OUTCOME (confirmed/rolled-back/none — read LIVE, set by
    /// `boot_confirm`; drives luna's rollback alert), `up`=uptime_s, `heap`=free bytes, `hmin`=min-
    /// free watermark, `btn`/`btnl`=BOOT short/long press counts. #49 extras (folded in, ignored by
    /// HA until it adds sensors): `fok`/`ffl`=flush ok/fail (#9 proof), `vok`/`vfl`=OTA verify ok/fail
    /// (#32 proof), `loss`=mesh loss % (luna's #74-reserved `loss` key, same semantic). Samples heap
    /// first so `hmin <= heap` holds. Heap `String` (like the STAT/telemetry builders) — panic-free.
    pub fn diag_record(&mut self) -> alloc::string::String {
        self.diag_sample_heap();
        // u32, not u64: the worst-case DIAG length is bounded by TYPE (see DIAG_CORE_MAX), and a u64
        // seconds field costs 20 digits of that bound to express a number that cannot exceed 10.
        // u32 seconds is 136 years of uptime — 10 B of provable headroom for no information at all.
        let up_s = (now_ms() / 1000).min(u32::MAX as u64) as u32;
        let d = crate::ota::boot_diag();
        // #323: the token now carries its build (`confirmed:<build>`), so it is an owned String
        // rather than a &'static str. Read LIVE — boot_confirm sets it after capture.
        let ota = crate::ota::ota_outcome_token();
        let heap = esp_alloc::HEAP.free();
        let (vok, vfl) = self.ota_leaf.verify_counts();
        let loss = self.bench.loss_pct();
        // #74 wave-2 fold-ins: mesh RTT + cumulative rx/tx (from `bench`), LED mode:state + time
        // age/source (mirrored from `main` via `set_diag_extra`). `loss`/`rtt`/`rx`/`tx` = the #49
        // link-quality set; `led`/`tage`/`tsrc` = items 6/8. (`toff`/`cfg` deferred — see luna Q.)
        let rtt = self.bench.last_rtt_ms.unwrap_or(0);
        let rx = self.bench.rx_count;
        let tx = self.bench.tx_count;
        let e = self.diag_extra;
        let led_state = if e.led_on { "on" } else { "off" };
        // #142: single-network operation — the #100 slot/fallback state is retired, so `net=` is
        // FROZEN to the constant `0:ok` (slot 0 was always the primary — every healthy board's
        // historical baseline is net=0:ok; the removed roam network was slot 1). Kept (not dropped) ONLY to preserve the HA dashboard's
        // POSITIONAL DIAG parse; a dashboard follow-up repurposes or drops it. Stage 2/3 override
        // state is still LIVE from the NVS net-record: brk=<baked|ovr|fb> (broker override — `fb` =
        // auto-disabled after repeated CONNACK failures, running the baked broker) + otah=<slot|ovr>.
        // tapstone#132: the mirror, not the flash — the flash read was the overflowing chain.
        // Primed by `start` at boot, so `None` here cannot happen on a running radio.
        let net = crate::ota::net_cfg_seen().flatten().unwrap_or_default();
        let net_fb = "ok"; // #142: frozen (no slot fallback in single-network mode)
        let brk = match (net.broker.is_some(), net.broker_fallback) {
            (true, false) => "ovr",
            (true, true) => "fb",
            _ => "baked",
        };
        let otah = if net.ota_host.is_some() { "ovr" } else { "slot" };
        // #13: this leaf's CURRENT origin hop — 1 = single-hop (normal / byte-identical),
        // MAX_HOP = escalated (stranded, emitting RELAY2). A gateway never originates, so it
        // reads 1. Surfaced so the rig sees a leaf latch/un-latch (and `fwd`/`dedup`/`ttl`
        // score P2/P3; `fwd == 0` fleet-wide is the C0 all-hear byte-identical canary).
        let mesh_hop = if self.relay.latch.latched() { crate::net::flood::MAX_HOP } else { 1 };
        // #164: this node's WORST per-peer link cost — 0 = every fresh link perfect, 253 = a
        // link is dragging, 255 = no fresh peer (isolated). `worst` not `min` on purpose (#155
        // review): min would hide an asymmetric drag. The per-peer roster surface is the precise
        // path for an options-1/2 policy (leaf→crown link); this DIAG field is the coarse beacon.
        let etx_worst = self.roster.worst_link_cost(now_ms());
        // ⚠️ BEFORE YOU ADD A FIELD HERE, READ THIS.
        //
        // This record must fit ONE MQTT publish (`DIAG_BUDGET`, 495 B) or `encode_publish` refuses it
        // and the board publishes NOTHING — on a fleet with no serial, a healthy board then looks dead.
        // It must also fit ONE ESP-NOW frame from a leaf (`RELAY_VALUE_MAX`, 232 B), which it ALREADY
        // does not: see `broadcast_diag`, where the overflow is now reported as `|cut=`.
        //
        // The type-provable worst case of this positional block plus the protected tail is
        // `DIAG_CORE_MAX` (464 B, re-derived 2026-08-01 under #306 — it read 444/51 here and 472/23
        // at the constant, and BOTH were stale), asserted against the budget at compile time. A new
        // POSITIONAL field here costs its type-max width against **31 B of machine-checked slack**, and the
        // build breaks when it runs out — deliberately, because the alternative is a fleet going
        // quiet. Declare the new field's width in DIAG-WIDTHS beside the constant: the gate refuses
        // an undeclared field, so the total can no longer drift the way it just did.
        //
        // So: prefer the SHEDDABLE tail below (appended only while there is room, and it says when it
        // shed), and prefer replacing a field over adding one. `net=` is a frozen constant since #142
        // (always `0:ok`, 9 B) and `cc=` is derivable HA-side from `apch=` — those are the two to spend
        // before anything else. Changing this block's fields is also an HA CONTRACT change: the fixed
        // fields are parsed POSITIONALLY, so removing one shifts every field after it.
        let mut rec = alloc::format!(
            "DIAG|slot={}|rst={}|boot={}|ota={}|up={}|heap={}|hmin={}|btn={}|btnl={}|fok={}|ffl={}|vok={}|vfl={}|loss={}|rtt={}|rx={}|tx={}|led={}:{}|tage={}|tsrc={}|net={}:{}|brk={}|otah={}|fwd={}|dedup={}|ttl={}|hop={}|dlseq={}|dfwd={}|etx={}",
            d.boot_slot,
            d.reset_reason,
            d.boot_count,
            ota,
            up_s,
            heap,
            self.diag.heap_min,
            self.diag.btn,
            self.diag.btnl,
            self.diag.flush_ok,
            self.diag.flush_fail,
            vok,
            vfl,
            loss,
            rtt,
            rx,
            tx,
            e.led_mode,
            led_state,
            e.tage_s,
            e.tsrc,
            0, // #142: net= frozen to slot 0 (the historical primary baseline); dashboard parse stays positional
            net_fb,
            brk,
            otah,
            self.diag.fwd,
            self.diag.dedup,
            self.diag.ttl,
            mesh_hop,
            // #13 Stage B: the leaf's last-adopted BATT2 downlink freshness (rig P4 watches this
            // stay unchanged when an older/replayed dl_seq is dropped). 0 on a gateway (source) or
            // a v1-only leaf. Representative of the downlink channel; GRID2 uses the same mechanism.
            self.batt.dl_seq,
            self.diag.dfwd,
            etx_worst, // #164 worst per-peer link cost (0 = all perfect … 253 = dragging … 255 = isolated)
        );
        // ── PROTECTED tail: appended unconditionally, and first ───────────────────────────────
        // These are inside `DIAG_CORE_MAX`, so the compile-time assertion above proves they always
        // fit. They go first because if anything must be lost it must not be these: `brst=` is
        // the UI-freeze number the bench is waiting on, `blrev=` answers a question the ROADMAP has
        // carried as UNPROVEN since July, and `apch=` is the off-channel signal behind a proven OTA
        // blocker. Order does not affect HA — every appended field is parsed by KEY, not position (the
        // positional contract covers the fixed block above and is untouched).
        //
        // #190 group-MAC (Fork B / B1) observe counters join this PROTECTED set, deliberately: `mf=`
        // is the single number the enforce-flip decision rests on (design §7.1) and #336's rollout
        // gate cannot distinguish a zero-keyed fleet without it — a counter that sheds under load is
        // worthless as a gate. Their 28 B is added to `DIAG_CORE_MAX` above, so the assertion PROVES
        // the record still fits one publish (464 ≤ 495, #306 re-derivation) rather than being blind to it.
        // `mo`/`mf` = inbound frames whose group HMAC verified / failed.
        rec.push_str(&alloc::format!(
            "|mo={}|mf={}|mfk={}",
            self.diag.mac_ok, self.diag.mac_fail, self.diag.mac_fail_keyed
        ));
        rec.push_str(&alloc::format!("|apch={}", self.my_ap_channel));
        if let Some(blrev) = crate::ota::bl_revert_token() {
            rec.push_str("|blrev=");
            rec.push_str(blrev);
        }
        if self.diag.brst_kind != 0 {
            rec.push_str(&alloc::format!(
                "|brst={}:{}:{}{}",
                self.diag.brst_gap,
                self.diag.brst_ms,
                self.diag.brst_kind as char,
                if self.diag.brst_clamped { "+" } else { "" }
            ));
            self.diag.brst_gap = 0;
            self.diag.brst_ms = 0;
            self.diag.brst_kind = 0;
            self.diag.brst_clamped = false;
        }

        // #181 mesh-ledger L1/L2/L3. THE WORK IS UNCONDITIONAL; ONLY THE REPORTING SHEDS.
        //
        // That split is the whole design of this block. Append the cadence's provenance record to the
        // L1 chain, and on the crown advance the L2 anchor / L3 signed tree-head, REGARDLESS of how
        // much DIAG budget is left — a tamper-evident chain whose contents depend on how wide an
        // unrelated telemetry string happened to be that minute is not tamper-evident at all, and the
        // STH epoch must advance monotonically or a verifier sees a stalled crown. So the strings are
        // built here and handed to `room_for` below, where they are the LAST fields offered and thus
        // the FIRST shed under pressure.
        //
        // They are sheddable (not protected like #190's `mo=/mf=`) because they cannot fit as a
        // guarantee: 33 B on a leaf and a further 53 B on the crown, against the 31 B that remains
        // after the core. Making them unconditional is precisely the bug the pre-rebase review caught
        // — bare `push_str` would put a leaf at 505 B and the crown at 558 B against a 495 B cliff,
        // and `encode_publish` answers an over-budget record by publishing NOTHING, so a healthy board
        // would simply stop reporting. Shedding a provenance field costs an operator a follow-up
        // question; shedding the whole record costs them the board.
        //
        // CONSEQUENCE, stated here because this is where the strings are born: under budget pressure
        // these fields DISAPPEAR FROM THE WIRE with no other trace than the record's `|shed=<n>`
        // counter. They are offered LAST in the sheddable block precisely so they are the first to
        // go — see the priority rationale at the `room_for` call site below. Absence therefore means
        // "shed", never "ledger inactive": the chain below is appended on every cadence regardless.
        let prov = alloc::format!("u{}b{}s{}o{}", up_s, d.boot_count, d.boot_slot, ota);
        self.ledger.append(prov.as_bytes());
        let (tip, clen, lok) = self.ledger.chain_summary();
        let lg_core = alloc::format!(
            "|lgt={:02x}{:02x}{:02x}{:02x}|lgn={}|lgok={}|lgk={}",
            tip[0],
            tip[1],
            tip[2],
            tip[3],
            clen,
            lok as u8,
            self.ledger.can_sign() as u8
        );
        let lg_crown = if self.relay.is_gateway {
            if let Some(sth) = self.ledger.sign_and_selfcheck(self.id) {
                let r = sth.root();
                Some(alloc::format!(
                    "|lgan={:02x}{:02x}{:02x}{:02x}|lgep={}|lgsz={}|lgsg=1",
                    r[0],
                    r[1],
                    r[2],
                    r[3],
                    sth.epoch(),
                    sth.size()
                ))
            } else {
                let a = self.ledger.anchor(self.id);
                Some(alloc::format!(
                    "|lgan={:02x}{:02x}{:02x}{:02x}|lgsg=0",
                    a[0], a[1], a[2], a[3]
                ))
            }
        } else {
            None
        };

        // ── SHEDDABLE tail: appended ONLY while the budget allows ─────────────────────────────
        // An over-budget record is not truncated by the publisher — `encode_publish` refuses it and
        // the board goes SILENT, which is indistinguishable from a dead board on a fleet with no
        // serial. So the record sheds instead, in a documented priority order, and SAYS that it did.
        //
        // Shed order (first to go is least missed): `cc`/`degraded` — `cc` is derivable HA-side as
        // `apch == 6`, so it is nearly redundant with a protected field; `io` — bound-input press
        // counters, absent on most boards anyway; `cdeaf` — crown-deaf telemetry, 0:0:0 on a healthy
        // board or any leaf; `cfg` — config-drift echo, valuable but reconstructible from the command
        // topics HA already holds; `ap` — the live association, whose channel the protected `apch=`
        // approximates. Nothing here is lost while there is room for it.
        //
        // ⚠️ The ranking in that paragraph is a statement of what we would least MIND losing. It is
        // NOT the order things are actually lost in, and the two disagree today (#339): `room_for`
        // appends while the budget lasts, so APPEND POSITION IS SHED PRIORITY — the LAST field
        // offered is the FIRST dropped. `cc` is appended 4th and therefore outlives `ap`, `cfg` and
        // `io`, the reverse of what the prose claims. Reordering the appends is a wire-visible
        // change and belongs in its own commit; #339 holds that argument.
        //
        // #181 appends the ledger fields (`lg_core`, then `lg`) AFTER `deaf`, so they are the two
        // cheapest things on the record to lose — deliberate: a missing `lg=` costs an operator a
        // ledger echo they can re-read from the topics, while a missing `apch=`/`ap=` costs them
        // the #204/#217 coexist diagnosis. Absence of `lg*` therefore means "the record was full",
        // not "the ledger is broken".
        //
        // The line below is the MACHINE-CHECKED truth. `tools/check_shed_order.py` (run by
        // `tools/gate.sh`, so on every PR) parses the `room_for` sequence below and fails the gate
        // unless it equals this list exactly. Change the appends and you must change this line —
        // which is the point: the prose above rotted precisely because nothing could test it.
        //
        // SHED-ORDER: bv, sog, cfgq, cdeaf, cc, ap, cfg, io, deaf, elect, lg_core, lg
        let mut shed = 0u8;
        {
            let mut room_for = |rec: &mut alloc::string::String, field: alloc::string::String| {
                if rec.len() + field.len() <= DIAG_BUDGET {
                    rec.push_str(&field);
                } else {
                    shed = shed.saturating_add(1);
                }
            };
            // #479: the board's own cell voltage (mV). FIRST offered = LAST shed, deliberately:
            // battery-voltage monitoring is the product's primary job (#511), so on a full record
            // it outlives everything else in this tail. Sheddable rather than protected because
            // it must not spend the positional core's machine-checked slack on a field only one
            // chip emits today (#498's configurable-divider boards join here later). Gated on a
            // real sample so a pre-telemetry DIAG omits the key instead of publishing 0 mV.
            #[cfg(feature = "esp32s3")]
            if self.diag.batt_mv != 0 {
                room_for(&mut rec, alloc::format!("|bv={}", self.diag.batt_mv));
            }
            // #33 WHY a crown did not self-install, as one hex digit: bit 0 = `leaf_ota_pending`,
            // bit 1 = `leaf_installs_outstanding`, bit 2 = an install already ARMED in RAM,
            // bit 3 = #381 the armed leaf install has LOST its veto (pre-relay stall). `1` bits in
            // 0/1 are suppressing — UNLESS bit 3 is set, which overrides both.
            //
            // `main`'s gate is `!leaf_ota_pending && !leaf_installs_outstanding &&
            // take_install_request()`, and the `&&` short-circuits BEFORE the take — so a suppressed
            // install KEEPS its RAM arm and waits silently, while its RETAINED topic is already gone
            // (cleared at catch, deliberately: #111, so a bad self-image cannot re-fetch for ever).
            // That pair of behaviours is indistinguishable from a swallowed command unless the gates
            // are visible, which cost two operator arms and a code read to work out on id5. `sog=4`
            // means armed and waiting on nothing — i.e. it will fire; `sog=6` means armed but held by
            // an outstanding leaf install.
            //
            // #381 adds bit 3, and it exists because the FIX is as invisible as the bug was. Once a
            // deaf leaf's install loses its veto the crown installs with bits 0/1 STILL SET, so
            // without bit 3 the record would say "held" at the exact moment the crown stopped being
            // held — the same read-it-backwards trap in the other direction. `sog=f` is the #381
            // state: armed, both legacy gates set, veto expired, installing anyway.
            //
            // In the DIAG record rather than the armdiag because `diag_record` already has `&mut self`
            // — the armdiag is built inside `mqtt_session`, which takes disjoint field borrows and
            // would need the value threaded through three signatures and three call sites for the same
            // 7 bytes. Sheddable, so it can never push the record over the publish cliff.
            // Read through the ACCESSORS, not the raw fields. #381 moved the gate decision out of
            // `main` into `crown_may_self_install`, which left `leaf_ota_pending()` with no callers
            // — and a `sog` digit built from raw fields could then drift from the gate it claims to
            // explain without anything noticing. Same accessors, same answer, and the dead-code
            // warning stops being a thing to silence.
            let sog = (self.leaf_ota_pending() as u8)
                | ((self.leaf_installs_outstanding() as u8) << 1)
                | ((self.install_requested as u8) << 2)
                | ((self.leaf_veto_expired() as u8) << 3);
            // Hex since #381's bit 3 took the value past 7; 0-f is still ONE character, so the
            // field's width (and its place in the #306 budget) is unchanged.
            room_for(&mut rec, alloc::format!("|sog={:x}", sog));
            // #21/#56 CROWN-ONLY: the keyed-CFG relay cache as `<used>/<cap>:<dropped>`.
            //
            // This exists because the 2026-07-28 investigation added a drop counter and then could
            // not read it: `CfgCache::dropped()` had ZERO call sites, so the number was as invisible
            // as the `log::warn!` it was meant to replace (release images are serial-silent —
            // ESP_LOG is baked at build time). A counter with no readout is the same bug as no
            // counter, and the whole leaf control plane dying silently is exactly the failure it was
            // supposed to make answerable.
            //
            // `used == cap` means the next NEW dashboard control is discarded; a climbing `dropped`
            // means it already is. Those are the two states in which every HA control for a leaf
            // goes quietly dead, and both are now one field away.
            //
            // GATEWAY-ONLY on purpose: `cfg_cache` is a crown-side structure (a leaf reports 0/16:0,
            // saying nothing), and the LEAF record is the one already over the 232 B relay cap and
            // shedding real fields. Costing leaves zero bytes is what keeps this from making the
            // truncation everyone is already fighting any worse. Sheddable, so it can never push a
            // record over the publish cliff.
            if self.relay.is_gateway {
                room_for(
                    &mut rec,
                    alloc::format!(
                        "|cfgq={}/{}:{}",
                        self.cfg_cache.count(),
                        crate::net::wifi::CfgCache::cap(),
                        self.cfg_cache.dropped()
                    ),
                );
            }
            // #204: crown dead-downstream telemetry — <deaf-streak>:<reassoc-cycles>:<deaf_shed 0/1>.
            // Named `cdeaf` to NOT collide with the mesh-test-only `deaf=` (an ESP-NOW deaf-LIST count).
            room_for(
                &mut rec,
                alloc::format!(
                    "|cdeaf={}:{}:{}",
                    self.relay.crown_deaf_streak,
                    self.relay.reassoc_cycles,
                    self.relay.deaf_shed as u8
                ),
            );
            // #217 rung-3 coexist-channel health. `cc` is THREE-VALUED, and that is the fix:
            //   1 = associated and CO-CHANNEL (live AP channel == mesh channel) — healthy
            //   0 = associated and OFF-CHANNEL — act on this; a proven OTA blocker
            //   2 = NOT ASSOCIATED — nothing to say (a leaf, or a crown between associations)
            //
            // It used to be two-valued, with `unwrap_or(0)` folding "not associated" into the SAME
            // value as "off-channel" — two states whose correct responses are opposite: one means
            // re-channel the AP, the other means nothing is wrong. That was survivable only because
            // the field is truncated off every leaf record today; the moment a leaf's tail reaches
            // HA, every unassociated leaf would report `cc=0` and a reader would blame a healthy
            // crown, fleet-wide. An audit reproduced exactly that: a false OFF-CHANNEL that also
            // masked a genuine death-point and a perfect OTA.
            //
            // Three values in the same one character, so this costs ZERO bytes of a record that has
            // 51 B of proven slack — and it is strictly better for every EXISTING consumer: readers
            // testing `cc == 1` for healthy are unaffected, and readers testing `cc == 0` for
            // off-channel get FEWER false positives than before, never more. Numeric (not `?`) so no
            // parser has to learn a non-integer. luna's HA mismatch sensor already wanted a third
            // outcome for this exact reason.
            //
            // The principle is the one `apch=0` uses for absence, applied to ignorance: encode "I
            // cannot tell" in the VALUE, so a consumer can never mistake it for a verdict.
            const CC_OFF_CHANNEL: u8 = 0;
            const CC_CO_CHANNEL: u8 = 1;
            const CC_NOT_ASSOCIATED: u8 = 2;
            let cc = match crate::net::current_ap_info() {
                Some((ch, _, _)) if ch == ESP_NOW_FIXED_CHANNEL => CC_CO_CHANNEL,
                Some(_) => CC_OFF_CHANNEL,
                None => CC_NOT_ASSOCIATED,
            };
            // `degraded` = strand-guard latched off-channel (MQTT alive, OTA off). Unchanged: it is a
            // latch, so 0 genuinely means "not latched" on every board including a leaf.
            let degraded = u8::from(self.crown_state == crate::net::coexist::CrownState::Degraded);
            room_for(&mut rec, alloc::format!("|cc={}|degraded={}", cc, degraded));
            // #204: the crown's CURRENT AP association (channel:rssi:bssid) — the coexist
            // off-ch6-starvation evidence. Only meaningful while associated (a leaf is not), so
            // `current_ap_info` returns None off-association and the field is simply absent.
            if let Some((ap_ch, ap_rssi, b)) = crate::net::current_ap_info() {
                room_for(
                    &mut rec,
                    alloc::format!(
                        "|ap={}:{}:{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                        ap_ch, ap_rssi, b[0], b[1], b[2], b[3], b[4], b[5]
                    ),
                );
            }
            // #74 item 3: the APPLIED-config string for HA config-drift, ONLY when `main` populated it.
            // ASCII by construction (as_wire/to_wire/hex/F24).
            if e.cfg_len > 0 {
                if let Ok(cfg) = core::str::from_utf8(&e.cfg[..e.cfg_len as usize]) {
                    room_for(&mut rec, alloc::format!("|cfg={}", cfg));
                }
            }
            // #72: the io registry's bound-input press counters (io=<pin>:<count>,…).
            #[cfg(feature = "io")]
            if self.diag_io_len > 0 {
                if let Ok(io) = core::str::from_utf8(&self.diag_io[..self.diag_io_len]) {
                    room_for(&mut rec, alloc::format!("|io={}", io));
                }
            }
            // #13 MESH-TEST rig: deaf-list state. `mesh-test`-gated → a production record is
            // byte-identical without it.
            #[cfg(feature = "mesh-test")]
            {
                let deaf_n = self.deaf.iter().flatten().count();
                room_for(
                    &mut rec,
                    alloc::format!("|deaf={}|ddrops={}", deaf_n, self.diag.ddrops),
                );
            }
            // #278/#269 ELECT observability — the deliverable of the observe-only landing, and the
            // only way the canary roll can see it. `ESP_LOG` is baked at build time, so a release
            // image is serial-SILENT: the `WOULD follow …` line in `service` exists for a debug
            // build and is invisible on the fleet. If it is not in DIAG, it did not happen.
            //
            //   `elect=<epoch>c<ch>n<accepted>m<moves><mode>`   e.g. `elect=3c11n42m1o`
            //
            // `mode` is `a` on the announcing crown, `o` observe-only on a leaf, `f` following.
            // `m` is the number that matters: `n` only proves the 2 s beacon works (a leaf on the
            // wrong channel hears nothing at all, so in the steady state every leaf is co-channel
            // and every announcement is a `Confirmed`), whereas `m` counts announcements naming a
            // DIFFERENT channel — i.e. the crown's PRE-move burst being caught, which is the one
            // hard part of the design and the thing that must be measured before anything acts.
            //
            // Offered BEFORE the ledger, per the instruction that block's comment leaves for
            // exactly this case: a field added later must justify shedding after the ledger or be
            // appended before it. During a channel-migration roll this is the most operationally
            // urgent field in the record and the ledger is explicitly the least, so it goes ahead
            // of it — and behind every #204/#217 coexist field, which keep their priority.
            //
            // ⚠️ THIS FIELD CAN VANISH SILENTLY, and here the ambiguity is INVERTED — which is worse
            // than the #183 ledger case and is the reason it is spelled out separately. A missing
            // `lgt=` merely means "provenance unavailable". A missing `elect=` reads to a canary
            // watcher as "this board never heard the crown" — the exact opposite of the truth,
            // because absence means the record was over budget and this field was shed, NOT that
            // `n` is 0. The two states are indistinguishable from the field alone.
            //
            // Read `|shed=<n>`: present ⇒ n field(s) were dropped for budget and this was among the
            // first in line; absent ⇒ nothing was shed and `elect=`'s absence would be a genuine
            // bug. Never conclude "the announcement path is dead" from a missing key — that is a
            // conclusion the record cannot support, and on a roll it is the conclusion that would
            // stop a good migration.
            {
                let (ep, ch, mode) = if self.relay.is_gateway {
                    (self.elect_announcer.epoch(), self.elect_announcer.channel(), 'a')
                } else {
                    let d = self.elect_follower.decision();
                    (d.epoch, d.channel, if crate::net::election::FOLLOW_ENABLED { 'f' } else { 'o' })
                };
                room_for(
                    &mut rec,
                    alloc::format!(
                        "|elect={}c{}n{}m{}{}",
                        ep,
                        ch,
                        self.elect_follower.accepted(),
                        self.elect_follower.moves(),
                        mode
                    ),
                );
            }
            // ── #181 ledger readout: OFFERED LAST, therefore SHED FIRST. That ordering is a
            // deliberate priority call, not an accident of where the code was appended.
            //
            // `room_for` appends while the budget lasts, so append position IS shed priority: the
            // LAST field offered is the FIRST to disappear. The full order in this block is
            //
            //     sog → cfgq → cdeaf → cc/degraded → ap → cfg → io → [deaf] → lgt/lgn/lgok/lgk → lgan/…
            //     └──────────── survives longest ────────────┘        └─ shed first (this) ─┘
            //
            // and the ledger sits at the end because everything ahead of it is load-bearing for a
            // diagnosis that already cost real days: `cdeaf`/`cc`/`ap` are the crown-deaf and
            // co-channel signals behind the #204/#217 OTA-deafness root cause, and losing those to
            // make room for provenance would trade a fleet-blocking diagnostic for a nice-to-have.
            // Mesh-ledger observability is the newest and least operationally urgent field in the
            // record; if exactly one thing must go, it is this. Anything added later must justify
            // being shed AFTER the ledger, or be appended before it.
            //
            // ⚠️ THESE FIELDS CAN VANISH SILENTLY. A DIAG record with no `lgt=` does NOT mean the
            // ledger is inactive — the chain is appended unconditionally above, so it is running
            // whether or not it is reported. Read `|shed=<n>`: present ⇒ n field(s) were dropped for
            // budget and the ledger was first in line; absent ⇒ nothing was shed and the record is
            // complete. Do not infer ledger state from the absence of these keys (the same
            // absence-is-ambiguous trap `cc=` is three-valued to avoid).
            //
            // `lgok=0` is the value worth alerting on: this node's own chain failed to self-verify.
            room_for(&mut rec, lg_core);
            if let Some(lg) = lg_crown {
                room_for(&mut rec, lg);
            }
        }
        // Loud, and it costs 6 B of the budget it is reporting on — worth it: a reader that cannot see
        // a field must be able to tell it was SHED rather than never sent. Absent when nothing was shed,
        // so a healthy record is byte-identical to one from a build without this guard.
        if shed > 0 {
            rec.push_str(&alloc::format!("|shed={}", shed));
            log::warn!(
                "smol #74: DIAG record over budget — {} field(s) shed to keep it publishable ({} of {} B used)",
                shed,
                rec.len(),
                DIAG_BUDGET
            );
        }
        rec
    }

    /// #40 #3: broadcast this LEAF's OTA RX-diag beacon (`LDBG` = id + heard/verdict/sent) so a
    /// relaying gateway captures `on_meta`'s verdict LIVE (folded into `…/ota/relaydiag`). `main`
    /// gates the call on `!is_gateway` + the ~2 s HELLO cadence. Payload is fixed-width binary.
    /// `espnow`-scoped: the `LDBG` frame + `ota_leaf` self-report only exist in the mesh build.
    #[cfg(feature = "espnow")]
    pub fn broadcast_ldbg(&mut self, heard: u16, verdict: u8, sent: u16) {
        let ch = self.current_channel(); // #3b: 0 = scanning/unlocked, else the locked channel
        let mut msg = [0u8; crate::ota_mesh::LDBG_FRAME_LEN];
        let base = encode_id_frame(crate::ota_mesh::LDBG_PREFIX, self.id, &mut msg);
        msg[base..base + 2].copy_from_slice(&heard.to_le_bytes());
        msg[base + 2] = verdict;
        msg[base + 3..base + 5].copy_from_slice(&sent.to_le_bytes());
        msg[base + 5] = ch;
        self.send_to(&BROADCAST_ADDRESS, &msg[..base + 6]);
    }

    /// #21 leaf-relay: GATEWAY-only. Broadcast one `SMOLv1 CFG` per CACHED leaf
    /// config (skipping the gateway's OWN id — it self-applies via the credentialed
    /// MQTT path). Single-hop (leaves never re-broadcast → no flood/loop). No-op on a
    /// leaf or an empty cache. `main` gates the call on `is_gateway` + the ~10 s tick,
    /// mirroring the BATT/GRID re-broadcast cadence; edge-trigger on the leaf side
    /// makes the periodic resend idempotent (never yanks a user off their screen).
    pub fn broadcast_cached_configs(&mut self) {
        if !self.relay.is_gateway {
            return;
        }
        let own = self.id;
        let count = self.cfg_cache.count();
        // #21/#56 ANTI-STARVATION: emit a BOUNDED, ROTATING window of the cache instead of
        // walking it from index 0 every tick.
        //
        // The old loop sent every entry from slot 0 back-to-back on each ~10 s tick. `CfgCache`
        // is APPEND-ordered and never reorders, so a config published today is always the LAST
        // frame of the burst — and whatever truncates a long unspaced ESP-NOW burst (each
        // `send_to` blocks on `waiter.wait()`, and the crown time-shares the radio with its STA
        // association) truncated the SAME tail entries every tick, forever. On the live fleet
        // the head of that burst was entries for node ids 7 and 9, which are not boards any
        // more, so the wasted slots were also the invisible ones.
        //
        // With a cursor, coverage is guaranteed even if only the first frame of a tick ever
        // reaches the air: every slot is visited within `ticks_to_cover(count)` ticks. That
        // turns "these particular configs never arrive" into "every config arrives within a
        // bounded delay", which is the property the leaf's edge-triggered, idempotent apply
        // was always written to assume.
        // A PRIMING tick (fresh crown after a handover, or a control just added) sweeps the whole
        // cache; steady-state ticks emit CFG_RELAY_PER_TICK. The buffer is sized for the larger.
        let mut slots = [0usize; crate::net::cfgsched::CFG_RELAY_MAX_BURST];
        let n = self.cfg_relay_cursor.take(count, &mut slots);
        for &i in slots.iter().take(n) {
            // Copy the entry out to release the `cfg_cache` borrow before the
            // `&mut self` broadcast_config call (disjoint-borrow discipline).
            let mut vbuf = [0u8; crate::net::wifi::CFG_VALUE_MAX];
            let (id, key, vlen) = match self.cfg_cache.entry(i) {
                Some((id, key, v)) => {
                    let l = v.len();
                    vbuf[..l].copy_from_slice(v);
                    (id, key, l)
                }
                None => continue,
            };
            if id == own {
                continue;
            }
            self.broadcast_config(id, key, &vbuf[..vlen]);
        }
    }

    /// #21/#56 leaf-relay: take the buffered inbound value for config channel `key` that
    /// targeted us (if any), clearing it. `None` if nothing pending or this build doesn't
    /// apply `key`. Twin of [`take_batt_offer`]; for the screen key `main` runs the bytes
    /// through `parse_default_screen` and edge-trigger-applies the result.
    ///
    /// [`take_batt_offer`]: RadioManager::take_batt_offer
    pub fn take_cfg_offer(&mut self, key: u8) -> Option<CfgOffer> {
        self.cfg.take(key)
    }

    /// #25 WLED: broadcast one WiZmote button over ESP-NOW on the CURRENT channel.
    /// Mirror of [`broadcast_batt`]: build the fixed 13-B frame → `send_to(&
    /// BROADCAST_ADDRESS, ..)` (fire-and-forget, exactly like BATT/TIME; the
    /// underlying `esp_now.send` result is already discarded). `wled_seq` wraps
    /// (reboot-to-0 panic-safe). The WLED controller acts only on frames from its
    /// linked-remote MAC, so this broadcast is harmless to other boards.
    #[cfg(feature = "wled")]
    pub fn broadcast_wled_button(&mut self, btn: crate::net::wled::WledButton, bat_level: u8) {
        let frame = crate::net::wled::encode_wizmote(btn, self.wled_seq, bat_level);
        self.wled_seq = self.wled_seq.wrapping_add(1);
        self.send_to(&BROADCAST_ADDRESS, &frame);
    }

    /// Broadcast one MMO-snake state frame (issue #5). 18 B; `main` calls this
    /// on the per-id phase-jittered 200 ms schedule while MeshSnake is active.
    pub fn broadcast_snk(&mut self, f: &SnkFrame) {
        let mut msg = [0u8; 24];
        if let Some(len) = snake_core::encode_snk(f, &mut msg) {
            self.send_to(&BROADCAST_ADDRESS, &msg[..len]);
        }
    }

    /// Drain one buffered MMO-snake frame (oldest first), or `None` if empty.
    /// `main` loops this each subtick into `MeshSnake::ingest`.
    pub fn take_snk(&mut self) -> Option<SnkFrame> {
        self.snk.pop()
    }

    // =====================================================================
    // #57 Mesh Familiar — the always-on creature, ticked from main's background
    // block. This module buffers/broadcasts; the LIVING happens in `FamState`.
    // =====================================================================

    /// Broadcast a FAM frame (heartbeat / handoff / call) — mirror of
    /// [`broadcast_snk`]: encode into a stack buffer, fire-and-forget to the
    /// broadcast address. `pub` so the Familiar plugin's CALL path can send too.
    pub fn broadcast_fam(&mut self, f: &FamFrame) {
        let mut msg = [0u8; FAM_FRAME_LEN];
        if let Some(len) = encode_fam(f, &mut msg) {
            self.send_to(&BROADCAST_ADDRESS, &msg[..len]);
        }
    }

    /// #57 the ALWAYS-ON familiar tick (called every main loop, all screens): drain
    /// inbound FAM frames into the state machine, then run the holder / heartbeat /
    /// arbitration / migration / orphan-takeover step and broadcast any resulting
    /// frame. The pet keeps living regardless of which screen is on top.
    pub fn fam_tick(&mut self, now_ms: u64, unix_now: u32) {
        // Ingest everything `service()` buffered this subtick (+ its RX RSSI).
        while let Some((f, rssi)) = self.fam_inbox.pop() {
            self.fam.ingest(&f, rssi, now_ms, unix_now);
        }
        // Elect / beat / migrate from the LIVE roster (RSSI-desc). `view` returns an
        // owned `Copy` snapshot, so `fam` + `broadcast_fam` borrow cleanly after it.
        let roster = self.roster.view(now_ms);
        if let Some(frame) = self.fam.tick(&roster, now_ms, unix_now) {
            self.broadcast_fam(&frame);
        }
    }

    /// #57 a `Copy` render snapshot for the Familiar plugin (no live borrow).
    pub fn fam_view(&self, now_ms: u64) -> crate::familiar::FamView {
        self.fam.view(now_ms)
    }

    /// #57 are WE the current holder? (holder → FEED on tap; else → CALL.)
    pub fn fam_is_holder(&self) -> bool {
        self.fam.is_holder()
    }

    /// #57 FEED the creature (holder BOOT tap) — resets hunger + a happy wiggle
    /// propagates on the next heartbeat.
    pub fn fam_feed(&mut self, unix_now: u32) {
        self.fam.feed(unix_now);
    }

    /// #57 build a CALL frame (non-holder BOOT tap) — the plugin broadcasts it to
    /// bias the holder's wander toward this node. `None` if no familiar is known.
    pub fn fam_call_frame(&self) -> Option<FamFrame> {
        self.fam.call_frame()
    }

    /// Take the freshest buffered peer TIME offer, clearing it so a later call
    /// only sees offers that arrive afterward. Returns `(peer_unix,
    /// peer_synced_at, peer_id)`; `main` decides via `should_adopt` whether to
    /// re-anchor, and records `peer_id` as the adoption source (Bench own-status).
    pub fn take_time_offer(&mut self) -> Option<(u32, u32, u8)> {
        if self.time.have {
            self.time.have = false;
            Some((self.time.best_unix, self.time.best_synced_at, self.time.best_id))
        } else {
            None
        }
    }

    /// Snapshot the per-peer roster for the Bench mesh-view (issue #8): fresh
    /// peers, strongest-RSSI first, as a `Copy` view (no live borrow). Read-only
    /// w.r.t. the LED (which still reads only `PeerTracker`).
    pub fn roster(&self, now: u64) -> RosterView {
        self.roster.view(now)
    }

    /// Our own relay role, decided at boot (associated to an AP → gateway, else
    /// leaf). Bench shows this as `GATE`/`LEAF` on its own-status line — own role
    /// only, since a peer's role is never on the wire (bench-mesh-view-spec §3).
    pub fn is_gateway(&self) -> bool {
        self.relay.is_gateway
    }

    /// #gateway-election: set the all-nodes-WiFi DEBUG flag (applied by `main` from the relayed /
    /// gateway-own `A` config, `take_cfg_offer(CFG_KEY_WIFI_ALL)`). When true, THIS node does its own
    /// periodic WiFi bursts even as a leaf (`relay_ready_to_flush` / `flush_telemetry` ungate) and may
    /// self-fetch OTA; the debug flush claim-SUPPRESSES so it never perturbs the crown election.
    pub fn set_debug_wifi_all(&mut self, on: bool) {
        // #548: a relayed CFG `A=1` must not turn the Tapstone gateway's WiFi on.
        #[cfg(feature = "tapstone-gw")]
        let on = {
            if on {
                log::info!("smol #548: all-nodes-WiFi debug ignored on the tapstone gateway");
            }
            false
        };
        if self.debug_wifi_all != on {
            log::info!("smol #gateway-election: all-nodes-WiFi debug -> {}", on);
        }
        self.debug_wifi_all = on;
    }

    /// #27/#29: this node's current ESP-NOW channel for the peers + MC publish. Leaf = its
    /// locked scan channel (`CANDIDATES[scan_idx]` while `scan_locked`), else 0 (scanning);
    /// gateway = its `learned_channel` (#29 — the channel `rx_control` last saw a frame on;
    /// 0 until the first frame). `0` ⇒ advisory-only: HA/leaves treat the `<ch>` field as absent
    /// and fall back (no roam-flag / HELLO-scan), so this never ships a false positive.
    fn current_channel(&self) -> u8 {
        if self.relay.is_gateway {
            self.learned_channel // #29: real gateway channel from rx_control (0 until learned)
        } else if !self.scan_locked {
            0
        } else {
            // #278: reads the SAME plan `leaf_scan_tick` hops. This used to be a second `[1, 6, 11]`
            // literal held in agreement by a `// must match the scan plan above` comment — a prose
            // contract between two constants, which is the shape that rots. There is now one plan
            // and nothing to keep true.
            let (plan, plan_len) = self.scan_plan();
            if plan_len == 0 {
                0 // advisory-only field; 0 means "absent" to every consumer
            } else {
                plan[self.scan_idx % plan_len]
            }
        }
    }

    /// #27: serialize the #8 roster into `out` as the retained `smol/<id>/peers`
    /// payload — `PEERS|<role>|<ch>|id,rssi,age,ch,flags;…` — and return the byte
    /// length. GATEWAY-primary (the hub hears every leaf + flushes ~30 s); a leaf
    /// passes an empty slice in v1. Total/panic-free: a bounded [`SliceWriter`]
    /// (writes truncate, never panic) + integer formatting only — no
    /// `unwrap`/index-on-external/alloc. Peers emit in the roster's RSSI-desc order,
    /// so a full buffer keeps the STRONGEST; a peer that wouldn't fit is dropped at a
    /// clean `;` boundary and the dropped count is logged (no silent truncation —
    /// per the no-silent-cap rule). Only `id_known` peers emit (HA needs an id to
    /// place a node). `flags` = bit0 `connected` | bit1 `has_mesh_time`.
    pub fn serialize_peers(&self, now: u64, out: &mut [u8]) -> usize {
        use core::fmt::Write as _;
        let view = self.roster(now);
        let ch = self.current_channel();
        let role = if self.relay.is_gateway { 'G' } else { 'L' };
        let mut w = SliceWriter { buf: out, len: 0, overflow: false };
        let _ = write!(w, "PEERS|{}|{}|", role, ch);
        let mut dropped = 0u32;
        let mut emitted = 0usize;
        for i in 0..view.count {
            let p = view.nodes[i];
            if !p.id_known {
                continue; // no id ⇒ HA can't place it; skip (never emit an unknown id)
            }
            // luna #4: the roster is keyed by MAC, so ONE board heard under two MACs (a
            // re-provision, a fresh MAC after a reflash) appears twice — `smol/50/peers` listed id51
            // as both `51,211,…` and `51,208,…`. Emit each id ONCE, keeping the STRONGEST entry: the
            // duplicate is the same physical board, and the stronger reading is the live one. Skip
            // this entry if another with the same id beats it; the index tie-break keeps the choice
            // total and stable (never emit both, never emit neither). O(n²) over ≤16 slots.
            let beaten = (0..view.count).any(|j| {
                let q = view.nodes[j];
                j != i
                    && q.id_known
                    && q.id == p.id
                    && (q.rssi > p.rssi || (q.rssi == p.rssi && j < i))
            });
            if beaten {
                continue;
            }
            let flags: u8 = (p.connected as u8) | ((p.has_mesh_time as u8) << 1);
            let sep = if emitted == 0 { "" } else { ";" };
            let start = w.len;
            let _ = write!(w, "{}{},{},{},{},{}", sep, p.id, p.rssi, p.age_s, ch, flags);
            if w.overflow {
                // Roll the partial peer back → clean boundary; a later (differently
                // sized) peer may still fit, so keep scanning rather than break.
                w.len = start;
                w.overflow = false;
                dropped += 1;
            } else {
                emitted += 1;
            }
        }
        if dropped > 0 {
            log::info!("smol: #27 peers publish truncated — dropped {} weakest peer(s)", dropped);
        }
        w.len
    }

    // --- Relay bridge (see the "Relay bridge" section) -----------------------

    /// Leaf only: is it time to emit a fresh telemetry message? Always false on a
    /// gateway (gateways relay leaves' telemetry, they don't originate RELAY).
    pub fn relay_emit_due(&self, now: u64) -> bool {
        !self.relay.is_gateway
            && (self.relay.last_emit_ms == 0
                || now.saturating_sub(self.relay.last_emit_ms) >= RELAY_EMIT_INTERVAL_MS)
    }

    /// #124: emit ONE fragment of OUR OWN uplink at the message's chosen framing.
    /// `hop <= 1` → plain `RELAY` (the byte-identical single-hop case AND the `H=1` un-latch probe);
    /// `hop > 1` → the fragment's plain `RELAY` frame WRAPPED in a `UP2` envelope (origin-stamped,
    /// hop-limited, forwarded by relays). Each wrapped fragment gets a FRESH per-origin envelope
    /// msgid (the flood-dedup key — distinct from the inner RELAY `msgid`, which stays the gateway's
    /// reassembly/RELAYACK2 key); a fresh env_msgid per (re)send means a retransmit is re-forwarded
    /// (the relay's seen-set doesn't suppress it — closing #13's single-relay retransmit gap). The
    /// inner + frame are built into LOCAL buffers before `send_to`, so no borrow of `self.relay` is
    /// held across the `&mut self` send.
    fn relay_send_frag(&mut self, msgid: u16, hop: u8, frag: u8, count: u8, off: usize, end: usize) {
        let mut fb = [0u8; ESP_NOW_MTU];
        let len = if hop <= 1 {
            encode_relay(self.id, msgid, frag, count, &self.relay.tx.buf[off..end], &mut fb)
        } else {
            // Build the inner plain RELAY, then wrap it in UP2 with a fresh envelope msgid.
            let mut inner = [0u8; 96]; // RELAY frame ≤ 27-byte header + RELAY_CHUNK(64) = 91
            let ilen =
                encode_relay(self.id, msgid, frag, count, &self.relay.tx.buf[off..end], &mut inner);
            let env_msgid = self.relay.up_env_msgid;
            self.relay.up_env_msgid = self.relay.up_env_msgid.wrapping_add(1);
            encode_up2(self.id, env_msgid, hop, &inner[..ilen], &mut fb)
        };
        self.send_to(&BROADCAST_ADDRESS, &fb[..len]);
    }

    /// #13 gateway: flood a RELAYACK2 back toward the stranded `target` origin (R1,
    /// table-free) at `MAX_HOP`, so a relay carries it the same distance the RELAY2 came.
    /// Broadcast (the origin isn't directly reachable — that's why it's stranded).
    fn flood_relayack2(&mut self, target: u8, msgid: u16, bitmap: u8) {
        let mut fb = [0u8; RELAYACK2_FRAME_MAX];
        let len = encode_relayack2(target, msgid, bitmap, crate::net::flood::MAX_HOP, &mut fb);
        self.send_to(&BROADCAST_ADDRESS, &fb[..len]);
    }

    /// Leaf only: fragment `telemetry` into RELAY frames and BROADCAST them all,
    /// staging the message for bounded retransmit. No-op on a gateway.
    pub fn relay_emit(&mut self, telemetry: &[u8], now: u64) {
        if self.relay.is_gateway {
            return;
        }
        // #13 P1 fix (deaf-list rig): the escalation streak must NOT depend solely on the
        // retry-exhaustion path. A totally-deaf gateway yields ZERO ACKs, and the retransmit loop
        // that feeds `on_relay_exhausted` can be starved — a stranded leaf is pinned in blocking
        // WiFi recovery bursts, and the 15 s emit re-stages `tries=1` before `relay_retransmit`
        // accumulates to `RELAY_MAX_TRIES` — so a fully-out-of-earshot leaf (the flagship case!)
        // never latched. Feed the streak at SUPERSESSION too: the message we're about to replace,
        // if still active with ZERO acks, went fully un-ACKed. Mutually exclusive with the
        // retry-exhaustion feed (which clears `active`), so no double-count; a totally-silent
        // gateway now latches in ESCALATE_STREAK emit cycles (~45 s) regardless of retransmit timing.
        let was_latched = self.relay.latch.latched();
        if self.relay.tx.active && self.relay.tx.acked == 0 {
            self.relay.latch.on_relay_exhausted(false);
        }
        if !was_latched && self.relay.latch.latched() {
            log::info!(
                "smol #13: leaf escalated to multi-hop (UP2) — gateway unreachable, {} un-ACKed msgs",
                crate::net::flood::ESCALATE_STREAK
            );
        }
        let count = self.relay.stage_tx(telemetry, now);
        if count == 0 {
            return;
        }
        self.relay.last_emit_ms = now;
        // #13: pick this message's framing from the escalation latch. `downlink_up` = the
        // elected owner's HELLO is being heard DIRECTLY + fresh (Gate A: only probe back
        // toward single-hop when the downlink is demonstrably alive — else we KNOW we're
        // still stranded, so don't waste probe airtime). `should_probe` is a no-op unless
        // latched, so the non-escalated path emits plain `RELAY` (hop 1) = byte-identical.
        let downlink_up = self.owner_hello_seen
            && now.saturating_sub(self.last_owner_heard_ms) < RELAY_DOWNLINK_FRESH_MS;
        let is_probe = self.relay.latch.should_probe(downlink_up);
        let hop = self.relay.latch.origin_hop(is_probe);
        self.relay.tx.hop = hop;
        let (msgid, total_len) = (self.relay.tx.msgid, self.relay.tx.total_len);
        for frag in 0..count {
            let off = frag as usize * RELAY_CHUNK;
            let end = (off + RELAY_CHUNK).min(total_len);
            self.relay_send_frag(msgid, hop, frag, count, off, end);
        }
        log::info!(
            "smol: relay emit msgid {} ({} frag) hop {}{}",
            msgid,
            count,
            hop,
            if is_probe { " probe" } else { "" }
        );
    }

    /// Leaf only: retransmit the fragments still unacked, bounded to
    /// RELAY_MAX_TRIES. No-op once fully acked, out of tries, too soon since the
    /// last send, or on a gateway.
    pub fn relay_retransmit(&mut self, now: u64) {
        if self.relay.is_gateway || !self.relay.tx.active {
            return;
        }
        if all_received(self.relay.tx.acked, self.relay.tx.count) {
            self.relay.tx.active = false;
            return;
        }
        if self.relay.tx.tries >= RELAY_MAX_TRIES {
            // #13 escalation / un-latch hook: this message is out of tries.
            if self.relay.latch.latched() && self.relay.tx.hop <= 1 {
                // A latched leaf emitting at hop 1 was firing an un-latch PROBE — its failure
                // means the direct uplink is still down, so RESET the un-latch streak but stay
                // latched (multi-hop keeps carrying telemetry). Distinct from escalation.
                self.relay.latch.on_probe_miss();
            } else {
                // A normal emit out of tries: if the gateway ACKed NOTHING (acked == 0) it heard
                // nothing from us directly → latch multi-hop (`RELAY2` next emit). If it ACKed ≥ 1
                // frag (direct, or via the flooded RELAYACK2 once already multi-hop) we're heard,
                // just lossy → no escalation.
                self.relay.latch.on_relay_exhausted(self.relay.tx.acked != 0);
            }
            self.relay.tx.active = false; // give up — telemetry is loss-tolerant
            return;
        }
        if now.saturating_sub(self.relay.tx.last_ms) < RELAY_RETX_MS {
            return; // give the gateway time to ACK before resending
        }
        let (msgid, count, acked, total_len, hop) = (
            self.relay.tx.msgid,
            self.relay.tx.count,
            self.relay.tx.acked,
            self.relay.tx.total_len,
            self.relay.tx.hop,
        );
        for frag in 0..count {
            if acked & (1u8 << frag) != 0 {
                continue; // already confirmed
            }
            let off = frag as usize * RELAY_CHUNK;
            let end = (off + RELAY_CHUNK).min(total_len);
            // Retransmit on the SAME framing the message was originated with (`tx.hop`).
            self.relay_send_frag(msgid, hop, frag, count, off, end);
        }
        self.relay.tx.tries += 1;
        self.relay.tx.last_ms = now;
    }

    /// Gateway only: are there buffered messages due for a flush burst (queue full,
    /// or the flush interval has elapsed with a non-empty queue)?
    pub fn relay_ready_to_flush(&self, now: u64) -> bool {
        // #gateway-election all-nodes-WiFi DEBUG: normally only the crown flushes. When the debug flag
        // is set, a NON-gateway node also flushes on the interval (reads the broker + publishes its own
        // telemetry + can self-fetch OTA) — the debug flush claim-SUPPRESSES so it never claims the crown.
        if !self.relay.is_gateway && !self.debug_wifi_all {
            return false;
        }
        let pending = self.relay.queue.iter().filter(|q| q.used).count();
        // M-1 (oracle MEDIUM): an EMPTY queue STILL flushes on the interval so the
        // gateway's retained MC record keeps refreshing (seq++). Without this a
        // quiet-but-alive lower-id gateway (no leaf traffic) stops bumping seq → looks
        // STALE to a re-electing leaf → gets falsely taken over (reintroduced
        // split-brain). HELLO (~2 s) stays the primary liveness beacon; this only stops
        // the MC record from FALSELY freezing. In coexist the gateway is already
        // associated, so an idle flush is a sub-second MQTT session (soak-proven, no
        // mesh loss) and also heartbeats the gateway's own telemetry to HA. Interval
        // 30 s vs MC_STALE_MS 90 s = a 3x liveness margin.
        if pending == 0 {
            return self.relay.last_flush_ms == 0
                || now.saturating_sub(self.relay.last_flush_ms) >= RELAY_FLUSH_INTERVAL_MS;
        }
        // "Queue full → flush now" applies only when NOT in a failing streak
        // (finding 1a): once flushes are failing, the interval backoff must govern
        // even a full queue, or a dead AP causes back-to-back bursts again.
        // `last_flush_ms == 0` is the "never flushed yet" fast path.
        (self.relay.flush_fails == 0 && pending >= GATEWAY_QUEUE)
            || self.relay.last_flush_ms == 0
            || now.saturating_sub(self.relay.last_flush_ms) >= RELAY_FLUSH_INTERVAL_MS
    }

    /// Gateway only: run an **MQTT burst** — PUBLISH each buffered leaf message +
    /// the gateway's own telemetry to `smol/<id>/telemetry` (+ retained discovery),
    /// and receive the retained `smol/display/batt` downlink into `batt` — then
    /// return to ESP-NOW ch6. This EXERCISES the `switch(Mode::WifiSta)` arm. (v2:
    /// replaces the retired UDP-to-collector egress; see `wifi::run_mqtt_burst`.)
    ///
    /// SINGLE-RADIO / SINGLE-THREAD COST (honest): this BLOCKS the main loop for
    /// the whole burst — so the **display and button are frozen and the mesh is
    /// deaf on ch6**, not merely "mesh deaf". `tick` fast-blinks the LED throughout.
    /// The burst is hard-bounded by `RELAY_FLUSH_BUDGET` (~15 s — hardware-tuned in
    /// 652155b), so a FAILED flush (AP down) can no longer block for the 30 s NTP
    /// budget. A future non-blocking (cooperative/async) flush would remove the
    /// stall entirely; that redesign is deliberately deferred.
    ///
    /// On success the queue is cleared. On FAILURE it backs off a full flush
    /// interval (see the unconditional `last_flush_ms` below) and, past
    /// `FLUSH_FAILS_BEFORE_DROP`, sheds its oldest message so a dead-AP gateway
    /// drains and stops re-bursting. Returns whether the flush succeeded.
    /// #6 OTA: take a pending gated announce (surfaced by a boot/flush burst) for
    /// `main` to act on — the pull pattern mirroring `take_time_offer`.
    pub fn take_ota_offer(&mut self) -> Option<crate::ota::Announce> {
        self.ota_offer.take()
    }

    /// #21 node-manager: take a pending default-screen command (surfaced by a
    /// boot/flush burst) for `main` to apply — the pull pattern mirroring the others.
    pub fn take_config_offer(&mut self) -> Option<crate::app::DefaultScreen> {
        self.config_offer.take()
    }

    /// #33 HA Update entity: take (and clear) the one-shot install-command flag. `main`
    /// AND-gates the OTA fetch on this, so the native Install button is the sole trigger
    /// (unless `ota::OTA_AUTO_INSTALL` is set).
    pub fn take_install_request(&mut self) -> bool {
        core::mem::take(&mut self.install_requested)
    }

    /// #6 OTA: run the update burst for a gated announce — re-associate, stream the
    /// image to the inactive slot, verify, activate + reboot. Returns only on a
    /// non-activating outcome (a SUCCESS reboots inside the fetch). Mesh-deaf for the
    /// whole download (spec §6-R4) — driven by the caller's responsive/abortable tick.
    pub async fn run_ota_update(
        &mut self,
        announce: &crate::ota::Announce,
        tick: &mut dyn FnMut() -> bool,
        // #153: forwarded to the fetch so `main`'s tick can paint the OTA progress edge.
        progress: &core::cell::Cell<crate::ota::OtaProgress>,
    ) -> bool {
        log::info!("smol OTA: opening update burst (mesh deaf for the whole download)");
        let _ = self.switch(Mode::WifiSta);
        // #gateway-election LAYER 3 (fetch-quiet): mark the self-fetch active so this node's own
        // downlink re-flood is suppressed (see the Batt2/Grid2 service arms). A SUCCESS reboots inside
        // the fetch (flag reset by the reboot); both non-activating returns below clear it.
        self.ota_fetching = true;
        // #217 rung-2B: pre-fetch AP-quality gate. If the current AP is weak (rssi < -75 — the pcap
        // deaf-AP class that never ACKs response byte 0), steer to a stronger ch6 AP BEFORE the
        // fetch (run_ota_fetch's own assoc-wait absorbs the reconnect latency). BEST-EFFORT
        // reassoc-then-fetch, NOT a defer: run_ota_update's `false` return is a self-fetch FAILURE
        // that feeds the #195/#225 fail-cap, so a defer-as-failure would poison the cap. Cap-neutral
        // true-defer = rung-2D follow-up.
        // #217 rung-3: co-channel-FIRST pre-fetch gate. Off-channel (ap_ch != mesh — RSSI-
        // INDEPENDENT, the id5 ch1-vs-ch6 bug the rung-2 rssi gate missed) OR weak → co-channel-
        // prefer reassoc before the fetch; fold the outcome into the strand-guard.
        // #gateway-election reliability (issue 2): my_ap_channel can be transiently 0 here — the
        // switch(WifiSta) above just (re)issued connect() and the association may not have settled, so
        // a stale/0 channel would read as "off-channel" and trigger a NEEDLESS reassoc that scanned
        // away from a good AP and came back ap_ch=0 → OTA aborted. Only reassoc when the channel is
        // KNOWN (nonzero) and genuinely off-channel/weak; a 0 (unknown/settling) SKIPS the reassoc and
        // lets run_ota_fetch's own assoc-wait establish the strongest AP (SCAN_METHOD=1 → ch6).
        let ap_known = self.my_ap_channel != 0;
        let off_channel = ap_known && self.my_ap_channel != ESP_NOW_FIXED_CHANNEL;
        if ap_known && (off_channel || self.my_rssi_to_ap < CROWN_AP_RSSI_MIN) {
            log::warn!(
                "smol #217r3: pre-fetch off_ch={} rssi={} — co-channel-prefer reassoc",
                off_channel,
                self.my_rssi_to_ap
            );
            let decision = self.reassoc_ch6_prefer().await;
            self.note_crown_ap(decision);
        } else if !ap_known {
            log::info!(
                "smol #gateway-election: pre-fetch AP channel unknown (transient after switch) — skipping reassoc, letting the fetch's assoc-wait pick the strongest AP"
            );
        }
        // Strand-guard OTA-enable: attempt OTA ONLY as a healthy co-channel (Normal) crown. If no
        // co-channel AP is reachable (Degraded/Shed), SKIP the fetch CAP-NEUTRALLY (`true` = "not
        // attempted", NOT a self-fetch failure that would poison the #195/#225 fail-cap) and STAY
        // crown (never crownless). A fresh announce / arm re-check retries once co-channel returns.
        if !crate::net::coexist::ota_enabled(self.crown_state) {
            log::warn!(
                "smol #217r3: crown off-channel (state={:?}) — OTA skipped cap-neutrally, staying crown",
                self.crown_state
            );
            self.ota_fetching = false; // LAYER 3: fetch not attempted → clear the quiet flag
            return true;
        }
        let rng = self.rng;
        let mut fail: Option<(u32, u32, u32, u32, u32)> = None;
        let ok = {
            {
                // Self-OTA: activate-on-success (relay_mode = false; the slot out-param is
                // unused since a successful self-fetch reboots inside `activate`).
                crate::net::wifi::run_ota_fetch(
                    &mut self.controller, self.stack, rng, announce, tick, false, &mut None, &mut fail,
                    progress,
                    Some(self.id), // #188: live progress → smol/<self>/ota/progress (self-OTA)
                ).await
            }
        };
        // #139-followup: a SUCCESS reboots INSIDE the fetch (never returns here), so reaching this
        // with ok==false is a genuine self-fetch failure — buffer the (chunk_k, chunk_n, retries,
        // stalls) snapshot so the next gateway flush publishes it retained to smol/<id>/ota/diag.
        // Release images are serial-silent, so this retained record is the ONLY fleet-visible signal
        // of WHY a self-fetch died (the blindness that turned tonight's mid-body deaths into a
        // three-hour diagnosis). `id` avoids borrowing self across the field set.
        if !ok {
            if let Some(rec) = fail {
                self.ota_self_fail = Some(rec);
                // #217 rung-2C: the fetch SOCKET was RX-deaf (a bulk-deaf ota_fail stage) — a leg the
                // #204 got_mc detector is BLIND to (cdeaf stayed 0:0:0 through the pcap's fetch death,
                // so the ladder never escalated). Reassoc to a better AP NOW so the buffered retry
                // lands on a healthy link instead of re-dying on the same AP. DIRECT fetch-leg
                // sensing→action, no got_mc/flush dependency. espnow-gated: ota_fail_is_bulk_deaf is
                // espnow-only, and run_ota_update also compiles on the wifi-only tier.
                #[cfg(feature = "espnow")]
                if crate::net::wifi::ota_fail_is_bulk_deaf(rec.4) {
                    log::warn!(
                        "smol #217: fetch-leg deaf (ota_fail stage {}) — reassoc before retry",
                        rec.4
                    );
                    self.reassoc_ch6_prefer().await;
                }
            }
        }
        self.ota_fetching = false; // LAYER 3: self-fetch attempt done → lift the quiet flag
        ok
    }

    /// #195: record a FAILED self-fetch of `build` (called by `main` after `run_ota_update`
    /// returns `false` — a success reboots inside the fetch and never returns here). Build-scoped,
    /// saturating streak, mirroring the relay's `leaf_ota_retries` counting: a DIFFERENT build
    /// starts a fresh count (a new target deserves its own N attempts). RAM-only (reboot clears).
    pub fn note_self_ota_failed(&mut self, build: u32) {
        if build != self.self_ota_fail_build {
            self.self_ota_fail_build = build;
            self.self_ota_fail_streak = 1;
        } else {
            self.self_ota_fail_streak = self.self_ota_fail_streak.saturating_add(1);
        }
        log::info!(
            "smol #195: self-fetch fail streak {}/{} for build {}",
            self.self_ota_fail_streak, SELF_OTA_MAX_RETRIES, build
        );
    }

    /// #195: has the self-fetch of `build` hit its consecutive-failure cap? `main` skips the
    /// re-trigger while true, bounding the mesh-deaf hammer a broken-downstream crown otherwise
    /// sustains (#204). Build-scoped, so a NEW staged build (or a reboot) resumes it automatically.
    /// Deliberately does NOT clear the retained arm (#134: a gateway-local fetch failure says
    /// nothing about the image — a self-heal / post-shed relay / successor crown can still finish it).
    pub fn self_ota_fetch_capped(&self, build: u32) -> bool {
        build == self.self_ota_fail_build && self.self_ota_fail_streak >= SELF_OTA_MAX_RETRIES
    }

    /// #40: record a leaf-OTA attempt's outcome (called by `main` after `run_leaf_ota_relay`,
    /// or with `MacUnknown` when the MAC wasn't in the roster). Decides whether to CLEAR the
    /// retained install (terminal — the leaf installed or rolled back — or the transient-retry
    /// cap is hit) vs LEAVE it retained to retry (mac-unknown / fetch / relay / timeout). The
    /// phase is published to `smol/<leaf>/ota/diag` on the next burst (headless observability).
    /// #237: `source_id` is the serve SOURCE — 0 = the gateway/crown (a #40 seed fetch or a
    /// fallback), else the peer HOLDER id that served this leaf — surfaced on `ota/diag` as `src=`.
    pub fn record_leaf_ota(
        &mut self,
        leaf_id: u8,
        outcome: crate::ota_mesh::LeafOtaOutcome,
        source_id: u8,
    ) {
        // #134 clear/retry policy — THREE cases, not two:
        //  1. terminal (leaf DEFINITIVELY acted: installed / rolled-back / id-mismatch) → CLEAR,
        //     reset both counters.
        //  2. PRE-RELAY transient (`FetchFailed`/`MacUnknown` — `!reached_leaf()`): the feed NEVER
        //     handed off to the leaf, so this is GATEWAY-LOCAL and says nothing about the leaf/image.
        //     NEVER clear — the retained install must survive for the next attempt or the NEXT CROWN
        //     (crown-portable per #111). Only count it, for the ota/diag retry number. THIS is the
        //     #134 fix: previously a fetch-broken crown (e.g. unicast-deaf) burned the order after
        //     LEAF_OTA_MAX_RETRIES fetch-fails, destroying an install a healthy successor would finish.
        //  3. POST-HANDOFF transient (`RelayFailed`/`Timeout`/`Aborted` — the image DID reach the
        //     leaf): the DOOMED-image backstop → bounded retries, then CLEAR so a bad image can't
        //     re-arm forever.
        let (clear, retry_n) = if outcome.is_terminal() {
            self.leaf_ota_retries = 0;
            self.leaf_ota_fetch_retries = 0;
            (true, 0)
        } else if !outcome.reached_leaf() {
            self.leaf_ota_fetch_retries = self.leaf_ota_fetch_retries.saturating_add(1);
            (false, self.leaf_ota_fetch_retries)
        } else {
            // #381: a relay that REACHED the leaf proves the crown's relay path is working right
            // now, so the pre-relay stall count is stale — reset it. `leaf_ota_fetch_retries` is a
            // single counter shared across leaves and it releases a single shared gate, so without
            // this a stale count from deaf leaf A would read as "stalled" while a healthy relay to
            // leaf B was mid-flight, and the crown would reboot into its own install underneath it.
            // With it, the counter means "consecutive pre-relay failures with NO successful handoff
            // in between" — which is the only condition under which holding the crown buys nothing.
            self.leaf_ota_fetch_retries = 0;
            self.leaf_ota_retries = self.leaf_ota_retries.saturating_add(1);
            let n = self.leaf_ota_retries;
            let exhausted = self.leaf_ota_retries >= LEAF_OTA_MAX_RETRIES;
            if exhausted {
                self.leaf_ota_retries = 0;
            }
            (exhausted, n)
        };
        log::info!(
            "smol #40/#134: leaf id{} OTA phase={} (clear_install={}, reached_leaf={}, retry={})",
            leaf_id, outcome.as_str(), clear, outcome.reached_leaf(), retry_n
        );
        self.leaf_ota_diag = Some((leaf_id, outcome.as_str(), clear, retry_n, source_id));
        // #1 DECOUPLE: the relay session is done for this install iff we're clearing it
        // (terminal outcome or retry cap). While NOT cleared (transient retry) it stays
        // pending so the gateway keeps suppressing its own self-OTA until the leaf resolves.
        // #3: the sticky MAC is likewise session-scoped — drop it on the same terminal edge so
        // a FUTURE install re-learns the (possibly re-homed) leaf from a live roster hit.
        if clear {
            self.leaf_ota_pending = false;
            self.leaf_ota_mac = None;
        }
    }

    /// #40 #1: mark that a leaf-OTA relay has been armed (called by `main` when it takes an
    /// armed `leaf_ota`). Suppresses the gateway's own self-OTA until the relay resolves.
    pub fn note_leaf_ota_armed(&mut self) {
        self.leaf_ota_pending = true;
    }

    /// #40 #1: is a leaf-OTA relay pending/in-flight? `main` gates the gateway's self-OTA
    /// (`do_install`) on `!leaf_ota_pending()` so a relay is never interrupted.
    pub fn leaf_ota_pending(&self) -> bool {
        self.leaf_ota_pending
    }

    /// #381: may the crown run its OWN pending install? The whole `do_install` gate, in one call,
    /// decided by the pure [`crate::net::otagate`] policy (host-tested by
    /// `experiments/381_gate_verify`).
    ///
    /// Supersedes `main` AND-ing `!leaf_ota_pending() && !leaf_installs_outstanding()` inline. Both
    /// accessors are kept — they still feed the `sog=` DIAG digit — but the DECISION now lives in
    /// one place, because the bug this fixes was that a permanently-deaf leaf pinned both gates on
    /// forever and the crown's skip was indistinguishable from being up to date.
    pub fn crown_may_self_install(&self) -> bool {
        crate::net::otagate::crown_may_self_install(
            self.leaf_ota_pending,
            self.leaf_installs_outstanding,
            self.leaf_ota_fetch_retries,
        )
    }

    /// #381: has the armed leaf install lost its veto over the crown's self-OTA (i.e. did
    /// [`Self::crown_may_self_install`] return true *despite* a gate being set)? Read only for the
    /// `sog=` DIAG bit 3, so an operator seeing bits 0/1 set can tell "held" from "released".
    pub fn leaf_veto_expired(&self) -> bool {
        crate::net::otagate::leaf_veto_expired(self.leaf_ota_fetch_retries)
    }

    /// #3: is ANY leaf still holding a retained OTA install, as of the last TRUSTED gateway flush?
    /// `main` AND-gates the gateway's self-OTA on `!leaf_installs_outstanding()` too — not just the
    /// per-session `!leaf_ota_pending()` — so the gateway can't self-OTA in the gap between one
    /// leaf's terminal `record_leaf_ota` (which clears `leaf_ota_pending`) and the next flush
    /// surfacing the next leaf. Goes false only when a completed flush sees zero installs, i.e.
    /// every leaf is done → the gateway updates itself LAST.
    pub fn leaf_installs_outstanding(&self) -> bool {
        self.leaf_installs_outstanding
    }

    /// #237: take the crown-delegated serve accepted in the RX drain (if any). main.rs drives the
    /// blocking `run_leaf_ota_relay(HolderActiveSlot, …)` + emits the ODON. One-shot (cleared on take).
    #[cfg(feature = "espnow")]
    pub fn take_pending_serve(&mut self) -> Option<crate::ota_mesh::PendingServe> {
        self.pending_serve.take()
    }

    /// #237: send one crown↔holder ARBITRATION frame (`ODEL`/`ODON`) as a RAW ESP-NOW unicast.
    /// Deliberately NOT routed through [`Self::send_to`]: once #248 (v346) lands, `send_to` appends a
    /// 9-B group-MAC trailer on TX, but the OTA family (incl. these arbitration frames) is consumed
    /// by the parser BEFORE any RX verify-then-strip, so a trailer would corrupt the frame (190L
    /// review item 1). Registers the peer first (bounded-LRU evict if the HW table is full), then
    /// fires + waits for the TX callback so we don't overrun the single in-flight send slot.
    #[cfg(feature = "espnow")]
    pub fn send_arb_raw(&mut self, dst: [u8; 6], frame: &[u8]) {
        self.ensure_peer(dst, now_ms());
        match self.esp_now.send(&dst, frame) {
            Ok(waiter) => abandon_tx(waiter), // #397: see `abandon_tx`
            Err(e) => log::warn!("smol #237: arb-frame raw send failed: {:?}", e),
        }
    }

    /// #237 CROWN baton term (§5.3 split-brain): the crown stamps every `ODEL` with its election
    /// generation so a dethroned crown's stale delegation is refused at the holder (it rejects a
    /// `term` older than the highest it has seen). Sourced from the MC election seq (`mc_seen_seq`),
    /// which advances each election → a newly-elected crown out-terms the old one. Low 16 bits (the
    /// wire `term` is `u16`; the guard needs only relative ordering within a roll).
    pub fn crown_term(&self) -> u16 {
        (self.mc_seen_seq & 0xFFFF) as u16
    }

    /// #237 CROWN baton source-pick (§8.2): the holder to DELEGATE the next serve to — the leaf this
    /// crown last confirmed healthy, IFF it is running the exact `want_build`, is not the `target`
    /// itself, and its MAC is resolvable (sticky). `None` ⇒ no baton (first target of a build, a
    /// build change, or the holder's MAC is unknown) ⇒ the caller SEEDS via the #40 gateway fetch.
    /// Reading the sticky MAC keeps the holder addressable across the minutes-long serve.
    pub fn baton_holder_for(&mut self, want_build: u32, target: u8) -> Option<(u8, [u8; 6])> {
        let (hid, hbuild) = self.last_confirmed_holder?;
        if hbuild != want_build || hid == target {
            return None;
        }
        let mac = self.mac_for_id_sticky(hid)?;
        Some((hid, mac))
    }

    /// #237 CROWN baton advance (§8.2): record `leaf_id` (now confirmed on `build`) as the source for
    /// the NEXT target. Called after a CONFIRMED serve — delegated OR seeded.
    pub fn note_confirmed_holder(&mut self, leaf_id: u8, build: u32) {
        self.last_confirmed_holder = Some((leaf_id, build));
    }

    /// #237 CROWN delegate-and-await (§8.2): delegate the serve of `leaf_id` to peer `holder`
    /// (confirmed running the target build) instead of a gateway WiFi bulk-fetch. Fires the `ODEL`
    /// — carrying the crown-staged `(M, sig)` — via RAW esp_now (NOT `send_to`: the #248 group-MAC
    /// trailer would corrupt the OTA family, 190L item 1), then AWAITS the holder's matching `ODON`
    /// within the serve deadline, keeping the UI + mesh alive (~1 Hz HELLO) throughout. Returns the
    /// reported `ServeResult` on a matching ODON, `Some(Aborted)` on a long-press, or `None` on a
    /// serve-deadline timeout / un-encodable manifest. THE CALLER FALLS BACK to the #40 gateway
    /// fetch on `None` OR any non-`Ok` — the UNCONDITIONAL safety floor. BLOCKS for minutes like
    /// `run_leaf_ota_relay`, so it runs from main.rs's loop, never the RX drain.
    pub fn run_crown_delegate(
        &mut self,
        holder_id: u8,
        holder_mac: [u8; 6],
        leaf_id: u8,
        announce: &crate::ota::Announce,
        term: u16,
        tick: &mut dyn FnMut() -> bool,
    ) -> Option<crate::ota_mesh::ServeResult> {
        use crate::ota_mesh as om;
        // session mirrors the OTAM discriminator the holder emits (build & 0xFFFF), so the crown↔
        // holder ODON correlates 1:1 with the leaf-facing session.
        let session: u16 = (announce.build & 0xFFFF) as u16;
        let mut odel = [0u8; om::ODEL_FRAME_MAX];
        let Some(n) = om::encode_odel(
            leaf_id,
            announce.build,
            session,
            term,
            announce.signed_msg(),
            announce.sig(),
            &mut odel,
        ) else {
            log::error!(
                "smol #237: crown could not encode ODEL for build {} (M too large?) — falling back",
                announce.build
            );
            return None;
        };
        let _ = self.switch(Mode::EspNow);
        self.ensure_peer(holder_mac, now_ms());
        // Opening BURST: fire a few ODELs so the holder catches one before it goes serve-busy
        // (mesh-deaf). Once accepted it single-sessions + ignores dups; a fast failure ODON
        // short-circuits the burst.
        const ODEL_BURST: u8 = 6;
        const ODEL_GAP_MS: u64 = 200;
        for _ in 0..ODEL_BURST {
            if tick() {
                return Some(om::ServeResult::Aborted);
            }
            let _ = self.esp_now.set_channel(ESP_NOW_FIXED_CHANNEL);
            self.send_arb_raw(holder_mac, &odel[..n]);
            let gap = now_ms() + ODEL_GAP_MS;
            while now_ms() < gap {
                if let Some(res) = self.poll_odon(holder_mac, leaf_id, session) {
                    return Some(res);
                }
            }
        }
        // AWAIT the ODON. The holder's serve ALWAYS ends with an ODON (OK or a failure code); the
        // only no-ODON case is holder death → the deadline backstops it → fall back. Keep a ~1 Hz
        // HELLO so leaves don't re-elect while the crown waits (same posture as the #40 confirm).
        let deadline = now_ms() + CROWN_DELEGATE_DEADLINE_MS;
        let mut last_hello_ms = 0u64;
        while now_ms() < deadline {
            if tick() {
                return Some(om::ServeResult::Aborted);
            }
            let t = now_ms();
            if t.saturating_sub(last_hello_ms) >= 1000 {
                let _ = self.esp_now.set_channel(ESP_NOW_FIXED_CHANNEL);
                self.broadcast_hello();
                last_hello_ms = t;
            }
            if let Some(res) = self.poll_odon(holder_mac, leaf_id, session) {
                log::info!(
                    "smol #237: crown got ODON id{} build {} → {:?}",
                    leaf_id, announce.build, res
                );
                return Some(res);
            }
        }
        log::warn!(
            "smol #237: crown DELEGATE serve-deadline elapsed (no ODON from holder id{}) — falling back to #40",
            holder_id
        );
        None
    }

    /// #237: one bounded RX drain step for [`Self::run_crown_delegate`] — return a `ServeResult`
    /// iff a matching `ODON` (from `holder_mac`, for `(leaf_id, session)`) is queued. Non-matching
    /// frames are discarded (same direct-drain posture as the #40 relay). Bounded so it never
    /// stalls the caller's tick.
    fn poll_odon(
        &mut self,
        holder_mac: [u8; 6],
        leaf_id: u8,
        session: u16,
    ) -> Option<crate::ota_mesh::ServeResult> {
        use crate::ota_mesh as om;
        for _ in 0..8 {
            let recv = self.esp_now.receive()?;
            if recv.info.src_address != holder_mac {
                continue;
            }
            if let Some(om::ArbFrame::Odon { target, session: s, result, .. }) =
                om::parse_arb_frame(recv.data())
            {
                if target == leaf_id && s == session {
                    return Some(result);
                }
            }
        }
        None
    }

    /// #40 GATEWAY leaf-mesh-OTA orchestration (§B4). Fetch the staged image (WiFi) into
    /// THIS gateway's inactive slot → relay it over ESP-NOW to ONE leaf (windowed-NAK) →
    /// watch for the leaf's Tier-2 STAT reappearance at the NEW build. CANARY-ONE-LEAF:
    /// targets exactly `leaf_mac`; there is NO broadcast image push. Blocking + mesh-
    /// degrading for its duration (WiFi fetch then ESP-NOW relay — never concurrent, §D#1);
    /// the UI-alive `tick` runs throughout and latches a long-press ABORT. Returns the
    /// outcome for the HA `smol/<leaf>/ota/state` publish. No-op on a non-gateway.
    pub async fn run_leaf_ota_relay(
        &mut self,
        source: crate::ota_mesh::ServeSource,
        leaf_id: u8,
        leaf_mac: [u8; 6],
        announce: &crate::ota::Announce,
        tick: &mut dyn FnMut() -> bool,
        // #153: written during the fetch (bytes) then the ESP-NOW push (chunks) so `main`'s
        // relay tick can paint the 1-px bottom progress edge over the frozen app frame.
        progress: &core::cell::Cell<crate::ota::OtaProgress>,
    ) -> crate::ota_mesh::LeafOtaOutcome {
        use crate::ota_mesh::{
            self as om, LeafOtaOutcome, CHUNK_PAYLOAD, WINDOW_BYTES, WINDOW_CHUNKS,
        };
        use esp_bootloader_esp_idf::partitions::AppPartitionSubType as Slot;
        // #237: a GATEWAY-fetch serve needs the crown role (it does the WiFi fetch); a HOLDER
        // active-slot serve is authorized by the crown's ODEL (term/session + serve-time
        // readback-sha verified by the caller), so it does NOT require is_gateway.
        if matches!(source, om::ServeSource::GatewayFetch) && !self.relay.is_gateway {
            return LeafOtaOutcome::RelayFailed;
        }
        let size = announce.size;
        let total = om::total_chunks(size);
        // Session discriminator (retry/concurrency): low 16 bits of the monotonic build.
        let session: u16 = (announce.build & 0xFFFF) as u16;
        log::info!(
            "smol #40: RELAY start → leaf id{} build {} ({} B, {} chunks)",
            leaf_id, announce.build, size, total
        );

        // --- #3b PRE-FETCH ARM (the AP-independent fix) ---------------------------------------
        // Broadcast the OTAM to the leaf WHILE IT'S STILL RECEPTIVE ON ch6 — BEFORE the WiFi fetch
        // takes the radio off-channel for minutes. At this point the leaf has only been
        // gateway-silent for the just-finished flush (~seconds), so it's hopping [1,6,11] but
        // still ONLINE (not yet the prolonged-re-election OFFLINE we saw post-fetch). The instant
        // it catches an OTAM on a ch6 dwell it (a) locks ch6 via `handle_ota_frame` and (b) arms
        // its session → `ota_leaf.is_active()` then PINS it on ch6 through the whole fetch (no
        // scan, no re-election — see leaf_scan_tick + maybe_leaf_reelect gates). Post-fetch OTAD
        // lands on the still-locked leaf. (The post-fetch wake-burst failed because it chased an
        // ALREADY-scanning/offline leaf — canary leaf_ch=0. Arming pre-fetch stops the scan before
        // it starts.) Bounded; breaks early once the leaf's LDBG shows armed (verdict=1) or it NAKs.
        {
            let _ = self.switch(Mode::EspNow); // ch6 (the flush left us in WifiSta)
            let mut s = 0u16;
            while s < 40 {
                if !self.controller.is_connected() {
                    break;
                }
                let _ = block_on(self.controller.disconnect_async());
                s = s.saturating_add(1);
                if tick() {
                    return LeafOtaOutcome::Aborted;
                }
            }
            let _ = self.esp_now.set_channel(ESP_NOW_FIXED_CHANNEL);
            if !self.esp_now.peer_exists(&BROADCAST_ADDRESS) {
                let _ = self.esp_now.add_peer(PeerInfo {
                    interface: EspNowWifiInterface::Station,
                    peer_address: BROADCAST_ADDRESS,
                    lmk: None,
                    channel: None,
                    encrypt: false,
                });
            }
            let mut otam_pre = [0u8; om::OTAM_FRAME_MAX];
            if let Some(pre_len) = om::encode_otam(
                leaf_id, session, announce.signed_msg(), announce.sig(), &mut otam_pre,
            ) {
                const PREARM_MS: u64 = 15_000;
                const PREARM_GAP_MS: u64 = 120;
                let deadline = now_ms() + PREARM_MS;
                let mut last = 0u64;
                while now_ms() < deadline {
                    if tick() {
                        return LeafOtaOutcome::Aborted;
                    }
                    let t = now_ms();
                    if t.saturating_sub(last) >= PREARM_GAP_MS {
                        let _ = self.esp_now.set_channel(ESP_NOW_FIXED_CHANNEL);
                        // #397: this `let _ =` USED TO BE the worst of the five. Discarding the
                        // `Result<SendWaiter>` drops the waiter immediately, and `Drop` carries the
                        // SAME unbounded spin as `wait()` — so the site that reads as
                        // fire-and-forget was a hang, and no `waiter.wait()` grep would ever find
                        // it. Now the waiter is named and abandoned explicitly.
                        if let Ok(waiter) = self.esp_now.send(&BROADCAST_ADDRESS, &otam_pre[..pre_len]) {
                            abandon_tx(waiter);
                        }
                        last = t;
                    }
                    if let Some(recv) = self.esp_now.receive() {
                        if recv.info.src_address == leaf_mac {
                            let armed = matches!(
                                om::parse_ldbg(recv.data(), leaf_id),
                                Some((_, 1, _, _))
                            ) || matches!(
                                om::parse_ota_frame(recv.data()),
                                Some(om::OtaFrame::Nak { .. })
                            );
                            if armed {
                                break; // leaf armed pre-fetch → its is_active hold now carries ch6
                            }
                        }
                    }
                }
                log::info!("smol #3b: pre-fetch arm burst done (leaf id{})", leaf_id);
            }
        }

        // --- SOURCE the image slot: #40 gateway FETCH (WiFi → inactive slot) OR #237 peer-serve
        // (read the build this holder is RUNNING from its ACTIVE slot — no WiFi, coexist-safe).
        // The RELAY machinery below is source-AGNOSTIC (it reads via `reader`), so peer-sourcing
        // only changes where these bytes come from.
        let slot = match source {
            om::ServeSource::GatewayFetch => {
                // CRITICAL: run_leaf_ota_relay is called IMMEDIATELY after flush_telemetry, which
                // leaves the radio in WifiSta. switch() is a NO-OP when already in-mode → it would
                // NOT issue a fresh connect(), but run_ota_fetch ASSUMES the caller's switch just
                // connect()'d (its contract). If the flush's association went stale, the fetch spins
                // its whole budget waiting for is_connected. So force a fresh association here:
                // EspNow (drop the stale link) → WifiSta (real connect), mirroring self-OTA.
                let _ = self.switch(Mode::EspNow);
                let _ = self.switch(Mode::WifiSta);
                let rng = self.rng;
                let mut staged: Option<Slot> = None;
                let fetched = {
                    crate::net::wifi::run_ota_fetch(
                        &mut self.controller, self.stack, rng, announce, tick, true, &mut staged, &mut None,
                        progress,
                        Some(leaf_id), // #188: live progress → smol/<leaf>/ota/progress (relay-fetch)
                    ).await
                };
                if fetched { staged } else { None }
            }
            om::ServeSource::HolderActiveSlot => {
                // #237: no WiFi fetch — the holder serves its RUNNING build from the ACTIVE slot.
                // The ODEL handler (caller) already verified term/session + ran verify_active_slot
                // against the manifest sha, so these bytes are the signed image the crown named.
                crate::ota::active_slot()
            }
        };
        let Some(slot) = slot else {
            log::error!("smol #237/#40: relay source slot unavailable — aborting (leaf untouched)");
            let _ = self.switch(Mode::EspNow);
            return LeafOtaOutcome::FetchFailed;
        };
        let Some(reader) = crate::ota::SlotReader::open(slot) else {
            log::error!("smol #40: relay slot-open failed — aborting");
            let _ = self.switch(Mode::EspNow);
            return LeafOtaOutcome::FetchFailed;
        };

        // --- RELAY (ESP-NOW) — windowed-NAK to the ONE leaf MAC. ---
        let _ = self.switch(Mode::EspNow);
        // #28: ensure the relay target is registered even when the HW peer table is full — evict
        // the least-valuable peer to make room (never this target: it is both `adding` and the
        // protected `leaf_ota_mac` sticky, nor the broadcast peer).
        self.ensure_peer(leaf_mac, now_ms());
        // #3b: DEFENSIVE — (re)add the broadcast peer in the relay ESP-NOW context. Normal HELLOs
        // egress without an explicit broadcast peer, but this send follows a WiFi fetch
        // (WifiSta→switch(EspNow)) which may have perturbed the peer table / TX state; a missing
        // broadcast peer makes `esp_now_send(ff:ff:…)` return NOT_FOUND → the OTAM never egresses
        // (candidate cause of leaf H0 with the gateway on-channel). The `otam_tx/otam_ok` diag
        // below proves whether the send now succeeds.
        if !self.esp_now.peer_exists(&BROADCAST_ADDRESS) {
            let _ = self.esp_now.add_peer(PeerInfo {
                interface: EspNowWifiInterface::Station,
                peer_address: BROADCAST_ADDRESS,
                lmk: None,
                channel: None,
                encrypt: false,
            });
        }
        // #3b CHANNEL FIX (the real one — canary 7708b20 proved otam_tx=17/17 egress OK, yet leaf
        // H0 with rx collapsed 10→2): the OTAM fires right after the WiFi FETCH. `switch(EspNow)`
        // above issued an ASYNC `disconnect()` + `set_channel(ch6)`, but while the STA is still
        // tearing down it HOLDS the AP's channel → the OTAM broadcast egresses on the AP channel,
        // not ch6, so the ch6 leaf never hears it. SPIN until the STA truly releases the PHY, THEN
        // pin ch6 (and re-pin right before each OTAM send below). `settle` (published) = how long
        // the STA held on — settle>0 confirms this WAS the off-channel egress.
        let mut settle: u16 = 0;
        while settle < 40 {
            if !self.controller.is_connected() {
                break;
            }
            let _ = block_on(self.controller.disconnect_async());
            settle = settle.saturating_add(1);
            if tick() {
                return LeafOtaOutcome::Aborted;
            }
        }
        let _ = self.esp_now.set_channel(ESP_NOW_FIXED_CHANNEL);
        let gwbuf = unsafe { &mut *core::ptr::addr_of_mut!(GW_OTA_WINDOW) };
        let mut otam = [0u8; om::OTAM_FRAME_MAX];
        let Some(otam_len) =
            om::encode_otam(leaf_id, session, announce.signed_msg(), announce.sig(), &mut otam)
        else {
            return LeafOtaOutcome::RelayFailed;
        };
        let mut otad = [0u8; om::OTAD_FRAME_MAX];

        // #3 RX-DIAG counters: rx_any = frames heard FROM this leaf during the relay windows;
        // otan_valid = valid advancing/NAK OTANs for the live session. Plus the leaf's own LDBG
        // self-report (heard/verdict/sent), captured live from its beacon; verdict 255 = none seen.
        // All stored into `leaf_relay_rx` at each terminal exit → published next flush (relaydiag).
        let mut rx_any: u16 = 0;
        let mut otan_valid: u16 = 0;
        let mut ldbg_heard: u16 = 0;
        let mut ldbg_verdict: u8 = 255;
        let mut ldbg_sent: u16 = 0;
        let mut ldbg_ch: u8 = 0; // #3b: leaf's channel at beacon time (0=scanning, 6=locked ch6)
        // #3b OTAM TX-diag: broadcast sends attempted vs returned-Ok (queued + TX-callback ok).
        let mut otam_tx: u16 = 0;
        let mut otam_ok: u16 = 0;
        // #397 STEP B2 / §3.2(ii): the THIRD counter. `otam_tx` counts attempts and `otam_ok`
        // counts PROVEN egress; this counts attempts whose outcome is not evidence either way —
        // a send that outlived TX_WAIT, or one whose success may have been a previous send's
        // completion (see TX_ABANDONED). Without it a timeout would have to be miscounted as a
        // failure, and `otam_ok=0 while otam_tx>0` would stop meaning what its doc comment says.
        let mut otam_to: u16 = 0;

        // #3b WAKE-BURST: the leaf lost the gateway during the off-ch6 fetch and is now hopping
        // [1,6,11] (on ch6 only ~⅓ of the time) and/or re-electing over WiFi — so a single OTAM
        // per window-0 round (spaced by the 800 ms OTAN wait) rarely coincides with the leaf's
        // brief ch6 dwell (canary: leaf H0). OPEN the relay with a DENSE OTAM flood: rebroadcast
        // the announce every ~120 ms for up to WAKE_MS, maximizing overlap with the leaf's sparse
        // ch6 windows. The first OTAM the leaf catches locks it to ch6 (`handle_ota_frame`) and
        // arms its session → it then holds ch6 (`leaf_scan_tick` is_active) for the transfer. Stop
        // early the instant the leaf NAKs (it's armed + ready for the windowed transfer).
        // #3b: this post-fetch burst is now a short FALLBACK + diag capture — the PRIMARY arming
        // happens PRE-fetch (above), so a leaf that pre-armed is already locked+active here and
        // this just backstops the case where pre-arm missed. Kept short (was 90s) since a leaf
        // that didn't pre-arm has drifted off-ch6 for the whole fetch and a long post-fetch flood
        // was proven dead (canary leaf_ch=0). Self-stops on first NAK. Also captures the leaf's
        // LDBG (leaf_ch/verdict) for relaydiag. Real coexist cure stays infra (ch6 fetch AP, JP).
        const WAKE_MS: u64 = 15_000;
        const WAKE_GAP_MS: u64 = 120;
        let wake_deadline = now_ms() + WAKE_MS;
        let mut last_wake_ms = 0u64;
        while now_ms() < wake_deadline {
            if tick() {
                return LeafOtaOutcome::Aborted;
            }
            let t = now_ms();
            if t.saturating_sub(last_wake_ms) >= WAKE_GAP_MS {
                let _ = self.esp_now.set_channel(ESP_NOW_FIXED_CHANNEL);
                otam_tx = otam_tx.saturating_add(1);
                // #397 STEP B2: bounded. `waiter.wait()` here was an unbounded spin on a
                // completion that may never come; a timeout is now counted as `otam_to` rather
                // than silently folded into "not ok" (§3.2(ii)).
                match self.tx_announce_bounded(&otam[..otam_len]).await {
                    TxOutcome::Confirmed => otam_ok = otam_ok.saturating_add(1),
                    TxOutcome::Unproven => otam_to = otam_to.saturating_add(1),
                    TxOutcome::Failed => {}
                }
                last_wake_ms = t;
            }
            if let Some(recv) = self.esp_now.receive() {
                if recv.info.src_address == leaf_mac {
                    rx_any = rx_any.saturating_add(1);
                    if let Some((h, v, n, c)) = om::parse_ldbg(recv.data(), leaf_id) {
                        ldbg_heard = h;
                        ldbg_verdict = v;
                        ldbg_sent = n;
                        ldbg_ch = c;
                    }
                    if matches!(
                        om::parse_ota_frame(recv.data()),
                        Some(om::OtaFrame::Nak { .. })
                    ) {
                        break; // leaf armed + NAKing → proceed to the windowed transfer
                    }
                }
            }
        }

        let mut wb: u32 = 0;
        // #157: set when the LAST window is positively acked by the leaf's finalize-ack (an
        // all-zero OTAN at the last window base) → delivered-CONFIRMED. Stays false if the last
        // window only exited via the blind round-exhaustion fallthrough → delivered-UNCONFIRMED.
        let mut last_win_acked = false;
        'windows: while wb < total {
            if tick() {
                return LeafOtaOutcome::Aborted;
            }
            // #153: surface leaf-feed chunk progress for the UI tick's bottom edge.
            progress.set(crate::ota::OtaProgress { done: wb, total });
            let wlen_chunks = core::cmp::min(WINDOW_CHUNKS as u32, total - wb);
            let window_off = wb * CHUNK_PAYLOAD as u32;
            let window_bytes = core::cmp::min(WINDOW_BYTES as u32, size - window_off) as usize;
            // Read this window from the staged slot (word-aligned length; extra padding
            // bytes past `window_bytes` are read but never sent).
            let read_len = ((window_bytes as u32).div_ceil(4) * 4) as usize;
            if !reader.read(window_off, &mut gwbuf[..read_len]) {
                log::error!("smol #40: slot readback failed at window {} — aborting", wb);
                self.leaf_relay_rx = Some(crate::net::wifi::RelayDiag {
                    leaf_id, rx_any, otan_valid, last_wb: wb as u16, total: total as u16,
                    leaf_heard: ldbg_heard, leaf_verdict: ldbg_verdict, leaf_sent: ldbg_sent,
                    otam_tx, otam_ok, otam_to,
                    settle,
                    leaf_ch: ldbg_ch,
                });
                let _ = self.switch(Mode::EspNow);
                return LeafOtaOutcome::RelayFailed;
            }
            let full = om::window_full_mask(wlen_chunks);
            let mut missing = full; // first pass: send every chunk in the window
            let mut rounds: u32 = 0;
            loop {
                if tick() {
                    return LeafOtaOutcome::Aborted;
                }
                // (Re)send OTAM during window 0 so a leaf that missed it can still arm.
                // #3b: BROADCAST the announce (not unicast to leaf_mac). Root cause of the
                // a949574 canary's `leaf=H0V0N0` (leaf hears ZERO OTAMs while rx=10 proves the
                // reverse path works): ESP-NOW unicast RX requires the SENDER be a registered
                // peer on the receiver, but the leaf only adds the gateway as a peer WHEN it
                // receives an OTA frame (handle_ota_frame) or a gateway HELLO — and the gateway
                // is HELLO-silent during the mesh-deaf relay → bootstrap deadlock. A BROADCAST
                // needs no peer (that's why HELLOs land), so the leaf receives it, arms, and
                // adds the gateway peer → the subsequent UNICAST OTAD/OTAN then flow to the
                // (correct, roster-learned) MACs. Design §B: only the small ANNOUNCE broadcasts;
                // the image (OTAD) stays unicast — "no broadcast image push" preserved. The
                // `target` id in the frame keeps canary-one-leaf semantics (only leaf_id arms).
                if wb == 0 {
                    // #3b: re-pin ch6 right before the announce (self-healing if the post-fetch
                    // STA teardown released the channel late), then capture the send Result
                    // (send_to swallows it) to prove egress.
                    let _ = self.esp_now.set_channel(ESP_NOW_FIXED_CHANNEL);
                    otam_tx = otam_tx.saturating_add(1);
                    // #397 STEP B2: bounded — see the wake-phase twin above.
                    match self.tx_announce_bounded(&otam[..otam_len]).await {
                        TxOutcome::Confirmed => otam_ok = otam_ok.saturating_add(1),
                        TxOutcome::Unproven => otam_to = otam_to.saturating_add(1),
                        TxOutcome::Failed => {}
                    }
                }
                for i in 0..wlen_chunks as usize {
                    if (missing >> i) & 1 == 1 {
                        let seq = wb + i as u32;
                        let coff = i * CHUNK_PAYLOAD;
                        let clen = core::cmp::min(CHUNK_PAYLOAD, window_bytes - coff);
                        let n = om::encode_otad(
                            leaf_id, session, seq as u16, &gwbuf[coff..coff + clen], &mut otad,
                        );
                        self.send_to(&leaf_mac, &otad[..n]);
                    }
                }
                // Wait for this window's OTAN (all-zero = advance; else the missing set).
                let deadline = now_ms() + GW_OTAN_WAIT_MS;
                let mut advanced = false;
                let mut got_nak = false;
                while now_ms() < deadline {
                    if let Some(recv) = self.esp_now.receive() {
                        if recv.info.src_address == leaf_mac {
                            rx_any = rx_any.saturating_add(1); // #3: heard SOMETHING from the leaf
                            // #3: capture the leaf's LDBG self-report (latest wins) — names WHY
                            // otan=0 without needing the leaf back online post-relay.
                            if let Some((h, v, n, c)) = om::parse_ldbg(recv.data(), leaf_id) {
                                ldbg_heard = h;
                                ldbg_verdict = v;
                                ldbg_sent = n;
                                ldbg_ch = c;
                            }
                            if let Some(om::OtaFrame::Nak { origin, session: s, window_base, bitmap }) =
                                om::parse_ota_frame(recv.data())
                            {
                                if origin == leaf_id && s == session && window_base as u32 == wb {
                                    otan_valid = otan_valid.saturating_add(1); // #3: valid OTAN
                                    let miss = om::bitmap_to_u64(bitmap) & full;
                                    if miss == 0 {
                                        advanced = true;
                                    } else {
                                        missing = miss;
                                        got_nak = true;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
                if advanced {
                    // #157: an all-zero OTAN at the LAST window base is the leaf's finalize-ack —
                    // positive proof it received the whole image + is activating. (For non-last
                    // windows it's the ordinary advance-ack.)
                    if wb + WINDOW_CHUNKS as u32 >= total {
                        last_win_acked = true;
                    }
                    wb += WINDOW_CHUNKS as u32;
                    break;
                }
                if !got_nak {
                    missing = full; // no NAK in the wait → resend the whole window
                }
                rounds += 1;
                if rounds > GW_WINDOW_ROUNDS_MAX {
                    // #3b TAIL FIX: the LAST window never gets an advance-ack — the leaf
                    // finalizes+Completes it (ota_mesh on_data sends the all-zero ack ONLY for
                    // non-last windows, then reboots into the new image). So the gateway CANNOT
                    // hear an advance for the last window; "exhaustion" here is EXPECTED, not a
                    // failure. The blind full-window resends across these rounds delivered the
                    // last chunks (98.8%→100% at the tail); the leaf's real completion signal is
                    // its REBOOT (build flip), which the CONFIRM phase below detects. So fall
                    // THROUGH to confirm — returning RelayFailed here failed even a perfect
                    // transfer (canary 7ee3982: 4288/4341, last window, leaf never confirmed).
                    if wb + WINDOW_CHUNKS as u32 >= total {
                        log::info!(
                            "smol #40: last window {} sent {} rounds (rx_any={} otan={}) — leaf finalizes w/o advance-ack → CONFIRM",
                            wb, GW_WINDOW_ROUNDS_MAX, rx_any, otan_valid
                        );
                        break 'windows;
                    }
                    log::error!(
                        "smol #40: window {} exceeded {} retransmit rounds (rx_any={} otan={}) — aborting (R2 bound)",
                        wb, GW_WINDOW_ROUNDS_MAX, rx_any, otan_valid
                    );
                    self.leaf_relay_rx = Some(crate::net::wifi::RelayDiag {
                        leaf_id, rx_any, otan_valid, last_wb: wb as u16, total: total as u16,
                        leaf_heard: ldbg_heard, leaf_verdict: ldbg_verdict, leaf_sent: ldbg_sent,
                        otam_tx, otam_ok, otam_to, settle, leaf_ch: ldbg_ch,
                    });
                    return LeafOtaOutcome::RelayFailed;
                }
            }
        }
        // #3 RX-DIAG: relay TX phase COMPLETE — all chunks delivered + acked (wb==total). Record
        // the full-progress RX evidence for the relaydiag; the confirm outcome (below) is the
        // separate Tier-2 verdict published to `…/ota/diag`.
        self.leaf_relay_rx = Some(crate::net::wifi::RelayDiag {
            leaf_id, rx_any, otan_valid, last_wb: total as u16, total: total as u16,
            leaf_heard: ldbg_heard, leaf_verdict: ldbg_verdict, leaf_sent: ldbg_sent,
            otam_tx, otam_ok, otam_to, settle,
            leaf_ch: ldbg_ch,
        });

        // --- CONFIRMING (Tier-2, build-matched): sample the leaf's SETTLED build over the
        // full confirm window. The leaf runs the NEW image immediately post-activate, so it
        // STATs the new build even mid-self-test; a FAILED self-test then rolls it back to an
        // OLDER build (and STATs that). We must NOT early-out:
        //   • an early-out on a NEW-build sighting would miss a later rollback;
        //   • an early-out on an OLD-build sighting would false-fail on a STALE STAT the leaf
        //     broadcast at its old build DURING the (minutes-long) relay, still buffered in
        //     the 10-deep ESP-NOW RX queue.
        // So: DRAIN the stale queue first, then track the LAST-seen build across the whole
        // window (> the leaf self-test window + a STAT cadence) → the settled verdict.
        // A stale old-build STAT is overwritten by the post-reboot new-build STAT; a genuine
        // rollback's old-build STAT is the last one seen. No STAT at all → possible brick.
        // This is the PROGRESSION gate, not the safety gate (the leaf's local Tier-1 protects
        // it); a wrong verdict at worst mis-labels the HA card, never bricks/compromises.
        log::info!(
            "smol #40: all {} chunks relayed — awaiting leaf id{} Tier-2 confirm at build {}",
            total, leaf_id, announce.build
        );
        // Discard any frames buffered during the relay (incl. the leaf's stale old-build STAT).
        for _ in 0..64 {
            if self.esp_now.receive().is_none() {
                break;
            }
        }
        let cdeadline = now_ms() + GW_CONFIRM_TIMEOUT_MS;
        let mut last_build: Option<u32> = None;
        // #40 IDENTITY GUARD: a logical id STATed by the TARGET MAC that isn't `leaf_id`.
        // With the runtime-NVS identity fix this stays None; if it fires, the image booted
        // with a stolen/wrong id → an explicit `id-mismatch` beats a silent leaf-timeout.
        let mut mac_seen_id: Option<u8> = None;
        let mut last_hello_ms = 0u64;
        while now_ms() < cdeadline {
            if tick() {
                return LeafOtaOutcome::Aborted;
            }
            // #3b REJOIN: HELLO on ch6 (~1 Hz) throughout the confirm window. The leaf just
            // activated + REBOOTED into the new image and must HEAR A VALID FRAME to pass its
            // hear-a-frame self-test (else it rolls back off the new build) AND lock onto us to
            // STAT its new build (the confirm signal). The old confirm loop was SILENT — the
            // rebooted leaf heard nothing → self-test never passed → it rolled back / never
            // rejoined, so a SUCCESSFUL delivery (image activated + booted) looked like a failure
            // (canary: leaf booted 126 from ota_1 but HA never saw a 126 STAT). Stay pinned ch6.
            let t = now_ms();
            if t.saturating_sub(last_hello_ms) >= 1000 {
                let _ = self.esp_now.set_channel(ESP_NOW_FIXED_CHANNEL);
                self.broadcast_hello();
                last_hello_ms = t;
            }
            if let Some(recv) = self.esp_now.receive() {
                // Copy the source MAC out FIRST (Copy) so the `recv.data()` borrow in the
                // parse below doesn't collide with the identity-guard MAC compare.
                let src_mac = recv.info.src_address;
                // #190: strip the group-MAC trailer before parsing — a v345 leaf's STAT now carries
                // it, and `om::stat_build` would choke on the 9-byte tail. This confirm loop is a
                // local PROGRESSION gate (a mis-verdict at worst mis-labels the HA card, never bricks
                // — see the window comment above), so it soft-accepts un-MAC'd/bad frames regardless
                // of MAC_ENFORCE; the main `service` path owns the enforce policy + the mo=/mf= counters.
                let cdata = recv.data();
                let cframe = match verify_group_mac(
                    cdata,
                    &[(crate::secrets::GROUP_KEY_EPOCH, &crate::secrets::GROUP_KEY)],
                ) {
                    MacVerdict::Ok { payload_len } => &cdata[..payload_len],
                    // #471: both failure verdicts behave identically HERE — this path does not
                    // count, it only decides whether to strip a trailer. Listed separately rather
                    // than with a wildcard so a future third verdict fails the BUILD instead of
                    // silently taking the soft-accept branch.
                    MacVerdict::Unkeyed | MacVerdict::BadTag => cdata,
                };
                if let Some(Frame::Stat { src, value }) = parse_frame(cframe) {
                    if src == leaf_id {
                        if let Some(b) = om::stat_build(value) {
                            last_build = Some(b); // keep the latest — the settled state wins
                        }
                    } else if src_mac == leaf_mac {
                        // Our target board (matched by sticky MAC) is STATing a DIFFERENT id.
                        mac_seen_id = Some(src);
                    }
                }
            }
        }
        match last_build {
            Some(b) if b >= announce.build => {
                log::info!("smol #40: leaf id{} CONFIRMED at build {} — update stuck", leaf_id, b);
                LeafOtaOutcome::Confirmed
            }
            // Settled at an OLD build. #157: distinguish a genuine self-test rollback (the leaf
            // finalize-acked → it DID complete + activate, then rolled back) from a stranded feed
            // (NO finalize-ack → it never completed the last window, so it's on the old build
            // because it never activated — not a rollback). The stranded case must RETRY, not clear.
            Some(b) if last_win_acked => {
                log::warn!(
                    "smol #40: leaf id{} settled at OLD build {} after finalize-ack — self-test rolled it back (HA re-offers)",
                    leaf_id, b
                );
                LeafOtaOutcome::RolledBack
            }
            Some(b) => {
                log::warn!(
                    "smol #40 #157: leaf id{} on OLD build {} + NO finalize-ack → DELIVERED-UNCONFIRMED (last-window frame lost; retrying)",
                    leaf_id, b
                );
                LeafOtaOutcome::RelayUnconfirmed
            }
            None => {
                if let Some(wrong) = mac_seen_id {
                    // The physical board booted + STATs, but under the WRONG id — a stolen
                    // baked-default identity (NVS not seeded / shared image on a fresh board).
                    // Explicit `id-mismatch` (terminal) instead of a mystery leaf-timeout.
                    log::error!(
                        "smol #40: leaf id{} target MAC now STATs as id{} — IDENTITY MISMATCH (stolen baked id / NVS unseeded), not a brick",
                        leaf_id, wrong
                    );
                    LeafOtaOutcome::IdMismatch
                } else if last_win_acked {
                    // #157: the leaf finalize-acked (completed + activating) but never re-STATed —
                    // it activated and went silent → a genuine possible brick (unchanged semantics).
                    log::error!(
                        "smol #40: leaf id{} finalize-acked then did not reappear at build {} — possible brick (USB recovery)",
                        leaf_id, announce.build
                    );
                    LeafOtaOutcome::Timeout
                } else {
                    // #157: never finalize-acked AND never re-STATed → the feed never completed
                    // (leaf still on the old image, mesh-silent this window) → delivered-unconfirmed,
                    // retry rather than mislabel as a brick.
                    log::warn!(
                        "smol #40 #157: leaf id{} never finalize-acked + no STAT → DELIVERED-UNCONFIRMED (retrying)",
                        leaf_id
                    );
                    LeafOtaOutcome::RelayUnconfirmed
                }
            }
        }
    }

    pub async fn flush_telemetry(
        &mut self,
        own_telemetry: &[u8],
        // #50: the gateway's live `STAT|<screen>:<page>` (main passes it from
        // `App::live_screen`) → forwarded to run_mqtt_burst → retained `smol/<id>/status`.
        status: &[u8],
        batt: &mut crate::batt::BattCache,
        grid: &mut crate::grid::GridCache,
        // #40: filled with `(leaf_id, staged announce)` if this flush surfaced a leaf OTA
        // install → `main` then calls `run_leaf_ota_relay` for that leaf. `None` otherwise.
        leaf_ota: &mut Option<(u8, crate::ota::Announce)>,
        tick: &mut dyn FnMut() -> bool,
    ) -> bool {
        // #gateway-election all-nodes-WiFi DEBUG: a NON-gateway reaches here only with the debug flag
        // set (relay_ready_to_flush gates the same way). It bursts telemetry + reads the broker + can
        // self-fetch, then returns to the mesh below; the election claim is suppressed (see the seed).
        if !self.relay.is_gateway && !self.debug_wifi_all {
            return false;
        }
        log::info!("smol: relay flush -> MQTT burst (mesh deaf on ch6 during it)");
        // Resurrected COEXIST arm: re-associate to the AP (retunes the PHY off
        // ch6). run_mqtt_burst waits for the association, so we only trigger it.
        let _ = self.switch(Mode::WifiSta);
        let id = self.id;
        let now = now_ms();
        // #204 2b/F1: snapshot a recent SELF-fetch's bulk-RECEIVE-stage failure BEFORE the burst
        // consumes self.ota_self_fail (mqtt_session publishes + clears it this flush). A fetch that
        // reached the response/body receive but couldn't complete it is the #26 downstream-bulk-deaf
        // signature — the bulk-inbound proof that gates the crown SHED (a small-frame got_mc streak
        // alone can't distinguish a partial-heal where small frames pass but the bulk download dies).
        let bulk_fetch_deaf = matches!(
            self.ota_self_fail,
            Some((_, _, _, _, w)) if crate::net::wifi::ota_fail_is_bulk_deaf(w)
        );
        // #27: serialize the roster into a stack buffer BEFORE the mutable-borrow burst
        // — the resulting slice is disjoint from `self` (same disjoint-borrow discipline
        // as `own_telemetry`), so it threads through with no borrow conflict. Worst case
        // (ROSTER_CAP=16 peers) ≈ 298 B; 320 matches the MqttScratch budget from #33.
        let mut peers_buf = [0u8; 320];
        let peers_len = self.serialize_peers(now, &mut peers_buf);
        let peers = &peers_buf[..peers_len];
        // #23 fix: seed the election from the live role + persistent staleness so THIS
        // flush RE-DECIDES ownership (demote a duplicate gateway that now sees a LIVE
        // lower-id owner — oracle #2). Read back below and applied to the live role.
        let mut elect = crate::net::wifi::MeshElect::new(id);
        elect.now_ms = now;
        elect.seen_owner = self.mc_seen_owner;
        elect.seen_seq = self.mc_seen_seq;
        elect.seen_ms = self.mc_seen_ms;
        // #64: carry the last-good RSSI-to-AP into the burst so the gateway PUBLISHES its
        // WiFi-uplink signal. Captured post-flush below (#51 B) → this is the previous
        // good flush's reading (~one heartbeat of lag, fine for a display value); -99
        // until the first good flush, which mqtt_session's publish guard skips.
        elect.my_rssi = self.my_rssi_to_ap;
        elect.my_channel = self.learned_channel; // #29: seed the MC record's <ch> (0 until learned)
        // #gateway-election: seed the best-gateway fitness signals (see maybe_leaf_reelect). On the
        // flush path my_ap_channel is known (a running gateway is associated), so the deferral +
        // fitness backoff are fully active. (#269 removed `ntp_holder` — see maybe_leaf_reelect.)
        elect.co_channel = self.my_ap_channel == ESP_NOW_FIXED_CHANNEL;
        elect.co_channel_known = self.my_ap_channel != 0;
        elect.mesh_channel = ESP_NOW_FIXED_CHANNEL; // LAYER 2: detect an off-channel owner in the MC
        // #gateway-election all-nodes-WiFi DEBUG: a NON-gateway node only reaches this flush because
        // its debug flag is set. It must NEVER claim the crown (that would let every debug node fight
        // for ownership) — suppress the claim exactly like the #146 flush-incapable guard, so the
        // debug flush publishes telemetry + reads the broker + can self-fetch, but leaves the real
        // election untouched. A genuine crown (is_gateway) is unaffected (flush_incapable stays false).
        if !self.relay.is_gateway {
            elect.flush_incapable = true;
        }
        // #6 OTA: capture any gated retained announce this flush surfaces.
        let mut ota_offer: Option<crate::ota::Announce> = None;
        // #21: capture any default-screen config this flush surfaces.
        let mut config_offer: Option<crate::app::DefaultScreen> = None;
        // #48: capture the GATEWAY's OWN keyed configs (led/…) this flush surfaces, then inject
        // them into our own CfgTracker below so `main`'s take_cfg_offer(key) self-applies them.
        let mut gw_own = crate::net::wifi::GwOwnCfg::new();
        // #52: capture any remote-reboot COMMANDS this flush surfaces (transient cmd/reset). Drained
        // below into a ONE-SHOT relay per leaf target (NEVER cached) + a self-reboot inject if own.
        let mut reset_req = crate::net::wifi::ResetReq::new();
        // #71: capture any on-demand WiFi-scan COMMANDS this flush surfaces (transient cmd/scan).
        // Drained below like reset_req: ONE-SHOT `<id>W` relay per leaf target + a self-scan inject.
        let mut scan_req = crate::net::wifi::ScanReq::new();
        // #197 herald: capture any transient on-glass toast commands (smol/+/notify); one-shot
        // relayed / self-toasted below like reset/scan.
        let mut notify_req = crate::net::wifi::NotifyReq::new();
        // #33: capture any OTA install command this flush surfaces.
        let mut install_requested = false;
        // #40 #1: set iff this flush SEES a retained leaf install (pre-arm) → latch pending below.
        let mut leaf_install_seen = false;
        // #329 B1: set by the burst's #111 version-flip sweep when a leaf is confirmed to have
        // reached the staged build. Applied below, AFTER the install-seen latch — see there.
        let mut leaf_flip_confirmed = false;
        // #70/#49: build the gateway's OWN DIAG record BEFORE the burst borrow (it takes `&mut self`
        // — the run_mqtt_burst call below already holds disjoint field borrows). Published retained
        // as `smol/<id>/diag`, and cached leaf diags are republished alongside via `diag_cache`.
        let diag_rec = self.diag_record();
        // #71: take the gateway's pending own-scan record (set by `run_scan` when the gateway
        // self-scanned) — one-shot: publish it THIS flush (retained holds it), then it's cleared.
        let own_scan = self.own_scan.take();
        let scan_bytes: &[u8] = own_scan.as_deref().map(|s| s.as_bytes()).unwrap_or(&[]);
        // #329 F2: snapshot the two self-install SUPPRESSION latches here, BEFORE the disjoint
        // `&mut self.*` borrows the burst call takes below — the armdiag is built inside
        // `mqtt_session`, which cannot reach `&self`. Bits match `sog` in `diag_record` above
        // (bit 0 = leaf_ota_pending, bit 1 = leaf_installs_outstanding); the third gate bit,
        // `install_requested`, already rides its own parameter. Read-only — publishing a gate
        // must never move it.
        let gate_latches =
            (self.leaf_ota_pending as u8) | ((self.leaf_installs_outstanding as u8) << 1);
        let ok = {
            {
                // (src_id, &payload) list to PUBLISH: the gateway's OWN telemetry
                // first (spec: "also PUBLISH its own telemetry"), then each queued
                // leaf message. Disjoint borrows: `own_telemetry` is the caller's;
                // the queue slices are `&self.relay`; `&mut self.controller`/`*sta`
                // are other fields. `+ 1` slot holds the gateway's own line.
                let empty: &[u8] = &[];
                let mut items: [(u8, &[u8]); GATEWAY_QUEUE + 1] =
                    [(0u8, empty); GATEWAY_QUEUE + 1];
                let mut n = 0;
                if !own_telemetry.is_empty() {
                    items[n] = (id, own_telemetry);
                    n += 1;
                }
                for q in self.relay.queue.iter() {
                    if q.used {
                        items[n] = (q.src_id, &q.buf[..q.len]);
                        n += 1;
                    }
                }
                crate::net::wifi::run_mqtt_burst(
                    &mut self.controller,
                    self.stack,
                    self.rng,
                    id,
                    &items[..n],
                    batt,
                    grid,
                    &mut elect,
                    &mut ota_offer,
                    &mut config_offer,
                    &mut gw_own, // #48: capture the gateway's own keyed configs
                    &mut reset_req, // #52: capture remote-reboot commands (one-shot relay below)
                    &mut install_requested,
                    &mut leaf_install_seen, // #40 #1: latch pending on install-SEEN (below)
                    &mut leaf_flip_confirmed, // #329 B1: clear the pending latch on a confirmed flip
                    gate_latches, // #329 F2: publish the self-install gate latches in the armdiag
                    peers, // #27: gateway publishes its roster as retained smol/<id>/peers
                    status, // #50: gateway publishes its live screen as smol/<id>/status
                    Some(&mut self.cfg_cache), // #21: gateway caches leaf configs to relay
                    Some(&self.stat_cache), // #50b: gateway republishes cached leaf statuses
                    diag_rec.as_bytes(), // #70/#49: gateway publishes its own smol/<id>/diag
                    Some(&self.diag_cache), // #70/#49: republish cached relayed-node diags
                    scan_bytes, // #71: gateway publishes its own smol/<id>/scan (empty unless it self-scanned)
                    Some(&self.scan_cache), // #71: republish cached relayed-node scans
                    &mut scan_req, // #71: capture on-demand scan commands (one-shot relay below)
                    &mut notify_req, // #197: capture on-glass toast commands (one-shot relay below)
                    leaf_ota, // #40: surface a pending leaf-OTA install for main to relay
                    &mut self.staged_raw, // #40: persist the staged across flushes (pair-safe)
                    &mut self.leaf_ota_diag, // #40: publish smol/<leaf>/ota/diag + clear/retry
                    &mut self.leaf_relay_rx, // #3: publish smol/<leaf>/ota/relaydiag (RX evidence)
                    &mut self.ota_self_fail, // #139-followup: publish own smol/<id>/ota/diag on self-fetch fail
                    tick,
                ).await
            }
        };
        // #49: record the flush outcome (`ok` = reached CONNACK) into the diag counters — the
        // flush-success rate is the on-device #9 flush-win proof (was UART0-only). Bumped here so
        // it rides the NEXT diag record.
        self.note_flush(ok);
        // #204 2a: crown dead-downstream detector (MEASUREMENT ONLY — no election change; 2b adds
        // the reassoc/shed actions). Only a CONNECTED flush (`ok`) is a valid downstream probe — a
        // flush that never reached CONNACK (`!ok`) is an uplink/AP failure (already handled by
        // `flush_fails`/R-DEMOTE), NOT crown-RX deafness. On a connected flush, `elect.downstream_seen`
        // (got_mc||batt||grid, set in the drain) separates healthy (received its own retained MC) from
        // downstream-dry. Streak (not one-shot): small retained frames sneak through intermittently
        // (#204 partial-heal), so a run of dry flushes is required before 2b escalates.
        if ok {
            // #204 2b/F1 (155 cruxes 2+3): TWO independent deaf signals.
            //  (a) crown_deaf_streak — the got_mc small-frame streak = the FULLY-deaf detector (small
            //      unicast dead). Resets on ANY small downstream received.
            //  (b) deaf_bulk_seen — a LATCHED bulk-inbound failure (a self-fetch that died RECEIVING
            //      the body). This is the PARTIAL-HEAL signal, and the measured steady state: small
            //      frames pass cycle after cycle (so the streak NEVER accrues) while every bulk
            //      transfer dies. It MUST NOT be cleared by a small-frame pass (that pass IS the
            //      partial-heal — clearing on it re-buries F1); cleared ONLY on a reassoc re-prove
            //      (fresh evidence after a realign, bounds staleness to one cycle) or on a shed.
            if elect.downstream_seen {
                self.relay.crown_deaf_streak = 0;
            } else {
                self.relay.crown_deaf_streak = self.relay.crown_deaf_streak.saturating_add(1);
            }
            if bulk_fetch_deaf {
                self.relay.deaf_bulk_seen = true;
            }
            // Self-heal ladder (GATEWAY-only — flush_telemetry is is_gateway-guarded; `ok`-gating keeps
            // it disjoint from the !ok flush-fail / R-DEMOTE path). ESCALATE on EITHER a got_mc streak
            // (fully-deaf) OR a latched bulk failure (partial-heal — where the streak never accrues, so
            // the bulk latch is the only driver). reassoc rung first (heal in place); SHED requires
            // BULK proof (deaf_bulk_seen) OR a DEEP got_mc streak (the fully-deaf backstop — never
            // fires in a small-passes partial-heal, 155 crux 4).
            let escalate =
                self.relay.crown_deaf_streak >= DEAF_REASSOC_N || self.relay.deaf_bulk_seen;
            if escalate {
                let shed_justified = self.relay.deaf_bulk_seen
                    || self.relay.crown_deaf_streak >= DEAF_SHED_DEEP_STREAK;
                // #217 rung-3 STRAND-GUARD: never shed into a crownless gap. Suppress the deaf-shed
                // abdication whenever the crown is NOT co-channel (state != Normal = Shed OR Degraded).
                // Gating on `!= Normal` (not `== Degraded`) closes a RACE: DEAF_SHED_M fires the
                // abdication at reassoc_cycles>=2, but the Degraded latch needs shed_reclaims>=3 — so
                // `== Degraded` left a shed_reclaims=1,2 window (state=Shed) where a sole off-channel
                // crown could abdicate ~1 cycle BEFORE latching → a bounded crownless gap. `!= Normal`
                // engages the instant the co-channel selector confirms no co-channel AP (Shed), so the
                // never-crownless invariant holds BY CONSTRUCTION, not by a timing race. SAFE for #204:
                // a co-channel decision resets crown_state to Normal, so a legitimate ch6-AP deaf-shed
                // (deaf for non-channel reasons) stays Normal → NOT suppressed.
                let strand_latched =
                    self.crown_state != crate::net::coexist::CrownState::Normal;
                if strand_latched {
                    log::warn!(
                        "smol #217r3: deaf-shed SUPPRESSED — strand-latched (no co-channel AP); staying crown (never crownless)"
                    );
                }
                if self.relay.reassoc_cycles >= DEAF_SHED_M && shed_justified && !strand_latched {
                    // SHED / abdicate. Mirrors the #155 channel-yield abdication shape (leaf-scan +
                    // HELLO-silent) but tags `deaf_shed` — NOT flush_fail_latch: our UPLINK is fine (we
                    // just flushed `ok`); we're RX-deaf, not flush-incapable. The frozen MC lets the
                    // H1/H2 machinery elect a healthy crown; the deaf_shed backoff (foreign-MC OR 5-min
                    // floor) damps the shed→heal-as-leaf→reclaim→re-deafen ping-pong (the #26 loop).
                    self.relay.is_gateway = false;
                    self.scan_locked = false;
                    self.last_owner_heard_ms = now;
                    self.silent_until_relock = true;
                    self.relay.deaf_shed = true;
                    self.relay.deaf_shed_ms = now;
                    self.relay.crown_deaf_streak = 0;
                    self.relay.reassoc_cycles = 0;
                    self.relay.deaf_bulk_seen = false;
                    let _ = self.switch(Mode::EspNow);
                    log::warn!(
                        "smol #204: crown SHED — {} ch6-reassocs still downstream-deaf; HELLO-silent + leaf-scanning",
                        DEAF_SHED_M
                    );
                } else if self.relay.reassoc_cycles < DEAF_SHED_M {
                    // Rung 1: ch6-preferred reassociate; keep the crown, re-measure next flush. RE-ARM
                    // the bulk latch + streak so the next shed decision re-proves deafness FRESH after
                    // the realign (155 crux 2 — never shed on pre-reassoc evidence).
                    self.reassoc_ch6_prefer().await;
                    self.relay.reassoc_cycles = self.relay.reassoc_cycles.saturating_add(1);
                    self.relay.crown_deaf_streak = 0;
                    self.relay.deaf_bulk_seen = false;
                }
                // else (reassoc rung exhausted, not yet shed-justified): HOLD — a fresh bulk failure or
                // a DEEP got_mc streak will arrive and shed. reassoc_cycles resets only on a shed, so a
                // repeat-offender crown (healed then deaf again in-tenure) sheds one reassoc sooner —
                // acceptable (demonstrated deafness ⇒ hand off faster).
            }
        }
        // #6 OTA: stash any announce this flush surfaced for `main` to act on.
        if ota_offer.is_some() {
            self.ota_offer = ota_offer;
        }
        // #21: stash any default-screen config this flush surfaced for `main`.
        if config_offer.is_some() {
            self.config_offer = config_offer;
        }
        // #48 GwOwnCfg: inject the gateway's OWN keyed configs into our (gateway-idle) CfgTracker
        // so `main`'s take_cfg_offer(key) self-applies them — same path as a leaf's relayed config.
        // `CfgTracker::set` key-filters (only CFG_APPLY_KEYS land), so a stray key is a no-op.
        if let Some((buf, len)) = gw_own.led {
            self.cfg.set(crate::net::wifi::CFG_KEY_LED, &buf[..len]);
        }
        // #43: the gateway's OWN global display units — same self-apply path (take_cfg_offer(U)).
        if let Some((buf, len)) = gw_own.units {
            self.cfg.set(crate::net::wifi::CFG_KEY_UNITS, &buf[..len]);
        }
        // #55: the gateway's OWN plugin-visibility mask — same self-apply path (take_cfg_offer(P)).
        if let Some((buf, len)) = gw_own.plugins {
            self.cfg.set(crate::net::wifi::CFG_KEY_PLUGINS, &buf[..len]);
        }
        // #45: the gateway's OWN custom-screen layout — same self-apply path (take_cfg_offer(Y)).
        if let Some((buf, len)) = gw_own.custom {
            self.cfg.set(crate::net::wifi::CFG_KEY_CUSTOM, &buf[..len]);
        }
        // #303: the gateway's OWN story prompt — same self-apply path (take_cfg_offer(T)).
        #[cfg(feature = "bard")]
        if let Some((buf, len)) = gw_own.tale {
            self.cfg.set(crate::net::wifi::CFG_KEY_TALE, &buf[..len]);
        }
        // #302: the gateway's OWN bard delivery setting — same self-apply path (take_cfg_offer(V)).
        #[cfg(feature = "bard")]
        if let Some((buf, len)) = gw_own.delivery {
            self.cfg.set(crate::net::wifi::CFG_KEY_DELIVERY, &buf[..len]);
        }
        // #100: the gateway's OWN active-slot index — same self-apply path (take_cfg_offer(N)).
        if let Some((buf, len)) = gw_own.net {
            self.cfg.set(crate::net::wifi::CFG_KEY_NET, &buf[..len]);
        }
        // #100 Stage 2: the gateway's OWN broker override — same self-apply path (take_cfg_offer(B)).
        if let Some((buf, len)) = gw_own.broker {
            self.cfg.set(crate::net::wifi::CFG_KEY_BROKER, &buf[..len]);
        }
        // #100 Stage 3: the gateway's OWN OTA-host override — same self-apply path (take_cfg_offer(O)).
        if let Some((buf, len)) = gw_own.ota {
            self.cfg.set(crate::net::wifi::CFG_KEY_OTA, &buf[..len]);
        }
        // #gateway-election: the crown's OWN all-nodes-WiFi debug flag — same self-apply path
        // (take_cfg_offer(A) → set debug_wifi_all).
        if let Some((buf, len)) = gw_own.wifi_all {
            self.cfg.set(crate::net::wifi::CFG_KEY_WIFI_ALL, &buf[..len]);
        }
        // #72: the gateway's OWN io pin-map — same self-apply path (take_cfg_offer(G)).
        #[cfg(feature = "io")]
        if let Some((buf, len)) = gw_own.io {
            self.cfg.set(crate::net::wifi::CFG_KEY_IO, &buf[..len]);
        }
        // #72: the gateway's OWN io output-states — same self-apply path (take_cfg_offer(g)).
        #[cfg(feature = "io")]
        if let Some((buf, len)) = gw_own.io_set {
            self.cfg.set(crate::net::wifi::CFG_KEY_IO_SET, &buf[..len]);
        }
        // #52 remote reboot — a COMMAND, not a config. Fire a ONE-SHOT `<id>R` frame per queued
        // leaf target via `broadcast_config` DIRECTLY (NOT `cfg_cache` / `broadcast_cached_configs`):
        // a cached/rebroadcast reboot = a permanent ~10 s reboot-loop soft-brick — the anti-loop
        // invariant. Own id → inject R into our OWN CfgTracker so `main`'s take_cfg_offer(R) reboots
        // us on the SAME boot-debounced path as a leaf (never a raw reset here). Empty value: the
        // key IS the command. `reset_req` is a local (not `self`) → the borrow is disjoint.
        for &leaf in reset_req.targets() {
            self.broadcast_config(leaf, crate::net::wifi::CFG_KEY_REBOOT, b"");
        }
        if reset_req.own() {
            self.cfg.set(crate::net::wifi::CFG_KEY_REBOOT, b"");
        }
        // #71 on-demand scan — twin of the reset drain: ONE-SHOT `<id>W` frame per queued leaf
        // target (direct `broadcast_config`, NEVER cached — a cached scan = a periodic off-channel
        // excursion, the coexist hazard). Own id → inject W into our OWN CfgTracker so `main`'s
        // take_cfg_offer(W) runs the scan on the SAME path as a leaf. Empty value: the key IS the command.
        for &leaf in scan_req.targets() {
            self.broadcast_config(leaf, crate::net::wifi::CFG_KEY_SCAN, b"");
        }
        if scan_req.own() {
            self.cfg.set(crate::net::wifi::CFG_KEY_SCAN, b"");
        }
        // #197 herald toast — twin of the reset/scan drain: a ONE-SHOT `<id>M` frame CARRYING the
        // message to the target leaf (direct `broadcast_config`, NEVER cached — a cached toast
        // re-shows on every boot). Own id / fleet-255 → inject `M` into our OWN CfgTracker so
        // `main`'s take_cfg_offer(M) toasts us on the SAME path as a leaf. Value = the wire message.
        if notify_req.have() {
            if let Some(t) = notify_req.relay() {
                self.broadcast_config(t, crate::net::wifi::CFG_KEY_NOTIFY, notify_req.msg());
            }
            if notify_req.own() {
                self.cfg.set(crate::net::wifi::CFG_KEY_NOTIFY, notify_req.msg());
            }
        }
        // #33: OR-in an install command (one-shot; `main`'s take clears it).
        if install_requested {
            self.install_requested = true;
        }
        // #40 #1 (self-OTA-first fix): if this flush SAW a retained leaf install, latch
        // `leaf_ota_pending` NOW — on install-SEEN, before the arm (which needs the cached staged
        // image). Otherwise the gateway's own `do_install` (gated on !leaf_ota_pending) could fire
        // in the window between seeing its own install and the leaf arming → self-OTA first,
        // inverting the demo order + rebooting the gateway early. Cleared on the terminal
        // `record_leaf_ota` (retained install goes away → not seen next flush).
        // #329 B3: the same step releases a latch whose order is gone, after a few flushes that
        // connected and received something. Nothing else would: with no order there is no relay
        // outcome and no flip to see. A relay runs inline between flushes, so none is in flight here.
        (self.leaf_ota_pending, self.leaf_ota_quiet) = crate::net::otagate::latch_after_flush(
            self.leaf_ota_pending,
            self.leaf_ota_quiet,
            crate::net::otagate::FlushView {
                install_seen: leaf_install_seen,
                connected: ok,
                received: elect.downstream_seen,
            },
        );
        // #329 B1: BOUND that latch — a leaf CONFIRMED at the staged build (the #111 version-flip
        // sweep) releases the crown's own self-install. The safety argument lives at the sweep
        // (wifi.rs, `leaf_flip_confirmed`): a mid-OTA leaf still reports its OLD build, so the
        // predicate structurally cannot fire inside the window the latch protects.
        //
        // THE ORDERING IS LOAD-BEARING — this MUST stay after the install-seen latch above.
        // The sweep only considers ids in `armed_installs`, which is filled in the very branch
        // that sets `leaf_install_seen` (wifi.rs:3853-3858), so a confirmed flip ALWAYS arrives in
        // a flush that also saw the order. Applied before the latch above, this would be
        // overwritten to `true` every time and the clear would never happen at all — and the next
        // flush cannot rescue it, because by then the order is gone (cleared by #111 in the same
        // burst), so neither the flip edge nor the seen-latch fires and the bool just sits there.
        // A no-op that looks like a fix is worse than no fix; keep these two adjacent and ordered.
        if leaf_flip_confirmed {
            self.leaf_ota_pending = false;
        }
        // #3 (self-OTA-first, multi-leaf gap): the flush is the AUTHORITY on "any leaf still has a
        // retained install." Latch it separately from the per-session `leaf_ota_pending` so the
        // gateway's self-OTA stays suppressed across the terminal→next-flush gap — after one leaf's
        // `record_leaf_ota` clears `leaf_ota_pending`, this stays true until a completed flush sees
        // NO installs (every leaf done). Only a TRUSTED flush (`ok`) updates the view: an aborted /
        // disconnected flush read no install topics, so it must NOT be taken as "no installs left."
        if ok {
            self.leaf_installs_outstanding = leaf_install_seen;
        }
        // #23 fix (oracle #2): APPLY the re-election result to the LIVE role. On a
        // connected flush, persist the refreshed staleness observation; if a LIVE
        // lower-id owner now holds the mesh, DEMOTE to a scanning leaf (drop to ESP-NOW)
        // — the runtime convergence the boot-only election never had. A NON-connected
        // flush (transient broker outage) is NOT trusted → keep the current role.
        if ok {
            // #64 fix: the RSSI-to-AP is now captured DURING the burst (run_mqtt_burst, while
            // is_connected()==true) into elect.my_rssi — persist it here across bursts for the
            // leaf-reelect path. The old post-burst self.controller.rssi() ran when the STA
            // state was unreliable → returned Err → my_rssi_to_ap stuck at -99 (dead #51
            // tiebreak + no #64 uplink publish).
            if elect.my_rssi > -99 {
                self.my_rssi_to_ap = elect.my_rssi;
            }
            self.mc_seen_owner = elect.seen_owner;
            self.mc_seen_seq = elect.seen_seq;
            self.mc_seen_ms = elect.seen_ms;
            // #114 H1: a CHANGED owner must re-prove itself by HELLO before we trust it as heard.
            if elect.owner_id != self.elected_owner {
                self.owner_hello_seen = false;
            }
            self.elected_owner = elect.owner_id;
            self.elected_owner_channel = elect.owner_channel; // #gateway-election reliability (leaf-lock guard)
            if !elect.i_am_owner {
                self.relay.is_gateway = false;
                self.scan_locked = false;
                self.last_owner_heard_ms = now;
                // #155: a HINT-DRIVEN yield (our channel != the operator's channel_hint) is an
                // abdication, not an adopt-a-live-owner demote — go HELLO-silent like an R-DEMOTE
                // so leaves stop following us on the wrong channel and re-elect a hinted-channel
                // crown promptly. We DON'T latch flush_fail_latch: our uplink is fine (we flush),
                // we're merely on the wrong channel — so we may reclaim once on a hinted-channel AP.
                if elect.hint_blocked {
                    self.silent_until_relock = true;
                }
                let _ = self.switch(Mode::EspNow);
                log::info!(
                    "smol: gateway DEMOTED — {} (leaf-scanning)",
                    if elect.hint_blocked {
                        "yielded on channel_hint, HELLO-silent"
                    } else {
                        "live owner holds the mesh"
                    }
                );
            }
        }
        // #23 stage 1 — PRODUCTION COEXIST: STAY WiFi-associated after the flush (NO
        // ESP-NOW teardown). The gateway keeps riding its AP channel, so the flush is
        // a sub-second DHCP+MQTT on the live link with no channel-deaf window — only
        // the CPU-blocking poll loop remains (soak-proven: 0/60 flush-window RX loss).
        // FINDING 1a: stamp the backoff UNCONDITIONALLY. Previously `last_flush_ms`
        // was set only on success, so a FAILED flush left it stale →
        // `relay_ready_to_flush` re-fired instantly → back-to-back multi-second
        // blocking bursts FOREVER (display + input + mesh all frozen). Now every
        // attempt resets the clock, so a failure backs off a full
        // RELAY_FLUSH_INTERVAL_MS instead of spinning.
        self.relay.last_flush_ms = now_ms();
        if ok {
            for q in self.relay.queue.iter_mut() {
                q.used = false;
            }
            self.relay.flush_fails = 0;
            // #146 CLAIM guard: a flush SUCCEEDED → our uplink is proven able to reach the
            // broker, so lift the abdication latch. Ownership is claimable again (this is the
            // literal "no re-claim until a flush succeeds" clear).
            self.relay.flush_fail_latch = false;
            log::info!("smol: relay flush done");
        } else {
            self.relay.flush_fails = self.relay.flush_fails.saturating_add(1);
            // FINDING 1c: once failures pile up, shed the OLDEST message each time
            // so the queue drains to empty (→ relay_ready_to_flush false → the
            // bursts stop) and never holds arbitrarily-stale telemetry.
            if self.relay.flush_fails >= FLUSH_FAILS_BEFORE_DROP {
                self.relay.drop_oldest();
            }
            // R-DEMOTE (oracle audit-#1): sustained failures mean the AP is truly gone
            // (a mere roam would have self-recovered via R-CONNECT within seconds).
            // Relinquish ownership so this board's HELLO stops pinning leaves to a
            // HA-unreachable owner — drop to leaf-scan; the broker election re-promotes
            // a reachable board (or this one, once an AP returns). Guarded on the demote
            // threshold (≈2.5 min) so a transient broker blip can't flap the role.
            if self.relay.is_gateway && self.relay.flush_fails >= FLUSH_FAILS_BEFORE_DEMOTE {
                self.relay.is_gateway = false;
                self.scan_locked = false;
                self.last_owner_heard_ms = now;
                // #51 A1: this is an ABDICATION (our uplink is genuinely dead). Go
                // HELLO-silent until we re-lock a new owner — otherwise our stale HELLO
                // keeps the leaves pinned to us and no successor can ever be elected.
                self.silent_until_relock = true;
                // #146 CLAIM guard: LATCH the abdication. Going HELLO-silent alone was NOT
                // enough — the next leaf recovery burst re-read our OWN stale retained `MC`
                // (owner == node_id) and RE-CLAIMED the crown (resetting flush_fails, resuming
                // HELLO, dragging the mesh across channels). The latch makes the election
                // resolver refuse that self-reclaim until a flush actually succeeds or we adopt
                // a live foreign owner — so a flush-incapable board stays leaf-only and the
                // H1/H2 machinery elects a capable owner off our now-frozen `MC` seq.
                self.relay.flush_fail_latch = true;
                let _ = self.switch(Mode::EspNow);
                log::warn!(
                    "smol: gateway DEMOTED after {} failed flushes — AP unreachable, HELLO-silent + leaf-scanning",
                    self.relay.flush_fails
                );
            }
            log::warn!(
                "smol: relay flush FAILED ({} consecutive) — backing off {} ms",
                self.relay.flush_fails,
                RELAY_FLUSH_INTERVAL_MS
            );
        }
        // #gateway-election all-nodes-WiFi DEBUG: a non-gateway debug node bursts then RETURNS to the
        // mesh (a real crown STAYS associated for coexist). The ok-path above only drops to EspNow when
        // it adopts a live owner; ensure a debug leaf returns to ch6 after EVERY burst — including a
        // FAILED one — so it stays a functional mesh member between its periodic debug bursts.
        // `switch` is a no-op when already in the mode, so this never double-switches.
        if !self.relay.is_gateway {
            let _ = self.switch(Mode::EspNow);
        }
        ok
    }

    /// Snapshot the current BENCH link stats for the UI. `fps` is measured by the
    /// render loop (this module can't see frame timing), so the caller passes it
    /// in and it is not part of this snapshot. Also refreshes the per-second
    /// TX/RX rate windows off `now_ms`.
    pub fn bench_stats(&mut self, now_ms: u64) -> BenchStats {
        self.bench.tick_rates(now_ms);
        BenchStats {
            tx_per_s: self.bench.tx_per_s,
            rx_per_s: self.bench.rx_per_s,
            rtt_ms: self.bench.last_rtt_ms,
            loss_pct: self.bench.loss_pct(),
            rssi: self.bench.last_rssi,
            link: self.peers.state(now_ms),
        }
    }

    /// Low-level send helper: fire one frame and wait for the TX callback so we
    /// don't overrun the single in-flight ESP-NOW send slot.
    ///
    /// RAW-SEND-SITES: send_to:1, send_arb_raw:1, run_leaf_ota_relay:1, tx_announce_bounded:1
    ///
    /// Every function permitted to reach the ESP-NOW driver directly, with its call COUNT, checked
    /// in both directions by `tools/check_elect_send_path.py`. Counts and not just names, because
    /// adding another send inside an already-listed function is exactly where a new send is easiest
    /// to add and a name-only allowlist would not notice.
    ///
    /// ── RESHAPED BY #397 STEP B2, AND THE INVARIANT RE-DERIVED ────────────────────────────────
    /// Was `run_leaf_ota_relay:3` (5 sites / 3 fns); now `run_leaf_ota_relay:1` +
    /// `tx_announce_bounded:1` (4 sites / 4 fns). Two things changed and BOTH are roster-visible:
    /// the two OTA-announce sends moved into one shared helper, and that helper reaches the driver
    /// via `send_async` — a form the old checker pattern (`send\s*\(`) did not match at all. Left
    /// alone, bounding those sends would have moved them out of this checker's sight while leaving
    /// them on the air; the count fell 5 -> 3 and the fail-closed arm fired instead, which is the
    /// gate working. The checker now counts `send` and `send_async` alike.
    ///
    /// **Does the new site widen ELECT's egress surface? No — enumerated, not asserted:**
    ///   1. `tx_announce_bounded` is PRIVATE (`fn`, not `pub fn`) and has exactly two callers, both
    ///      in `run_leaf_ota_relay`, both passing `&otam[..otam_len]` — an OTAM announce frame.
    ///   2. For an ELECT frame to reach it, something would have to obtain `SealedElect`'s bytes.
    ///      It has no byte accessor and no `pub` field (arm 3 asserts exactly that), so the only
    ///      way out of a seal is to hand it to a `GroupMacSink`.
    ///   3. There is one `GroupMacSink` impl and its body routes to `send_to` (arms 1 and 2). So
    ///      sealed ELECT bytes reach `send_to` or they reach nothing.
    ///   4. `wire::encode` has one call site, inside `SealedElect::seal` (arm 4), and the frame
    ///      prefix is written once (arm 5) — so a frame cannot be hand-built to skirt 2-3 either.
    ///
    /// The new site is therefore reachable only by OTAM, and it is declared, so a future caller
    /// changes the roster rather than slipping past it. What this roster does NOT do — for the new
    /// site or for the pre-existing `send_arb_raw` — is bound what a CALLER may pass; that is what
    /// arms 1-5 are for, and it is why they are five arms and not a comment.
    ///
    /// Why the list is short and must stay short: this method is the choke that appends #190's
    /// group-MAC trailer, so every entry here is, by construction, a way for a frame to reach the
    /// air UNAUTHENTICATED. That is correct and deliberate for the OTA family (`send_arb_raw`'s
    /// ODEL/ODON and `run_leaf_ota_relay`'s OTAM broadcasts are consumed before the RX
    /// verify-then-strip, so a trailer would corrupt them, and they carry their own ed25519
    /// signature instead). It would be catastrophic for `SMOLv1 ELECT `, which a leaf cannot
    /// verify before acting on. A new entry is therefore a security decision and belongs in a
    /// diff, not in someone's afternoon.
    ///
    /// #190 (Fork B / B1): this is the SINGLE TX choke every `broadcast_*`/relay helper funnels
    /// through, so the group-MAC auth trailer is appended HERE — once — for every SMOLv1 frame.
    /// The gate `starts_with(b"SMOLv1 ")` is load-bearing: `send_to` ALSO carries the #25 WLED
    /// WiZmote frame to a THIRD-PARTY WLED controller, which must NOT receive a trailer. The frame
    /// builders reserve `MAC_TRAILER_LEN` out of the MTU (`UP2_INNER_MAX`, `OBS_VALUE_MAX`), so the
    /// fit check never fails for a real frame; if it ever did, we send raw rather than exceed the
    /// MTU. The OTA-mesh sends (OTAM/OTAD/OTAN) bypass `send_to` entirely and carry their own
    /// ed25519 signature, so they are (intentionally) untouched by the group MAC.
    ///
    /// #548: returns whether the driver ACCEPTED the frame (queued it) — not whether it was
    /// delivered, which `abandon_tx` deliberately never waits to learn. Every fleet caller ignores
    /// it, as before; the Tapstone gateway reports it to the arena as `TXOK` / `TXERR send-failed`.
    fn send_to(&mut self, dst: &[u8; 6], data: &[u8]) -> bool {
        let mut buf = [0u8; ESP_NOW_MTU];
        // #190: append the group-MAC trailer only when `should_group_mac` says so — a pure decision
        // (host-tested) that EXCLUDES the OTA family (OTAM/OTAD/OTAN/LDBG). Those frames are
        // consumed by `parse_ota_frame`/`parse_ldbg` BEFORE the RX verify-then-strip, so a trailer
        // would never be removed → a MAC'd OTAN is dropped (bitmap over-cap) and a MAC'd partial
        // OTAD chunk corrupts the image (finalize-SHA mismatch). Non-SMOLv1 (WLED) + over-MTU
        // frames are likewise sent verbatim.
        let out: &[u8] = if should_group_mac(data) {
            buf[..data.len()].copy_from_slice(data);
            let n = append_group_mac(
                &mut buf,
                data.len(),
                &crate::secrets::GROUP_KEY,
                crate::secrets::GROUP_KEY_EPOCH,
            );
            &buf[..n]
        } else {
            data
        };
        match self.esp_now.send(dst, out) {
            Ok(waiter) => {
                abandon_tx(waiter); // #397: see `abandon_tx`
                true
            }
            Err(e) => {
                log::warn!("smol: esp-now send failed: {:?}", e);
                false
            }
        }
    }

    /// Service inbound ESP-NOW traffic and advance the handshake.
    ///
    /// Drains up to a few queued frames (bounded so we never block the render
    /// loop), and for each recognised HELLO/ACK updates the [`PeerTracker`]
    /// timestamps. On hearing a peer HELLO it also (a) registers that peer so we
    /// can unicast back, and (b) replies with an ACK echoing the peer's id —
    /// this is the reply that lets the *other* unit reach the Connected state.
    ///
    /// Returns an optional short display string for the OLED bottom line (the
    /// most recent recognised frame), so the clock UI can show peer activity.
    pub fn service(&mut self) -> Option<alloc::string::String> {
        // Bound the drain: ESP-NOW's RX queue is 10 deep. The MMO-snake game
        // (netcode §2) bursts up to ~16 peers/round + background; raise the
        // per-call drain to 24 so it absorbs TYPICAL bursts, while staying BOUNDED
        // so a pathological flood can't stall the 1 Hz clock tick or the LED.
        // (Note: the decoded-SNK inbox is SNK_RX_RING=8 vs the 10-deep HW queue, so
        // a worst-case all-SNK window can drop ≤2 SNK frames/subtick — tolerated by
        // design: per-id upsert + absolute state + 200 ms resend recover it.)
        // Each parse is a cheap prefix match.
        let mut label: Option<alloc::string::String> = None;
        for _ in 0..24 {
            let Some(recv) = self.esp_now.receive() else {
                break;
            };
            let src = recv.info.src_address;
            // #68/#76 SELF-MAC FILTER: the esp-wifi RX path can deliver our OWN broadcasts back
            // to us (HELLO/TIME/PEERS). With no guard the gateway rosters ITSELF (roster anomaly
            // #1: a constant-RSSI, age-0, flags-3 self-entry that, being always freshest, is
            // eviction-immune and permanently burns a 16-slot LRU slot — the #28 ceiling too).
            // Drop our own frames before ANY handler (OTA dispatch + generic Frame parse below).
            if src == self.self_mac {
                continue;
            }
            // #13 MESH-TEST rig: drop frames from a deaf-listed source BEFORE any handler
            // (OTA dispatch, roster, parse) — a deterministic stand-in for "out of RF range"
            // that forces a 2-hop topology. `ddrops` counts these so a leftover entry is
            // visible in DIAG. Compiled out entirely in a production build (no `mesh-test`).
            #[cfg(feature = "mesh-test")]
            if self.deaf.iter().flatten().any(|m| *m == src) {
                self.diag.ddrops = self.diag.ddrops.saturating_add(1);
                continue;
            }
            // RSSI of this frame (dBm) from the ESP-NOW RX control info; used by BENCH and the
            // roster. Captured up front so each arm can record it if relevant.
            //
            // luna #1 (a real data bug): the RX control field arrives as an UNSIGNED byte widened to
            // i32, so -81 dBm reached the roster — and `smol/<id>/peers` — as 175. Every published
            // value was in 175..=230 and any consumer that did not defend itself was silently wrong,
            // which is why this belongs at the PUBLISHER and not in each reader. `as i8 as i32`
            // reinterprets the byte as two's complement; it is idempotent for a value that was
            // already correctly negative (-81 as i8 is -81), so it cannot double-convert.
            let rssi = recv.info.rx_control.rssi as i8 as i32;
            // #29: learn the channel this frame arrived on = this board's live ESP-NOW channel.
            // Advisory; the gateway publishes it in the MC record so leaves can pre-tune on roam.
            self.learned_channel = recv.info.rx_control.channel as u8;
            let now = now_ms();

            // #40 leaf-mesh-OTA transport (OTAM/OTAD/OTAN). Dispatched BEFORE the generic
            // Frame parse — the 64-B signed manifest / raw image chunk don't fit the Frame
            // enum. A LEAF drives its receive session here; a GATEWAY's relay is the
            // dedicated blocking `run_leaf_ota_relay`, so it no-ops these in this drain.
            if let Some(otaf) = crate::ota_mesh::parse_ota_frame(recv.data()) {
                self.handle_ota_frame(otaf, src, rssi, now);
                continue;
            }
            // #237 peer-relay ARBITRATION (ODEL/ODON) — crown↔holder unicast, dispatched like the
            // OTA frames above. handle_arb_frame is FAST (records the delegation into pending_serve);
            // the blocking serve runs from main.rs, never in this drain.
            if let Some(arb) = crate::ota_mesh::parse_arb_frame(recv.data()) {
                self.handle_arb_frame(arb, src, now);
                continue;
            }

            // #190 (Fork B / B1) VERIFY-THEN-PARSE: check the group-MAC and STRIP its trailer before
            // the parser runs. OTA frames were consumed above (their own ed25519 gate) and our own
            // frames were dropped at the self-MAC filter, so everything here is a peer SMOLv1 frame.
            // OBSERVE (MAC_ENFORCE=false): SOFT-ACCEPT — parse regardless, but count ok/fail so the
            // rollout is measurable (design §7.1). ENFORCE: DROP a frame that fails the MAC before it
            // reaches the parser. A group-key/epoch mishap manifests as leaf HELLO-drop → owner-churn,
            // NOT a crown-deaf-shed (design §7.3) — `mac_fail` is the telemetry that tells the two
            // apart, so it must be counted SEPARATELY from RF-deafness signals.
            let raw = recv.data();
            let verdict = verify_group_mac(
                raw,
                // Accepted (epoch, key) set. Rotation: add `(GROUP_KEY_EPOCH + 1, &GROUP_KEY_NEXT)`
                // as a second pair for the one-release overlap window (design §4.1), then drop the old.
                &[(crate::secrets::GROUP_KEY_EPOCH, &crate::secrets::GROUP_KEY)],
            );
            let payload: &[u8] = match verdict {
                MacVerdict::Ok { payload_len } => {
                    self.diag.mac_ok = self.diag.mac_ok.saturating_add(1);
                    &raw[..payload_len]
                }
                // #471: two counters, because one could not answer the question the gate asks.
                // `mf=` is BENIGN-DOMINATED and expected non-zero forever (legacy un-MAC'd members);
                // `mfk=` is ACTIONABLE and expected ZERO. The enforce behaviour is identical for
                // both — the split is about what an operator can READ, not about what is accepted.
                MacVerdict::Unkeyed => {
                    self.diag.mac_fail = self.diag.mac_fail.saturating_add(1);
                    if MAC_ENFORCE {
                        continue; // enforce: an un-MAC'd / bad-MAC frame never reaches the parser
                    }
                    raw // observe: soft-accept — a legacy un-MAC'd frame parses verbatim (no trailer)
                }
                MacVerdict::BadTag => {
                    self.diag.mac_fail_keyed = self.diag.mac_fail_keyed.saturating_add(1);
                    if MAC_ENFORCE {
                        continue;
                    }
                    raw
                }
            };

            // #548: the Tapstone gateway forwards every MATCH frame to USB and nothing else sees
            // it. After the verify (so the counters above stay whole, and ENFORCE, once on, drops a
            // bad frame here exactly as it does for the fleet) and before `parse_frame`, which has
            // no MATCH arm — registering the family in `classify()` is tapstone smol-issues #1.
            #[cfg(feature = "tapstone-gw")]
            if crate::net::ts_lines::is_match(raw) {
                self.ts_forward(src, rssi, verdict, raw, now);
                continue;
            }

            match parse_frame(payload) {
                Some(Frame::Snk(f)) => {
                    // An MMO-snake frame proves the peer is audible → counts
                    // toward the LED "detected" state exactly like HELLO/BEACON.
                    self.peers.last_hello_ms = now;
                    // Roster (additive; never touches the LED): learn this peer's
                    // id (SNK frames carry it) + freshen heard/rssi.
                    self.roster.heard(src, Some(f.id), rssi, now);
                    // Register the peer so any future unicast can reach it (#28: bounded LRU).
                    self.ensure_peer(src, now);
                    // Buffer for `main` to drain into the game PeerTable; do NOT
                    // set `label` — the MeshSnake screen owns its own render.
                    self.snk.push(f);
                }
                Some(Frame::Fam(f)) => {
                    // #57 Mesh Familiar: a FAM frame proves the peer is audible → counts
                    // toward the LED "detected" state like HELLO/SNK.
                    self.peers.last_hello_ms = now;
                    // Roster (additive): learn the SENDER's logical id — the holder for
                    // a heartbeat/handoff (`f.holder`), the caller for a call (`f.target`).
                    let sender_id = if f.kind == crate::familiar::FAM_CALL { f.target } else { f.holder };
                    self.roster.heard(src, Some(sender_id), rssi, now);
                    // Register the peer so a future unicast can reach it (#28: bounded LRU).
                    self.ensure_peer(src, now);
                    // Buffer (+ RSSI, for the orphan-takeover weighting) for `fam_tick` to
                    // ingest; do NOT set `label` — the Familiar screen owns its own render.
                    self.fam_inbox.push(f, rssi);
                }
                Some(Frame::Hello(peer_id)) => {
                    // We can hear a peer -> at least "detected".
                    self.peers.last_hello_ms = now;
                    // Roster (additive): HELLO carries the sender's id — the
                    // primary place peer ids are learned (every node HELLOs 2 Hz).
                    self.roster.heard(src, Some(peer_id), rssi, now);
                    // #164: this is a HELLO specifically → feed the ETX register. Non-HELLO
                    // frames call `heard` (liveness) but NOT `mark_hello`, so the metric tracks
                    // the periodic-beacon reception ratio, not traffic volume.
                    self.roster.mark_hello(src);

                    // #23 leaf channel-lock: a leaf that hears the ELECTED OWNER's
                    // HELLO has found the mesh channel — lock (stop scanning) + stamp
                    // the time (silence re-scan is driven by `leaf_scan_tick`).
                    // #gateway-election reliability: a CO-CHANNEL-capable board must NOT settle as a
                    // happy leaf under a PROVEN OFF-CHANNEL owner. Locking (+ resetting owner-silence)
                    // would stop the recovery bursts that RE-EVALUATE the co-channel SEIZE — making the
                    // seize racy (it fired only ~2/3, when co_channel happened to be known before the
                    // leaf-lock). So for a known-off-channel owner we SKIP the lock/silence-reset: the
                    // leaf keeps re-electing (each recovery burst re-runs the seize with co_channel
                    // reliably known from my_ap_channel) until it seizes the off-channel crown for good.
                    let owner_off_channel = crate::net::election::refuse_leaf_lock_off_channel(
                        self.my_ap_channel,
                        ESP_NOW_FIXED_CHANNEL,
                        self.elected_owner_channel,
                    );
                    if !self.relay.is_gateway && peer_id == self.elected_owner && !owner_off_channel {
                        self.scan_locked = true;
                        self.last_owner_heard_ms = now;
                        // #114 H1: our elected owner is provably ALIVE on the mesh (heard its
                        // HELLO) — so it is NOT a phantom; recovery keeps the RSSI stagger for it.
                        self.owner_hello_seen = true;
                        // #51 A1: re-locked a valid owner's HELLO → resume normal HELLO
                        // (we are a healthy leaf again, no longer an abdicated ghost).
                        self.silent_until_relock = false;
                    } else if !self.relay.is_gateway && peer_id == self.elected_owner && owner_off_channel {
                        log::info!(
                            "smol: #gateway-election — heard off-channel owner id{} (ch{}); NOT leaf-locking (co-channel, will re-elect to seize)",
                            peer_id,
                            self.elected_owner_channel
                        );
                    }

                    // #548: the Tapstone gateway has no owner to follow — it never reads the broker's
                    // `MC`, so `elected_owner` is its own id and the arm above can never match. Every
                    // mesh member rides the crown's channel, so ANY peer's HELLO says the mesh is here:
                    // hold this channel while HELLOs keep arriving, and let `leaf_scan_tick`'s
                    // owner-silence unlock re-scan if they stop. A scanning leaf passing through a
                    // wrong channel can lock it briefly; it dwells 1.5 s and moves on, so the lock
                    // lapses after SCAN_SILENCE_MS and converges on the channel HELLOs stay on.
                    #[cfg(feature = "tapstone-gw")]
                    if !self.relay.is_gateway {
                        if !self.scan_locked {
                            log::info!(
                                "smol #548: tapstone gateway locked to ch{} (heard id{}'s HELLO)",
                                self.learned_channel,
                                peer_id
                            );
                        }
                        self.scan_locked = true;
                        self.last_owner_heard_ms = now;
                    }

                    // Register the broadcaster so the ACK below can be unicast (#28: bounded LRU).
                    self.ensure_peer(src, now);

                    // Reply "I heard you, <peer_id>" so the peer can confirm the
                    // link is two-way from its side.
                    let mut ack = [0u8; 16];
                    let len = encode_id_frame(ACK_PREFIX, peer_id, &mut ack);
                    self.send_to(&src, &ack[..len]);

                    // Show the PEER's name, derived LOCALLY from the id in the frame (names never
                    // travel on the MESH wire). id-suffixed: up to 9 ids share any one noun, so a
                    // bare noun here could not tell you WHICH peer answered — and "a peer answered"
                    // is already signalled by the blue LED, so the noun alone added nothing.
                    // 14 cols at 5x8 across 72 px.
                    let short = crate::net::names::short_name(peer_id, 14);
                    label = Some(alloc::string::String::from(short.as_str()));
                }
                Some(Frame::Ack(acked_id)) => {
                    // An ACK addressed to US proves a peer received our HELLO ->
                    // the link is bidirectional -> "connected".
                    if acked_id == self.id {
                        self.peers.last_ack_for_us_ms = now;
                        // Roster (additive): attribute per-peer "connected" to the
                        // MAC that acked US (an ACK's payload id is OURS, so only
                        // `src` identifies the acker — the whole reason for MAC keying).
                        self.roster.acked(src, now);
                        label = Some(alloc::string::String::from("linked"));
                    }
                    // We heard *a* frame from this MAC regardless of whom it acked;
                    // record it as audible (id unknown from an ACK → learned via HELLO).
                    self.roster.heard(src, None, rssi, now);
                    // ACKs for other ids are peer-to-peer chatter; ignore (LED-wise).
                }
                Some(Frame::Beacon { seq, echo }) => {
                    // A peer BENCH beacon. Update RX count, RSSI, loss (seq
                    // gaps), and RTT (if the echo matches a seq we recently
                    // sent). A BEACON also proves we can hear the peer, so it
                    // counts toward the LED "detected" state like a HELLO.
                    self.peers.last_hello_ms = now;
                    // Roster (additive): a BEACON's sender id is not parsed (the
                    // frame drops it), so pass None — the id is learned from this
                    // MAC's HELLO, always present at 2 Hz alongside the BEACON.
                    self.roster.heard(src, None, rssi, now);
                    self.bench.rx_count = self.bench.rx_count.wrapping_add(1);
                    self.bench.last_rssi = Some(rssi);

                    // Packet loss from gaps in the peer's seq stream: if the new
                    // seq is more than +1 beyond the last, the in-between seqs
                    // were lost. (Only counts forward jumps; reordering/wrap is
                    // treated as no loss to avoid huge spurious counts.)
                    if let Some(prev) = self.bench.peer_last_seq {
                        if seq > prev {
                            self.bench.lost_count = self
                                .bench
                                .lost_count
                                .wrapping_add(seq - prev - 1);
                        }
                    }
                    // Track the highest peer seq (what our own beacons echo).
                    if self.bench.peer_last_seq.is_none_or(|p| seq > p) {
                        self.bench.peer_last_seq = Some(seq);
                    }

                    // RTT: the peer echoed `echo` = a seq WE sent. If that slot
                    // still holds its send time, RTT = now − send_time.
                    let slot = (echo as usize) & (RTT_RING - 1);
                    let sent = self.bench.send_time[slot];
                    if sent != 0 && now >= sent {
                        self.bench.last_rtt_ms = Some((now - sent) as u32);
                    }

                    // Register the peer so future unicast (if any) can reach it (#28: bounded LRU).
                    self.ensure_peer(src, now);
                    label = Some(alloc::format!("bench seq {}", seq));
                }
                Some(Frame::Elect(f)) => {
                    // The announcement arrives on the AUTHENTICATED path: `service` verifies and
                    // strips the #190 group-MAC before `parse_frame` ever sees these bytes, so a
                    // forged "everybody move to channel N" never reaches this arm.
                    //
                    // Treat it as crown liveness too — it is a crown-only frame, so hearing one is
                    // the same evidence a HELLO is, and a leaf that hears ELECT but is between
                    // HELLOs should not be re-electing.
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, Some(f.node_id), rssi, now);
                    // `learned_channel` was set from THIS frame's `rx_control` a few lines above,
                    // so it is the most accurate answer to "what channel am I on" available here —
                    // more so than `current_channel`, which reports a leaf's *planned* rung.
                    let mine = self.learned_channel;
                    let verdict = self.elect_follower.observe(&f, now, mine);
                    match verdict {
                        mesh_elect::Follow::Stale => {
                            // Not newer. Deliberately silent and deliberately not counted as
                            // liveness for probation — a replayed old frame must not look like a
                            // crown that is still talking.
                        }
                        mesh_elect::Follow::Confirmed => {
                            label = Some(alloc::format!("elect e{} ch{}", f.epoch, f.channel));
                        }
                        mesh_elect::Follow::Move(ch) => {
                            // A crown does not follow: it IS the channel authority, and a gateway
                            // retuning away from its own AP would strand the fleet it is serving.
                            // An active OTA session holds its channel too — the precedent is
                            // `leaf_scan_tick`'s `#3b` hold, for the same reason (hopping
                            // mid-transfer drops chunks).
                            let may_move = crate::net::election::FOLLOW_ENABLED
                                && !self.relay.is_gateway
                                && !self.ota_leaf.is_active();
                            if may_move {
                                let _ = self.esp_now.set_channel(ch);
                                // Re-acquire on the new channel: the owner we were locked to is by
                                // definition not where we were listening any more.
                                self.scan_locked = false;
                                self.last_scan_hop_ms = now;
                                log::info!(
                                    "smol #278: following crown id{} to ch{} (epoch {})",
                                    f.gateway, ch, f.epoch
                                );
                            } else {
                                // The observe-only report. This line IS the deliverable of the
                                // default-off landing: it says what the board would have done,
                                // from a real fleet, before any board moves.
                                log::info!(
                                    "smol #278: observe-only — WOULD follow crown id{} to ch{} (epoch {}, from ch{})",
                                    f.gateway, ch, f.epoch, mine
                                );
                            }
                            label = Some(alloc::format!("elect e{} ->ch{}", f.epoch, ch));
                        }
                    }
                }
                Some(Frame::Time { id, unix, synced_at }) => {
                    // Buffer the FRESHEST offer (highest synced_at) seen since
                    // `main` last took one, so a burst of frames collapses to the
                    // single best candidate. `main` owns the adopt decision + the
                    // clock re-anchor (see main::should_adopt); we only surface
                    // the offer here — this module never touches the clock.
                    if !self.time.have || synced_at > self.time.best_synced_at {
                        self.time.best_unix = unix;
                        self.time.best_synced_at = synced_at;
                        self.time.best_id = id;
                        self.time.have = true;
                    }
                    // Hearing a TIME frame also proves the peer is audible, so it
                    // counts toward the LED "detected" state exactly like a HELLO
                    // or a BEACON does.
                    self.peers.last_hello_ms = now;
                    // Roster (additive): record this peer's synced_at (drives the
                    // `*` mesh-time marker) + learn its id (TIME carries it now).
                    self.roster.synced(src, Some(id), synced_at, rssi, now);
                    label = Some(alloc::format!("time {}", synced_at));
                }
                Some(Frame::Relay { src_id, msgid, frag, count, chunk }) => {
                    // A RELAY fragment proves we can hear the peer (LED detected).
                    self.peers.last_hello_ms = now;
                    // Roster (additive): RELAY carries the leaf's src_id — learn it.
                    self.roster.heard(src, Some(src_id), rssi, now);
                    // Only a GATEWAY reassembles + acks; a leaf ignores RELAY so
                    // work + memory stay with the role that needs them.
                    if self.relay.is_gateway {
                        let (bitmap, complete) =
                            self.relay.accept(src, (src_id, msgid, frag, count), chunk, now);
                        // Register the source so the RELAYACK can be unicast back (same pattern
                        // as the HELLO -> ACK reply; #28: bounded LRU eviction when the table fills).
                        self.ensure_peer(src, now);
                        let mut ack = [0u8; RELAYACK_FRAME_MAX];
                        let len = encode_relayack(msgid, bitmap, &mut ack);
                        self.send_to(&src, &ack[..len]);
                        label = Some(if complete {
                            alloc::format!("relay {:03} ok", src_id)
                        } else {
                            alloc::format!("relay {:03} {}/{}", src_id, bitmap.count_ones(), count)
                        });
                    }
                }
                Some(Frame::RelayAck { msgid, bitmap }) => {
                    // Leaf: the gateway confirmed these fragments — stop resending
                    // them. On a gateway (no outstanding tx) this is a no-op.
                    self.relay.apply_ack(msgid, bitmap);
                    // #13: the gateway ACKed a fragment directly → it hears us → reset the
                    // escalation streak so a LATER transient full-loss starts counting fresh
                    // (escalation is CONSECUTIVE-only; this is what keeps fwd=0 under normal loss).
                    if bitmap != 0 {
                        self.relay.latch.on_uplink_progress();
                    }
                    // #13: a DIRECT (unicast) RELAYACK also proves the gateway heard an H=1 frame
                    // from us directly → the uplink is back. While latched, count it toward
                    // un-latching (UNLATCH_STREAK consecutive drops the latch back to single-hop).
                    // A no-op when not latched. NOTE: the flooded RELAYACK2 does NOT call this —
                    // it proves only the multi-hop path, not direct reach.
                    self.relay.latch.on_direct_ack();
                    label = Some(alloc::format!("ack {:05}", msgid));
                }
                Some(Frame::Up2 { origin, env_msgid, hop, inner }) => {
                    // #124 multi-hop uplink ENVELOPE. Proves the SENDER (last relay, or the origin)
                    // is audible (LED detected + roster). Its id is `origin` ONLY for an un-relayed
                    // envelope: `src` is the last relay's MAC, and learning `origin` for it seated a
                    // gateway's own id on its relaying peer (#548, see `flood::up2_sender_id`).
                    self.peers.last_hello_ms = now;
                    let sender_id = crate::net::flood::up2_sender_id(origin, hop, self.id);
                    self.roster.heard(src, sender_id, rssi, now);
                    if origin == self.id {
                        // Our OWN envelope echoed back by a relay — never re-forward/reassemble it
                        // (bogus fwd + could loop). But the echo PROVES a relay heard + forwarded us
                        // on the channel we're physically on → the #126 early park signal (arrives a
                        // hop sooner than the gateway's RELAYACK2). Feed it while latched.
                        if self.relay.latch.latched() {
                            self.relay.park.on_signal(now);
                        }
                        label = Some(alloc::format!("up2 self {:03}", origin));
                    } else if self.relay.is_gateway {
                        // GATEWAY SINK: dispatch by the INNER frame type (#124 Stage 2). Everything is
                        // keyed by the envelope `origin` (the stranded leaf), NOT `src` (the last relay):
                        //   • RELAY → reassemble (synthetic origin MAC) + flood a RELAYACK2 back toward
                        //     the origin. `imsgid` is the INNER RELAY msgid = reassembly/ACK key (distinct
                        //     from env_msgid). accept()+DONE_RING dedup fragments/retransmits, so we do
                        //     NOT consult the seen-set here (a seen-set drop would kill a lost-ACK
                        //     retransmit's re-ACK).
                        //   • STAT/DIAG/SCAN → the same gateway caches the DIRECT arms feed (the P1
                        //     observability closure): a stranded leaf's /stat /diag /scan now reach HA.
                        //     STAT stamps the synthetic origin MAC so the leaf stays mac-resolvable
                        //     (mirror of the direct STAT arm, which stamps the real `src`).
                        let synth = synth_origin_mac(origin);
                        match parse_frame(inner) {
                            Some(Frame::Relay { msgid: imsgid, frag, count, chunk, .. }) => {
                                let (bitmap, complete) =
                                    self.relay.accept(synth, (origin, imsgid, frag, count), chunk, now);
                                self.flood_relayack2(origin, imsgid, bitmap);
                                label = Some(if complete {
                                    alloc::format!("up2 {:03} ok", origin)
                                } else {
                                    alloc::format!("up2 {:03} {}/{}", origin, bitmap.count_ones(), count)
                                });
                            }
                            Some(Frame::Stat { value, .. }) => {
                                self.stat_cache.set(
                                    origin, crate::net::wifi::CFG_KEY_SCREEN, value, synth, now,
                                );
                                label = Some(alloc::format!("up2 {:03} stat", origin));
                            }
                            Some(Frame::Diag { value, .. }) => {
                                self.diag_cache.set(origin, value, now);
                                label = Some(alloc::format!("up2 {:03} diag", origin));
                            }
                            Some(Frame::Scan { value, .. }) => {
                                self.scan_cache.set(origin, value, now);
                                label = Some(alloc::format!("up2 {:03} scan", origin));
                            }
                            // An inner we don't sink (nested/unknown) — drop, never re-wrap.
                            _ => label = Some(alloc::format!("up2 {:03} ?inner", origin)),
                        }
                    } else {
                        // RELAY role: envelope-only, inner-AGNOSTIC flood — forwards RELAY and
                        // STAT/DIAG/SCAN alike (the relay never parses the inner). Seen-set-gated on
                        // the ENVELOPE msgid `(origin, env_msgid, 0)` — each UP2 is one atomic frame
                        // (the frag dimension is absorbed into env_msgid, unique per emitted/
                        // retransmitted UP2).
                        let seen = self.relay.seen.seen_or_insert(origin, env_msgid, 0);
                        match crate::net::flood::forward_decision(false, hop, seen) {
                            crate::net::flood::ForwardAction::Forward { hop: next_hop } => {
                                self.diag.fwd = self.diag.fwd.saturating_add(1);
                                // Re-wrap the SAME inner verbatim at hop-1 (env_msgid preserved).
                                // `inner` borrows the RX buffer; copied into `fb` before the send.
                                let mut fb = [0u8; ESP_NOW_MTU];
                                let len = encode_up2(origin, env_msgid, next_hop, inner, &mut fb);
                                self.send_to(&BROADCAST_ADDRESS, &fb[..len]);
                                if self.diag.fwd.is_multiple_of(8) {
                                    log::info!(
                                        "smol #124: fwd {} (origin {:03} env_msgid {} -> h{})",
                                        self.diag.fwd, origin, env_msgid, next_hop
                                    );
                                }
                                label = Some(alloc::format!("fwd {:03} h{}", origin, next_hop));
                            }
                            crate::net::flood::ForwardAction::DedupDrop => {
                                self.diag.dedup = self.diag.dedup.saturating_add(1);
                                label = Some(alloc::format!("dedup {:03}", origin));
                            }
                            crate::net::flood::ForwardAction::TtlDrop => {
                                self.diag.ttl = self.diag.ttl.saturating_add(1);
                                label = Some(alloc::format!("ttl {:03}", origin));
                            }
                            // Reassemble is only returned for is_gateway=true (handled above).
                            crate::net::flood::ForwardAction::Reassemble => {}
                        }
                    }
                }
                Some(Frame::RelayAck2 { target, msgid, bitmap, hop }) => {
                    // #13 multi-hop ACK. Proves the SENDER is audible.
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, None, rssi, now);
                    if target == self.id {
                        // We're the stranded origin being ACKed — fold in the bitmap (stop resending
                        // the confirmed frags), exactly like a direct RELAYACK. We do NOT call
                        // `on_direct_ack`: this arrived via the flood, so it proves the multi-hop path
                        // works, NOT that the gateway can hear us DIRECTLY (only an H=1 probe drawing a
                        // direct RELAYACK un-latches us). Never re-forward an ACK addressed to us.
                        self.relay.apply_ack(msgid, bitmap);
                        // Multi-hop delivery worked → the gateway hears us (via the relay) → reset
                        // the escalation streak (does NOT un-latch — that still needs a direct probe).
                        if bitmap != 0 {
                            self.relay.latch.on_uplink_progress();
                        }
                        // #126: the ACK reached us on the channel we're physically on → the round-trip
                        // works HERE. Park on it (confirming signal; complements the earlier UP2-echo).
                        if self.relay.latch.latched() {
                            self.relay.park.on_signal(now);
                        }
                        label = Some(alloc::format!("ack2 {:05}", msgid));
                    } else if hop > 1 {
                        // Not for us + hops left: flood it one hop further toward the target. Loop
                        // safety rides the hop decrement (MAX_HOP=2 ⇒ at most one forward), so this
                        // needs no seen-set. A 3-hop future would add a RELAYACK2 seen-set.
                        let mut fb = [0u8; RELAYACK2_FRAME_MAX];
                        let len = encode_relayack2(target, msgid, bitmap, hop - 1, &mut fb);
                        self.send_to(&BROADCAST_ADDRESS, &fb[..len]);
                        label = Some(alloc::format!("fwdack {:03} h{}", target, hop - 1));
                    }
                }
                Some(Frame::Batt(payload)) => {
                    // A gateway's battery downlink. Buffer the verbatim payload for
                    // `main` to store into its `BattCache` (this module never touches
                    // the cache — mirror of the TIME/`take_time_offer` split). Only a
                    // well-formed `BATT|…` payload is kept, so a stray frame can't wipe
                    // a good reading. Also proves the peer is audible (LED detected).
                    if payload.starts_with(b"BATT|") {
                        self.batt.set(payload);
                        // Issue #15b: log receipt so leaf-side downlink adoption is
                        // observable in serial (mirrors the "adopted mesh time" line
                        // for TIME frames — a BATT frame is the display's downlink).
                        log::info!("smol: BATT frame received ({} B) — cached", payload.len());
                    }
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, None, rssi, now);
                    label = Some(alloc::string::String::from("batt"));
                }
                Some(Frame::Grid(payload)) => {
                    // Twin of the BATT arm (issue #16): a gateway's grid downlink.
                    // Buffer the verbatim `GRID|…` payload for `main` to store into
                    // its `GridCache`; a stray/foreign frame can't wipe a good reading.
                    if payload.starts_with(b"GRID|") {
                        self.grid.set(payload);
                        log::info!("smol: GRID frame received ({} B) — cached", payload.len());
                    }
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, None, rssi, now);
                    label = Some(alloc::string::String::from("grid"));
                }
                Some(Frame::Batt2 { seq, payload }) => {
                    // #13 Stage B: a freshness-stamped battery downlink. A LEAF adopts + RE-FLOODS
                    // it ONLY when strictly newer than what it holds (the TIME strict-newer template)
                    // — that both bounds the flood (a replay/echo is dropped, no loop) and carries a
                    // genuinely-new value one hop further toward a stranded leaf. A GATEWAY ignores
                    // inbound downlink entirely: it IS the source (its `BattCache` comes from HA), so
                    // it must never adopt a mesh value back into its own cache. Only a well-formed
                    // `BATT|` is kept (a stray frame can't wipe a good reading).
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, None, rssi, now);
                    if !self.relay.is_gateway
                        && !self.ota_fetching // #gateway-election LAYER 3: fetch-quiet — no reflood TX mid-self-fetch
                        && payload.starts_with(b"BATT|")
                        && self.batt.set_fresh(payload, seq)
                    {
                        // Re-broadcast the SAME frame verbatim (payload + seq). `payload` borrows the
                        // RX buffer; it's copied into the local frame buffer before the &mut-self send.
                        let mut fb = [0u8; DL_FRAME_MAX];
                        let len = encode_dl(BATT2_PREFIX, seq, payload, &mut fb);
                        self.send_to(&BROADCAST_ADDRESS, &fb[..len]);
                        // DOWNLINK re-flood (Stage B, nonzero by design) — counted SEPARATELY from the
                        // uplink `fwd` invariant so C0's `fwd==0` stays machine-checkable.
                        self.diag.dfwd = self.diag.dfwd.saturating_add(1);
                        log::info!("smol: BATT2 seq {} adopted + reflooded (dfwd)", seq);
                    }
                    label = Some(alloc::format!("batt2 {}", seq));
                }
                Some(Frame::Grid2 { seq, payload }) => {
                    // #13 Stage B: the grid twin of the Batt2 arm — leaf adopts + re-floods strictly
                    // newer; gateway ignores (it's the source).
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, None, rssi, now);
                    if !self.relay.is_gateway
                        && !self.ota_fetching // #gateway-election LAYER 3: fetch-quiet — no reflood TX mid-self-fetch
                        && payload.starts_with(b"GRID|")
                        && self.grid.set_fresh(payload, seq)
                    {
                        let mut fb = [0u8; DL_FRAME_MAX];
                        let len = encode_dl(GRID2_PREFIX, seq, payload, &mut fb);
                        self.send_to(&BROADCAST_ADDRESS, &fb[..len]);
                        self.diag.dfwd = self.diag.dfwd.saturating_add(1); // downlink re-flood (see BATT2)
                        log::info!("smol: GRID2 seq {} adopted + reflooded (dfwd)", seq);
                    }
                    label = Some(alloc::format!("grid2 {}", seq));
                }
                Some(Frame::Cfg { target, key, value }) => {
                    // #21/#56 leaf-relay: a gateway's keyed CONFIG downlink. Target-filter
                    // FIRST — buffer if addressed to US (`self.id`) OR to the #43 broadcast
                    // sentinel CFG_TARGET_ALL (255, a fleet-global config like display units);
                    // a config for any OTHER specific leaf is ignored here. `CfgTracker::set`
                    // then per-KEY-filters:
                    // a key this build doesn't apply (a future channel from a newer gateway)
                    // is DROPPED (#56 forward-compat, #46 clamp). The value is opaque here;
                    // the matching `main` dispatch validates it (screen → strict/panic-free
                    // `parse_default_screen`: unknown/wrong-tier/bad-page → keep current;
                    // empty → clear). HARD BOUNDARY: screen config ONLY on `S` — never OTA.
                    // Buffering the raw bytes (not parsing here) keeps this arm total.
                    if target == self.id || target == crate::net::wifi::CFG_TARGET_ALL {
                        if self.cfg.set(key, value) {
                            log::info!(
                                "smol #56: CFG frame for us (key '{}', {} B value) — buffered",
                                key as char,
                                value.len()
                            );
                        } else {
                            // Forward-compat: a key this firmware predates (newer gateway
                            // mid rolling-OTA). Dropped, not mis-applied (#46 clamp).
                            log::info!("smol #56: CFG frame for us (unknown key '{}') — ignored", key as char);
                        }
                    }
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, None, rssi, now);
                    label = Some(alloc::string::String::from("cfg"));
                }
                Some(Frame::Stat { src: leaf_id, value }) => {
                    // #50b leaf-status uplink: a leaf's LIVE screen:page. GATEWAY-only
                    // cache — a leaf hearing another leaf's STAT ignores it (no MQTT to
                    // publish from). Buffer the raw `<screen>:<page>` value keyed by the
                    // SENDER leaf id; the MQTT flush republishes it as retained
                    // `smol/<leaf_id>/status`. Opaque bytes (mirror CFG) — a stray/foreign
                    // frame can at worst set a bad screen string, self-corrected next
                    // cadence; never a brick.
                    //
                    // #40 FIX (was `None`): LEARN the leaf's id↔MAC from its STAT. The STAT
                    // frame CARRIES the sender's id (`leaf_id`), and the relay-eligible set is
                    // exactly "leaves the gateway heard STAT from" (stat_cache / §B2). The old
                    // `None` assumed the id↔MAC was already learned from the leaf's 2 s HELLOs
                    // — but a leaf can be STAT-audible yet HELLO-silent to the gateway (e.g.
                    // #51 silent-until-relock, or its HELLO simply not landing), leaving
                    // `id_known=false` → `mac_for_id(leaf)` returned None → the relay armed but
                    // bailed at the MAC lookup with no fetch (RUNTIME-confirmed via ota/diag=
                    // mac-unknown). Recording `Some(leaf_id)` here makes the relay-set and the
                    // MAC lookup consistent. Threat model unchanged: id↔MAC from an unauth STAT
                    // is no weaker than from an unauth HELLO (both already trusted), and the
                    // relayed image is ed25519-signed so a spoofed id→MAC only wastes a session.
                    if self.relay.is_gateway {
                        // #68 F6/roster-robustness: stamp the STAT with the sender's MAC + time so
                        // a stale leaf stops ghosting its status and stays mac-resolvable if the
                        // LRU roster later evicts it. #56: pin the single-channel stat cache to one
                        // fixed key (screen key) so its (id, key) upsert behaves id-keyed.
                        self.stat_cache.set(leaf_id, crate::net::wifi::CFG_KEY_SCREEN, value, src, now);
                    }
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, Some(leaf_id), rssi, now);
                    label = Some(alloc::string::String::from("stat"));
                }
                Some(Frame::DiagCont { src: node_id, part, value }) => {
                    // #382: the next field-boundary slice of that leaf's record. APPEND rather than
                    // reassemble — every part begins on a field boundary, so no partial-field
                    // stitching is needed and the cache never has to hold two halves at once.
                    //
                    // `append_cont` REPLACES part A's trailing `|cut=<n>` and re-derives it from
                    // what is still missing, so `cut=` stops being an epitaph and becomes a
                    // CHECKSUM: 0 means the reader has the whole record. That was the fitness
                    // criterion for this change, and it is the one an operator can see.
                    //
                    // GATEWAY-only (a leaf hearing another's continuation has no MQTT), and a
                    // continuation with no part A cached is DROPPED — a slice with no head is a
                    // record whose field positions are unknown, and guessing at them is how a
                    // positional parse produces confident nonsense. It self-corrects next cadence.
                    if self.relay.is_gateway {
                        self.diag_cache.append_cont(node_id, part, value, now);
                    }
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, Some(node_id), rssi, now);
                    label = Some(alloc::string::String::from("diagc"));
                }
                Some(Frame::Diag { src: node_id, value }) => {
                    // #70/#49 observability uplink: a node's DIAG record. GATEWAY-only cache (a
                    // leaf hearing another's DIAG ignores it — no MQTT). Buffer the raw record keyed
                    // by SENDER id; the flush republishes it retained `smol/<id>/diag` (F6-gated).
                    // Opaque bytes (mirror STAT) — a stray frame at worst yields a bad diag string,
                    // self-corrected next cadence; never a brick.
                    if self.relay.is_gateway {
                        self.diag_cache.set(node_id, value, now);
                    }
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, Some(node_id), rssi, now);
                    label = Some(alloc::string::String::from("diag"));
                }
                Some(Frame::Scan { src: node_id, value }) => {
                    // #71 observability uplink: a leaf's one-shot WiFi-scan record. GATEWAY-only
                    // cache (twin of the DIAG arm) → republished retained `smol/<id>/scan`.
                    if self.relay.is_gateway {
                        self.scan_cache.set(node_id, value, now);
                    }
                    self.peers.last_hello_ms = now;
                    self.roster.heard(src, Some(node_id), rssi, now);
                    label = Some(alloc::string::String::from("scan"));
                }
                None => {
                    // Unrecognised payload (other ESP-NOW traffic on-channel);
                    // surface it on the OLED but don't touch the handshake.
                    label = Some(alloc::string::String::from_utf8_lossy(recv.data()).into_owned());
                }
            }
        }
        // #40: nudge the leaf OTA session once per service pass (idle-NAK a stalled
        // window; abort on a progress/hard-cap timeout). No-op unless a transfer is live.
        {
            let mut out = [0u8; crate::ota_mesh::OTAN_FRAME_MAX];
            match self.ota_leaf.tick(self.id, now_ms(), &mut out) {
                crate::ota_mesh::LeafAction::Nak(n) => {
                    let gw = self.ota_leaf.gateway_mac();
                    self.send_to(&gw, &out[..n]);
                }
                // #157: the leaf self-activates from the finalize-ack timer (belt-and-braces) —
                // even if the gateway never acknowledged the finalize-ack, a verified complete
                // image must not stay stranded. `activate` reboots into the new slot on success.
                crate::ota_mesh::LeafAction::Complete(slot, build) => {
                    crate::ota::activate(slot, build, true);
                }
                crate::ota_mesh::LeafAction::None | crate::ota_mesh::LeafAction::Abort => {}
            }
        }
        label
    }

    /// #40: dispatch one decoded leaf-mesh-OTA frame. Updates peer liveness (an OTA frame
    /// proves the gateway is audible — it also satisfies the leaf self-test's "heard a
    /// valid SMOLv1 frame"), registers the sender for the unicast NAK back-channel, then
    /// drives the receive session. On `Complete` [`crate::ota::activate`] reboots into the
    /// new slot; on `Nak` we unicast the OTAN to the gateway; `Abort`/`None` do nothing.
    /// #237 peer-relay ARBITRATION dispatch (crown↔holder ODEL/ODON). Runs in the RX drain, so it
    /// MUST be fast: it validates + RECORDS the delegation into `pending_serve`; the actual serve
    /// (minutes) runs later from main.rs. Never blocks, never serves here.
    #[cfg(feature = "espnow")]
    fn handle_arb_frame(&mut self, arb: crate::ota_mesh::ArbFrame<'_>, src: [u8; 6], _now: u64) {
        use crate::ota_mesh::ArbFrame;
        match arb {
            ArbFrame::Odel { target, build: _, session, term, m, sig } => {
                // §5.3 replay/stale guard: reject a dethroned crown's older-term delegation.
                if term < self.highest_arb_term {
                    return;
                }
                self.highest_arb_term = term;
                // Holder single-session: don't clobber a serve already accepted / in flight.
                if self.pending_serve.is_some() {
                    return;
                }
                // Rebuild the signed Announce from the ODEL's (M,sig); malformed → ignore (the crown
                // times out → falls back to the #40 gateway fetch, the safety floor). main.rs
                // resolves target's MAC + runs verify_active_slot + the serve + the ODON.
                if let Some(ann) = crate::ota::Announce::from_signed(m, sig) {
                    self.pending_serve = Some(crate::ota_mesh::PendingServe {
                        target,
                        session,
                        ann,
                        crown_mac: src,
                    });
                }
            }
            ArbFrame::Odon { .. } => {
                // Crown-side ODON is consumed DIRECTLY by `run_crown_delegate` (it drains the RX
                // queue itself while awaiting the serve outcome, like `run_leaf_ota_relay` drains
                // OTANs) — never through this async drain. A stray/late ODON reaching here (outside
                // a delegate wait) has no session to advance, so ignoring it is correct.
            }
        }
    }

    fn handle_ota_frame(&mut self, f: crate::ota_mesh::OtaFrame<'_>, src: [u8; 6], rssi: i32, now: u64) {
        use crate::ota_mesh::{LeafAction, OtaFrame};
        // Benign "heard a frame" liveness — safe to record for ANY decoded OTA-shaped frame:
        // both only feed roster freshness + the self-test hear-a-frame proof, and neither gates
        // trust. The VOLATILE mutations (owner-silence reset, channel lock, peer insert) are
        // deferred to the `authed` block below — see F2.
        self.peers.last_hello_ms = now;
        self.roster.heard(src, None, rssi, now);
        let mut out = [0u8; crate::ota_mesh::OTAN_FRAME_MAX];
        let id = self.id;
        let action = match f {
            OtaFrame::Meta { target, session, m, sig } => {
                self.ota_leaf.on_meta(target, session, m, sig, src, id, now)
            }
            OtaFrame::Data { target, session, seq, payload } => {
                self.ota_leaf.on_data(target, session, seq, payload, src, id, now, &mut out)
            }
            // A NAK is leaf→gateway; the gateway consumes it inside its blocking relay
            // loop, never here. A leaf ignores it.
            OtaFrame::Nak { .. } => LeafAction::None,
        };
        // F2 (oracle LOW): only a frame the leaf-OTA state machine ACCEPTED may mutate volatile
        // mesh state. A valid Meta arms the session (on_meta sets `active` + `gateway_mac = src`
        // ONLY after the ed25519 + freshness gates pass); a valid Data/Complete belongs to that
        // armed session (on_data rejects any other src/session). A spoofed or replayed OTA-shaped
        // frame fails those gates → never arms → NOT authed → it cannot pin the leaf's channel,
        // reset its owner-silence (suppressing re-election), or squat a peer-table slot pre-auth.
        // (The relayed image is itself ed25519-signed, so this only closes the pre-session spoof
        // window — hence LOW — but it keeps unauthenticated frames off the volatile mesh state.)
        let authed = matches!(action, LeafAction::Nak(_) | LeafAction::Complete(_, _))
            || (self.ota_leaf.is_active() && self.ota_leaf.gateway_mac() == src);
        if authed {
            // #3b: an ACCEPTED OTA frame proves the gateway is audible on THIS channel (the relay
            // runs on ESP_NOW_FIXED_CHANNEL). Treat it like the owner's HELLO — reset the
            // owner-silence timer AND lock the channel — so the leaf STOPS the scan hop and STAYS
            // on ch6 for the rest of the transfer. This is what lets the FIRST caught OTAM (caught
            // while the leaf was mid-hop) pin the leaf so it hears the OTAD chunks + OTAM resends.
            self.last_owner_heard_ms = now;
            if !self.relay.is_gateway {
                self.scan_locked = true;
            }
            // Register the gateway for the unicast OTAN back-channel (needed before the Nak send;
            // #28: bounded LRU eviction when the table fills).
            self.ensure_peer(src, now);
        }
        match action {
            LeafAction::Nak(n) => {
                let gw = self.ota_leaf.gateway_mac();
                self.send_to(&gw, &out[..n]);
            }
            LeafAction::Complete(slot, build) => {
                // Leaf mesh-OTA → is_leaf_ota=true → confirm via hear-a-frame on next boot.
                crate::ota::activate(slot, build, true); // reboots on success
            }
            LeafAction::None | LeafAction::Abort => {}
        }
    }

    /// #40 self-test (HOLE-1): has this node decoded ≥1 valid inbound `SMOLv1` frame since
    /// boot? This is the leaf's mesh-terms health proof (radio+parse+RX work on the new
    /// image) — the leaf analog of `reached_dhcp`, which a credential-less leaf never hits.
    pub fn heard_valid_frame(&self) -> bool {
        self.peers.last_hello_ms != 0
    }

    /// #40: look up a leaf's MAC (from the #27 roster, learned via its HELLOs) so the
    /// gateway can unicast an OTA relay to it. `None` until the leaf has been heard.
    pub fn mac_for_id(&self, id: u8) -> Option<[u8; 6]> {
        self.roster.mac_for_id(id)
    }

    /// #40 #3: eviction-proof MAC lookup for the armed leaf-OTA install. Prefers the LIVE
    /// roster (refreshing the sticky cache whenever the leaf is addressable), and falls back
    /// to the cached `(leaf_id, mac)` when the LRU roster has EVICTED the leaf during the
    /// mesh-deaf relay. The cache is set here on first sight and cleared by `record_leaf_ota`
    /// on a terminal/exhausted outcome — so it holds for exactly one install session. This is
    /// the fix for the a5d9b33 canary's `mac-unknown` dominance (relay could rarely even start).
    pub fn mac_for_id_sticky(&mut self, id: u8) -> Option<[u8; 6]> {
        if let Some(mac) = self.mac_for_id(id) {
            self.leaf_ota_mac = Some((id, mac)); // freshest wins; refresh the session cache
            return Some(mac);
        }
        if let Some((cid, mac)) = self.leaf_ota_mac {
            if cid == id {
                return Some(mac); // roster evicted it mid-session → use the session cache
            }
        }
        // #68 roster-admission robustness: the roster (a 16-slot LRU with no staleness reaping)
        // can EVICT a leaf that HELLOs sparsely while a chatty peer stays resident — so a leaf the
        // gateway currently RELAYS/STATs (id8, live) can be absent from `mac_for_id`, silently
        // no-arming its retained install. The stat_cache holds the id↔MAC of every recently-heard
        // leaf (freshness-gated), so resolve from there as a last resort → any STAT-heard leaf
        // stays armable. If it's genuinely off-air, the entry ages past STAT_FRESH_MS → None (no
        // arm to a gone leaf; a stale ghost can't fake reachability).
        let mac =
            self.stat_cache
                .mac_for(id, now_ms(), crate::net::wifi::STAT_FRESH_MS)?;
        self.leaf_ota_mac = Some((id, mac));
        Some(mac)
    }

    /// #28: register `mac` as an ESP-NOW unicast peer, evicting the least-valuable existing peer
    /// first when the HW table is full (`ESP_NOW_PEER_CAP`, which includes the broadcast peer).
    /// This is the bound that stops the mesh ceilinging at ~20 nodes: esp-wifi has no auto-eviction
    /// and `add_peer` silently `Err`s once full, so a large fleet's later joiners could otherwise
    /// never be unicast (HELLO→ACK never latches `Connected`; a gateway's RELAYACK/OTAN never
    /// lands). No-op if the peer already exists. Routed through by every unicast-reply add-peer site
    /// (SNK / HELLO / BEACON / RELAY frames, the OTA back-channel, and the relay target).
    fn ensure_peer(&self, mac: [u8; 6], now: u64) {
        if self.esp_now.peer_exists(&mac) {
            return;
        }
        // Evict the least-valuable peer(s) until under cap. Bounded: a `None` victim (everything
        // left is protected) or a `remove_peer` error breaks out rather than spinning — leaving
        // the final `add_peer` to `Err` exactly as it did before the fix (never worse than today).
        while matches!(self.esp_now.peer_count(), Ok(c) if c.total_count >= ESP_NOW_PEER_CAP) {
            let Some(victim) = self.peer_evict_victim(mac, now) else {
                break;
            };
            if self.esp_now.remove_peer(&victim).is_err() {
                break;
            }
        }
        let _ = self.esp_now.add_peer(PeerInfo {
            interface: EspNowWifiInterface::Station,
            peer_address: mac,
            lmk: None,
            channel: None,
            encrypt: false,
        });
    }

    /// #28: pick the least-valuable HW peer to evict. Walks the ESP-NOW peer list (`fetch_peer`
    /// SKIPS broadcast/multicast, so only unicast peers are candidates) and ranks each by the
    /// roster value-key, with a peer no longer in the roster (a ghost the roster already dropped)
    /// sorted BELOW every live peer so it goes first. NEVER evicts the MAC we're about to add, the
    /// BROADCAST peer, or the active leaf-OTA relay target (`leaf_ota_mac` — its sticky MAC must
    /// survive the mesh-deaf relay). `None` when nothing is evictable (all remaining peers protected).
    ///
    /// Broadcast belt-and-suspenders (nebula finding): `fetch_peer` is documented to already skip
    /// broadcast/multicast (so it can't be a candidate), and evicting broadcast would be
    /// catastrophic — `esp_now_send(ff:ff…)` would return NOT_FOUND and this node's HELLOs would
    /// silently stop egressing, dropping it off the mesh. We therefore ALSO guard it explicitly, so
    /// the code is self-evidently safe without depending on that external `fetch_peer` contract.
    fn peer_evict_victim(&self, adding: [u8; 6], now: u64) -> Option<[u8; 6]> {
        let protect = self.leaf_ota_mac.map(|(_, m)| m);
        let mut victim: Option<[u8; 6]> = None;
        let mut victim_rank: (bool, bool, bool, i32, u64) = (true, true, true, i32::MAX, u64::MAX);
        let mut from_head = true;
        while let Ok(p) = self.esp_now.fetch_peer(from_head) {
            from_head = false;
            let mac = p.peer_address;
            if mac == adding || mac == BROADCAST_ADDRESS || Some(mac) == protect {
                continue;
            }
            // Rank = (is_live, id_known, connected, rssi, last_heard); LOWER = evict first. A ghost
            // (not in the roster) is `is_live=false` → below any live peer regardless of the rest.
            let rank = match self.roster.value_key_for_mac(mac, now) {
                Some((idk, conn, rssi, heard)) => (true, idk, conn, rssi, heard),
                None => (false, false, false, i32::MIN, 0),
            };
            if victim.is_none() || rank < victim_rank {
                victim = Some(mac);
                victim_rank = rank;
            }
        }
        victim
    }

    /// #40 #3: the leaf's OTA RX-diag `(otam_heard, on_meta_verdict, otan_sent)` — `main`
    /// beacons it via `broadcast_ldbg` so a headless canary names (a)/(b)/(c) for a `relay-failed`.
    /// `espnow`-scoped: `ota_leaf` (the receive session) only exists in the mesh build.
    #[cfg(feature = "espnow")]
    pub fn ota_leaf_dbg(&self) -> (u16, u8, u16) {
        self.ota_leaf.dbg()
    }

    /// #161: a read-only snapshot of a mesh-OTA THIS leaf is RECEIVING, for the dedicated
    /// on-board OTA screen — `main` paints [`crate::ota_screen`] over the frozen app frame while
    /// this is `Some`, so an inbound transfer AUTO-takes the glass (not a menu item). `None` in
    /// steady state. Resolves the feeding gateway's MAC → a roster id for the "from <noun>" line.
    /// READ-ONLY: reads the leaf receive session + roster, mutates neither. `espnow`-scoped like
    /// `ota_leaf_dbg` (the `ota_leaf` receive session only exists in the mesh build).
    #[cfg(feature = "espnow")]
    pub fn ota_rx_view(&self) -> Option<crate::ota::OtaRxView> {
        let (done, total, build, gw_mac) = self.ota_leaf.rx_progress()?;
        Some(crate::ota::OtaRxView {
            source_id: self.roster.id_for_mac(gw_mac),
            hop: 1, // leaf-mesh-OTA is single-hop (gateway→leaf) today
            build,
            done,
            total,
        })
    }

    /// Current peer-link state as an [`LedState`], evaluated at `now_ms`.
    /// One of `Idle` / `PeerDetected` / `Connected` (never `WifiSync` — that is
    /// owned by the boot-time WiFi burst, not the steady-state loop).
    pub fn peer_led_state(&self, now_ms: u64) -> LedState {
        self.peers.state(now_ms)
    }
}

/// Encode `"<prefix>NNN"` (3-digit zero-padded id) into `out`; returns length.
fn encode_id_frame(prefix: &[u8], id: u8, out: &mut [u8]) -> usize {
    out[..prefix.len()].copy_from_slice(prefix);
    out[prefix.len()] = b'0' + (id / 100) % 10;
    out[prefix.len() + 1] = b'0' + (id / 10) % 10;
    out[prefix.len() + 2] = b'0' + id % 10;
    prefix.len() + 3
}

/// Encode a BENCH beacon `"SMOLv1 BEACON NNN SSSSS EEEEE"` into `out`; returns
/// length. `seq`/`echo` are rendered as 5-digit zero-padded decimals (mod
/// 100000) — plenty of range for a link test and keeps the frame fixed-width.
fn encode_beacon(id: u8, seq: u32, echo: u32, out: &mut [u8]) -> usize {
    let mut n = 0;
    out[..BEACON_PREFIX.len()].copy_from_slice(BEACON_PREFIX);
    n += BEACON_PREFIX.len();
    out[n] = b'0' + (id / 100) % 10;
    out[n + 1] = b'0' + (id / 10) % 10;
    out[n + 2] = b'0' + id % 10;
    n += 3;
    out[n] = b' ';
    n += 1;
    write_u5(seq, &mut out[n..]);
    n += 5;
    out[n] = b' ';
    n += 1;
    write_u5(echo, &mut out[n..]);
    n += 5;
    n
}

// (write_u5 / write_u10 / parse_id / parse_u5 / parse_u10 moved to `net::wire`, glob-imported.)

/// Encode a TIME frame `"SMOLv1 TIME NNN UUUUUUUUUU SSSSSSSSSS"` into `out`;
/// returns length (37). `unix`/`synced_at` are 10-digit zero-padded decimals —
/// 10 digits spans the whole u32 range, so (unlike [`write_u5`]) no modulo clamp
/// is needed. Pure + fixed-width so a serial sniffer and a host unit test can
/// both read it. Mirrors [`encode_beacon`].
fn encode_time(id: u8, unix: u32, synced_at: u32, out: &mut [u8]) -> usize {
    let mut n = 0;
    out[..TIME_PREFIX.len()].copy_from_slice(TIME_PREFIX);
    n += TIME_PREFIX.len();
    out[n] = b'0' + (id / 100) % 10;
    out[n + 1] = b'0' + (id / 10) % 10;
    out[n + 2] = b'0' + id % 10;
    n += 3;
    out[n] = b' ';
    n += 1;
    write_u10(unix, &mut out[n..]);
    n += 10;
    out[n] = b' ';
    n += 1;
    write_u10(synced_at, &mut out[n..]);
    n += 10;
    n
}

/// Parse an inbound payload into a [`Frame`], or `None` if it isn't ours.
/// #278/#269 SECURITY BOUNDARY — the one route an ELECT announcement may take to the air.
///
/// A leaf cannot verify a channel announcement before acting on it: `coex_background_scan` is
/// hardcoded `false` in esp-radio 0.18, so peeking at another channel costs the very association it
/// would need if the announcement turned out to be a lie. It must TRUST the frame. That makes an
/// unauthenticated ELECT a remote fleet-stranding primitive — "everybody move to channel N", with no
/// cheap way for a leaf to detect it — so #190's group-MAC trailer is not a bonus here, it is the
/// thing that makes trusting the frame safe.
///
/// [`Self::send_to`] is the choke that appends that trailer (`should_group_mac` admits any
/// non-OTA-family `SMOLv1 ` frame that fits the MTU, and `SMOLv1 ELECT ` is 61 B + 9 B = 70 B).
/// `send_arb_raw` deliberately does NOT append it — correct for the #237 OTA arbitration frames it
/// exists for, catastrophic for this one.
///
/// ⚠️ THE REGRESSION THIS INVITES, named so it is not discovered later: this body is one line, and
/// the one-line edit that breaks the fleet ("just use the other sender") compiles clean, passes every
/// test, and looks like a simplification. `tools/check_elect_send_path.py` reads this impl and fails
/// if it names any sender but `send_to`, or if a second implementation appears. Do not delete that
/// check because this comment exists — the comment is what failed last time.
/// #548 the Tapstone USB-serial gateway's view of the radio. The line codec is
/// `net::ts_lines`; the USB side and the main-loop driver are `crate::ts_gw`.
#[cfg(feature = "tapstone-gw")]
impl RadioManager {
    /// Forward one received MATCH frame to USB as `@TS1 RX …`, straight from the RX drain: no
    /// queue, so a frame is on the wire the same pass `service` pulls it off the radio.
    fn ts_forward(&mut self, src: [u8; 6], rssi: i32, verdict: MacVerdict, raw: &[u8], now: u64) {
        use crate::net::ts_lines::{self, Show, Trailer};
        // Liveness and roster, like any other peer frame. The id is NOT learned from the frame's
        // header byte: that is a claim inside an unverified payload, and the roster's ids are the
        // ones `send_to_id`-style unicast resolves against, learned from HELLO.
        self.peers.last_hello_ms = now;
        self.roster.heard(src, None, rssi, now);
        let trailer = match verdict {
            MacVerdict::Ok { .. } => Trailer::Verified,
            MacVerdict::BadTag => Trailer::BadTag,
            MacVerdict::Unkeyed => Trailer::Absent,
        };
        let (frame, mac_ok) = ts_lines::forward(raw, trailer);
        // `<src>` is the LINK-layer sender (the arena keeps it apart from the header's `src`):
        // the roster's id for this MAC, else the header's claim, else 0 for a runt with neither.
        let src_id = self
            .roster
            .id_for_mac(src)
            .or_else(|| frame.get(ts_lines::MATCH_SRC_OFFSET).copied())
            .unwrap_or(0);
        let rssi = rssi.clamp(i8::MIN as i32, i8::MAX as i32) as i8;
        esp_println::println!("{}", Show(|f| ts_lines::write_rx(f, src_id, rssi, mac_ok, frame)));
        // tapstone#132 (c): the station hears the air too. A frame whose trailer FAILED is not
        // handed to the seat (a forged commit is a forged result); an unkeyed one is, as the
        // fleet's observe-mode accepts it.
        #[cfg(feature = "tapstone-station")]
        if !matches!(trailer, Trailer::BadTag) {
            self.ts_inbox.push(src_id, false, frame);
        }
    }

    /// Send one MATCH frame to node `dst` (255 = broadcast) through the `send_to` choke, so it
    /// carries the #190 trailer exactly like every other SMOLv1 frame. `Ok` means the driver
    /// accepted it, not that `dst` received it (ESP-NOW's delivery callback is not awaited).
    pub fn ts_send(&mut self, dst: u8, frame: &[u8]) -> Result<(), crate::net::ts_lines::Reason> {
        use crate::net::ts_lines::Reason;
        // tapstone#132 (c): the arena on this board's USB reaches this board's own seat here, and
        // hears nothing back over the air (the station answers up the USB).
        #[cfg(feature = "tapstone-station")]
        {
            let seat = crate::tapstone_station::station_node(self.id);
            if dst == 255 || dst == seat {
                self.ts_inbox.push(seat, true, frame);
                if dst == seat {
                    return Ok(());
                }
            }
        }
        let mac = if dst == 255 {
            BROADCAST_ADDRESS
        } else if dst == self.id {
            return Err(Reason::SelfDst);
        } else {
            let mac = self.roster.mac_for_id(dst).ok_or(Reason::UnknownDst)?;
            self.ensure_peer(mac, now_ms());
            mac
        };
        if self.send_to(&mac, frame) {
            Ok(())
        } else {
            Err(Reason::SendFailed)
        }
    }

    /// Fresh, id-known roster entries as `(id, mac, rssi)` into `out`; returns how many.
    pub fn ts_roster(&self, now: u64, out: &mut [(u8, [u8; 6], i8); ROSTER_CAP]) -> usize {
        let mut n = 0;
        for node in self.roster.nodes.iter() {
            if !node.used || !node.id_known || now.saturating_sub(node.last_heard_ms) > ROSTER_STALE_MS {
                continue;
            }
            out[n] = (node.id, node.mac, node.rssi.clamp(i8::MIN as i32, i8::MAX as i32) as i8);
            n += 1;
        }
        n
    }

    /// This node's station MAC, as the arena's port discovery matches it (spec D8).
    pub fn ts_self_mac(&self) -> [u8; 6] {
        self.self_mac
    }

    /// This node's mesh id.
    pub fn ts_node_id(&self) -> u8 {
        self.id
    }

    /// Never true on the gateway (see the `#548` guards); the driver checks it anyway and says so
    /// loudly, because "never the crown" is the property the arena's timing rests on.
    pub fn ts_is_crown(&self) -> bool {
        self.relay.is_gateway
    }
}

impl mesh_elect::GroupMacSink for RadioManager {
    fn send_group_mac(&mut self, dst: &[u8; 6], frame: &[u8]) {
        self.send_to(dst, frame);
    }
}

fn parse_frame(data: &[u8]) -> Option<Frame<'_>> {
    // MMO-snake frames are the hot path in the game; try them first. `parse_snk`
    // validates prefix/length/ver itself and degrades on unknown ver.
    if data.starts_with(snake_core::SNK_PREFIX) {
        return snake_core::parse_snk(data).map(Frame::Snk);
    }
    // #57 Mesh Familiar: FAM diverges from SNK at prefix byte 7 ('F' vs 'S'), so this
    // prefix check never collides. `parse_fam` validates length/kind/seed itself.
    if data.starts_with(FAM_PREFIX.as_slice()) {
        return parse_fam(data).map(Frame::Fam);
    }
    if let Some(rest) = data.strip_prefix(HELLO_PREFIX) {
        return parse_id(rest).map(Frame::Hello);
    }
    if let Some(rest) = data.strip_prefix(ACK_PREFIX) {
        return parse_id(rest).map(Frame::Ack);
    }
    if let Some(rest) = data.strip_prefix(BEACON_PREFIX) {
        // "NNN SSSSS EEEEE": id (3) space seq (5) space echo (5) = 15 bytes.
        if rest.len() >= 15 {
            let seq = parse_u5(&rest[4..9])?;
            let echo = parse_u5(&rest[10..15])?;
            return Some(Frame::Beacon { seq, echo });
        }
        return None;
    }
    if let Some(rest) = data.strip_prefix(TIME_PREFIX) {
        // "NNN UUUUUUUUUU SSSSSSSSSS": id (3) space unix (10) space
        // synced_at (10) = 25 bytes. Freshness (not identity) drives adoption, but
        // the sender id IS retained now — for adoption provenance (Bench's
        // `adopt<Noun>` own-status) and to learn ids into the roster. This reads a
        // field already on the wire; the TIME frame format is unchanged.
        if rest.len() >= 25 {
            let id = parse_id(&rest[0..3])?;
            let unix = parse_u10(&rest[4..14])?;
            let synced_at = parse_u10(&rest[15..25])?;
            return Some(Frame::Time { id, unix, synced_at });
        }
        return None;
    }
    if let Some((src_id, msgid, frag, count, chunk)) = parse_relay(data) {
        return Some(Frame::Relay { src_id, msgid, frag, count, chunk });
    }
    if let Some((msgid, bitmap)) = parse_relayack(data) {
        return Some(Frame::RelayAck { msgid, bitmap });
    }
    // #124 multi-hop variants. Order vs RELAY/RELAYACK is moot — `strip_prefix` is exact and UP2
    // diverges from RELAY at byte 7 (`'U'` vs `'R'`), RELAYACK2 from RELAYACK at byte 15 — so a
    // non-escalated leaf's plain frames never mis-classify (byte-identical) and vice-versa.
    if let Some((origin, env_msgid, hop, inner)) = parse_up2(data) {
        return Some(Frame::Up2 { origin, env_msgid, hop, inner });
    }
    if let Some((target, msgid, bitmap, hop)) = parse_relayack2(data) {
        return Some(Frame::RelayAck2 { target, msgid, bitmap, hop });
    }
    if let Some(rest) = data.strip_prefix(BATT_PREFIX) {
        // The rest is the verbatim `BATT|…` payload (no length byte).
        return Some(Frame::Batt(rest));
    }
    if let Some(rest) = data.strip_prefix(GRID_PREFIX) {
        // Twin of BATT (issue #16): the rest is the verbatim `GRID|…` payload.
        return Some(Frame::Grid(rest));
    }
    // #13 Stage B freshness variants. Exclusive from BATT/GRID (the `2` at byte 11 vs the
    // trailing space), so order is moot; kept adjacent to their base tag.
    if let Some((seq, payload)) = parse_dl(BATT2_PREFIX, data) {
        return Some(Frame::Batt2 { seq, payload });
    }
    if let Some((seq, payload)) = parse_dl(GRID2_PREFIX, data) {
        return Some(Frame::Grid2 { seq, payload });
    }
    if let Some(rest) = data.strip_prefix(CFG_PREFIX) {
        // #21/#56 leaf-relay: "NNN<KEY><value>" — 3-ASCII target id, a 1-byte config KEY,
        // then the verbatim value (to end-of-frame; empty = clear that key). `parse_id`
        // rejects short/non-digit and guarantees `rest.len() >= 3`. The byte after the id
        // is the KEY; `&rest[4..]` is its value (an empty slice for a keyed clear like
        // "007S"). A key-less frame (id only, `rest.len() == 3`) is read as an empty-value
        // clear on the SCREEN key — #56 back-compat with the pre-key `default_screen` wire.
        // Unknown keys parse fine here and are dropped at the leaf's per-key dispatch.
        let target = parse_id(rest)?;
        let (key, value): (u8, &[u8]) = match rest.get(3) {
            Some(&k) => (k, &rest[4..]),
            None => (crate::net::wifi::CFG_KEY_SCREEN, &rest[3..]),
        };
        return Some(Frame::Cfg { target, key, value });
    }
    if let Some(rest) = data.strip_prefix(STAT_PREFIX) {
        // #50b leaf-status uplink: "NNN<value>" — 3-ASCII SENDER id then the verbatim
        // `<screen>:<page>` value (to end-of-frame; empty = none). `parse_id` rejects
        // short/non-digit and guarantees `rest.len() >= 3`, so `&rest[3..]` never panics.
        let src = parse_id(rest)?;
        return Some(Frame::Stat { src, value: &rest[3..] });
    }
    // #382 CONTINUATION — MUST be tried BEFORE the DIAG arm below. `DIAG_PREFIX` is a strict
    // prefix of `DIAGC_PREFIX` ("SMOLv1 DIAG " vs "SMOLv1 DIAGC "), so a parser that tries DIAG
    // first matches EVERY continuation as a DIAG whose record begins "C<part>" — a well-formed
    // frame silently decoded as a malformed one, which is the worst shape of parse bug because
    // nothing errors. The compile-time assert beside `DIAGC_PREFIX` proves the two prefixes still
    // nest; this ordering is what makes that harmless.
    if let Some(rest) = data.strip_prefix(DIAGC_PREFIX) {
        // "NNN<part><slice>": 3-ASCII sender id, ONE ASCII digit part, then the slice. `parse_id`
        // guarantees `rest.len() >= 3`; the part digit needs its own length check because
        // `parse_id` knows nothing about the extra byte.
        let src = parse_id(rest)?;
        let part = *rest.get(3)?;
        if !part.is_ascii_digit() {
            return None; // not our frame shape — refuse rather than guess at an index
        }
        return Some(Frame::DiagCont { src, part: part - b'0', value: &rest[4..] });
    }
    if let Some(rest) = data.strip_prefix(DIAG_PREFIX) {
        // #70/#49 observability uplink: "NNN<record>" — 3-ASCII SENDER id then the verbatim
        // key=val DIAG record (to end-of-frame; empty = none). Same `parse_id` guard as STAT.
        let src = parse_id(rest)?;
        return Some(Frame::Diag { src, value: &rest[3..] });
    }
    if let Some(rest) = data.strip_prefix(SCAN_PREFIX) {
        // #71 observability uplink: "NNN<record>" — 3-ASCII SENDER id then the verbatim WiFi-scan
        // record (to end-of-frame; empty = none). Twin of the DIAG arm.
        let src = parse_id(rest)?;
        return Some(Frame::Scan { src, value: &rest[3..] });
    }
    // #278/#269: the crown's channel announcement. `mesh_elect::wire::parse` owns the whole
    // decode — exact length, every field digit-checked, channel range-checked at the boundary —
    // because this frame is the one that can RETUNE a leaf's radio, and a leaf cannot verify an
    // announcement before acting on it. Deliberately last: it is the rarest frame (one crown, one
    // per beacon interval) and every arm above is a cheaper prefix match.
    if let Some(f) = mesh_elect::wire::parse(data) {
        return Some(Frame::Elect(f));
    }
    None
}

// -------------------------------------------------------------------------
// Public flow used by `main` under `--features espnow`.
// -------------------------------------------------------------------------

/// The manager, built into its `StaticCell` in a frame of its own (tapstone#132, 2026-10-01).
///
/// Built by value inside `start()`, the 20 KB struct sat in `start()`'s poll frame, and that poll
/// is inlined into `run()`'s: so it held 20 KB of `run()`'s 30 KB frame for the whole life of the
/// program, not just at boot. On the S3 tapstone station the periodic `diag_record` →
/// `read_net_cfg` chain then summed to 44,864 B against a 43,828 B `.stack`, and both shrines
/// rebooted with stack-overflow panics. Not inlined, the temporary exists only while this function
/// runs, once, at boot: `run()`'s frame went from 30,304 B to 9,200 B (`tools/check_stack_depth.py`
/// gates the whole chain now, this boot peak included).
#[inline(never)]
fn build_radio(
    p: WifiPeripherals,
    id: u8,
    spawner: embassy_executor::Spawner,
) -> Option<&'static mut RadioManager> {
    static RADIO: static_cell::StaticCell<RadioManager> = static_cell::StaticCell::new();
    RadioManager::new(RADIO.uninit(), p, id, spawner)
}

/// Bring the radio up, run a REAL WiFi -> DHCP -> SNTP burst (fast-blinking the
/// blue LED throughout), then TIME-SHARE-switch the single radio to ESP-NOW.
///
/// Returns the live `RadioManager` (now in ESP-NOW mode) and the synced Unix
/// time (or `None` if the burst failed — the clock then free-runs). The LED is
/// left in whatever physical state the last fast-blink tick set; `main`'s loop
/// immediately takes over and drives it from the peer state.
///
/// Credentials come from `crate::secrets` (git-ignored; repo is public). The
/// burst genuinely runs DHCP + SNTP against the STA device, which esp-wifi hands
/// out once alongside the ESP-NOW handle — we drive it here, then drop it before
/// pinning the ESP-NOW channel, so the single radio is never double-driven.
pub async fn start(
    p: WifiPeripherals,
    id: u8,
    // #335 STEP T: threaded from `#[esp_rtos::main]` so `RadioManager::new` can spawn
    // `net_task` onto the executor that is actually running this future.
    spawner: embassy_executor::Spawner,
    // #20: `main` passes the responsive tick (poll button + "Syncing…" redraw +
    // LED fast-blink); returns true to ABORT the boot burst (a long-press → boot
    // ends early and proceeds straight to the Menu). Replaces the old internal
    // LED-only closure, keeping this radio module UI-agnostic — it just calls
    // `tick() -> bool`.
    tick: &mut dyn FnMut() -> bool,
    // #89 Stage 1: painted on each assoc/DHCP/SNTP yield so the boot screen shows a
    // LIVE clock through the sync window (UI-agnostic — the draw lives in `main`). Not
    // called during the still-blocking MQTT tail, which freezes as before.
    render: &mut dyn FnMut(),
    batt: &mut crate::batt::BattCache,
    grid: &mut crate::grid::GridCache,
) -> (Option<&'static mut RadioManager>, Option<u32>) {
    // #335 STEP T: the manager is built into a `StaticCell` and handed out by reference,
    // and this is a MEMORY-LAYOUT decision, not a style one.
    //
    // `RadioManager` is 17,216 B. Returned BY VALUE it was materialised in two places that
    // the compiler cannot overlay: inside `start()`'s own future (held across the boot
    // `burst_ntp().await`) and again as `run()`'s `radio` local (held across every
    // main-loop `.await`). Those live in DIFFERENT variants of `run()`'s async state
    // machine, so the enum takes the max of the two rather than sharing one slot — and the
    // measured `__embassy_main::POOL` carried BOTH, plus 17,280 B of padding reserving the
    // slot for the other variant. Measured with `-Zprint-type-sizes`.
    //
    // Behind a `StaticCell` the struct lives in `.bss` exactly once and both futures hold a
    // 4-byte reference. The bytes do not vanish — they move from a doubled-and-padded
    // future into a single static — but that is the whole point: `.bss` grows by 17,216 and
    // the futures shrink by roughly twice that, so the DRAM stack region (which is what is
    // left after `.bss`) grows back. See the PR body's A/B table.
    // Prime the net-record mirror DIAG reads (tapstone#132): here at boot, not under DIAG, and not
    // inside `build_radio` either, whose 24 KB frame it would sit on (measured: 44,752 B, over .stack).
    let _ = crate::ota::read_net_cfg();
    let Some(radio) = build_radio(p, id, spawner) else {
        return (None, None);
    };

    // --- WiFi burst for NTP; `main`'s responsive `tick` runs inside every busy-
    // wait loop (LED fast-blink + "Syncing…" redraw + long-press abort). `batt`/
    // `grid` ride along: the same burst runs the MQTT downlink at its tail to seed
    // the Batt/Grid screens at boot. If `tick` returns true (abort), the burst
    // returns early (no sync) and boot proceeds straight to the Menu.
    // #23 stage 3-4: the boot MQTT session (inside the burst) runs the single-gateway
    // election over the retained `smol/mesh/channel`; `elect` returns whether I own the
    // mesh (coexist gateway) or must demote to a scanning leaf.
    let mut elect = crate::net::wifi::MeshElect::new(id);
    elect.now_ms = now_ms(); // seed the ONE clock the stale-owner timeout runs on
    elect.boot = true; // #51 return-flap: never displace a different owner already in the MC
    // #gateway-election LAYER 2: seed the mesh channel so the BOOT election can recompute co_channel
    // from the LIVE AP (mqtt_session reads current_ap_info) — WITHOUT this the boot resolver's
    // co_channel stayed false and the co-channel seize could never fire at boot (the regression).
    elect.mesh_channel = ESP_NOW_FIXED_CHANNEL;
    #[cfg_attr(feature = "tapstone-gw", allow(unused_mut))]
    let mut ota_offer: Option<crate::ota::Announce> = None;
    #[cfg_attr(feature = "tapstone-gw", allow(unused_mut))]
    let mut config_offer: Option<crate::app::DefaultScreen> = None;
    #[cfg_attr(feature = "tapstone-gw", allow(unused_mut))]
    let mut install_requested = false;
    #[cfg(not(feature = "tapstone-gw"))]
    let (reached_dhcp, synced) = radio.burst_ntp(
        batt,
        grid,
        &mut elect,
        &mut ota_offer,
        &mut config_offer,
        &mut install_requested,
        tick,
        render,
    ).await;
    // #548: the Tapstone gateway skips the boot burst entirely — no association, no DHCP, no
    // SNTP, no broker election. So it boots as a leaf with no elected owner (`elect.owner_id` is
    // its own id), never publishes an `MC`, and so can never be the crown. Time comes from the
    // mesh (TIME adoption), as on any credential-less leaf.
    #[cfg(feature = "tapstone-gw")]
    let (reached_dhcp, synced): (bool, Option<u32>) = {
        let _ = (batt, grid, tick, render);
        log::info!("smol #548: tapstone gateway — WiFi off, skipping the boot burst");
        (false, None)
    };
    // #6 OTA: stash any gated boot-time announce for `main` to fetch after boot.
    radio.ota_offer = ota_offer;
    // #21: stash the boot-time default-screen config so `main` seeds the boot screen
    // from it (the reconciled per-node config), falling back to DEFAULT_APP if absent.
    radio.config_offer = config_offer;
    // #33: stash a boot-time install command (retained) so `main` fetches after boot.
    radio.install_requested = install_requested;

    // OTA MF-1 / #40 HOLE-1 — ROLE-AWARE first-boot self-test.
    // A node that reached DHCP has a working uplink → confirm NOW (DHCP is the gateway's
    // health proof; a broken-WiFi image can't reach it, so a healthy image won't
    // false-rollback). A node that did NOT reach DHCP is a LEAF (it can never win the
    // gateway election): confirming on `reached_dhcp=false` here would roll back EVERY
    // mesh-OTA (the credential-less leaf never does DHCP). So a leaf DEFERS its self-test
    // to the main loop, which confirms on the mesh predicate (heard ≥1 valid SMOLv1 frame
    // within N s) instead. `boot_confirm(true)` may still reboot-on-nothing (no-op if the
    // image is already Valid). See main.rs `leaf_selftest_pending`.
    if reached_dhcp {
        crate::ota::boot_confirm(true);
    }

    // #23: GATEWAY iff we reached DHCP AND won the election (lowest-id owner). A board
    // that reached DHCP but LOST (a lower-id owner already holds it) demotes to leaf.
    // `synced` stays best-effort for TIME (mesh-time adoption handles an unsynced GW).
    radio.relay.is_gateway = reached_dhcp && elect.i_am_owner;
    radio.elected_owner = elect.owner_id;
    radio.elected_owner_channel = elect.owner_channel; // #gateway-election reliability (leaf-lock guard)
    // #51 B: if we associated, seed the initial RSSI-to-AP so the first recovery
    // election already has a real signal-strength reading to compare on.
    if reached_dhcp {
        if let Ok(r) = radio.controller.rssi() {
            radio.my_rssi_to_ap = r.clamp(-127, 0) as i8;
        }
    }
    // #217 rung-3 (HW-fix v900): do NOT reassoc at crown-assumption. burst_ntp's boot association
    // (used for DHCP/NTP/boot-MQTT) must NOT be torn down here — `start()` time-share-switches to
    // ESP-NOW immediately after, so a disconnect + pinned-reconnect would never complete → the crown
    // ends un-associated → no telemetry. (v900 regression: `my_ap_channel` defaulted to 0, so the
    // off_channel gate fired for EVERY crown, not just off-channel ones.) Co-channel is only required
    // in the OTA/coexist window (crown fetching WHILE serving the mesh) — achieved JUST-IN-TIME at
    // the pre-fetch 2B gate, where run_ota_fetch's assoc-wait absorbs the reconnect and the
    // strand-guard gates OTA. Here we ONLY capture the REAL associated channel so off_channel is
    // accurate for 2B + DIAG; crown stays Normal at boot (not pre-judged).
    if radio.relay.is_gateway {
        if let Some((ap_ch, _, _)) = crate::net::current_ap_info() {
            radio.my_ap_channel = ap_ch;
        }
    }
    // #23 fix: persist the boot election's staleness observation → a leaf's later
    // recovery re-election measures the owner's seq freshness FROM this first sample.
    radio.mc_seen_owner = elect.seen_owner;
    radio.mc_seen_seq = elect.seen_seq;
    radio.mc_seen_ms = elect.seen_ms;
    log::info!(
        "smol: relay role = {} (assoc+dhcp {}, elected-owner id{}, ntp {})",
        if radio.relay.is_gateway { "GATEWAY" } else { "leaf" },
        reached_dhcp,
        elect.owner_id,
        if synced.is_some() { "ok" } else { "miss" }
    );

    // --- #23 stage 1: PRODUCTION COEXIST (soak-proven, retire the burst) ---------
    // A GATEWAY (reached DHCP) STAYS WiFi-associated — the mesh rides its AP channel,
    // no ESP-NOW time-share teardown, so the flush is sub-second on the live link
    // (0/60 flush-window RX loss in the 30-min soak). A LEAF (didn't reach DHCP)
    // switches to ESP-NOW and discovers the mesh channel (stages 2-4). Under the
    // `coexist-soak` measurement feature the gateway additionally rides the pinned
    // ch1 (ESP_NOW_FIXED_CHANNEL) via the ClientConfiguration channel pin.
    if radio.relay.is_gateway {
        // Coexist gateway (elected owner): stay WiFi-STA, mesh rides my AP channel.
        log::info!("smol: coexist gateway — staying WiFi STA on AP channel (no teardown)");
    } else {
        // Leaf (no DHCP, or lost the election): drop to ESP-NOW and scan 1/6/11 for the
        // elected owner's HELLO — channel-agnostic discovery (stage 2).
        let _ = radio.switch(Mode::EspNow);
        log::info!("smol: leaf — scanning for gateway id{}", radio.elected_owner);
    }

    (Some(radio), synced)
}
