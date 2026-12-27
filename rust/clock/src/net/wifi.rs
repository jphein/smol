//! Phase 2 — WiFi STA bring-up + SNTP time sync (blocking, no async runtime).
//!
//! Also hosts the shared radio init used by Phase 3's ESP-NOW switching
//! (`crate::net::mode`).
//!
//! ## Single-radio reality (READ THIS)
//!
//! The ESP32-C3 has ONE 2.4 GHz radio tuned to ONE channel at a time. WiFi
//! (STA) and ESP-NOW share that PHY:
//!   * Associated to an AP -> radio sits on the AP's channel; ESP-NOW works
//!     only on that same channel (all peers must match it).
//!   * Want ESP-NOW on a fixed known channel -> drop the WiFi association and
//!     pin the channel yourself (time-sharing).
//!
//! `crate::net::mode::RadioManager` (Phase 3) makes this trade-off explicit.
//! Phase 2 uses only the WiFi-burst path: connect, DHCP, SNTP, done.
//!
//! We deliberately avoid an async executor and the git-only
//! `blocking-network-stack` crate; instead we drive `smoltcp` directly with a
//! tiny blocking poll loop, which keeps the dependency set on crates.io.

// In the `wifi`-only build every item below is live. When `espnow` is also on,
// `main` drives the radio through `net::mode` instead, so this module's SNTP
// path is present-but-unused; suppress the resulting dead-code noise there.
#![cfg_attr(feature = "espnow", allow(dead_code))]

extern crate alloc;

use core::net::Ipv4Addr;

use esp_hal::{
    // #335 P1.2: SoftwareInterruptControl / TimerGroup / SW_INTERRUPT / TIMG0 are gone from this
    // module — `esp_rtos::start` and the peripherals it consumes moved to `main`.
    peripherals::WIFI,
    rng::Rng,
    time::{Duration, Instant},
};
use esp_radio::wifi::{sta::{ScanMethod, StationConfig}, Config};

// #233: esp-radio 0.18's connect/disconnect are async-only; drive them to completion
// synchronously (the esp-rtos scheduler preempts the busy loop to run the radio task).
use embassy_futures::block_on;
// #335 STEP T: what is LEFT of the smoltcp import is the measure of the step. The interface,
// socket set, socket storage, the three socket types and the DHCP option all moved inside
// embassy-net; `IpAddress` survives because embassy-net re-uses smoltcp's wire types for
// endpoints, so this is now an address-formatting dependency rather than a stack one.
use smoltcp::wire::IpAddress;

// -------------------------------------------------------------------------
// Configuration (compile-time placeholders — set before flashing).
// -------------------------------------------------------------------------

// #142: WiFi creds are read at runtime from the single baked `WIFI_NETWORK` (ssid/pass) inside
// `associate` — no fixed SSID const, and (post-#142) no slot selection or un-brickable fallback.

/// NTP server IPv4. We hardcode an anycast IP so we need no DNS resolver in
/// the smoltcp build. time.cloudflare.com's NTP anycast address:
const NTP_SERVER_IP: Ipv4Addr = Ipv4Addr::new(162, 159, 200, 123);
const NTP_PORT: u16 = 123;

// #100 HA Mosquitto broker (v2 MQTT-native bridge): the leg is now the ACTIVE slot's own-VLAN
// broker, resolved at RUNTIME in `mqtt_session` from the NVS net-record (`active_broker()`) — a
// slot IS a (ssid, broker, ota) tuple, so the broker MUST follow the associated network (the
// quad-homed-broker rule: a cross-VLAN leg drops CONNACK). Not a compile-time const any more.

/// The retained downlink topic every node subscribes to for battery voltages, and
/// the uplink topic template `smol/<id>/telemetry` — see `mqtt_session`.
#[cfg(feature = "wifi")]
const BATT_TOPIC: &[u8] = b"smol/display/batt";

/// Twin of [`BATT_TOPIC`] (issue #16): the retained grid-power downlink. Subscribed
/// on the SAME MQTT session — one extra SUBSCRIBE on the already-open connection.
#[cfg(feature = "wifi")]
const GRID_TOPIC: &[u8] = b"smol/display/grid";

/// #23 stage 4: the retained single-gateway ELECTION topic — `MC|<owner_id>|<ch>|<seq>`.
/// Broker-mediated so it can't fragment (all gateways reach the one broker regardless
/// of channel); lowest owner_id wins; `seq` is the load-bearing liveness counter.
#[cfg(feature = "wifi")]
const MESH_CHANNEL_TOPIC: &[u8] = b"smol/mesh/channel";

/// luna #3: the roster on a FIXED, mesh-wide topic — retained, published by whichever board is crown.
/// The per-node `smol/<id>/peers` is keyed by the CROWN'S id, so a dashboard would need one mirror
/// per possible crown; unhardcodable, and exactly why the roster went dark when the crown moved (it
/// has moved twice in the last hour: id8 → id50 → id5). One fixed topic ends that class of bug. Same
/// shape and rationale as `smol/mesh/channel` above; the per-node publish stays for per-board history.
#[cfg(feature = "wifi")]
const MESH_PEERS_TOPIC: &[u8] = b"smol/mesh/peers";

/// #155 channel-drag OPERATOR LEVER: a retained hint the crown HONORS at claim time.
/// Payload = a decimal 2.4 GHz channel (the fleet uses `1`/`6`/`11`); an EMPTY payload (the
/// retain-clear) restores un-hinted behavior. The mesh channel is PHYSICALLY the crown's AP
/// channel (coexist single-radio: while associated the PHY sits on the AP's channel), so a hint
/// can only steer WHICH board holds the crown — a candidate whose LEARNED channel != the hint
/// refuses to claim (see the claim gate in `mqtt_session`), so the (re)election converges onto a
/// board already on the hinted channel and the fleet stops being dragged onto a weak AP. This
/// replaces JP's manual seq-forged `MC` plant with a first-class, documented control. Absent/empty
/// ⇒ the election is byte-identical to pre-#155. See issue #155 (option 3). SAFETY: an
/// unsatisfiable hint (no capable board on that channel) leaves the mesh crownless until the
/// operator clears the topic — the lever is deliberate, not automatic.
#[cfg(feature = "wifi")]
const MESH_CHANNEL_HINT_TOPIC: &[u8] = b"smol/mesh/channel_hint";

/// #gateway-election OPERATOR LEVER: the retained best-gateway METRIC. Payload = keyed weights
/// `c<n>r<n>n<n>u<n>` (co-channel / rssi / ntp-ACCEPTED-AND-IGNORED / uptime), the literal `legacy` (→
/// historical lowest-id + RSSI election), or empty (retain-clear → the on-by-default co-channel-
/// dominant metric). Read in-burst by [`mqtt_session`] into `elect.elect_cfg` — the election consumes
/// it in the SAME burst it claims in, so (unlike the CFG-relay family) no relay round-trip is needed.
/// Twin transport of `channel_hint`; parsed by `election::parse_elect_config` (panic-free, fail-open).
#[cfg(feature = "wifi")]
const MESH_ELECT_TOPIC: &[u8] = b"smol/mesh/elect";

/// #23 stage 3-4 boot ELECTION result, filled by [`mqtt_session`] from the retained
/// `smol/mesh/channel`. A board that reached DHCP is a candidate; the lowest-id
/// candidate is the OWNER (coexist gateway). Non-owners demote to leaf + scan for the
/// owner's HELLO. `channel` is advisory (0 = unknown → leaves discover by scanning).
#[cfg(feature = "wifi")]
#[derive(Clone, Copy)]
pub struct MeshElect {
    // --- inputs (seeded by the caller from the live RadioManager) ---
    /// Monotonic "now" in ms (same clock the caller uses for scan/liveness), so the
    /// stale-owner timeout is measured on ONE clock across bursts. (The node's own id
    /// is the `node_id` param `mqtt_session` already carries — not duplicated here.)
    pub now_ms: u64,
    // --- persistent staleness observation (in AND out) ---
    /// The owner id of the last retained `MC` record this node observed.
    pub seen_owner: u8,
    /// That record's `seq`.
    pub seen_seq: u32,
    /// When the current `(seen_owner, seen_seq)` pair was FIRST seen (ms). An owner
    /// whose seq stays frozen past `MC_STALE_MS` from here is presumed dead.
    pub seen_ms: u64,
    // --- #51 inputs (seeded by the caller) ---
    /// This board's live RSSI-to-AP (dBm, signed; weaker = more negative). Captured
    /// after association and persisted on the RadioManager. Consumed by the #51 leaf
    /// RECOVERY election so the strongest-uplink survivor takes over a dead owner
    /// FIRST (weaker boards defer + adopt it). Ignored on the boot/flush paths.
    pub my_rssi: i8,
    /// #29: the owner's LEARNED ESP-NOW channel (from `rx_control`; 0 until known). Seeded by the
    /// caller from the live RadioManager; written into the retained `MC|owner|<ch>|seq` record when
    /// this board publishes as owner, so a roaming/re-electing leaf can pre-tune to it instead of
    /// scanning 1/6/11. ADVISORY: `0` ⇒ leaves keep HELLO-scanning (the proven fallback). The
    /// election destructures the channel field as `_ch` (ignored), so this can never perturb it.
    pub my_channel: u8,
    /// #51: true ONLY on a LEAF's recovery re-election (a lost owner). Selects the
    /// WiFi-strength "sticky live owner + RSSI-weighted takeover" rule. On boot and
    /// gateway-flush this is false → the original, hardware-validated lowest-id
    /// election runs UNCHANGED (preserves #2 split-brain + fast cold-start).
    pub recovery: bool,
    /// #114 H1: (recovery only) true iff this leaf has NEVER heard a HELLO from the owner it is
    /// following. A DEAD owner (frozen seq) that was never heard is a forged / phantom retained MC
    /// (the crown-handover standoff) — there is no live board to stagger against, so the resolver
    /// takes it over PROMPTLY (id-only tiebreak) instead of waiting the full RSSI backoff. Never
    /// overrides the FROZEN-seq safety gate: an owner whose seq still advances is alive and is never
    /// taken over regardless of this flag (RF-dead-zone protection intact).
    pub owner_never_heard: bool,
    /// #136: (recovery only) a floor for the HEARD-path takeover window = the worst-case gap
    /// between a LIVE owner's *observed* MC seq advances (`RELAY_FLUSH_INTERVAL_MS` + a slow/failed
    /// flush bounded by `RELAY_FLUSH_BUDGET`). The caller (espnow tier) computes it from those two
    /// constants and seeds it here so the wifi-tier resolver can honor it without a cross-cfg
    /// dependency. The resolver takes over a heard-then-lost owner only past
    /// `max(RECOVERY_STALE_MS, recovery_stale_floor_ms)`, so a gateway that republishes within a
    /// flush-interval-plus-budget always advances its seq before the window completes → adopted,
    /// never taken over (even at a budget-edge re-assoc flush). 0 on boot/gateway-flush/wifi-only
    /// (those use the single-signal `MC_STALE_MS` path anyway) → `max(35s, 0)` = unchanged.
    pub recovery_stale_floor_ms: u64,
    /// #51 return-flap fix: true ONLY on the one-shot BOOT election. A freshly-booted board
    /// must NEVER claim over a DIFFERENT owner already present in the retained MC — it comes
    /// up as a leaf and lets leaf-scan (fast HELLO lock) + the recovery election decide (live
    /// owner → adopt, no flap; dead → take over after the recovery window). Only claims at
    /// boot when the MC is empty or already names THIS board. Gateway-flush keeps `boot=false`
    /// so a running gateway's lowest-id split-brain resolution (#2) is unchanged.
    pub boot: bool,
    /// #146 CLAIM guard: true iff the caller has LATCHED this board out of ownership because it
    /// abdicated on sustained flush failure (`mode.rs` `flush_fail_latch`). When set, the resolver
    /// refuses to (re)claim the crown in ANY arm — including re-grabbing this board's own stale
    /// retained `MC` (the `owner == node_id` self-reclaim that defeated R-DEMOTE in issue #146) —
    /// and leaves the record to freeze so a flush-capable board takes over. Leaf adoption of a live
    /// owner is unaffected. Always false on boot/gateway-flush and for a healthy fleet (a board that
    /// can flush is never latched), so this is a no-op on every path except a proven-incapable owner.
    pub flush_incapable: bool,
    /// #155 channel-drag operator lever: the retained `smol/mesh/channel_hint` value (a decimal
    /// 2.4 GHz channel), or `None` when the topic is absent/empty/garbage. Seeded by
    /// [`mqtt_session`] from the broker each burst. When `Some(h)`, this board's own channel
    /// (`my_channel`) is KNOWN (non-zero) and != `h`, the claim gate refuses to (re)claim the crown
    /// — so the mesh converges onto a crown actually on the hinted channel and the drag heals.
    /// FAIL-OPEN on an unknown own-channel (`my_channel == 0`): a not-yet-learned board claims as
    /// before, so a mesh is never left crownless while a channel is still being learned. `None` ⇒
    /// no gate ⇒ election unchanged. Same claim-guard shape as `flush_incapable` (#146).
    pub channel_hint: Option<u8>,
    /// Best-gateway election (#gateway-election): this board's AP channel == the fixed mesh channel
    /// (`ESP_NOW_FIXED_CHANNEL`) — the DOMINANT default-weighted fitness signal (an off-channel crown
    /// is OTA-deaf regardless of RSSI, #217). Seeded by the caller from `self.my_ap_channel`.
    pub co_channel: bool,
    /// #gateway-election LAYER 2: the fixed mesh channel (`ESP_NOW_FIXED_CHANNEL`), seeded by the
    /// caller. Lets the resolver detect an OFF-channel owner (retained MC `<ch>` known and != this)
    /// so a CO-CHANNEL board seizes the wrong (off-channel, OTA-deaf) crown IMMEDIATELY instead of
    /// deferring to it (the dead/ghost or off-channel id5 case). 0 = unknown (unseeded / boot before
    /// association) → the off-channel override never fires (safe).
    pub mesh_channel: u8,
    /// Best-gateway election FAIL-OPEN guard: true iff this board's AP channel is KNOWN (`my_ap_channel
    /// != 0`), so `co_channel` is trustworthy. The empty-MC claim deferral fires ONLY when this is set —
    /// a freshly-booted board (pre-scan, channel unknown) claims a vacant crown IMMEDIATELY (fast
    /// cold-start preserved, mirroring #155's `my_channel == 0` fail-open). Best-gateway preference then
    /// engages on later bursts once the channel is learned. Seeded by the caller.
    pub co_channel_known: bool,
    /// Best-gateway election POLICY from the retained `smol/mesh/elect` topic (twin of `channel_hint`):
    /// `BestGateway(weights)` (default = on-by-default co-channel-dominant) or `Legacy` (the escape
    /// hatch → historical lowest-id + RSSI recovery). Seeded in [`mqtt_session`] from the broker.
    pub elect_cfg: crate::net::election::ElectConfig,
    // --- outputs (applied to the live role by the caller) ---
    /// True iff I claimed / hold ownership (I am the coexist gateway).
    pub i_am_owner: bool,
    /// The elected owner's id (== my_id when I own it).
    pub owner_id: u8,
    /// #gateway-election reliability: the adopted/deferred owner's MC channel (`<ch>`; 0 = unknown /
    /// self-claim). The caller records it as `elected_owner_channel` so a co-channel leaf REFUSES to
    /// leaf-lock to a proven off-channel owner (keeps re-electing until the seize fires reliably).
    pub owner_channel: u8,
    /// #51: true iff the adopted owner was GENUINELY LIVE (fresh seq), false iff it
    /// was dead-but-inside-our-backoff (a deferred takeover). The caller grace-resets
    /// its owner-silence clock ONLY for a genuinely-live owner — a dead-deferred owner
    /// gets no reset, so the next recovery burst fires on cadence (faster failover).
    pub owner_alive: bool,
    /// #155: true iff the CHANNEL-HINT claim gate fired this burst — i.e. we would have claimed /
    /// held the crown but our channel != the operator's `channel_hint`, so we yielded. The caller
    /// uses this on the gateway-flush path to go HELLO-silent on a hint-driven demote (like an
    /// R-DEMOTE abdication), so a sitting crown vacates promptly and leaves re-elect a
    /// hinted-channel board instead of staying pinned to our now-wrong-channel HELLO.
    pub hint_blocked: bool,
    /// #204 2a: true iff this burst RECEIVED any of its own retained downstream (MC/batt/grid) —
    /// the crown dead-unicast-RX liveness signal. A gateway flush that CONNECTS (`ok`) but leaves
    /// this FALSE is a downstream-dry tick (the #204 crown-deafness: TX + broadcast fine, sustained
    /// inbound unicast starves). Set in [`mqtt_session`]'s drain (`got_mc || got_batt || got_grid`);
    /// the caller reads it post-burst to drive `crown_deaf_streak`. False until the drain runs.
    pub downstream_seen: bool,
}

#[cfg(feature = "wifi")]
impl MeshElect {
    pub fn new(my_id: u8) -> Self {
        Self {
            now_ms: 0,
            seen_owner: 0,
            seen_seq: 0,
            seen_ms: 0,
            my_rssi: -99, // weak default until the first association captures it
            my_channel: 0, // #29: advisory 0 until a frame's rx_control is learned
            recovery: false,
            owner_never_heard: false,
            recovery_stale_floor_ms: 0, // #136: seeded by the caller on a recovery election
            boot: false,
            flush_incapable: false, // #146: seeded by the caller from the flush-fail abdication latch
            channel_hint: None, // #155: seeded by the caller from the retained smol/mesh/channel_hint
            co_channel: false, // best-gateway: seeded by the caller from my_ap_channel == mesh
            mesh_channel: 0, // LAYER 2: seeded by the caller (ESP_NOW_FIXED_CHANNEL); 0 → override off
            co_channel_known: false, // best-gateway: false at boot (channel unknown) → claim fast
            // best-gateway is ON by default (team-lead 2026-07-20); the retained smol/mesh/elect topic
            // re-weights or selects `legacy`. Absent/empty/garbage config keeps THIS default.
            elect_cfg: crate::net::election::ElectConfig::BestGateway(
                crate::net::election::MetricWeights::default_for(
                    crate::net::election::FOLLOW_ENABLED,
                ),
            ),
            i_am_owner: false,
            owner_id: my_id,
            owner_channel: 0, // #gateway-election reliability: set from the MC <ch> in the resolver
            owner_alive: false,
            hint_blocked: false, // #155: set by the claim gate on a channel-hint yield
            downstream_seen: false, // #204 2a: set true in the drain on any retained downstream
        }
    }

    /// Best-gateway election: build the pure [`election::FitnessInputs`] from this board's seeded
    /// signals. `uptime_ms` = `now_ms` (the monotonic loop clock IS uptime-since-boot), so the
    /// empty-MC claim deferral is stateless.
    fn fitness_inputs(&self) -> crate::net::election::FitnessInputs {
        crate::net::election::FitnessInputs {
            co_channel: self.co_channel,
            ap_rssi: self.my_rssi,
            uptime_ms: self.now_ms,
        }
    }
}

// #51 → #gateway-election: the RSSI-weighted dead-owner takeover stagger + its `RSSI_BUCKET_STEP_MS`
// moved into the PURE `net::election` module and were GENERALIZED into the configurable best-gateway
// fitness backoff (co-channel-dominant by default; `election::elect_backoff_ms`). The historical
// RSSI-only rule survives byte-faithfully as `election::legacy_recovery_backoff_ms`, selected by the
// `ElectConfig::Legacy` escape hatch. The recovery resolver below dispatches on `elect.elect_cfg`.

/// OTA (#33 Model-A): the ONE retained fleet STAGING topic (`OTA|build|size|sha256|url`)
/// published by `ota_publish.sh stage`. Every board subscribes it as its `latest_version`
/// source + the fetch TARGET — but a staged line NEVER auto-fetches; the board fetches only
/// on its own per-device HA Update `install` command. There is deliberately NO per-id
/// `smol/ota/announce/<id>` act-topic (that path is dropped) — so no publish can trigger a
/// fleet fetch. That structural absence is the #32 canary-discipline closure.
#[cfg(feature = "wifi")]
const OTA_STAGED_TOPIC: &[u8] = b"smol/ota/staged";

/// #349: the PER-CHIP staged topic, `smol/ota/staged/<chip>` (e.g. `smol/ota/staged/esp32c3`),
/// built at runtime from this board's own [`crate::net::target::SELF`].
///
/// The fleet-wide topic above arms EVERY board with ONE retained line. That was fine while the
/// fleet was one chip; with C3 / C6 / S3 it is a correctness bug independent of any device-side
/// guard — an S3 staging would arm every C3 in the fleet, each of which then downloads ~1.1 MB
/// before refusing it. Routing by chip means the wrong image never reaches the board at all.
///
/// **Chip only, not chip+tier**, deliberately. #349 proposed `<chip>/<tier>`, but a "tier" here
/// is a feature BITSET, not a name — putting it in a topic segment would mint a new topic every
/// time a feature moves and make each board's subscription brittle in exactly the way WLED's
/// per-env explosion was. Chip is a small, closed, stable set, and it is the axis where a wrong
/// image is worst (the bootloader catches it by boot-looping into rollback). Every finer
/// distinction is already carried by the signed target tuple and re-checked against the image's
/// own descriptor, so the topic does not need to encode it.
///
/// The legacy fleet-wide topic is still subscribed, and both feed the same parse+gate. That
/// overlap is the migration: see `docs/protocol.md` for which step needs a ROLLED fleet.
#[cfg(feature = "wifi")]
fn ota_staged_chip_topic() -> MqttScratch {
    let mut t = MqttScratch::new();
    let _ = write!(t, "smol/ota/staged/{}", crate::net::target::chip_name(crate::net::target::SELF.chip));
    t
}

/// A retained owner whose `seq` has not advanced for this long is presumed DEAD and
/// may be taken over. The owner re-publishes `MC` (seq++) every gateway flush (~30 s),
/// so 3 missed refreshes with a frozen seq is a safe "owner gone" threshold. Consumed
/// by the [`mqtt_session`] adopt decision (a leaf re-election is what re-reads `MC`
/// after a prolonged HELLO silence, giving the stale check a second sample to fire on).
#[cfg(feature = "wifi")]
const MC_STALE_MS: u64 = 90_000;

/// #51 speed-up: the dead-owner window used ONLY on a LEAF RECOVERY election. It can be far
/// shorter than `MC_STALE_MS` because recovery carries INDEPENDENT corroboration — the leaf
/// only re-elects after `REELECT_SILENCE_MS` of owner-HELLO silence (a live gateway HELLOs
/// every 2 s, so an audible one never reaches here). A takeover thus means the owner is quiet
/// on BOTH the mesh (HELLO) AND the broker (MC seq frozen this long).
/// LOWER BOUND: it MUST stay above the gateway's MC-republish cadence (`RELAY_FLUSH_INTERVAL_MS`
/// ≈ 30 s) — a genuinely-alive gateway's seq is frozen up to one flush interval between flushes,
/// and the seq-advance-resets-`alive` guard only protects us if our window spans a full flush.
/// 35 s = one flush + margin → confidently dead, ~half the old MC_STALE_MS latency. Boot/
/// gateway-flush keep `MC_STALE_MS` (single-signal, no HELLO corroboration → keep the 3× margin).
#[cfg(feature = "wifi")]
const RECOVERY_STALE_MS: u64 = 35_000;

/// Parse a retained `MC|<owner_id>|<channel>|<seq>` election payload → (owner, ch, seq).
/// ASCII, decimal fields. Returns `None` on any malformed field (panic-free).
#[cfg(feature = "wifi")]
fn parse_mesh_channel(payload: &[u8]) -> Option<(u8, u8, u32)> {
    let s = core::str::from_utf8(payload).ok()?;
    let rest = s.strip_prefix("MC|")?;
    let mut it = rest.split('|');
    let owner: u8 = it.next()?.parse().ok()?;
    let ch: u8 = it.next()?.parse().ok()?;
    let seq: u32 = it.next()?.parse().ok()?;
    Some((owner, ch, seq))
}

/// #155: parse a retained `smol/mesh/channel_hint` payload → the hinted 2.4 GHz channel.
/// A single decimal `u8` (the operator publishes `1`/`6`/`11`); surrounding ASCII whitespace is
/// tolerated. An EMPTY payload (the retain-clear) or any malformed / out-of-range value → `None`
/// (no hint) — so clearing the topic restores the un-hinted election, and a typo (e.g. `99`) can
/// never wedge the mesh onto a channel no board can be on (fail-open). Panic-free (checked parse,
/// no indexing). Accepts only 1..=13 (real 2.4 GHz channels); 0 is the advisory sentinel elsewhere.
#[cfg(feature = "wifi")]
fn parse_channel_hint(payload: &[u8]) -> Option<u8> {
    let ch: u8 = core::str::from_utf8(payload).ok()?.trim().parse().ok()?;
    if (1..=13).contains(&ch) {
        Some(ch)
    } else {
        None
    }
}

/// #21/#48/#55 leaf-relay: extract the leaf id `N` from a `smol/<N><suffix>` topic (the shape
/// the wildcard subscribe delivers), IFF the tail matches `suffix` (e.g. `/config/default_screen`,
/// `/config/led`, `/config/plugins`). Total/panic-free: fixed prefix + exact suffix match + 1–3
/// ASCII-digit parse clamped to u8; anything else → `None`. The topic is broker-supplied, so
/// parse defensively (not just trust the subscribe filter). One helper serves every per-node
/// config key so a new key = one call site, not a new parser.
#[cfg(feature = "wifi")]
fn parse_leaf_config_topic(topic: &[u8], suffix: &[u8]) -> Option<u8> {
    let rest = topic.strip_prefix(b"smol/")?;
    let slash = rest.iter().position(|&b| b == b'/')?;
    let (idb, tail) = rest.split_at(slash);
    if tail != suffix {
        return None;
    }
    if idb.is_empty() || idb.len() > 3 {
        return None;
    }
    let mut val: u16 = 0;
    for &b in idb {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val * 10 + (b - b'0') as u16;
    }
    (val <= 255).then_some(val as u8)
}

/// #40: parse a leaf id out of the wildcard-delivered `smol/<id>/ota/install` topic
/// (the shape `smol/+/ota/install` delivers). Twin of [`parse_leaf_config_topic`] —
/// same defensive parse (broker-supplied topic; 1–3 ASCII digits clamped to u8).
/// `cfg(wifi)`: it is called from the shared `mqtt_session` (a gateway is `espnow`, but
/// the function must still compile in the `wifi`-only build, where it is simply never hit).
#[cfg(feature = "wifi")]
fn parse_leaf_install_topic(topic: &[u8]) -> Option<u8> {
    let rest = topic.strip_prefix(b"smol/")?;
    let slash = rest.iter().position(|&b| b == b'/')?;
    let (idb, tail) = rest.split_at(slash);
    if tail != b"/ota/install" {
        return None;
    }
    if idb.is_empty() || idb.len() > 3 {
        return None;
    }
    let mut val: u16 = 0;
    for &b in idb {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val * 10 + (b - b'0') as u16;
    }
    (val <= 255).then_some(val as u8)
}

/// Budget for one full MQTT session (TCP connect → CONNECT/CONNACK → publishes →
/// SUBSCRIBE → retained downlink → DISCONNECT). Sub-bound of the enclosing burst
/// so MQTT can't eat the whole flush/NTP window; a miss just leaves the cache be.
/// On a gateway flush the session runs INSIDE the association the flush already
/// holds, so it does not extend the mesh-deaf window beyond `RELAY_FLUSH_BUDGET`.
#[cfg(feature = "wifi")]
const MQTT_SESSION_BUDGET: Duration = Duration::from_millis(3000);

/// Seconds between the NTP epoch (1900-01-01) and the Unix epoch (1970-01-01).
const NTP_TO_UNIX_OFFSET: u32 = 2_208_988_800;

/// Overall budget for the WiFi+SNTP burst. If we don't have the time by then,
/// give up and let the clock free-run from its compile-time constant.
const SYNC_BUDGET: Duration = Duration::from_secs(30);

/// Overall budget for a RELAY flush burst (associate + DHCP + UDP sends + drain),
/// MUCH shorter than the NTP burst's 30 s so a gateway can't block the whole
/// firmware loop for 30 s when the AP is down (finding 1b).
///
/// HARDWARE-TUNED 2026-07-07: 6 s was NOT enough on the real AP — wave-3 flashes
/// showed both gateways failing with "relay flush — DHCP timed out" (associate
/// succeeded; the FRESH DHCP exchange overran the remaining budget), 0/N flushes,
/// exactly as the pass-3 review's N2 note predicted. 15 s gives the observed
/// associate+DHCP ~2.5× headroom while keeping the outage freeze bounded and far
/// below the old 30 s spin. Tradeoff unchanged: longer budget = longer worst-case
/// display/input freeze per attempt during an outage.
#[cfg(feature = "espnow")]
pub(crate) const RELAY_FLUSH_BUDGET: Duration = Duration::from_secs(15); // read by the #136 takeover floor AND the #324 re-elect silence gate

// -------------------------------------------------------------------------
// Peripheral bundle handed over from `main` (single esp_hal::init()).
// -------------------------------------------------------------------------

pub struct WifiPeripherals {
    // #233: esp-radio 0.18's scheduler (esp-rtos) needs SW_INTERRUPT.software_interrupt0 for
    // context switches, and TIMG0 for its timebase. #335 P1.2 moved BOTH out of this bundle:
    // `esp_rtos::start` is now called once, by `main`, at the same instant in boot that the two
    // radio-init paths used to call it. The RNG peripheral is not threaded in either — esp-hal
    // 1.1's `Rng::new()` is arg-less and esp-radio pulls entropy internally. So the bundle is
    // down to the one peripheral the radio itself consumes.
    pub wifi: WIFI<'static>,
}

/// Phase 2 entry point: bring WiFi up, DHCP, run one SNTP exchange, return the
/// current Unix time in seconds. Returns `None` on any failure/timeout so the
/// caller falls back to the free-running clock.
pub async fn try_time_sync(
    p: WifiPeripherals,
    // #335 STEP T: the wifi-only tier brings the stack up here, exactly as the espnow tier
    // does in `RadioManager::new` — one shared `bring_up_stack`, so the DR-M3 seed, the
    // read-MAC-before-the-move ordering and the panic-free spawn cannot diverge between the
    // two radio tiers. That divergence is the whole reason the helper exists.
    spawner: embassy_executor::Spawner,
    batt: &mut crate::batt::BattCache,
    grid: &mut crate::grid::GridCache,
    // #89 Stage 1: painted on each prologue yield so the (wifi-only bench) boot screen
    // shows a LIVE clock through the assoc/DHCP/SNTP sync window instead of a frozen splash.
    render: &mut dyn FnMut(),
) -> Option<u32> {
    super::init_heap();

    // --- Radio init (#233: esp-radio 0.18 + esp-rtos scheduler) ----------
    // #335 P1.2: `esp_rtos::start` used to be the first statement here. esp-radio's os-adapter
    // still needs the scheduler running BEFORE `wifi::new`, and it is — `main` starts it
    // immediately before dispatching to this function, which is the same instant in boot.
    // `Rng` is a `Copy` handle; keep our own copy for the SNTP source-port seed.
    let mut rng = Rng::new();
    // In 0.18 the WIFI peripheral is 'static, so wifi::new returns an owned 'static
    // controller + interfaces — no more EspWifiController Box::leak.
    let (mut controller, interfaces) =
        esp_radio::wifi::new(p.wifi, super::radio_controller_config()).ok()?;
    // #335 STEP T: `SmolWifiDevice::new(interfaces.station)` — the wifi-only tier's half of
    // the pair STEP T exists to delete — becomes the shared embassy-net bring-up. This
    // consumes `interfaces.station`, which is why the helper takes it by value.
    let stack = super::bring_up_stack(spawner, interfaces.station, &mut rng);

    // Phase-2 (wifi-only) build has no status LED, so the tick is a no-op.
    // wifi-only build has no relay/gateway role, so the reached-DHCP flag is unused.
    let mut reached_dhcp = false;
    // wifi-only build has no mesh election; pass a throwaway result.
    let mut elect = MeshElect::new(crate::node_id());
    // wifi-only build has no main-loop OTA/config consume; capture (unused) offers.
    let mut _ota_offer: Option<crate::ota::Announce> = None;
    let mut _config_offer: Option<crate::app::DefaultScreen> = None;
    let mut _install_requested = false;
    let synced = run_ntp_burst(
        &mut controller,
        stack,
        rng,
        &mut || false, // wifi-only bench: no #20 abort button wired
        render,
        &mut reached_dhcp,
        crate::node_id(),
        batt,
        grid,
        &mut elect,
        &mut _ota_offer,
        &mut _config_offer,
        &mut _install_requested,
    ).await;
    // OTA MF-1 (wifi-only build): confirm/rollback the running image on its first boot.
    // self-test = reached DHCP (a broken-WiFi image can't reach it; the just-run OTA
    // download proved the network is up, so a healthy image won't false-rollback). May
    // reset (rollback) → never returns in that case.
    crate::ota::boot_confirm(reached_dhcp);
    synced
}

// ===========================================================================
// #89 Stage 1 → #335 STEP T — the NTP prologue (assoc / DHCP / SNTP).
// ===========================================================================
//
// HISTORY, because this section is now the SECOND rewrite of the same three waits and the
// reason it shrank matters more than the code that is left.
//
// Originally the pre-MQTT prologue was three back-to-back blocking
// `loop { tick(); iface.poll(); … }` spins. #89 Stage 1 replaced them with `NtpMachine`, a
// hand-rolled resumable state machine (`NtpPhase::{Assoc,Dhcp,Sntp}` + `NtpPoll::Pending`)
// whose entire job was to RETURN from the middle of a wait so the boot screen could paint a
// live clock frame and poll the #20 abort button between polls.
//
// That machine was a hand-written coroutine. `async` is coroutines, so under embassy-net it
// DISSOLVES: `NtpPhase`, `NtpPoll`, the phase dispatch, the `progressed` bookkeeping, the
// `BURST_POLL_BUDGET` yield cap and the `assoc_configured`/`sntp_bound`/`sntp_sent` latches
// are all replaced by the shape of the `.await`s below. The behaviour it existed to provide
// is NOT dropped — `render()` + `tick()` are still called on every stall, on the same
// ~ABORT_POLL_SLICE cadence the old `Pending` yield produced. This is the one place in STEP
// T where a large deletion is the deliverable rather than a risk, so it is spelled out.
//
// WHAT IS DELIBERATELY UNCHANGED: the association step. Every `WifiController` call below —
// `disconnect_async`, `set_config`, `connect_async`, `is_connected` — is carried over
// VERBATIM, including its `block_on`. STEP T must not touch a single controller call: STEP
// C moves the controller into its own `wifi_task`, and a controller already half-converted
// here is a merge conflict with the step that owns it. The seam was already structural
// (assoc touches only the controller; DHCP/SNTP touched only the device), which is why the
// device half could move to embassy-net without the controller half moving with it.
//
// RETIRED STATICS (the `.bss` these three waits used to hold):
//   NTP_SOCK_STORAGE  4 × SocketStorage   — embassy-net owns the SocketSet
//   NTP_DHCP_OPTS     the kind-12 option  — now `DhcpConfig::hostname` in `bring_up_stack`
//   the dhcpv4 socket                     — embassy-net's DHCP client lives in `net_task`
// The UDP buffers survive (retyped to embassy-net's) because SNTP still needs a datagram
// socket, and the TCP buffers survive because the MQTT tail still needs a stream.

/// #142: association attempts on the single baked `WIFI_NETWORK` before giving up
/// (mesh-only this burst; retry next boot — never a network switch).
#[cfg(feature = "wifi")]
const ASSOC_ATTEMPTS: u8 = 3;

// --- Hoisted socket buffers (F2 precedent; boot-path, single-caller) ---
// #335 STEP T: retyped from smoltcp's `udp::PacketMetadata` to embassy-net's. Same sizes,
// same `.bss`, same alias argument — see `NtpSockets::take`.
#[cfg(feature = "wifi")]
static mut NTP_UDP_RX_META: [embassy_net::udp::PacketMetadata; 4] =
    [embassy_net::udp::PacketMetadata::EMPTY; 4];
#[cfg(feature = "wifi")]
static mut NTP_UDP_RX_DATA: [u8; 512] = [0; 512];
#[cfg(feature = "wifi")]
static mut NTP_UDP_TX_META: [embassy_net::udp::PacketMetadata; 4] =
    [embassy_net::udp::PacketMetadata::EMPTY; 4];
#[cfg(feature = "wifi")]
static mut NTP_UDP_TX_DATA: [u8; 512] = [0; 512];
#[cfg(feature = "wifi")]
static mut NTP_TCP_RX: [u8; 512] = [0; 512];
#[cfg(feature = "wifi")]
static mut NTP_TCP_TX: [u8; 512] = [0; 512];

/// What the prologue concluded. Replaces `NtpPoll`, minus the `Pending` variant that only
/// existed so a hand-rolled coroutine could return from the middle of a wait.
#[cfg(feature = "wifi")]
enum NtpOutcome {
    /// Assoc or DHCP gave up: caller returns `None` and runs NO MQTT tail (mesh-only leaf).
    Failed,
    /// Reached DHCP; carries the SNTP result. N3c: reaching DHCP — not the SNTP result — is
    /// what qualifies this node as a gateway, so an SNTP outage cannot demote a node whose
    /// LAN uplink works.
    ReachedDhcp(Option<u32>),
}

/// Paint a frame + poll the #20 abort, then park for one slice.
///
/// This IS `NtpPoll::Pending`. The old machine returned to `run_ntp_burst`, which called
/// `render()`/`tick()` and polled again; every wait below calls this instead, so the live
/// boot clock and the abort button keep exactly the responsiveness #89 gave them.
/// Returns true if the caller should abort.
#[cfg(feature = "wifi")]
async fn ntp_yield(tick: &mut dyn FnMut() -> bool, render: &mut dyn FnMut()) -> bool {
    render();
    if tick() {
        return true;
    }
    embassy_time::Timer::after(ABORT_POLL_SLICE).await;
    false
}

/// Association: the #142 attempt loop, controller calls verbatim from the pre-T `step_assoc`.
/// Returns false if every attempt timed out (→ mesh-only this burst, retry next boot).
#[cfg(feature = "wifi")]
async fn ntp_assoc(
    controller: &mut esp_radio::wifi::WifiController<'static>,
    tick: &mut dyn FnMut() -> bool,
    render: &mut dyn FnMut(),
) -> bool {
    let net = &crate::secrets::WIFI_NETWORK;
    // #192: an ALREADY-associated caller (the periodic NTP re-sync burst on a coexist
    // gateway) skips the disconnect/reconfigure/connect FFI — issuing it would TEAR a live
    // coexist association (mesh-deaf + re-election churn) for no reason. Boot is NOT yet
    // connected here, so the boot burst still runs the full setup → boot behaviour is
    // byte-identical.
    if controller.is_connected() {
        return true;
    }
    for _attempt in 0..ASSOC_ATTEMPTS {
        // Drop any prior association before reconfiguring (harmless if not connected).
        let _ = block_on(controller.disconnect_async());
        // #233: esp-radio 0.18's StationConfig has private fields — build via BuilderLite.
        #[allow(unused_mut)]
        let mut sta_cfg = StationConfig::default()
            .with_ssid(net.ssid)
            .with_password(net.pass.into())
            // #337/#233: carry the 2026-07-20 ALL-CHANNEL SCAN fix forward. It used to be the
            // build-env knob ESP_WIFI_CONFIG_SCAN_METHOD=1, which esp-radio 0.18 deleted; the
            // 0.18 equivalent is this runtime StationConfig field, and its default is
            // `Fast` — i.e. the exact WIFI_FAST_SCAN behaviour that was the #204/#217 root
            // cause (stop at the FIRST matching-SSID AP → associate to a WEAK ch1 AP over the
            // STRONG ch6 one → off-channel → OTA-deaf). Scan every channel, then take the
            // strongest. Prerequisite for the best-gateway election's co_channel/ap_rssi inputs.
            .with_scan_method(ScanMethod::AllChannels);
        // COEXIST SOAK (#23 PART 1): pin association to ch1. (0.18 with_channel takes u8,
        // wrapping it in Some internally.)
        #[cfg(feature = "coexist-soak")]
        {
            sta_cfg = sta_cfg.with_channel(1);
        }
        let ok = controller
            // #233: set_config STARTS the controller in 0.18 (no separate start()).
            .set_config(&Config::Station(sta_cfg))
            .is_ok()
            && block_on(controller.connect_async()).is_ok();
        if ok {
            // Per-attempt assoc budget, polled exactly as the pre-T machine polled it.
            let deadline = Instant::now() + SYNC_BUDGET;
            loop {
                if controller.is_connected() {
                    log::info!("smol #142: associated to '{}'", net.ssid);
                    return true;
                }
                if Instant::now() > deadline {
                    log::warn!(
                        "smol #142: assoc timed out on '{}' — retry next burst (mesh-only leaf)",
                        net.ssid
                    );
                    break;
                }
                if ntp_yield(tick, render).await {
                    return false; // #20 long-press
                }
            }
        }
    }
    log::warn!("smol #142: primary assoc unreachable — mesh-only this burst, retry next");
    false
}

/// The assoc → DHCP → SNTP prologue. Replaces `NtpMachine` + its `poll` dispatch.
#[cfg(feature = "wifi")]
async fn ntp_prologue(
    controller: &mut esp_radio::wifi::WifiController<'static>,
    stack: embassy_net::Stack<'static>,
    sntp_src_port: u16,
    tick: &mut dyn FnMut() -> bool,
    render: &mut dyn FnMut(),
) -> NtpOutcome {
    if !ntp_assoc(controller, tick, render).await {
        return NtpOutcome::Failed;
    }

    // Shared DHCP+SNTP budget, starting at association exactly as the pre-T machine set it
    // on the Assoc→Dhcp transition.
    let deadline = Instant::now() + SYNC_BUDGET;

    // --- DHCP ---
    // embassy-net's DHCP client runs in `net_task`; this waits for it rather than driving a
    // dhcpv4 socket by hand. On the boot burst the lease is genuinely being acquired here;
    // on a later re-sync it is already up and this falls straight through.
    loop {
        if stack.is_config_up() {
            if let Some(cfg) = stack.config_v4() {
                log::info!("smol: DHCP address {}", cfg.address);
            }
            break;
        }
        if Instant::now() > deadline {
            log::warn!("smol: DHCP timed out");
            return NtpOutcome::Failed;
        }
        if ntp_yield(tick, render).await {
            return NtpOutcome::Failed;
        }
    }

    // --- SNTP: one exchange, best-effort ---
    // A timeout here yields `ReachedDhcp(None)`, NOT `Failed`: DHCP already succeeded, so
    // the MQTT tail still runs and the node still qualifies as a gateway (N3c). Folding
    // these two outcomes together would let a throttled time server demote a healthy node.
    // SAFETY (#335 STEP T): boot/re-sync path, single-caller, main-thread; the socket is
    // dropped at the end of this function before any next burst can build one, so these
    // `static mut` borrows never overlap in time.
    let mut sock = embassy_net::udp::UdpSocket::new(
        stack,
        unsafe { &mut *core::ptr::addr_of_mut!(NTP_UDP_RX_META) },
        unsafe { &mut *core::ptr::addr_of_mut!(NTP_UDP_RX_DATA) },
        unsafe { &mut *core::ptr::addr_of_mut!(NTP_UDP_TX_META) },
        unsafe { &mut *core::ptr::addr_of_mut!(NTP_UDP_TX_DATA) },
    );
    if sock.bind(sntp_src_port).is_err() {
        log::warn!("smol: SNTP bind failed");
        return NtpOutcome::ReachedDhcp(None);
    }
    // The NTPv4 request: LI=0, VN=4, Mode=3 ⇒ first byte 0x23.
    let mut request = [0u8; 48];
    request[0] = 0x23;
    if sock
        .send_to(&request, (IpAddress::Ipv4(NTP_SERVER_IP), NTP_PORT))
        .await
        .is_err()
    {
        log::warn!("smol: SNTP send failed");
        return NtpOutcome::ReachedDhcp(None);
    }
    loop {
        let mut buf = [0u8; 48];
        match embassy_futures::select::select(
            sock.recv_from(&mut buf),
            embassy_time::Timer::after(ABORT_POLL_SLICE),
        )
        .await
        {
            embassy_futures::select::Either::First(Ok((len, _from))) if len >= 48 => {
                // Transmit Timestamp seconds field = bytes 40..44, big-endian, from the
                // NTP epoch (1900).
                let ntp_secs = u32::from_be_bytes([buf[40], buf[41], buf[42], buf[43]]);
                if ntp_secs > NTP_TO_UNIX_OFFSET {
                    return NtpOutcome::ReachedDhcp(Some(ntp_secs - NTP_TO_UNIX_OFFSET));
                }
            }
            embassy_futures::select::Either::First(_) => {}
            embassy_futures::select::Either::Second(_) => {}
        }
        if Instant::now() > deadline {
            log::warn!("smol: SNTP timed out");
            return NtpOutcome::ReachedDhcp(None);
        }
        if ntp_yield(tick, render).await {
            // #20 long-press during the SNTP wait. DHCP already succeeded, so this is
            // `ReachedDhcp(None)` and not `Failed` — same reasoning as the timeout.
            return NtpOutcome::ReachedDhcp(None);
        }
    }
}

/// #100: the broker leg (IPv4, port) to connect THIS burst, resolved at RUNTIME from the NVS
/// net-record (default slot 0 if erased/corrupt). Precedence: a Stage-2 CFG-`B` OVERRIDE wins
/// UNLESS it has been auto-disabled (`broker_fallback`, after repeated CONNACK failures) — then, or
/// when there is no override, the ACTIVE slot's baked broker is used. The baked broker is the
/// un-brickable FLOOR: it follows the associated network (own-VLAN leg rule, a cross-VLAN leg drops
/// CONNACK), so a wrong override always self-heals back to a reachable broker. Panic-free slot index.
#[cfg(feature = "wifi")]
fn active_broker() -> (Ipv4Addr, u16) {
    let cfg = crate::ota::read_net_cfg();
    // A CFG-`B` override wins UNLESS it has been auto-disabled (`broker_fallback`).
    if let Some((ip, port)) = cfg.and_then(|c| c.broker.filter(|_| !c.broker_fallback)) {
        return (Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3]), port);
    }
    let net = &crate::secrets::WIFI_NETWORK;
    (
        Ipv4Addr::new(net.broker_ip[0], net.broker_ip[1], net.broker_ip[2], net.broker_ip[3]),
        net.broker_port,
    )
}

/// #100 Stage 2: consecutive broker-connect failures WHILE a CFG-`B` override is active, counted
/// IN-RAM across bursts (resets on reboot — a fresh boot re-tries the override from scratch). At
/// [`BROKER_FAIL_LIMIT`] the override is auto-disabled (see [`note_broker_connect`]). Single-core,
/// main-thread-only (the flush path), so a plain `static mut` matches the OTA-outcome idiom here.
#[cfg(feature = "espnow")]
static mut BROKER_FAIL_STREAK: u8 = 0;

/// #100 Stage 2: how many consecutive failed CONNACKs on an override broker trigger the self-heal.
#[cfg(feature = "espnow")]
const BROKER_FAIL_LIMIT: u8 = 3;

/// #100 Stage 2 un-brickable broker fallback. Called after each gateway MQTT flush with whether the
/// broker CONNACK'd. It only acts when a CFG-`B` override is ACTIVE (set AND not already fallen
/// back) — the baked broker is the floor, so a baked-broker miss never counts. Called ONLY after the
/// WiFi association already succeeded (see the call site), so a failure here is genuinely a
/// broker/TCP problem, not a WiFi flap. On [`BROKER_FAIL_LIMIT`] consecutive misses it disables the
/// override with ONE NVS write (`broker_fallback = true`, keeping `broker` for DIAG + the CFG-`B`
/// edge-trigger); the next flush uses the slot's baked broker. A success resets the streak. Once
/// fallen back it early-returns (zero further writes — the anti-ping-pong / zero-wear guarantee,
/// mirroring the WiFi assoc fallback). The escape is a NEW CFG-`B` value (which clears the flag).
#[cfg(feature = "espnow")]
pub fn note_broker_connect(connected: bool) {
    let Some(cfg) = crate::ota::read_net_cfg() else {
        return;
    };
    // No ACTIVE override (none set, or already fallen back to baked) → nothing to self-heal from.
    if cfg.broker.is_none() || cfg.broker_fallback {
        unsafe {
            *core::ptr::addr_of_mut!(BROKER_FAIL_STREAK) = 0;
        }
        return;
    }
    if connected {
        unsafe {
            *core::ptr::addr_of_mut!(BROKER_FAIL_STREAK) = 0;
        }
        return;
    }
    let streak = unsafe {
        let p = core::ptr::addr_of_mut!(BROKER_FAIL_STREAK);
        *p = (*p).saturating_add(1);
        *p
    };
    if streak >= BROKER_FAIL_LIMIT {
        // ONE NVS write: disable the override (keep `broker` for DIAG + edge-trigger) → baked broker.
        crate::ota::write_net_cfg(crate::ota::NetCfg { broker_fallback: true, ..cfg });
        unsafe {
            *core::ptr::addr_of_mut!(BROKER_FAIL_STREAK) = 0;
        }
        log::warn!(
            "smol #100: broker override unreachable x{} — disabled, reverting to the slot's baked broker",
            streak
        );
    }
}

/// #192: re-sync NTP when the last true sync (`my_synced_at`) is older than this. try_time_sync
/// runs ONLY at boot, so without a periodic re-sync the wall-clock free-runs on the ESP32-C3
/// oscillator forever (~10–40 ppm drift → seconds/day, unbounded). 1 h caps the accumulated
/// error before correction while keeping the extra WiFi bursts rare (≈1/120 flushes).
/// ⚠️ HARDWARE-WATCH tuning knob.
#[cfg(feature = "espnow")]
pub(crate) const NTP_RESYNC_AGE_S: u32 = 3600;

/// #192: periodic NTP re-sync — a lightweight SNTP-only burst on the shared prologue.
/// UNLIKE `run_ntp_burst` it runs NO MQTT tail (no election, no downlink, no discovery): it
/// exists solely to refresh the clock when `my_synced_at` goes stale (main-loop trigger,
/// GATEWAY only — leaves refresh via mesh time adoption). On an already-associated coexist
/// gateway, `ntp_assoc` returns immediately on `is_connected()`, so this does NOT tear the
/// coexist association → DHCP → one SNTP exchange → the Unix time (`None` on
/// timeout/abort/assoc-DHCP fail).
///
/// #335 STEP T: it no longer "rebuilds the smoltcp stack (fresh interface)" — there is ONE
/// embassy-net stack for the boot, so a re-sync reuses the live interface, the live
/// neighbour cache and the still-valid DHCP lease. That also retires the #404 hazard at its
/// root: that bug was `SocketSet::new` finding this function's previous incarnation's
/// sockets still occupying the shared `static` storage on re-entry, which is impossible
/// when the socket set is owned by the stack and outlives every burst.
///
/// Reuses the same module `static mut` NTP buffers as the boot burst — alias-safe for the F2
/// reason: the boot burst completes BEFORE the main loop, and re-syncs are sequential (only one
/// flush/burst is ever in flight in the single-threaded main loop), so the borrows never overlap.
#[cfg(feature = "espnow")]
pub async fn run_ntp_resync(
    controller: &mut esp_radio::wifi::WifiController<'static>,
    stack: embassy_net::Stack<'static>,
    rng: Rng,
    tick: &mut dyn FnMut() -> bool,
) -> Option<u32> {
    let sntp_src_port = 49152 + (rng.random() % 16384) as u16;
    // The re-sync has no display to paint (it runs from the main loop, not the boot screen),
    // so `render` is a no-op — the pre-T machine likewise only rendered from `run_ntp_burst`.
    match ntp_prologue(controller, stack, sntp_src_port, tick, &mut || {}).await {
        // Assoc/DHCP gave up (e.g. AP briefly unreachable) → no fresh time this cycle; the
        // main-loop trigger re-attempts on the next flush once still stale.
        NtpOutcome::Failed => None,
        // Reached DHCP; carry the SNTP result. NO MQTT tail (that is run_ntp_burst / the flush).
        NtpOutcome::ReachedDhcp(t) => t,
    }
}

/// Shared WiFi -> DHCP -> SNTP burst, reused by both the Phase-2 `wifi`-only
/// build and the Phase-3 `espnow` build. #100: associates on the NVS-selected slot with the
/// un-brickable fallback (see the assoc loop below), drives a `smoltcp` DHCP+UDP stack over
/// `device`, runs one SNTP exchange, and returns the Unix time (seconds) or `None` on any timeout.
///
/// `tick` is invoked frequently inside every busy-wait loop; the `espnow` build
/// passes a closure that fast-blinks the blue LED so "WiFi/NTP in progress" is
/// visible on hardware. The `wifi`-only build passes a no-op.
///
/// Blocking, no async executor — we poll the stack directly, matching the rest
/// of the firmware's style and keeping the dependency set on crates.io.
#[allow(clippy::too_many_arguments)] // +grid (issue #16) tips this to 8 params
pub async fn run_ntp_burst(
    controller: &mut esp_radio::wifi::WifiController<'static>,
    // #335 STEP T: the ONE embassy-net stack, in place of the per-burst smoltcp device.
    stack: embassy_net::Stack<'static>,
    rng: Rng,
    tick: &mut dyn FnMut() -> bool,
    // #89 Stage 1: painted on each prologue yield (assoc/DHCP/SNTP stall) so the boot
    // screen shows a LIVE clock through the sync window. UI-agnostic here — the display
    // lives in `main`; net/ just calls back. NOT invoked during the (still-blocking)
    // MQTT tail below, which freezes exactly as before (that is #89 Stage 2).
    render: &mut dyn FnMut(),
    // N3c: set true once we've ASSOCIATED + got a DHCP lease (before SNTP runs).
    // The caller uses this — NOT the returned NTP Option — to decide gateway role,
    // so an SNTP outage can't demote a node with a working LAN uplink.
    reached_dhcp: &mut bool,
    // This node's logical id — the MQTT client-id at the tail of the burst is
    // `smol-<node_id>`.
    node_id: u8,
    // HA battery cache filled by the MQTT downlink at the tail of this burst (the
    // spec's boot fetch — every wifi/espnow build that reaches DHCP receives the
    // retained `smol/display/batt` payload here).
    batt: &mut crate::batt::BattCache,
    // Twin grid cache (issue #16): filled from `smol/display/grid` on the same
    // downlink session as `batt`.
    grid: &mut crate::grid::GridCache,
    // #23 boot election result (filled from the retained `smol/mesh/channel`).
    elect: &mut MeshElect,
    // #6 OTA: filled with a gated retained announce, if one is present for this board.
    ota_offer: &mut Option<crate::ota::Announce>,
    // #21: filled with the parsed default-screen config for this board, if present.
    config_offer: &mut Option<crate::app::DefaultScreen>,
    // #33: set true iff a retained OTA `install` command is present for this board.
    install_requested: &mut bool,
) -> Option<u32> {
    // --- assoc → DHCP → SNTP prologue --------------------------------------
    // The three waits (assoc, up to ASSOC_ATTEMPTS × SYNC_BUDGET; then a shared DHCP+SNTP
    // SYNC_BUDGET) are `ntp_prologue`. On each round-trip stall it calls `render()` for a
    // live clock frame + `tick()` (LED + #20 long-press abort), so the boot screen still
    // ticks through the whole sync window instead of holding a frozen splash — that is
    // #89's deliverable, now carried by the `.await` points rather than by a hand-rolled
    // state machine (see the section header).
    //
    // #142 (unchanged): assoc retries the ONE baked network forever, never switches
    // SSID, writes no NVS on failure; all attempts timing out → mesh-only this burst,
    // retry next boot.
    let sntp_src_port = 49152 + (rng.random() % 16384) as u16;
    let synced = match ntp_prologue(controller, stack, sntp_src_port, tick, render).await {
        // Assoc or DHCP gave up → mesh-only leaf this burst; NO MQTT tail (matches
        // the pre-#89 early returns). The next burst/boot retries the primary (#142).
        NtpOutcome::Failed => return None,
        NtpOutcome::ReachedDhcp(t) => t,
    };
    // N3c: the prologue only yields `ReachedDhcp` on an association + DHCP lease — that
    // alone qualifies the node as a relay GATEWAY (see start()); SNTP is best-effort for
    // TIME, so an SNTP outage can't demote a node with a working LAN uplink.
    *reached_dhcp = true;

    // --- HA battery downlink (MQTT, on this same open burst) -------------
    // We reached DHCP (the loop above only breaks on a lease), so the LAN + broker
    // are reachable — open a short MQTT session and SUBSCRIBE to the retained
    // `smol/display/batt`, receiving it into the cache. DOWNLINK-ONLY here: at boot
    // there is no telemetry to publish yet (the empty publish list). Runs in every
    // wifi/espnow build that reaches DHCP, independent of the SNTP result.
    //
    // FRESH deadline (issue #15a): give MQTT its OWN `MQTT_SESSION_BUDGET` window,
    // NOT the enclosing NTP `deadline`. A slow/rate-limited SNTP can consume the
    // whole 30 s `SYNC_BUDGET` (Cloudflare anycast throttling several boards booting
    // together — HW-observed on id8, 2026-07-08), which would leave the clamped
    // deadline already expired and starve the batt fetch to an instant timeout. The
    // boot burst runs BEFORE the main loop, so the ≤ 3 s tail (worst case ~33 s total)
    // costs nothing the mesh cares about; a miss still leaves the cache untouched.
    let mqtt_deadline = Instant::now() + MQTT_SESSION_BUDGET;
    let mqtt_port = 49152 + (rng.random() % 16384) as u16;
    let mut _leaf_seen_boot = false; // #40 #1: boot burst is not a gateway relay → never set
    let mut _leaf_flip_boot = false; // #329 B1: boot burst runs no #111 flip sweep (stat_cache=None)
    let mut _ntp_gw_own = GwOwnCfg::new(); // #48: boot/NTP burst never captures gateway-own cfg (cfg_cache=None)
    let mut _ntp_reset_req = ResetReq::new(); // #52: boot/NTP burst subscribes no cmd/reset (cfg_cache=None)
    let mut _ntp_scan_req = ScanReq::new(); // #71: boot/NTP burst subscribes no cmd/scan (cfg_cache=None)
    let mut _ntp_notify_req = NotifyReq::new(); // #197: boot/NTP burst subscribes no notify (cfg_cache=None)
    // #335 STEP T: the MQTT tail runs on a TCP socket over the same live stack the
    // prologue just brought up. `tick` still runs (LED + abort); `render` is still not
    // called here, so the display holds its last clock frame for the ≤ MQTT_SESSION_BUDGET
    // tail exactly as before.
    //
    // SAFETY: boot-path, single-caller, main-thread; this socket is dropped when
    // `run_ntp_burst` returns, before the main loop's first flush can build its own.
    // These buffers are the NTP path's OWN (`NTP_TCP_*`), distinct from `run_mqtt_burst`'s
    // `MQTT_TCP_*` — kept separate deliberately rather than shared, so neither path has to
    // reason about the other's lifetime.
    let tcp_rx: &'static mut [u8] = unsafe { &mut *core::ptr::addr_of_mut!(NTP_TCP_RX) };
    let tcp_tx: &'static mut [u8] = unsafe { &mut *core::ptr::addr_of_mut!(NTP_TCP_TX) };
    let mut sock = embassy_net::tcp::TcpSocket::new(stack, tcp_rx, tcp_tx);
    let _ = mqtt_session(
        &mut sock,
        node_id,
        &[],
        mqtt_port,
        batt,
        grid,
        elect,
        ota_offer,
        config_offer,
        &mut _ntp_gw_own,
        &mut _ntp_reset_req,
        install_requested,
        &mut _leaf_seen_boot, // #40 #1: boot burst sees no leaf installs
        &mut _leaf_flip_boot, // #329 B1: boot burst runs no flip sweep (stat_cache=None)
        0, // #329 F2: boot burst is not a gateway relay (cfg_cache=None) → no armdiag published
        &[], // #27: boot NTP+downlink burst publishes no peers (no roster yet)
        &[], // #50: boot burst publishes no live-screen status
        None, // #21: boot burst is not a gateway relay (no leaf-config cache)
        None, // #50b: boot burst republishes no cached leaf status
        &[], // #70/#49: boot burst publishes no own diag
        None, // #70/#49: boot burst republishes no cached diag
        &[], // #71: boot burst publishes no own scan
        None, // #71: boot burst republishes no cached scan
        &mut _ntp_scan_req, // #71: boot burst subscribes no cmd/scan (cfg_cache=None)
        &mut _ntp_notify_req, // #197: boot burst subscribes no notify (cfg_cache=None)
        &mut None, // #40: boot burst never relays a leaf OTA
        &mut None, // #40: boot burst has no persistent staged to carry
        &mut None, // #40: boot burst has no relay diag to publish
        &mut None, // #3: boot burst has no relay RX-diag to publish
        &mut None, // #139-followup: boot/NTP burst is never a self-OTA fetch
        mqtt_deadline,
        tick,
    ).await;

    synced
}



use core::fmt::Write as _;

/// Heap-free scratch buffer for building an MQTT topic / client-id / discovery JSON
/// via `write!`. 320 bytes (bumped from 224 for #33, D6) holds the largest discovery
/// config (~170 B) + the update state JSON with `title` (~140 B), each built + sent
/// sequentially so only one need fit at a time — with headroom for future fields.
#[cfg(feature = "wifi")]
struct MqttScratch {
    // Stays 320: it backs 11 short scratch instances (topics ≤64 B, #33 djson ≤288 B worst case after #322's +15,
    // sjson 96 B, MC 20 B…) that all fit. Bumping it to 512 would have grown EVERY
    // one of those stack locals in mqtt_session — argus/team-lead's F1-must-not-undo-F2
    // warning. The ONLY payload that exceeded 320 is the #12 discovery JSON (373 B);
    // that one alone moved to a `.bss` static (`MQTT_JSON`/`JsonScratch`), so the
    // mqtt_session frame nets SMALLER than pre-F1 (−320 for json off-stack, +192 for
    // the pkt bump) → the F1 fix cannot reintroduce the F2 stack overflow.
    buf: [u8; 320],
    len: usize,
}

#[cfg(feature = "wifi")]
impl MqttScratch {
    fn new() -> Self {
        Self { buf: [0; 320], len: 0 }
    }
    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

#[cfg(feature = "wifi")]
impl core::fmt::Write for MqttScratch {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            if self.len < self.buf.len() {
                self.buf[self.len] = b;
                self.len += 1;
            }
        }
        Ok(())
    }
}

/// F1 (oracle): a 512-B scratch for the ONE oversized MQTT payload — the #12 typed
/// discovery JSON (373 B, which overflowed the 320-B [`MqttScratch`] → silent truncate
/// → HA rejected the config → typed entities never appeared). Held in a `.bss` static
/// ([`MQTT_JSON`]), NOT on the mqtt_session stack, so fixing the capacity does NOT grow
/// the stack frame (F1-must-not-reintroduce-F2). Single-caller (one burst at a time)
/// → the `&'static mut` borrow is alias-safe. Same `write!`/`as_bytes` shape as
/// `MqttScratch`; `clear()` resets it between the 3 per-node configs.
#[cfg(feature = "wifi")]
struct JsonScratch {
    buf: [u8; 512],
    len: usize,
}

#[cfg(feature = "wifi")]
impl JsonScratch {
    const fn new() -> Self {
        Self { buf: [0; 512], len: 0 }
    }
    fn clear(&mut self) {
        self.len = 0;
    }
    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
    /// #309: TRUE when the last build may have lost bytes off the end. `write_str` below drops
    /// overflow silently and returns `Ok`, so a too-long config yields TRUNCATED JSON that is
    /// still a perfectly sendable packet — HA then rejects it and the entity never appears,
    /// which is the exact failure mode the 320→512 bump was made to fix (see [`MqttScratch`]).
    /// A full buffer cannot be distinguished from an overflowed one, so both count as overflow:
    /// every payload here is ≤ ~450 B by design, so `len == 512` only ever means "too long".
    /// Callers must SKIP the publish — a missing config self-heals on the next flush (they are
    /// retained + republished on a rotation), while malformed JSON is silently permanent.
    fn overflowed(&self) -> bool {
        self.len >= self.buf.len()
    }
}

#[cfg(feature = "wifi")]
impl core::fmt::Write for JsonScratch {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            if self.len < self.buf.len() {
                self.buf[self.len] = b;
                self.len += 1;
            }
        }
        Ok(())
    }
}

/// F1: the static backing for [`JsonScratch`] — off the mqtt_session stack (see above).
#[cfg(feature = "wifi")]
static mut MQTT_JSON: JsonScratch = JsonScratch::new();

/// The HA device-block extras. HA merges device blocks across discovery messages sharing
/// `identifiers`, so these need to arrive on exactly ONE of a node's configs — carrying them
/// on all three cost 2 ⨯ 48 B of a budget that had none to spare (see [`DISCOVERY_BUDGET`]).
///
/// 2026-07-28: `model` is DERIVED FROM THE TARGET, not asserted. It used to be the literal
/// `"smol ESP32-C3"` for every consumer of this code — correct on a C3 board and a lie
/// anywhere else. The esp32c6-watch port carries this discovery code, so both C6 watches
/// advertised themselves as `smol ESP32-C3`, and `model` is the first field anyone checks when
/// asking "what is this device?" It gave a confident, false answer: a registry-based
/// identification of id122/id236 concluded they were C3 fleet nodes, twice, and the only
/// reliable discriminator left was a DIAG format literal in another repo
/// (`slot=ota_0` + `rst=unknown`) — ugly, and it depends on a string that repo is free to change.
///
/// THE FLEET HAS FIVE TARGETS (JP, 2026-08-24; four on 08-01, three on 07-31, two before): the
/// C3 OLED board ($2.76), the screenless C3 SuperMini ($1), the Waveshare ESP32-C6 touch watch
/// (own repo, a smol target all the same — converging in-tree, #347), the NM-CYD-C5 (#388,
/// first non-C3 silicon heard on the mesh, 2026-08-24),
/// and the ESP32-S3 2.8" touchscreen that runs Ember
/// (ember.realm.watch, the hearth voice satellite — today an ESPHome device; #331 tracks the
/// path: fleet-membership first over an ESPHome component, full firmware target after
/// smol-core). The two C3 boards run ONE image and differ only at runtime: a missing OLED
/// NACKs the display init and the board carries on headless (see the tolerance block in
/// `main.rs`). So the C3 model string cannot be a single compile-time constant without lying
/// about half the fleet — "OLED" on a screenless board sends someone hunting for a panel that
/// was never soldered.
///
/// #352: the labels themselves, and the taxonomy above, now live in ONE place —
/// [`crate::net::profile`]. This function is the seam that hands it the runtime half.
///
/// ⚠️ WHAT CHANGED AND WHY, because the previous mechanism looked fine and was not. The label
/// used to be chosen by `#[cfg(target_feature = "a")]` / `not(...)` — the RISC-V atomics
/// extension, true on the C6's `riscv32imac`, false on the C3's `riscv32imc`. That is not a
/// chip discriminant; it is a negation that means "C3" only while exactly two chips exist.
/// Xtensa has no `a` feature, so an S3 build would take the `not(...)` arm and announce itself
/// as `smol ESP32-C3 OLED`. The comment that used to sit here predicted the opposite failure —
/// "no cfg arm here can even compile for it yet" — but the default arm compiles perfectly and
/// picks the wrong silicon's label, which is the difference between a build break someone must
/// fix and a dashboard lie nobody notices. That mattered: the paragraph above records two C6
/// watches being identified as C3 fleet nodes, twice, from exactly this field.
///
/// The chip is now a VALUE, `net::target::SELF_CHIP`, which `build.rs` parses three ways from
/// the target triple and which already carries a const-assert that it is not `CHIP_UNKNOWN`.
/// One derivation, positive rather than negated, and `profile.rs` is pure — so
/// `experiments/profile_verify` covers every chip on the host, including the S3 this tree
/// cannot yet compile for.
#[cfg(feature = "wifi")]
fn device_extras() -> &'static str {
    // `crate::headless()` is written once on the single-threaded boot path before the net loop
    // exists, so this read needs no synchronisation.
    super::profile::for_self(!crate::headless()).ha_device_extras()
}

/// Longest extras variant THIS target can emit — the budget must fit the worst case, not the
/// variant that happened to be measured. Still derived from the strings themselves (see
/// [`crate::net::profile::SELF_EXTRAS_MAX`]) so a reworded label re-derives the fit proof
/// instead of silently outgrowing a copied literal; now derived over the PROFILE SET rather
/// than over a list of named constants, so a variant added to the match is covered without
/// anyone remembering to extend a second expression.
#[cfg(feature = "wifi")]
const DEVICE_EXTRAS_MAX: usize = super::profile::SELF_EXTRAS_MAX;

/// Payload bytes ONE HA discovery PUBLISH can carry: the 512 B `pkt` buffer, less the PUBLISH
/// fixed header (1), the remaining-length varint (2 for any payload in 128..16383), the 2 B
/// topic-length prefix, and the longest discovery topic we ever publish.
///
/// This is a CLIFF, exactly like [`super::mode::DIAG_BUDGET`], and it bites HARDER because it is
/// silent on BOTH sides: `encode_publish` returns `None` when the packet will not fit, so the
/// config is never sent, so HA never creates the entity — and there is no error anywhere. A board
/// boots, joins, publishes telemetry, and simply has no sensors. Before the device-block was
/// de-duplicated, 29 of the 256 possible ids were over this line: a board provisioned as id191
/// would never have appeared in Home Assistant at all.
/// The packet buffer in [`mqtt_session`] — the 512 B the #12 discovery work bumped it to. Named so
/// that buffer and every bound derived from it cannot drift apart the way a copied literal can.
#[cfg(feature = "wifi")]
const MQTT_PKT_CAP: usize = 512;

/// #309: derived from the longest topic across **every** discovery family, not just the telemetry
/// one. It was `512 - 5 - "…/sensor/smol255/voltage/config".len()` — a 43 B topic — which made it
/// **16 B too generous** the moment a second family arrived with longer topics (the DIAG configs
/// reach 59 B: `binary_sensor` is a longer component than `sensor`, and their object_ids are
/// semantic). A budget whose derivation silently assumes one family's topic shape is exactly the
/// guard that *looks* general and is not, so the assumption is now computed rather than written in.
#[cfg(feature = "wifi")]
const DISCOVERY_BUDGET: usize = MQTT_PKT_CAP - 1 - 2 - 2 - discovery_topic_max();

/// The longest discovery topic this firmware can ever publish, over BOTH config families. A bound,
/// not a sample: the telemetry fields are a fixed 3-member set and the DIAG rows are a fixed table,
/// so the only variable is the id, at its 3-digit maximum.
///
/// Keeping ONE budget honest is worth more than two tight ones, and the trade is worth stating
/// precisely rather than glossing. A family whose topics are SHORTER than this maximum is bounded
/// more tightly than it strictly needs: the telemetry configs really do have 42 B of packet headroom
/// (their topic is 43 B, not 59), but they are held to 26 B here. That direction is safe — the worst
/// case is a build break that is a FALSE ALARM, and the fix is to check the family's own topic length
/// before shortening anything. The direction this prevents is the dangerous one: a family adopting a
/// budget derived from someone else's SHORTER topic, passing the assert, and shipping over the cliff
/// where `encode_publish` returns `None` and HA silently never creates the entity.
///
/// If that ever costs a real 16 B, split it into per-family budgets that each derive from their OWN
/// `discovery_topic_max`-style computation — but never by reusing one family's number for another.
#[cfg(feature = "wifi")]
const fn discovery_topic_max() -> usize {
    // Telemetry family (#12): "homeassistant/sensor/smol<id>/<field>/config" — `voltage` is longest.
    let mut worst = "homeassistant/sensor/smol255/voltage/config".len();
    // DIAG family (#309): the component and the object_id both vary per row.
    let mut i = 0;
    while i < DIAG_DISCOVERY.len() {
        let (_key, obj, _uid, comp, _extra) = DIAG_DISCOVERY[i];
        // "homeassistant/" + comp + "/smol" + <3-digit id> + "/" + obj + "/config"
        let t = 14 + comp.len() + 5 + 3 + 1 + obj.len() + 7;
        if t > worst {
            worst = t;
        }
        i += 1;
    }
    worst
}

/// TYPE-PROVABLE worst case of the WIDEST per-node config (`voltage`: longest template AND
/// longest `extra`). Each term is a maximum implied by a type or by the longest member of a fixed
/// set, so this is a bound — it cannot be flattered by a node having a short name.
///
///   230  format-string literal (device extras parameterised out; +15 in #322: `object_id` -> `default_entity_id` + `sensor.`)
///    14  `field` ⨯2 ("voltage")            7  `name` ("Voltage")
///    90  longest `value_template`          51  longest `extra`
///    15  `id` ⨯5 at u8 max width (3)       17  longest adjective (9) + longest noun (8)
///     5  build number (5 digits)            8  longest FORGE noun ("Crucible")
///
/// ⚠️ If you add a field, widen a corpus word, or lengthen a template, update this. The build
/// breaks if a config stops fitting — which is the intended failure: a compile error instead of a
/// board that is silently invisible in HA. Do NOT raise `pkt` to make room without re-deriving
/// this AND the `mqtt_session` stack frame it was sized against.
#[cfg(feature = "wifi")]
const DISCOVERY_CFG_MAX: usize = 230 + 14 + 7 + 90 + 51 + 15 + 17 + 5 + 8;

/// Same bound for the telemetry-family config that carries the device extras (`status`:
/// shortest template, no `extra` — which is why it was chosen to carry them). The extras term
/// is [`DEVICE_EXTRAS_MAX`] — the longest variant this target can pick at runtime — not a
/// sample. NOTE the extras ride TWO configs since #325: this one and the gateway's own
/// `uplink` config, bounded separately by [`DISCOVERY_CFG_MAX_UPLINK`]. If you add a third
/// carrier, give it its own bound — a config without an assert is invisible-when-over.
///   230 literal + 12 field⨯2 + 6 name + 73 template + 0 extra + extras-max + 15 id⨯5 + 17 name + 5 build + 8 forge
#[cfg(feature = "wifi")]
const DISCOVERY_CFG_MAX_WITH_EXTRAS: usize =
    230 + 12 + 6 + 73 + DEVICE_EXTRAS_MAX + 15 + 17 + 5 + 8;

/// #325: worst case of the gateway's own `uplink` discovery config — the SECOND carrier of
/// the device extras. Same term style as the bounds above; each term is a type- or
/// fixed-set-maximum, so this is a bound, not a sample. Independently derived twice
/// (measured 372 B for the longest C3 variant BEFORE #322, which added 15 B to the literal: 387 B now; the terms below sum to the same 387).
///   284 format-string literal (extras parameterised out; +15 in #322, see DISCOVERY_CFG_MAX)
///    15 `id` ⨯5 at u8 max width (3)     17 longest adjective (9) + longest noun (8)
///   extras-max ([`DEVICE_EXTRAS_MAX`])   5 build number (5 digits) + 8 longest FORGE noun
/// ⚠️ If you lengthen the uplink format string or a corpus word, update the literal term —
/// the assert below is what turns "silently never created in HA" into a build break.
#[cfg(feature = "wifi")]
const DISCOVERY_CFG_MAX_UPLINK: usize = 284 + 15 + 17 + DEVICE_EXTRAS_MAX + 5 + 8;

#[cfg(feature = "wifi")]
const _: () = assert!(
    DISCOVERY_CFG_MAX_UPLINK <= DISCOVERY_BUDGET,
    "the uplink discovery config no longer fits one MQTT publish — the entity would SILENTLY \
     never be created (encode_publish returns None). Shrink the device block or the extras \
     variant strings; do NOT raise the pkt buffer without re-deriving every bound."
);

#[cfg(feature = "wifi")]
const _: () = assert!(
    DISCOVERY_CFG_MAX <= DISCOVERY_BUDGET,
    "an HA discovery config no longer fits one MQTT publish — the entity would SILENTLY never be \
     created (same cliff as DIAG_BUDGET). Shrink the device block or a template; do NOT raise the \
     `pkt` buffer without re-deriving this bound and the mqtt_session stack frame."
);

#[cfg(feature = "wifi")]
const _: () = assert!(
    DISCOVERY_CFG_MAX_WITH_EXTRAS <= DISCOVERY_BUDGET,
    "the discovery config carrying the device extras no longer fits one MQTT publish (checked \
     against the LONGEST runtime variant) — move the extras to a config with a shorter \
     template, or drop a device field."
);

/// #309: the DIAG record's fields, as HA entities — `(key, name, component, extra_json)`.
///
/// **Why this exists.** `ha/packages/smol_mesh.yaml` hand-wrote these entities PER NODE ID, so a
/// board only appeared in the dashboard if somebody had typed a stanza for it. ids 50/51/122 were on
/// the mesh with nothing drawn, while dead families for 7/9 kept rendering. A hand-maintained id list
/// cannot know an id exists; the firmware always does. Same move `439fb95` made for the device
/// registry — the fleet manifest becomes self-reported — extended from the device block to the fields.
///
/// **This costs the DIAG record ZERO bytes.** These are separate retained PUBLISHes on
/// `homeassistant/<comp>/smol<id>/diag_<key>/config`; the record on `smol/<id>/diag` is untouched, so
/// neither the leaf's one ESP-NOW frame (`RELAY_VALUE_MAX` = 232 B, already breached) nor the
/// gateway's `DIAG_BUDGET` (495 B) moves by a byte. Nothing here may ever add a field to the record.
///
/// **Absent ⇒ UNKNOWN, never 0.** Each `value_template` renders Jinja `None` when its key is missing,
/// which HA's MQTT platform maps to state `unknown` (`PAYLOAD_NONE`). This is load-bearing, not
/// defensive: `blrev=`/`brst=` are absent-until-measured by design, a leaf's record is cut on a field
/// boundary (`broadcast_diag`) so ANY tail field can vanish, the sheddable tail drops under budget
/// pressure, and the C6 watches (a second, divergent producer — `esp32c6-watch/src/main.rs:2599`)
/// stop at `dfwd=` and never emit `etx`/`apch`/`blrev`/`brst`/`cdeaf`/`cc`/`degraded` at all. An
/// entity reporting `0` for "no answer yet" is a lie that looks like data.
///
/// **The parse is by KEY, not position.** The YAML parsed the fixed block POSITIONALLY, which is why
/// the record's comments warn that removing a field shifts every field after it. Splitting on
/// `|<key>=` is immune to that, and immune to the two documented substring traps: the leading `|`
/// stops `|deaf=` matching inside `|cdeaf=`, and the trailing `=` stops `|ap=` matching inside
/// `|apch=` (a real harness bug that read free heap as a channel — `mode.rs:3316`).
///
/// **The names are NOT new — they are the ones the YAML already published,** and that is the whole
/// migration. The entity NAME reproduces the YAML's `name:` verbatim (`smol 7 heap free`), so HA slugs
/// out the same `sensor.smol_7_heap_free`, and `unique_id` reproduces the YAML's `unique_id`
/// the SAME registry rows and therefore its recorder history, while a board that never had any gets
/// them for the first time. Two things depend on this and would otherwise break silently:
///   * `ha/dashboard/build_control_room.py` probes `sensor.smol_<id>_heap_free` / `_uptime` /
///     `_boot_slot` to decide a card is "thin" — the exact ids above. Publishing under a fresh
///     namespace would have left ids 50/51/122 thin and fixed nothing visible.
///   * the cross-node consumers in `smol_mesh.yaml` (`smol_ota_rollback_alert`,
///     `binary_sensor.smol_<id>_config_drift`) reference those entity_ids by hand.
///
/// So the object_id stem is a CONTRACT with HA's registry, not a label — it is what the entity NAME
/// is built from, and renaming it renames entities.
///
/// **Deliberately NOT here:**
///   * `ap=` — its YAML family splits `ch:rssi:bssid` into a state plus `json_attributes`, and
///     `sensor.smol_coexist_health` reads those attributes. A single value_template cannot reproduce
///     them inside the packet budget, so that family STAYS hand-written. `apch=` (what coexist
///     BELIEVES) is published instead and is the more useful of the two.
///   * `toff=` — **no producer has ever emitted it** (`set_diag_extra`'s own doc says "toff
///     deferred"), and as of #371's re-audit (2026-08-24) there is no consumer either: `grep -rn
///     toff ha/` is empty, so the hand-written sensor that used to render a fabricated `0` is gone.
///     Nothing is fabricating anything today. *(Checked against the REPO's `ha/`. Live-vs-repo HA
///     drift is a recurring problem here, so if a `toff` entity still exists on the live instance,
///     that is the drift, not this note.)*
///   * `net=` IS here, unlike the first draft: it is a frozen constant (`0:ok` since #142), but its
///     YAML family is being deleted and the rule is that nothing gets deleted without a replacement.
///   * `deaf=`/`ddrops=` (`mesh-test` rig only) and `io=` (`io` feature only) — a config for either
///     would strand a permanently-`unknown` entity on every production board.
///
/// Composite values (`led`, `cdeaf`, `brst`) are published verbatim as strings, as the YAML did.
///
/// **`object_id` does NOT pin the entity_id, and no config here relies on it.** The first version of
/// this table did, on the strength of the `#12`/`uplink` comments claiming `has_entity_name` +
/// `object_id` "kill the doubling". That is FOLKLORE, and it shipped a broken feature: HA ignores
/// `object_id` and prefixes the DEVICE NAME, so ids 50/51/122 came out as
/// `sensor.smol_50_mystic_chalice_heap_free` and the dashboard probe for `sensor.smol_50_heap_free`
/// went on missing them. The clean legacy ids that comment points to survived by registry STICKINESS,
/// not by `object_id` — visible fleet-wide, where only id8 is clean and every other node carries an
/// old bare-noun device name (`smol_5_aegis_temp`, `smol_51_sigil_temp`, `smol_122_crown_temp`,
/// `smol_236_herald_temp`, `smol_50_ember_temp`). See the call site for the measurement that settled
/// it. **#322 fixed the telemetry, uplink and Update configs (the ones that DO carry a device
/// block) by pinning with `default_entity_id`**, which HA honours: measured on HA 2026.12.3,
/// `has_entity_name` + `default_entity_id` + device gives `sensor.smol_254_temp_b`, and the `update`
/// component the same. `tools/check_discovery_entity_id.py` holds that in the gate. Rows already in
/// HA's registry keep whatever id they have; this only changes what a NEW id gets.
///
/// **No `entity_category`** either — it belongs on diagnostics, but it is one more field whose effect
/// on entity_id derivation nobody here has measured, and the cost of being wrong is a renamed entity.
///
/// Columns: `(diag_key, object_id_stem, unique_id_stem, component, extra_json)`. There is no `name`
/// column: the name is DERIVED from the stem ('_' -> ' ') so the two cannot drift, which is the
/// property that makes `entity_id == smol_<id>_<stem>` true by construction rather than by review.
/// The two stems are carried separately because the YAML's own two did not always agree — `button
/// count` is `sensor.smol_7_button_count` with unique_id `smol_7_btn_count_mirror`.
#[cfg(feature = "wifi")]
#[rustfmt::skip]
const DIAG_DISCOVERY: &[(&str, &str, &str, &str, &str)] = &[
    // ── boot / image identity ─────────────────────────────────────────────────────────────────
    // `slot` and `rst` stay PLAIN STRING sensors on purpose: the C6 watches publish `slot=ota_0`
    // and `rst=unknown`, so a numeric device_class here would make those two devices' records
    // unreadable rather than merely different. The YAML mapped `0`/`1` → `ota_0`/`ota_1` and
    // anything else → the string `unknown`; the raw token is published instead, which is honest
    // for BOTH producers and is what `smol_ota_rollback_alert` already compares against.
    ("slot",      "boot_slot",             "boot_slot_mirror",            "sensor", ""),
    ("rst",       "reset_reason",          "reset_reason_mirror",         "sensor", ""),
    ("ota",       "ota_outcome",           "ota_outcome_mirror",          "sensor", ""),
    ("boot",      "boot_count",            "boot_count_mirror",           "sensor", ",\"state_class\":\"total_increasing\""),
    ("blrev",     "bl_revert",             "bl_revert_mirror",            "sensor", ""),
    ("brk",       "broker_state",          "broker_state_mirror",         "sensor", ""),
    ("otah",      "ota_host_state",        "ota_host_state_mirror",       "sensor", ""),
    ("vok",       "verify_ok",             "verify_ok_mirror",            "sensor", ",\"state_class\":\"total_increasing\""),
    ("vfl",       "verify_fail",           "verify_fail_mirror",          "sensor", ",\"state_class\":\"total_increasing\""),
    // ── resources ─────────────────────────────────────────────────────────────────────────────
    ("up",        "uptime",                "uptime_mirror",               "sensor", ",\"unit_of_measurement\":\"s\",\"device_class\":\"duration\",\"state_class\":\"measurement\""),
    ("heap",      "heap_free",             "heap_free_mirror",            "sensor", ",\"unit_of_measurement\":\"B\",\"device_class\":\"data_size\",\"state_class\":\"measurement\""),
    ("hmin",      "heap_min",              "heap_min_mirror",             "sensor", ",\"unit_of_measurement\":\"B\",\"device_class\":\"data_size\",\"state_class\":\"measurement\""),
    // #479: the board's OWN cell voltage (divider ADC, mV). Emitted only by boards whose divider
    // is a board fact (S3 today — see mode.rs batt_mv); elsewhere the key is absent and the
    // sensor reads unknown, the `blrev`/`cdeaf` precedent for conditionally-emitted fields.
    ("bv",        "batt_mv",               "batt_mv_mirror",              "sensor", ",\"unit_of_measurement\":\"mV\",\"device_class\":\"voltage\",\"state_class\":\"measurement\""),
    // ── mesh link quality ─────────────────────────────────────────────────────────────────────
    ("loss",      "mesh_loss",             "mesh_loss_mirror",            "sensor", ",\"unit_of_measurement\":\"%\",\"state_class\":\"measurement\""),
    ("rtt",       "mesh_rtt",              "mesh_rtt_mirror",             "sensor", ",\"unit_of_measurement\":\"ms\",\"state_class\":\"measurement\""),
    ("rx",        "mesh_rx",               "mesh_rx_mirror",              "sensor", ",\"state_class\":\"total_increasing\""),
    ("tx",        "mesh_tx",               "mesh_tx_mirror",              "sensor", ",\"state_class\":\"total_increasing\""),
    ("etx",       "link_cost",             "link_cost_mirror",            "sensor", ",\"state_class\":\"measurement\""),
    // ── flood / relay counters. `fwd` is the C0 all-hear invariant: it must read 0 fleet-wide, ──
    //    which is exactly the kind of check nobody could run before because it had no entity.
    ("fwd",       "mesh_fwd",              "mesh_fwd_mirror",             "sensor", ",\"state_class\":\"total_increasing\""),
    ("dfwd",      "mesh_dfwd",             "mesh_dfwd_mirror",            "sensor", ",\"state_class\":\"total_increasing\""),
    ("dedup",     "mesh_dedup",            "mesh_dedup_mirror",           "sensor", ",\"state_class\":\"total_increasing\""),
    ("ttl",       "mesh_ttl",              "mesh_ttl_mirror",             "sensor", ",\"state_class\":\"total_increasing\""),
    ("hop",       "mesh_hop",              "mesh_hop_mirror",             "sensor", ""),
    ("dlseq",     "downlink_seq",          "downlink_seq_mirror",         "sensor", ""),
    // ── coexist / channel: the evidence behind a PROVEN OTA blocker, and none of it had an ─────
    //    entity before, on any board. `ap=` is deliberately absent — see the doc comment.
    ("apch",      "ap_channel_believed",   "ap_channel_believed_mirror",  "sensor", ""),
    ("cc",        "co_channel",            "co_channel_mirror",           "binary_sensor", ",\"payload_on\":\"1\",\"payload_off\":\"0\""),
    ("degraded",  "coexist_degraded",      "coexist_degraded_mirror",     "binary_sensor", ",\"payload_on\":\"1\",\"payload_off\":\"0\",\"device_class\":\"problem\""),
    ("cdeaf",     "crown_deaf",            "crown_deaf_mirror",           "sensor", ""),
    ("brst",      "burst_freeze_peak",     "burst_freeze_peak_mirror",    "sensor", ""),
    // ── node state ────────────────────────────────────────────────────────────────────────────
    ("led",       "led_state",             "led_state_mirror",            "sensor", ""),
    ("tage",      "time_sync_age",         "time_sync_age_mirror",        "sensor", ",\"unit_of_measurement\":\"s\",\"device_class\":\"duration\",\"state_class\":\"measurement\""),
    ("tsrc",      "time_source",           "time_source_mirror",          "sensor", ""),
    ("net",       "network",               "network_mirror",              "sensor", ""),
    ("btn",       "button_count",          "btn_count_mirror",            "sensor", ",\"state_class\":\"total_increasing\""),
    ("btnl",      "long_press_count",      "btnl_count_mirror",           "sensor", ",\"state_class\":\"total_increasing\""),
    ("fok",       "flush_ok",              "flush_ok_mirror",             "sensor", ",\"state_class\":\"total_increasing\""),
    ("ffl",       "flush_fail",            "flush_fail_mirror",           "sensor", ",\"state_class\":\"total_increasing\""),
    ("cfg",       "config_applied",        "cfg_applied_mirror",          "sensor", ""),
    // ── record integrity: how much of the record did NOT survive the wire. A leaf's DIAG is cut ─
    //    at 232 B and these two are the only way to see it from the dashboard. Absence is
    //    AMBIGUOUS here (nothing cut/shed, or the marker itself was cut), which is exactly why
    //    they render `unknown` rather than `0` like everything else.
    ("cut",       "diag_cut",              "diag_cut_mirror",             "sensor", ",\"unit_of_measurement\":\"B\""),
    ("shed",      "diag_shed",             "diag_shed_mirror",            "sensor", ""),
];

/// #309: how many DIAG fields get a config per flush, and where the rotation is.
///
/// The configs are RETAINED, so each needs publishing once per broker lifetime — but there are
/// `DIAG_DISCOVERY.len()` of them per node and up to `1 + RELAY_CACHE_CAP` nodes, and emitting all
/// of them in one burst would swamp a window that also carries telemetry, downlinks and OTA. So a
/// slice goes out each flush and the cursor walks the table, covering every field in
/// `ceil(len / PER)` flushes (~13 at the ~60 s cadence). Steady state is already populated: only a
/// NEW node or a NEW field needs a lap, and a config skipped by the burst deadline simply lands on
/// the next one — the rotation is self-healing, which is why nothing here needs an ack.
#[cfg(feature = "wifi")]
const DIAG_DISCOVERY_PER_FLUSH: usize = 3;

/// #309: rotation cursor into [`DIAG_DISCOVERY`]. `.bss`, single-caller (one burst at a time), same
/// alias-safety argument as [`MQTT_JSON`].
#[cfg(feature = "wifi")]
static mut DIAG_DISCOVERY_CURSOR: usize = 0;

/// Bytes of the discovery-config format string that are LITERAL — every `"key":"`, quote, comma and
/// brace, with no argument substituted. Cross-checked against all 39 rendered configs by the host
/// harness in `scratch/309-discovery/` (it derives this number from the rendered length minus the
/// arguments and asserts a single consistent value, so a format-string edit that changes it fails
/// there as well as here).
///
/// Note what is NOT in it: no `model`, no `manufacturer`, no `sw_version`, no device `name`. Those
/// ride the telemetry configs once and HA merges them by `identifiers` — see the call site.
#[cfg(feature = "wifi")]
const DIAG_DISCOVERY_SCAFFOLD: usize = 181;

/// #309: the widest PAYLOAD any row of [`DIAG_DISCOVERY`] can produce, asserted against the SHARED
/// [`DISCOVERY_BUDGET`]. Unlike the DIAG record's own length this really is a compile-time value:
/// every part is a literal in the table, the scaffold, or a 3-digit id, so it is an exact maximum and
/// not a realistic case — the distinction `DIAG_BUDGET` was learned from, since a *realistic* bound
/// is exactly what lets a cliff stay reachable.
///
/// **There is now ONE discovery budget, and it covers both families.** This used to compute a whole
/// packet and assert it against the 512 B buffer directly, because `DISCOVERY_BUDGET` derived its
/// topic allowance from the telemetry family alone (`…/sensor/smol255/voltage/config`, 43 B) and was
/// therefore 16 B too generous for these longer DIAG topics. Rather than keep two bounds that each
/// looked general, [`discovery_topic_max`] now computes the longest topic over BOTH families, so a
/// single budget is honest for both and every config family asserts against the same number.
///
/// **If you add a row and the build breaks, shorten an object_id/name/`extra` — do not raise the
/// buffer** without re-deriving this, `DISCOVERY_CFG_MAX`, and the `mqtt_session` stack frame.
#[cfg(feature = "wifi")]
const fn diag_discovery_worst_payload() -> usize {
    let mut worst = 0;
    let mut i = 0;
    while i < DIAG_DISCOVERY.len() {
        let (key, obj, uid, _comp, extra) = DIAG_DISCOVERY[i];
        // The id is substituted 3× (unique_id, name, state_topic) at 3 digits max. `obj` appears once,
        // as the DERIVED entity name ('_' -> ' ', so the same length).
        let payload =
            DIAG_DISCOVERY_SCAFFOLD + 3 * 3 + uid.len() + obj.len() + key.len() + extra.len();
        if payload > worst {
            worst = payload;
        }
        i += 1;
    }
    worst
}

#[cfg(feature = "wifi")]
const _: () = assert!(
    diag_discovery_worst_payload() <= DISCOVERY_BUDGET,
    "a DIAG discovery config no longer fits one MQTT publish — `encode_publish` would return `None`, \
     the config would never be sent, and HA would SILENTLY never create the entity (the same cliff as \
     DISCOVERY_CFG_MAX and DIAG_BUDGET). Shorten an object_id/name/extra in DIAG_DISCOVERY."
);

// The JSON must also fit `JsonScratch` (512) BEFORE the packet is framed, or `write!` truncates it
// into malformed-but-sendable JSON. No separate assertion: DISCOVERY_BUDGET is already the 512 B
// buffer less framing and the longest topic, so a payload inside it is comfortably inside 512.
// `JsonScratch::overflowed()` is the runtime backstop if that reasoning ever stops holding.

/// F4 (oracle): the inbound MQTT byte-stream accumulation buffer, 512 B, in a `.bss`
/// static — NOT on the mqtt_session stack. At 256 B it OVERFLOWED on a long-url #33
/// staged announce (`OTA|build|size|sha|url`, url ≤160 B ⇒ packet ~380–410 B): the
/// PUBLISH never fully accumulated, so `parse_packet` never returned it and the
/// announce was silently never read (F1-class, on the CORE OTA path — and it blocks
/// the OTA-proof: the release board can't read the canary's staged announce). 512 also
/// covers the #32 signed 6-field announce (~410 B) → zero rework for that wave. Held in
/// a static (like `MQTT_JSON`) so the +256 does NOT grow the stack frame → cannot
/// reintroduce F2. Single-caller (one burst) → alias-safe.
#[cfg(feature = "wifi")]
static mut MQTT_ACC: [u8; 512] = [0; 512];

/// #335 STEP T: the MQTT session's TCP ring buffers, sized exactly as the per-burst stack
/// arrays they replace (`let mut tcp_rx/tcp_tx = [0u8; 512]` in `run_mqtt_burst`).
///
/// Same size, different memory: `.bss` instead of the burst's stack frame. That is the
/// point — T-SCOPE §7.1's floor is `ceil(measured_peak × 4/3)`, so moving a byte out of the
/// measured peak is worth 4/3 of a byte against the region shortfall, while `.bss` grows
/// only 1:1. See the borrow site in `run_mqtt_burst` for the alias argument.
/// espnow-gated to match `run_mqtt_burst`, their only consumer — the wifi-only tier reaches
/// the broker through `run_ntp_burst`'s tail, which has its own `NTP_TCP_*`.
#[cfg(feature = "espnow")]
static mut MQTT_TCP_RX: [u8; 512] = [0; 512];
#[cfg(feature = "espnow")]
static mut MQTT_TCP_TX: [u8; 512] = [0; 512];

/// #21 leaf-relay: max bytes of a relayed keyed-CFG value. Lives here (not `net::mode`) because
/// the gateway FILLS the cache from MQTT in `mqtt_session` (compiled under `wifi`), while the
/// ESP-NOW frame layer that CONSUMES it is `#[cfg(espnow)]` — and `espnow ⊃ wifi`, so a
/// wifi-level type is namable from both with no signature cfg.
///
/// **64** (was 16): the #45 Custom-screen wire (`<count>|<size><align>text;…`, up to 4 segments
/// clipped to 12 chars → ≈ 61 B) is the largest keyed value; screen/led/units/plugins/reboot all
/// stay ≤ 12 B. Sizing the ONE uniform buffer to the largest key reuses the CFG frame verbatim
/// (issue #45: "reuse that frame, don't invent one") rather than a per-key buffer or a second
/// transport. Also removes the old 16-B truncation risk on the STAT uplink (which reuses this).
/// Cost: ~2 KB `.bss` across cfg_cache + stat_cache + the tracker — comfortable on the C3.
#[cfg(feature = "wifi")]
pub const CFG_VALUE_MAX: usize = 64;

/// #56 keyed CFG: the single-ASCII config KEY that follows the 3-digit target id in a
/// `SMOLv1 CFG` frame (`<NNN><KEY><value>`). ONE relay now carries N per-node config
/// channels — `S` = default screen (#21, the only channel #56 ships); #48/#43/#55 add
/// `L` (led) / `U` (units) / `P` (plugins). Defined at the `wifi` tier (like
/// `CFG_VALUE_MAX`, §771) so the gateway FILL path (`mqtt_session`, wifi-only) and the
/// ESP-NOW frame layer that RELAYS/parses it (espnow) both name it with no per-profile cfg.
#[cfg(feature = "wifi")]
pub const CFG_KEY_SCREEN: u8 = b'S';
/// #48 blue-LED mode channel (`status`/`on`/`off`). Per-node retained `smol/<id>/config/led`.
/// (#43/#55/#52 add their keys `U`/`P`/`R` + the `CFG_TARGET_ALL` global-units target here as
/// each feature lands, so the const stays used — no dead_code in the interim.)
#[cfg(feature = "wifi")]
pub const CFG_KEY_LED: u8 = b'L';
/// #43 display-units channel (`<F|C>|<24|12>`). GLOBAL, not per-node: the retained topic is
/// `smol/config/units` (no id). The gateway caches it under the broadcast target
/// [`CFG_TARGET_ALL`] so ONE `SMOLv1 CFG <255>U<val>` frame reaches every leaf.
#[cfg(feature = "wifi")]
pub const CFG_KEY_UNITS: u8 = b'U';
/// #43 broadcast TARGET sentinel for a fleet-global CFG frame. No node ever holds id 255
/// (ids are 1..=254 by convention), so it can't collide with a real per-node target. A leaf
/// applies a CFG frame whose target is its own id OR this sentinel (mode.rs `service()` CFG
/// arm); the gateway caches global configs under `(255, key)` and relays them to all leaves.
#[cfg(feature = "wifi")]
pub const CFG_TARGET_ALL: u8 = 255;
/// #55 plugin-visibility channel (ASCII-hex u16 mask, e.g. `007F`). Per-node retained
/// `smol/<id>/config/plugins`. Bit i (see `app::plugin_bit`) set = that app is shown in the
/// Home menu; a leaf gets it relayed (key `P`), the gateway reads its own directly.
#[cfg(feature = "wifi")]
pub const CFG_KEY_PLUGINS: u8 = b'P';
/// #52 remote-reboot COMMAND (key `R`). Rides the CFG WIRE (`SMOLv1 CFG <id>R`) and IS in
/// `CFG_APPLY_KEYS` (a leaf buffers + applies it) — but is NEVER cached / rebroadcast: a
/// cached reboot = a permanent ~10 s reboot-loop soft-brick. The gateway subscribes the
/// TRANSIENT `smol/<id>/cmd/reset` (retain:false) and fires a ONE-SHOT `<id>R` frame on
/// receipt only (own id → self-reboot). The leaf applies it once, with a boot-debounce.
// allow(dead_code): unlike S/L/U/P, the reboot key is NEVER named in a wifi-tier fill arm — R is
// cache-BYPASS (the #52 anti-reboot-loop rule), so the `/cmd/reset` arm captures into `ResetReq`
// WITHOUT a `cache.set(.., R, ..)`. It's referenced only on espnow (mode.rs CFG_APPLY_KEYS + the
// one-shot drain, main's apply, the net re-export), so a wifi-only build sees it unused. Keeping it
// in the wifi-tier CFG-key family (beside S/L/U/P) reads clearer than cfg(espnow)-gating one key.
#[cfg(feature = "wifi")]
#[allow(dead_code)]
pub const CFG_KEY_REBOOT: u8 = b'R';
/// #45 Custom-screen channel (key `Y`). Per-node retained `smol/<id>/config/custom` = the compose
/// wire `<count>|<size><align>text;…` (entities pre-resolved HA-side; empty = clear). A leaf gets
/// it relayed; the gateway reads its own directly. The largest keyed value (drives CFG_VALUE_MAX).
#[cfg(feature = "wifi")]
pub const CFG_KEY_CUSTOM: u8 = b'Y';

/// #71 on-demand WiFi-scan COMMAND (key `W`). EXACT twin of `R` (#52): rides the CFG WIRE
/// (`SMOLv1 CFG <id>W`), IS in `CFG_APPLY_KEYS` (a node buffers + applies it), but is NEVER
/// cached / rebroadcast — a cached/periodic scan would take the single radio off the mesh
/// channel every ~10 s (the exact coexist hazard #71 forbids). The gateway subscribes the
/// TRANSIENT `smol/<id>/cmd/scan` (retain:false) and fires a ONE-SHOT `<id>W` frame on receipt
/// (own id → self-scan via its own CfgTracker). Applying `W` runs ONE WiFi AP scan → the top APs
/// are published to `smol/<id>/scan`. Same cache-BYPASS + wifi-tier-family rationale as `R`.
#[cfg(feature = "wifi")]
#[allow(dead_code)]
/// #303 Bard story-prompt channel (key `T`). Per-node retained `smol/<id>/config/tale` = the
/// story OPENING the Bard continues, e.g. `"Once upon a time, there was a little owl"`. EMPTY
/// payload = retain-clear ⇒ the node falls back to its built-in per-node persona prompt (same
/// "empty = default" convention as `S`). The leaf VALIDATES against the model's own 512-token
/// vocabulary before accepting and keeps the previous prompt on refusal, so a bad value can
/// never derail generation — the interesting failure is silent (worse prose, screen looks
/// fine), which is why validation lives on the node and not in the dashboard. Cached + relayed
/// like S/L/U/P/Y, applied live (no reboot): the next story uses it.
pub const CFG_KEY_TALE: u8 = b'T';

/// #302 Bard DELIVERY channel (key `V`). Per-node retained `smol/<id>/config/delivery` =
/// `<ms_per_char>:<mode>`, e.g. `160:inf` (write forever, continuous scroll) or `80:page` (one
/// screenful, then wait for a press). EMPTY payload = retain-clear ⇒ back to the built-in defaults
/// (`160:inf`), the same "empty = default" convention as `S` and `T`. The speed is CLAMPED to
/// 20..=500 ms/char on the node (a 0 would peg the reveal loop) and a malformed value is REFUSED
/// with the previous setting kept — see `bard::delivery::Delivery::parse`. Cached + relayed like
/// S/L/U/P/Y/T, applied live: the next tick uses it, mid-tale, no reboot.
/// `#[allow(dead_code)]`: every consumer of this key is `espnow`-gated — the relay/cache paths in
/// `net::mode` and the `take_cfg_offer` apply in `main.rs` — so a `wifi`-only build compiles the
/// constant and never reads it. Kept HERE, ungated, so the whole keyed-CFG namespace stays in one
/// place and a future key cannot silently reuse the letter (`V`); an unused `const` emits no code.
#[allow(dead_code)]
pub const CFG_KEY_DELIVERY: u8 = b'V';

/// `#[allow(dead_code)]`: same as [`CFG_KEY_DELIVERY`] — consumed only by `espnow` paths
/// (`net::mode`'s scan-request relay + `main.rs`'s offer apply). Kept for namespace integrity (`W`).
#[allow(dead_code)]
pub const CFG_KEY_SCAN: u8 = b'W';
/// ~~#100 network-switch CONFIG (key `N`)~~ — **RETIRED by #142.** It used to carry the active
/// WiFi-slot index (`0`/`1`), applied by writing the NVS net-record and rebooting into the slot.
/// The fleet is single-network now: there is no slot to select, the net-record's slot bytes are
/// reserved-zero, and **a received `N` is DRAINED AND IGNORED** (`main.rs`'s bare
/// `take_cfg_offer(CFG_KEY_NET)`) — nothing writes a slot, nothing reboots, and a board never
/// switches networks (a failed primary assoc makes a mesh-only leaf that keeps retrying the
/// primary, which is not a reason to switch).
///
/// The constant, the subscribe, the cache slot and the `CFG_APPLY_KEYS` entry all REMAIN on
/// purpose: a pre-#142 dashboard may still hold a retained `smol/<id>/config/net` (or the
/// fleet-wide `smol/config/net`), and the value has to be consumed so it cannot sit in the tracker
/// forever. Do NOT describe this as a live feature — an operator control that silently no-ops is
/// worse than an absent one. `docs/protocol.md` is the reference (`~~N~~`, "drained + ignored").
/// The broker (`B`) and OTA-host (`O`) overrides are independent and very much alive.
#[cfg(feature = "wifi")]
pub const CFG_KEY_NET: u8 = b'N';
/// #100 Stage 2 broker-override CONFIG (key `B`) = the MQTT broker leg `"a.b.c.d"` or `"a.b.c.d:port"`
/// (RFC1918-gated, IP-only v1; empty = clear back to the baked broker). RETAINED/CACHED STATE
/// (relayed like S/L/U/P/Y). A node applies it by writing the NVS net-record + rebooting; EDGE-triggered on
/// a change of the COMMANDED broker (a re-read is a no-op → never a reboot-loop, even after the CONNACK
/// fallback disables the override). Per-node `smol/<id>/config/broker` or fleet-wide `smol/config/broker`.
#[cfg(feature = "wifi")]
pub const CFG_KEY_BROKER: u8 = b'B';
/// #100 Stage 3 OTA-host-override CONFIG (key `O`) = one extra RFC1918 image host `"a.b.c.d"` appended
/// to the fetch allowlist (empty = clear). RETAINED/CACHED STATE (relayed like S/L/U/P/Y). Applied by writing
/// the NVS net-record — NO reboot (the allowlist is read at fetch/gate time). EDGE-triggered on a change.
/// Per-node `smol/<id>/config/ota_host` or fleet-wide `smol/config/ota_host`.
#[cfg(feature = "wifi")]
pub const CFG_KEY_OTA: u8 = b'O';

/// #72 IO/component registry CONFIG (key `G`) = the node's whole pin-map descriptor:
/// `;`-separated `<pin><kind>` tokens (e.g. `0L;7B;10R`), ≤ `CFG_VALUE_MAX`. RETAINED /
/// CACHED (relayed like S/L/U/P/Y, not a one-shot command). Per-node
/// `smol/<id>/config/io`. Applied by (re)binding the free GPIOs via
/// `crate::io::apply_wire`, EDGE-triggered on a CHANGE of the map (a re-read of the same
/// retained value is a no-op). Writes NO NVS (zero flash wear / sector risk — the nvs
/// partition is full); survives reboot purely via the gateway's ~10 s config re-relay.
// allow(dead_code): named in `CFG_APPLY_KEYS` (espnow) unconditionally so a G slot exists
// for the relay, and in the `io`-gated fill/apply plumbing — but NOT in any wifi-tier fill
// arm, so a wifi-only (no-espnow, no-io) build sees it unused. Same rationale as R/W.
#[cfg(feature = "wifi")]
#[allow(dead_code)]
pub const CFG_KEY_IO: u8 = b'G';

/// #72 IO output CONTROL (key `g`, lowercase — distinct from the `G` config map) = the
/// node's output STATES: `;`-separated `<pin>=<0|1>` (e.g. `0=1;10=0`), ≤ `CFG_VALUE_MAX`.
/// RETAINED / CACHED (relayed like G), NOT a command — a lamp/relay holds its commanded
/// level across reboot / relay-loss (re-asserted from the retained value after a re-relay
/// or a `G` re-bind). Applied by driving each named OUTPUT slot via `crate::io::apply_set`
/// (no-op on an unbound / input slot). Per-node `smol/<id>/io/set`. Writes NO NVS.
/// Same allow(dead_code) rationale as `G` (unused in a wifi-only build).
#[cfg(feature = "wifi")]
#[allow(dead_code)]
pub const CFG_KEY_IO_SET: u8 = b'g';

/// #197 herald NOTIFY (key `M`) = a TRANSIENT on-glass toast message. Verified free against
/// the full key family (`S L U P R Y W N B O G g`). One-shot like R/W — captured from the
/// transient `smol/<id>/notify` topic (retain:false), relayed via `broadcast_config` with the
/// message as the value, and **NEVER cached / re-armed** (a retained or cached notify would
/// re-toast on every boot — the load-bearing #197 invariant). The leaf applies it by pushing a
/// `crate::toast` overlay (auto-dismiss), it is NOT in `CFG_APPLY_KEYS`' cached set. Value =
/// `[~<dur>]<msg>` (optional TTL-seconds prefix, then the message), ≤ `CFG_VALUE_MAX`.
/// Same wifi-tier / allow(dead_code) rationale as R/W (unused in a wifi-only build).
#[cfg(feature = "wifi")]
#[allow(dead_code)]
pub const CFG_KEY_NOTIFY: u8 = b'M';

/// #gateway-election ALL-NODES-WiFi DEBUG flag (key `A`, verified free against the family
/// `S L U P R Y W N B O G g M`). Fleet-GLOBAL, retained `smol/config/wifi_all`, value `0`/`1`.
/// RETAINED/CACHED STATE (relayed like `U`/`N` under [`CFG_TARGET_ALL`]) — normally only the crown
/// does WiFi bursts; when set, ANY node runs its own periodic telemetry burst (reads the broker +
/// publishes its own telemetry) AND may self-fetch OTA on its own install command, so JP can verify
/// each board's association / co-channel / OTA in isolation. Applied by setting
/// `RadioManager::debug_wifi_all` (ungates `relay_ready_to_flush`; the debug flush claim-SUPPRESSES
/// so it never perturbs the real crown election). DEBUG lever — default OFF; while ON every node
/// periodically goes mesh-deaf + associates (the mesh fragments across channels), which is the
/// intended test condition, not a normal-operation setting. Same wifi-tier/allow(dead_code)
/// rationale as `R`/`W` (unused in a wifi-only build with no RadioManager).
#[cfg(feature = "wifi")]
#[allow(dead_code)]
pub const CFG_KEY_WIFI_ALL: u8 = b'A';

/// #48 (GwOwnCfg — approved arch): the GATEWAY's OWN per-node configs read from its own MQTT
/// topics this burst. A leaf gets these RELAYED (→ its `CfgTracker`); the gateway reads them
/// DIRECTLY. Bundled into ONE `run_mqtt_burst`/`mqtt_session` out-param (net +1, not +N) — after
/// the burst `service()` injects each present value into the gateway's OWN (otherwise-idle)
/// `CfgTracker`, so `main`'s `take_cfg_offer(key)` applies it on the EXACT same path as a leaf's
/// relayed config (a node is gateway XOR leaf → the one tracker has a single feeder). Screen stays
/// on its own `config_offer` path (untouched). #43/#55 add `units`/`plugins` fields as they land.
#[cfg(feature = "wifi")]
#[derive(Clone, Copy)]
// The fields are READ only on espnow (mode.rs gateway flush injects them into the CfgTracker);
// a wifi-only build FILLS them in mqtt_session but has no RadioManager to read them back, so they
// are write-only there → allow(dead_code) keeps the `-D warnings` clippy gate green in BOTH
// configs (same cross-profile rationale as CfgCache above).
#[allow(dead_code)]
pub struct GwOwnCfg {
    /// The gateway's own `smol/<id>/config/led` value `(buf, len)`, or `None` if absent this burst.
    pub led: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #43 the GLOBAL `smol/config/units` value `(buf, len)`, or `None` if absent this burst.
    /// The gateway applies its own display units directly (it also relays them to leaves under
    /// the broadcast target); captured here so `service()` self-applies via the same path.
    pub units: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #55 the gateway's own `smol/<id>/config/plugins` value `(buf, len)`, or `None` if absent.
    pub plugins: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #303 the gateway's own `smol/<id>/config/tale` story prompt `(buf, len)`, or `None`.
    /// `bard`-gated like the `io` fields below: a build without the Bard carries no field.
    #[cfg(feature = "bard")]
    pub tale: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #302 the gateway's own `smol/<id>/config/delivery` value `(buf, len)`, or `None`. Same
    /// `bard` gate as `tale`.
    #[cfg(feature = "bard")]
    pub delivery: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #45 the gateway's own `smol/<id>/config/custom` value `(buf, len)`, or `None` if absent.
    pub custom: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #100 the gateway's own `smol/<id>/config/net` (or global `smol/config/net`) active-slot
    /// index value `(buf, len)`, or `None` if absent this burst.
    pub net: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #100 Stage 2 the gateway's own `smol/<id>/config/broker` (or global `smol/config/broker`)
    /// broker-leg override value `(buf, len)`, or `None` if absent this burst.
    pub broker: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #100 Stage 3 the gateway's own `smol/<id>/config/ota_host` (or global `smol/config/ota_host`)
    /// OTA-host override value `(buf, len)`, or `None` if absent this burst.
    pub ota: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #gateway-election the GLOBAL `smol/config/wifi_all` all-nodes-WiFi debug flag `(buf, len)`, or
    /// `None` if absent this burst. The gateway self-applies it (sets its own `debug_wifi_all`) via
    /// the CfgTracker inject, and relays it to leaves under `CFG_TARGET_ALL` (key `A`).
    pub wifi_all: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #72 the gateway's own `smol/<id>/config/io` pin-map value `(buf, len)`, or `None` if
    /// absent this burst. `io`-gated so a non-io build's struct is byte-unchanged.
    #[cfg(feature = "io")]
    pub io: Option<([u8; CFG_VALUE_MAX], usize)>,
    /// #72 the gateway's own `smol/<id>/io/set` output-states value `(buf, len)`, or `None`.
    #[cfg(feature = "io")]
    pub io_set: Option<([u8; CFG_VALUE_MAX], usize)>,
}

#[cfg(feature = "wifi")]
impl GwOwnCfg {
    pub const fn new() -> Self {
        Self {
            led: None,
            units: None,
            plugins: None,
            custom: None,
            net: None,
            broker: None,
            ota: None,
            wifi_all: None,
            #[cfg(feature = "bard")]
            tale: None,
            #[cfg(feature = "bard")]
            delivery: None,
            #[cfg(feature = "io")]
            io: None,
            #[cfg(feature = "io")]
            io_set: None,
        }
    }
    /// Pack a payload into the `(buf, len)` a field holds (truncated to `CFG_VALUE_MAX`), so the
    /// mqtt-drain arms stay one-liners: `gw_own.led = Some(GwOwnCfg::val(payload));`.
    pub fn val(value: &[u8]) -> ([u8; CFG_VALUE_MAX], usize) {
        let mut b = [0u8; CFG_VALUE_MAX];
        let n = value.len().min(CFG_VALUE_MAX);
        b[..n].copy_from_slice(&value[..n]);
        (b, n)
    }
}

/// #52 how many distinct leaf reboot targets one burst can queue. A reset is TRANSIENT +
/// re-pressable, so a full queue just drops extras (the user re-presses) — no soft state lost.
#[cfg(feature = "wifi")]
pub const RESET_REQ_MAX: usize = 8;

/// #52 remote-reboot capture — the reset COMMANDS seen on the TRANSIENT `smol/+/cmd/reset` topics
/// this burst. NOT a config: NEVER cached / rebroadcast (a cached reboot = a permanent ~10 s
/// reboot-loop soft-brick). Bundled into ONE `mqtt_session`/`run_mqtt_burst` out-param (like
/// `GwOwnCfg`). After the burst, `service()` fires a ONE-SHOT `broadcast_config(id, R, "")` per
/// leaf target (direct ESP-NOW, bypassing `cfg_cache`) and injects R into its OWN `CfgTracker`
/// if `own` — so `main`'s `take_cfg_offer(R)` self-reboots on the SAME boot-debounced path as a
/// leaf. `#[allow(dead_code)]`: read only on espnow (mode.rs), write-only on a wifi-only build.
#[cfg(feature = "wifi")]
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub struct ResetReq {
    targets: [u8; RESET_REQ_MAX],
    n: usize,
    own: bool,
}

#[cfg(feature = "wifi")]
#[allow(dead_code)]
impl ResetReq {
    pub const fn new() -> Self {
        Self { targets: [0; RESET_REQ_MAX], n: 0, own: false }
    }
    /// Queue a leaf id for a one-shot reboot relay (deduped; dropped if full — re-pressable).
    pub fn push_leaf(&mut self, id: u8) {
        if self.targets[..self.n].contains(&id) {
            return;
        }
        if self.n < RESET_REQ_MAX {
            self.targets[self.n] = id;
            self.n += 1;
        }
    }
    /// Mark that THIS node's own `cmd/reset` fired this burst → self-reboot after the burst.
    pub fn set_own(&mut self) {
        self.own = true;
    }
    pub fn own(&self) -> bool {
        self.own
    }
    /// The queued leaf reboot targets (to relay one-shot; NEVER cached).
    pub fn targets(&self) -> &[u8] {
        &self.targets[..self.n]
    }
}

/// #71 on-demand WiFi-scan capture — the scan COMMANDS seen on the TRANSIENT `smol/+/cmd/scan`
/// topics this burst. EXACT twin of [`ResetReq`] (a target queue + own flag): NEVER cached (a
/// cached scan = a periodic off-channel excursion, the #71 coexist hazard). After the burst
/// `service()` fires a ONE-SHOT `broadcast_config(id, W, "")` per leaf target + injects `W` into
/// its OWN `CfgTracker` if `own`, so `main`'s `take_cfg_offer(W)` runs the scan on the same path
/// for a leaf or the gateway. `#[allow(dead_code)]`: read only on espnow, write-only on wifi-only.
#[cfg(feature = "wifi")]
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub struct ScanReq {
    targets: [u8; RESET_REQ_MAX],
    n: usize,
    own: bool,
}

#[cfg(feature = "wifi")]
#[allow(dead_code)]
impl ScanReq {
    pub const fn new() -> Self {
        Self { targets: [0; RESET_REQ_MAX], n: 0, own: false }
    }
    /// Queue a leaf id for a one-shot scan relay (deduped; dropped if full — re-triggerable).
    pub fn push_leaf(&mut self, id: u8) {
        if self.targets[..self.n].contains(&id) {
            return;
        }
        if self.n < RESET_REQ_MAX {
            self.targets[self.n] = id;
            self.n += 1;
        }
    }
    /// Mark that THIS node's own `cmd/scan` fired this burst → self-scan after the burst.
    pub fn set_own(&mut self) {
        self.own = true;
    }
    pub fn own(&self) -> bool {
        self.own
    }
    /// The queued leaf scan targets (to relay one-shot; NEVER cached).
    pub fn targets(&self) -> &[u8] {
        &self.targets[..self.n]
    }
}

/// #197 herald NOTIFY capture — a transient toast COMMAND seen on `smol/+/notify` this burst.
/// Like [`ResetReq`]/[`ScanReq`] it is NEVER cached (a cached toast re-shows on every boot), but it
/// CARRIES the message (unlike the value-less R/W). One notify per burst (last-wins): the operator
/// sends one message to one target (or `CFG_TARGET_ALL` = 255 for the whole fleet). After the burst
/// `service()` fires a ONE-SHOT `broadcast_config(target, M, msg)` relay + injects `M` into its OWN
/// `CfgTracker` if `own`, so `main`'s `take_cfg_offer(M)` toasts a leaf or the gateway on one path.
#[cfg(feature = "wifi")]
#[allow(dead_code)]
pub struct NotifyReq {
    msg: [u8; CFG_VALUE_MAX],
    len: usize,
    relay_to: Option<u8>, // Some(leaf | 255) to relay; None = own-only (target was our id)
    own: bool,
    have: bool,
}

#[cfg(feature = "wifi")]
#[allow(dead_code)]
impl NotifyReq {
    pub const fn new() -> Self {
        Self { msg: [0; CFG_VALUE_MAX], len: 0, relay_to: None, own: false, have: false }
    }
    /// Capture a notify for `target` (the `<id>` from `smol/<id>/notify`, may be `CFG_TARGET_ALL`),
    /// given our own id. Bounded copy (untrusted relayed value → the #46 clamp discipline).
    pub fn set(&mut self, target: u8, own_id: u8, payload: &[u8]) {
        let n = payload.len().min(CFG_VALUE_MAX);
        self.msg[..n].copy_from_slice(&payload[..n]);
        self.len = n;
        self.have = true;
        if target == CFG_TARGET_ALL {
            self.own = true; // fleet: toast us too
            self.relay_to = Some(CFG_TARGET_ALL); // ...and relay to every leaf
        } else if target == own_id {
            self.own = true; // just us — no relay
        } else {
            self.relay_to = Some(target); // a specific leaf
        }
    }
    pub fn have(&self) -> bool {
        self.have
    }
    pub fn own(&self) -> bool {
        self.own
    }
    /// The leaf/fleet id to one-shot relay the toast to, if any.
    pub fn relay(&self) -> Option<u8> {
        self.relay_to
    }
    /// The captured `[~<dur>]<msg>` wire.
    pub fn msg(&self) -> &[u8] {
        &self.msg[..self.len]
    }
}

/// #40 #3: one relay attempt's diagnostic snapshot — gateway-side RX evidence PLUS the leaf's
/// self-reported OTA state (captured from its `LDBG` beacon during the relay). Published to
/// retained `smol/<leaf>/ota/relaydiag`. Defined at the `wifi` level (not `ota_mesh`/`mode`,
/// both espnow-only) so this `run_mqtt_burst` publish path names it in the wifi-only profile too.
/// `leaf_verdict == 255` ⇒ no `LDBG` captured (old leaf fw / leaf off-air during the relay).
/// Together they name a `rx>0 otan=0` relay-failed: leaf_heard=0 → OTAM TX not landing on the
/// leaf; verdict 2-6 → `on_meta` rejected (which gate); verdict=1 & leaf_sent=0 → armed but never
/// NAK'd (servicing); leaf_sent>0 & otan_valid=0 → leaf NAK'd but the gateway never heard it.
#[cfg(feature = "wifi")]
#[derive(Clone, Copy)]
pub struct RelayDiag {
    pub leaf_id: u8,
    pub rx_any: u16,
    pub otan_valid: u16,
    pub last_wb: u16,
    pub total: u16,
    pub leaf_heard: u16,
    pub leaf_verdict: u8,
    pub leaf_sent: u16,
    /// #3b TX-diag: OTAM broadcast sends ATTEMPTED / that returned Ok (queued + TX-callback ok).
    /// `otam_ok=0` while `otam_tx>0` ⇒ the send itself fails (peer-table / post-fetch ESP-NOW TX
    /// state) → the announce never egresses (explains leaf H0 with the gateway on-channel).
    /// `otam_ok>0` while leaf stays H0 ⇒ frame egresses but the leaf's RX drops it (deeper).
    pub otam_tx: u16,
    pub otam_ok: u16,
    /// #397 STEP B2: announces whose outcome is NOT evidence either way — the send outlived the
    /// 30 ms bound, or its success may have been a previously-abandoned send's completion (esp-radio
    /// carries no generation on its status globals). Added because bounding the send introduced a
    /// third possible outcome, and PHASE3-PLAN §3.2(ii) is explicit that folding a timeout into
    /// either `otam_ok` or "not ok" corrupts the only evidence smol has that the announce egressed.
    ///
    /// READ IT WITH THE OTHER TWO: `otam_tx = otam_ok + otam_to + (confirmed failures)`. So
    /// `otam_ok=0, otam_to=0, otam_tx>0` still means "every send confirmed-failed" (the original
    /// peer-table/TX-state diagnosis), whereas `otam_ok=0, otam_to=otam_tx` is the NEW reading:
    /// the sends are not completing inside the bound at all, which is a radio/timing story rather
    /// than a send-path one. Those two used to be indistinguishable.
    pub otam_to: u16,
    /// #3b CHANNEL-diag: iterations spent waiting for the WiFi STA to release the PHY after the
    /// fetch, before pinning ch6. `settle>0` ⇒ the STA WAS still holding the AP channel post-fetch
    /// (confirms the OTAM was egressing off-channel → the leaf H0 cause); `settle=0` ⇒ STA already
    /// down, so a persistent H0 is NOT the channel (→ leaf RX-filter, instrument the leaf next).
    pub settle: u16,
    /// #3b LEAF-CHANNEL: the leaf's `current_channel()` from its captured LDBG (0=scanning/unlocked,
    /// else the locked channel). Splits the settle=0 H0 fork: leaf_ch=6 ⇒ leaf on ch6 yet no OTAM
    /// (RX issue); leaf_ch≠6 ⇒ leaf drifted off ch6 during the gateway's mesh-deaf fetch window.
    pub leaf_ch: u8,
}

#[cfg(feature = "wifi")]
const CFG_CACHE_CAP: usize = 16;

// #21/#56: a PRIMING relay tick sweeps the WHOLE cache in one go, naming every slot, so its index
// buffer must be able to hold every slot. If CFG_CACHE_CAP ever outgrows CFG_RELAY_MAX_BURST the
// sweep would silently cover only the first MAX_BURST entries and the tail would be reachable by
// the rotating cursor alone — quietly reintroducing the very starvation cfgsched exists to
// prevent, on the entries most recently added. Fail the BUILD instead.
#[cfg(feature = "espnow")]
const _: () = assert!(
    CFG_CACHE_CAP <= crate::net::cfgsched::CFG_RELAY_MAX_BURST,
    "CFG_RELAY_MAX_BURST must be >= CFG_CACHE_CAP or a priming sweep cannot name every slot"
);

/// #68 F6: a cached leaf STAT older than this (ms since last heard) is treated as STALE — its
/// `smol/<id>/status` republish is skipped (no ghost) and its MAC no longer resolves a relay arm.
/// ~4.5× the 10 s STAT cadence: a leaf that missed several STATs is genuinely gone, not just laggy.
#[cfg(feature = "wifi")]
pub const STAT_FRESH_MS: u64 = 45_000;

/// #70/#49 F6 (diag twin): a cached node DIAG older than this is STALE — its `smol/<id>/diag`
/// republish is skipped so an off-air node ages out (no ghost). Sized off the SLOW ~60 s DIAG
/// broadcast cadence (diag is slow-moving, kept low-airtime), NOT the 10 s STAT cadence: at ~2.5×
/// the beat a node that missed 2 diags is gone. MUST exceed the diag cadence or a live node's
/// record would flicker stale between broadcasts (the STAT gate's 45 s would wrongly drop it).
#[cfg(feature = "wifi")]
pub const DIAG_FRESH_MS: u64 = 150_000;

/// #21 leaf-relay: the GATEWAY's per-leaf default-screen cache. Filled from the
/// retained wildcard `smol/+/config/default_screen` during a flush; re-broadcast as
/// `SMOLv1 CFG` frames on the ~10 s cadence (mode.rs `broadcast_cached_configs`) so
/// credential-less leaves converge on their dashboard-set screen — and a (re)joined
/// leaf still gets its config without HA re-publishing. Bounded `.bss`, no heap.
#[cfg(feature = "wifi")]
pub struct CfgCache {
    ids: [u8; CFG_CACHE_CAP],
    /// #56 keyed CFG: the config KEY (`S`/`L`/`U`/`P`) each entry belongs to. Upsert is
    /// now on the COMPOSITE (id, key) so one leaf can hold N per-channel configs at once,
    /// each relayed as its own `SMOLv1 CFG <NNN><KEY><value>` frame. #56 fills only `S`
    /// (from `default_screen`); the column is inert for the single-channel `stat_cache`
    /// reuse (it always upserts under one fixed key → identical id-keyed behaviour).
    keys: [u8; CFG_CACHE_CAP],
    vals: [[u8; CFG_VALUE_MAX]; CFG_CACHE_CAP],
    lens: [u8; CFG_CACHE_CAP],
    /// #68 F6: last-heard timestamp (now_ms) per entry. Gates the stat republish on freshness
    /// (a leaf that goes off-air STOPS refreshing its retained smol/<id>/status → HA sees it go
    /// stale instead of a perpetually-fresh GHOST — the ghost that masked id9's floor-wipe + faked
    /// id8-alive all demo). Also bounds the `mac_for` fallback to recently-heard leaves.
    last_ms: [u64; CFG_CACHE_CAP],
    /// #68: the src MAC the entry was last heard from. Lets the relay arm resolve a STAT-heard
    /// leaf's MAC even after the volatile 16-slot LRU roster evicts it (roster-admission robustness
    /// — "any STAT-heard leaf stays mac_for_id-resolvable"). Only meaningful for stat_cache (uplink);
    /// cfg_cache (downlink configs) passes a zero MAC + is never mac-queried.
    macs: [[u8; 6]; CFG_CACHE_CAP],
    count: usize,
    /// #21/#56: configs DROPPED because the cache was full and no slot could be reclaimed.
    /// A `log::warn!` was the only signal before, and release images are serial-silent (the
    /// logger is baked at build time), so a full cache silently ate every new dashboard
    /// control on the fleet with nothing to read anywhere. Counted so it is at least
    /// answerable; see `dropped()`.
    dropped: u32,
}

#[cfg(feature = "wifi")]
impl CfgCache {
    // `new`/`count`/`entry` are called only by the espnow gateway (RadioManager +
    // broadcast_cached_configs); in a wifi-only build they're unused (the RadioManager
    // doesn't exist) → allow dead_code so the clippy gate stays clean in BOTH configs.
    #[allow(dead_code)]
    pub const fn new() -> Self {
        Self {
            ids: [0; CFG_CACHE_CAP],
            keys: [0; CFG_CACHE_CAP],
            vals: [[0; CFG_VALUE_MAX]; CFG_CACHE_CAP],
            lens: [0; CFG_CACHE_CAP],
            last_ms: [0; CFG_CACHE_CAP],
            macs: [[0; 6]; CFG_CACHE_CAP],
            count: 0,
            dropped: 0,
        }
    }

    /// #56: upsert a leaf's config value under its channel `key` (truncated to
    /// `CFG_VALUE_MAX`). Match/insert is on the COMPOSITE (id, key) so one leaf holds N
    /// keyed configs simultaneously — a `key` change never clobbers a different channel.
    /// A full cache drops the entry and logs it (no silent cap). Value bytes are opaque
    /// here — the gateway RELAYS them verbatim; the leaf's per-key dispatch validates
    /// (screen → `parse_default_screen`). #68 F6: `mac`/`now` stamp the entry for the
    /// stat-cache reuse (freshness gate + MAC-resolvable relay); the downlink cfg_cache
    /// passes a zero MAC and is never mac-queried.
    pub fn set(&mut self, id: u8, key: u8, value: &[u8], mac: [u8; 6], now: u64) {
        let n = value.len().min(CFG_VALUE_MAX);
        for i in 0..self.count {
            if self.ids[i] == id && self.keys[i] == key {
                self.vals[i][..n].copy_from_slice(&value[..n]);
                self.lens[i] = n as u8;
                self.last_ms[i] = now; // #68 F6: freshen
                self.macs[i] = mac;
                return;
            }
        }
        // Free slot, else RECLAIM one from a redundant clear. A full cache used to simply drop
        // the new entry, which froze membership at the first CFG_CACHE_CAP arrivals for the rest
        // of the crown's tenure — so every dashboard control added after that point was inert,
        // silently. Worse, a config that is *deleted* arrives as an empty retained payload and
        // was stored as a permanent empty-valued ghost, so testing a config cost a slot forever.
        // Measured on the live fleet 2026-07-28: 19 distinct (id,key) pairs wanted 16 slots.
        //
        // An empty value means "keep current / board default", which is exactly what a leaf that
        // never hears it does anyway — so a clear is the one entry that is safe to forget, and a
        // real config outranks it. `evict_slot` is the pure, host-tested choice (cfgsched).
        // NOTE: bumping CFG_CACHE_CAP is deliberately not the fix — `vals` is
        // [[u8; CFG_VALUE_MAX]; CAP], so +16 slots is ~1.3 KB of .bss, and esp-hal shrinks
        // .stack silently as .bss grows. Fix the eviction, don't spend the stack floor.
        #[cfg(feature = "espnow")]
        let reclaim = if self.count >= CFG_CACHE_CAP && n > 0 {
            crate::net::cfgsched::evict_slot(&self.lens[..self.count])
        } else {
            None
        };
        #[cfg(not(feature = "espnow"))]
        let reclaim: Option<usize> = None;
        let slot = if self.count < CFG_CACHE_CAP {
            let i = self.count;
            self.count += 1;
            Some(i)
        } else {
            reclaim
        };
        match slot {
            Some(i) => {
                self.ids[i] = id;
                self.keys[i] = key;
                self.vals[i][..n].copy_from_slice(&value[..n]);
                self.lens[i] = n as u8;
                self.last_ms[i] = now;
                self.macs[i] = mac;
            }
            None => {
                // Every slot holds a real config: drop, but COUNT it — a log line is not
                // observability in a release image (ESP_LOG is compile-time; the serial port
                // is silent), and this is precisely the state in which the whole control plane
                // goes quietly dead.
                self.dropped = self.dropped.saturating_add(1);
                log::warn!(
                    "smol #21/#56: cfg cache full ({}) — dropping id{} key '{}' (dropped={})",
                    CFG_CACHE_CAP,
                    id,
                    key as char,
                    self.dropped
                );
            }
        }
    }

    /// #21/#56: configs dropped for want of a cache slot since boot. Nonzero means the crown
    /// is silently discarding dashboard controls — the condition that made every leaf-facing
    /// HA control on the fleet inert on 2026-07-28.
    #[allow(dead_code)]
    pub fn dropped(&self) -> u32 {
        self.dropped
    }

    /// Slot capacity, so the DIAG `cfgq=` field can report occupancy AGAINST the cap rather
    /// than as a bare number a reader has to know the cap to interpret. `used == cap` is the
    /// state in which the next new dashboard control is discarded.
    #[allow(dead_code)]
    pub const fn cap() -> usize {
        CFG_CACHE_CAP
    }

    /// Number of cached leaf configs.
    #[allow(dead_code)]
    pub fn count(&self) -> usize {
        self.count
    }

    /// The `i`-th cached entry as `(leaf_id, key, value_bytes)`, or `None` if out of range.
    /// #56: `key` is the config channel (`S`/…); the `stat_cache` reuse ignores it.
    #[allow(dead_code)]
    pub fn entry(&self, i: usize) -> Option<(u8, u8, &[u8])> {
        if i < self.count {
            let n = self.lens[i] as usize;
            Some((self.ids[i], self.keys[i], &self.vals[i][..n]))
        } else {
            None
        }
    }

    /// #68 F6: the `i`-th entry, but ONLY if it was heard within `ttl` ms of `now`. The stat
    /// republish uses this so a leaf that stopped transmitting stops refreshing its retained
    /// status → HA sees it go stale instead of a perpetually-fresh ghost.
    #[allow(dead_code)]
    pub fn entry_fresh(&self, i: usize, now: u64, ttl: u64) -> Option<(u8, &[u8])> {
        if i < self.count && now.saturating_sub(self.last_ms[i]) <= ttl {
            let n = self.lens[i] as usize;
            Some((self.ids[i], &self.vals[i][..n]))
        } else {
            None
        }
    }

    /// #68: the MAC last heard for `id`, IFF the entry is fresh (within `ttl`). Lets the relay
    /// arm resolve a recently-STAT-heard leaf's MAC even after the LRU roster evicts it — so a
    /// STAT-audible-but-roster-dropped leaf is still armable (vs the silent mac-unknown no-arm).
    #[allow(dead_code)]
    pub fn mac_for(&self, id: u8, now: u64, ttl: u64) -> Option<[u8; 6]> {
        for i in 0..self.count {
            if self.ids[i] == id && now.saturating_sub(self.last_ms[i]) <= ttl {
                return Some(self.macs[i]);
            }
        }
        None
    }
}

/// #70/#71 observability: max bytes of a relayed DIAG or SCAN record value. Larger than
/// `CFG_VALUE_MAX` (16, sized for a screen string) because a diag/scan record is a multi-field
/// line (~130 B) — but still well under the ~250 B ESP-NOW frame budget once the 12 B frame
/// prefix + 3 B id are added. #74 wave-2 folds ~7 more keys onto the DIAG record (led/rtt/rx/tx/
/// tage/tsrc/loss); stage-2 adds the ~24 B `cfg=` applied-config string (config-drift). 232 — the
/// ESP-NOW frame is then 12 (prefix) + 3 (id) + 232 = 247 B, still under the ~250 B ceiling. This
/// bounds ONLY relayed LEAF records (the gateway self-publishes its own full record via MQTT); the
/// ~24 B headroom absorbs long-uptime counter growth (up/rx/tx) so `cfg=` (record tail) survives.
#[cfg(feature = "wifi")]
pub const RELAY_VALUE_MAX: usize = 232;

#[cfg(feature = "wifi")]
const RELAY_CACHE_CAP: usize = 12;

/// #70/#71: the GATEWAY's per-leaf cache of a relayed observability record (DIAG or SCAN). A
/// leaf has no MQTT, so it broadcasts its record over ESP-NOW; the gateway caches the most
/// recent per leaf id and republishes it RETAINED on each flush (`smol/<leaf>/diag`|`/scan`).
/// Twin of [`CfgCache`] but id-keyed only (no config-key / MAC columns — MAC resolution stays
/// with `stat_cache`) and a bigger value buffer. Bounded `.bss`, no heap; instantiated twice
/// (diag + scan). #68 F6 freshness (`entry_fresh`) gates the republish so an off-air leaf's
/// retained record ages out instead of ghosting.
#[cfg(feature = "wifi")]
pub struct RelayCache<const VAL: usize = RELAY_VALUE_MAX> {
    ids: [u8; RELAY_CACHE_CAP],
    vals: [[u8; VAL]; RELAY_CACHE_CAP],
    lens: [u16; RELAY_CACHE_CAP],
    last_ms: [u64; RELAY_CACHE_CAP],
    count: usize,
}

/// #382: the DIAG cache's value width, and THE ONE PLACE the reassembly memory decision lives.
///
/// `RELAY_VALUE_MAX` (232) is sized to exactly ONE frame, which is correct for `scan_cache` and
/// impossible for a DIAG record that arrives in parts — a reassembled record is by definition
/// larger than one frame. That is the feature, not a bug in the sizing.
///
/// ⚠️ THIS IS THE EXPENSIVE CONSTANT, and `.bss` is the expensive currency. `esp-hal` takes `.bss`
/// growth out of `.stack`, one for one — measured on the same build in PR #530, where an 8 B
/// arena growth moved `.stack` 73,088 -> 73,080. The C3's remaining stack headroom is 8,605 B, so
/// every 12 bytes added here costs 144 B of it (`RELAY_CACHE_CAP` = 12).
///
///   360 (this)  = part A (<= OBS_VALUE_MAX 226) + one ~128 B continuation   -> +1,536 B .bss
///   448         = enough for the whole 389 B record measured 2026-08-26     -> +2,592 B (~30 %)
///
/// 360 is chosen to hold part A plus ONE continuation, matching `DIAG_CONT_PARTS`. Raise the two
/// TOGETHER or not at all: more parts than the cache can hold is airtime spent on data the
/// receiver drops, which is strictly worse than not sending it.
pub const DIAG_CACHE_VALUE_MAX: usize = 360;

/// A widening that does not widen is a feature that silently does nothing: if this is ever set at
/// or below one frame, `append_cont` has no room and every continuation is dropped while the code
/// still looks present. Refused at compile time rather than discovered on a bench.
const _: () = assert!(
    DIAG_CACHE_VALUE_MAX > RELAY_VALUE_MAX,
    "DIAG_CACHE_VALUE_MAX must exceed one frame or #382's continuations have nowhere to land"
);

#[cfg(feature = "wifi")]
impl<const VAL: usize> RelayCache<VAL> {
    // Like `CfgCache`, these are called only by the espnow gateway (`RadioManager`); a
    // wifi-only build (no `RadioManager`) leaves `new`/`set`/`count` unused → allow dead_code
    // so the clippy gate stays clean in every profile.
    #[allow(dead_code)]
    pub const fn new() -> Self {
        Self {
            ids: [0; RELAY_CACHE_CAP],
            vals: [[0; VAL]; RELAY_CACHE_CAP],
            lens: [0; RELAY_CACHE_CAP],
            last_ms: [0; RELAY_CACHE_CAP],
            count: 0,
        }
    }

    /// #382: append a CONTINUATION slice to leaf `id`'s cached record.
    ///
    /// Append, not reassemble — every continuation begins on a field boundary (the sender's
    /// `rposition('|')`), so there is no partial field to stitch and the cache never holds two
    /// halves at once. That property is what keeps this a memcpy instead of a state machine.
    ///
    /// `cut=` STOPS BEING AN EPITAPH AND BECOMES A CHECKSUM. Part A carries `|cut=<dropped>`; this
    /// strips it, appends the slice, and re-derives the tag from what is STILL missing. A reader
    /// seeing `|cut=0` knows it has the whole record — which is the fitness criterion this change
    /// was approved against, and the one an operator can actually see. The instrument that reported
    /// the bug becomes the one that proves the fix.
    ///
    /// Refuses, rather than guesses, in three cases:
    ///   * no entry for `id` — a slice with no head is a record whose field POSITIONS are unknown,
    ///     and a positional parse fed a headless tail produces confident nonsense. Self-corrects
    ///     next cadence.
    ///   * `part != 1` — only the first continuation is supported while `DIAG_CONT_PARTS == 1`.
    ///     A part 2 arriving means sender and receiver disagree about the budget, and appending it
    ///     out of order would corrupt a record that is merely short.
    ///   * the cached record has no `|cut=` tag — then it was never truncated, so a continuation
    ///     for it is not ours to apply.
    ///
    /// ⚠️ `espnow`-GATED, and the gate is load-bearing rather than tidy. `RelayCache` is a `wifi`
    /// item, but `net::wire` — where the `|cut=` helpers live — is `espnow`-gated (`net.rs:97`),
    /// so a wifi-only build has no `wire` and this method would not compile. That is the correct
    /// shape and not a workaround: a continuation is a MESH frame, so a build with no mesh has
    /// nothing to continue. CI caught it as 12 red tiers; see the commit message for why I did not.
    #[cfg(feature = "espnow")]
    #[allow(dead_code)]
    pub fn append_cont(&mut self, id: u8, part: u8, value: &[u8], now: u64) {
        if part != 1 {
            return;
        }
        let Some(i) = (0..self.count).find(|&i| self.ids[i] == id) else {
            return; // continuation with no part A — see the doc comment
        };
        let len = self.lens[i] as usize;
        // Locate the trailing `|cut=<n>` written by `broadcast_diag`. Searching from the END and
        // requiring it to be the LAST field is deliberate: `cut=` is appended last by construction,
        // and matching an earlier occurrence would truncate a real record at a coincidence.
        let cur = &self.vals[i][..len];
        let Some(tag_at) = crate::net::wire::find_last_cut(cur) else {
            return; // not a truncated record — nothing to continue
        };
        let dropped: usize = crate::net::wire::parse_cut(&cur[tag_at..]).unwrap_or(0);
        let take = value.len().min(VAL - tag_at);
        self.vals[i].copy_within(0..tag_at, 0); // no-op; kept explicit for the reader
        self.vals[i][tag_at..tag_at + take].copy_from_slice(&value[..take]);
        let mut end = tag_at + take;
        // Re-derive the tag from what is STILL missing. Saturating: a sender that shipped MORE than
        // it said it dropped yields 0, which is the honest answer ("nothing is missing"), not a
        // wrapped huge number.
        let still = dropped.saturating_sub(take);
        let mut tag = [0u8; 8];
        let tlen = crate::net::wire::write_cut(&mut tag, still);
        if end + tlen <= VAL {
            self.vals[i][end..end + tlen].copy_from_slice(&tag[..tlen]);
            end += tlen;
        }
        self.lens[i] = end as u16;
        self.last_ms[i] = now;
    }

    /// Upsert leaf `id`'s record (truncated to `RELAY_VALUE_MAX`), stamping `now` for the F6
    /// freshness gate. A full cache drops the entry and logs it (no silent cap).
    #[allow(dead_code)]
    pub fn set(&mut self, id: u8, value: &[u8], now: u64) {
        let n = value.len().min(VAL);
        for i in 0..self.count {
            if self.ids[i] == id {
                self.vals[i][..n].copy_from_slice(&value[..n]);
                self.lens[i] = n as u16;
                self.last_ms[i] = now;
                return;
            }
        }
        if self.count < RELAY_CACHE_CAP {
            let i = self.count;
            self.ids[i] = id;
            self.vals[i][..n].copy_from_slice(&value[..n]);
            self.lens[i] = n as u16;
            self.last_ms[i] = now;
            self.count += 1;
        } else {
            log::warn!(
                "smol #70/#71: relay cache full ({}) — dropping id{}",
                RELAY_CACHE_CAP,
                id
            );
        }
    }

    /// Number of cached leaf records.
    #[allow(dead_code)]
    pub fn count(&self) -> usize {
        self.count
    }

    /// The `i`-th entry as `(leaf_id, value)`, but ONLY if heard within `ttl` ms of `now`
    /// (#68 F6 freshness gate). Off-air leaves age out instead of ghosting a retained record.
    #[allow(dead_code)]
    pub fn entry_fresh(&self, i: usize, now: u64, ttl: u64) -> Option<(u8, &[u8])> {
        if i < self.count && now.saturating_sub(self.last_ms[i]) <= ttl {
            let n = self.lens[i] as usize;
            Some((self.ids[i], &self.vals[i][..n]))
        } else {
            None
        }
    }
}

/// #335 STEP T: the longest an `.await` inside the transport adapters may park before it
/// surfaces to re-poll `tick()`.
///
/// This constant exists because the blocking→async conversion silently DELETES an abort
/// path if you let it. The pre-T `tcp_send` re-evaluated `tick()` on every spin of a busy
/// loop, so a #20 long-press aborted mid-send within microseconds. The natural async
/// rewrite is `sock.write(..).await`, which parks until the peer moves — and `tick` is a
/// synchronous `FnMut`, so nothing polls it while that future is pending. On a wedged
/// broker (the exact case the abort exists for) the button would go dead until the
/// deadline, i.e. up to `MQTT_SESSION_BUDGET`. Racing every await against this slice keeps
/// the button's worst-case latency bounded and roughly where it was.
///
/// 50 ms is below human perception for a button and costs at most 20 extra wakeups/second
/// on a path that is idle by definition (it is only reached while blocked on the network).
#[cfg(feature = "wifi")]
const ABORT_POLL_SLICE: embassy_time::Duration = embassy_time::Duration::from_millis(50);

/// #335 STEP T: how long a `close()` may wait for its FIN to reach the wire.
///
/// Pre-T, the `iface.poll()` immediately after `socket.close()` is what pushed the FIN out
/// before the function returned. Under embassy-net the equivalent nudge is `flush()`, and
/// it is REQUIRED rather than tidy: `TcpSocket`'s `Drop` removes the socket from the
/// stack's `SocketSet` immediately (embassy-net-0.9.1 tcp.rs:466-470) **without waiting for
/// the FIN to be sent**. A bare `close(); return;` therefore drops the clean MQTT goodbye
/// on the floor and leaves the broker holding a half-open session until its own keepalive
/// reaps it — a silent protocol regression that no compiler error and no gate would catch.
///
/// Bounded because the peer may be gone: on a LAN the FIN+ACK is a sub-5 ms round trip, so
/// 250 ms is ~50× headroom while still refusing to strand a burst behind a dead broker.
#[cfg(feature = "wifi")]
const CLOSE_FLUSH_BUDGET: embassy_time::Duration = embassy_time::Duration::from_millis(250);

/// #335 STEP T: `deadline - now` as an embassy-time `Duration`, saturating at zero.
///
/// The tree's `Instant`/`Duration` are `esp_hal::time`'s (see the import at the top of this
/// file), while `Timer::after` wants `embassy_time`'s. Converting HERE — rather than
/// re-typing the `deadline` parameter that 65 call sites pass — is what keeps this step's
/// diff to the transport seam instead of spilling into every caller.
#[cfg(feature = "wifi")]
fn remaining(deadline: Instant) -> embassy_time::Duration {
    let now = Instant::now();
    if now >= deadline {
        return embassy_time::Duration::from_ticks(0);
    }
    embassy_time::Duration::from_micros((deadline - now).as_micros())
}

/// Push `data` out a connected TCP socket until it is all queued or `deadline` passes.
/// Our MQTT packets are tiny (< tx buffer), so this normally completes in one `write`;
/// returns false on a socket error, a #20 abort, or timeout.
///
/// #335 STEP T: the stack is pumped by `net_task`, so there is no `iface.poll` here and no
/// device/socket-set to thread — the four smoltcp parameters collapse to the socket itself.
/// The `(data, deadline, tick) -> bool` shape is deliberately UNCHANGED so the 65 call
/// sites gain `.await` and nothing else.
#[cfg(feature = "wifi")]
async fn tcp_send(
    sock: &mut embassy_net::tcp::TcpSocket<'_>,
    data: &[u8],
    deadline: Instant,
    tick: &mut dyn FnMut() -> bool,
) -> bool {
    let mut off = 0;
    while off < data.len() {
        if tick() {
            return false; // #20 abort mid-send (QoS0 — partial send tolerable)
        }
        let left = remaining(deadline);
        if left.as_ticks() == 0 {
            return false;
        }
        // Race the write against the shorter of (remaining deadline, abort slice) so that
        // BOTH bounds stay live while parked. Dropping a pending `write` future is safe:
        // it enqueues bytes or it does not, and it reports what it enqueued on success —
        // a cancelled write has consumed nothing, so `off` cannot run ahead of the wire.
        let slice = if left < ABORT_POLL_SLICE { left } else { ABORT_POLL_SLICE };
        match embassy_futures::select::select(
            sock.write(&data[off..]),
            embassy_time::Timer::after(slice),
        )
        .await
        {
            // `Ok(0)` means the socket will never accept more (closed for writing) — the
            // pre-T loop reached the same verdict via `send_slice`'s Err. Distinguished
            // from the timeout arm on purpose: a zero-length write is a DEAD socket, while
            // an expired slice is merely "not yet", and folding them together would have
            // turned every slow broker into a connection error.
            embassy_futures::select::Either::First(Ok(0)) => return false,
            embassy_futures::select::Either::First(Ok(n)) => off += n,
            embassy_futures::select::Either::First(Err(_)) => return false,
            // Slice expired: fall through to re-poll `tick` and re-check the deadline.
            embassy_futures::select::Either::Second(_) => {}
        }
    }
    true
}

/// Append whatever bytes are readable on the TCP socket into the stream accumulator
/// `acc[..*acc_len]` (bounded by its capacity). MQTT is a byte stream, so packets
/// can split/coalesce across reads — [`mqtt_session`] parses whole packets out of
/// this accumulator with `mqtt::parse_packet`.
///
/// #335 STEP T: pre-T this was a NON-BLOCKING drain — it took whatever smoltcp had already
/// buffered and returned immediately, because the caller's own loop did the waiting. That
/// property is preserved rather than replaced by an `await` on `read`: the callers are
/// deadline-driven loops that must keep re-polling `tick` and re-checking their own
/// budgets, and a bare `read().await` here would park them past both. So this waits only
/// for readability, bounded, and still returns having taken only what was ready.
#[cfg(feature = "wifi")]
async fn recv_into(
    sock: &mut embassy_net::tcp::TcpSocket<'_>,
    acc: &mut [u8],
    acc_len: &mut usize,
) {
    if *acc_len >= acc.len() {
        return;
    }
    // Bounded wait for readability. Without this the enclosing `loop { recv_into; .. }`
    // becomes a hot spin that starves `net_task` — the very task that has to run for bytes
    // to arrive — so the loop would burn its whole deadline and receive nothing.
    if embassy_futures::select::select(
        sock.wait_read_ready(),
        embassy_time::Timer::after(ABORT_POLL_SLICE),
    )
    .await
    .is_second()
    {
        return; // nothing ready this slice — caller re-polls tick/deadline and comes back
    }
    if let Ok(n) = sock.read(&mut acc[*acc_len..]).await {
        *acc_len += n;
    }
}

/// #147 self-fetch failure POINT — the exact stage a failed `run_ota_fetch` died at, carried as
/// the 5th field of the `(chunk_k, chunk_n, retries, stalls, where)` self-fail record and rendered
/// into the retained `smol/<id>/ota/diag` payload (`… at=<label>`). Release images are serial-
/// silent, so this is the ONLY fleet-visible signal of WHERE a self-fetch died: the #139 record
/// showed how FAR the download got but not WHICH stage wedged (a chunk-2 handshake wedge and a
/// mid-body stall both surfaced as `chunk=1/N retry=0 stall=0`). Defined once here so the espnow
/// fetch loop and the wifi diag formatter agree on the codes.
#[cfg(feature = "wifi")]
mod ota_fail {
    pub const NONE: u32 = 0; // no point recorded (should not surface on a real failure)
    pub const ASSOC: u32 = 1; // WiFi association timed out (pre-download)
    pub const DHCP: u32 = 2; // DHCP lease timed out (pre-download)
    pub const SLOT: u32 = 3; // inactive OTA slot would not open (pre-download)
    pub const CONNECT: u32 = 4; // smoltcp connect() returned Err on the (reused) socket
    pub const HANDSHAKE: u32 = 5; // connect() ok but the TCP handshake never completed in-window
    pub const SEND: u32 = 6; // the HTTP GET/Range request could not be enqueued
    pub const STATUS: u32 = 7; // bad HTTP status / Content-Length on a chunk
    pub const FALLBACK: u32 = 8; // 200 full-body fallback died mid-stream (non-resumable)
    pub const STALL: u32 = 9; // consecutive zero-progress attempts exhausted
    pub const DEADLINE: u32 = 10; // global OTA_FETCH_BUDGET elapsed mid-download
    pub const VERIFY: u32 = 11; // download completed but the size/SHA-256/ed25519 gate rejected it
    pub const RECYCLE: u32 = 12; // the socket never returned to a connectable state between chunks
    /// #349: first code of the SUITABILITY band — the image is intact and authentic, and it is
    /// not for this board. `TARGET_BASE + TargetReject::code()`, so the `at=` label IS the
    /// reason (`tgt-chip`, `tgt-bench`, …) with no second mapping table to drift.
    ///
    /// This band exists because folding a suitability refusal into `VERIFY` would have made the
    /// two most different OTA failures indistinguishable on the wire: "the bytes are damaged"
    /// and "the bytes are perfect, but they are someone else's". Release images are
    /// serial-silent, so an operator's only account of a refusal is this label.
    pub const TARGET_BASE: u32 = 13;

    /// Short, stable label for the retained diag payload (kept terse — the MQTT packet is capped).
    pub fn label(fp: u32) -> &'static str {
        // #349 suitability band, delegated to the reject type itself so this function can never
        // disagree with it about what a code means.
        if fp >= TARGET_BASE {
            if let Some(r) = crate::net::target::TargetReject::from_code((fp - TARGET_BASE) as u8) {
                return r.label();
            }
        }
        match fp {
            ASSOC => "assoc",
            DHCP => "dhcp",
            SLOT => "slot",
            CONNECT => "connect",
            HANDSHAKE => "handshake",
            SEND => "send",
            STATUS => "status",
            FALLBACK => "fallback-trunc",
            STALL => "stall",
            DEADLINE => "deadline",
            VERIFY => "verify",
            RECYCLE => "recycle",
            NONE => "none",
            _ => "?",
        }
    }
}

/// #204 2b/F1: is a self-fetch failure stage a BODY-RECEPTION (bulk-deaf) signature — did the fetch
/// reach the point of receiving the 206 response/body and then fail to complete it? These gate the
/// aggressive crown SHED (the small-frame `got_mc` streak can false-green on a partial-heal, so the
/// shed needs bulk-inbound proof). TRUE (post-206, body-reception): status (bad 206 header /
/// Content-Length on a chunk) / fallback (200 body died mid-stream) / stall (zero-progress exhausted
/// = the #26 "ACKs zero downstream") / deadline (elapsed mid-download) / recycle (chunk never
/// drained). FALSE — the PRE-206 / non-RX stages (155 crux 3): assoc/dhcp/slot (pre-net), connect
/// (never established), handshake (TCP SYN-ACK — pre-206, and an upstream/AP blip could cause it, the
/// R-DEMOTE lane), send (TX-side, HEALTHY in the disease), verify (body FULLY received, only the
/// size/SHA/sig gate rejected it → downstream worked).
#[cfg(feature = "espnow")]
pub(crate) fn ota_fail_is_bulk_deaf(w: u32) -> bool {
    matches!(
        w,
        ota_fail::STATUS
            | ota_fail::FALLBACK
            | ota_fail::STALL
            | ota_fail::DEADLINE
            | ota_fail::RECYCLE
    )
}

/// One short MQTT 3.1.1 QoS0 session over a fresh TCP socket to the HA broker:
/// TCP connect → CONNECT (client-id `smol-<node_id>`, username+password) → CONNACK
/// → SUBSCRIBE `smol/display/batt` (downlink FIRST — the retained payload every node
/// needs is prioritized over loss-tolerant telemetry) → for each `(id, line)` in
/// `telemetry` PUBLISH `smol/<id>/telemetry` (bare line, transient) + a RETAINED
/// discovery config → drain the RETAINED battery payload into `batt` → DISCONNECT.
/// Everything is hard-bounded by `deadline` (a sub-bound of the enclosing burst).
/// `telemetry` empty ⇒ downlink-only (the boot path). Returns whether we CONNECTED
/// (CONNACK rc=0): that is the "flush delivered" signal for the caller's backoff —
/// a downlink miss is NOT a failure (the cache simply keeps its prior value).
///
/// MC-PUBLISH-SITES: mqtt_session:2
///
/// Every function that formats a retained crown announce (`MC|<id>|<ch>|<seq>`), with its call
/// COUNT, checked in BOTH directions by `tools/check_elect_send_path.py` (arm 7). Counts and not
/// just names, because #403 *was* a guard present on one branch and absent from its sibling: a
/// THIRD announce site — inside this function or a new one — is precisely what a name-only
/// allowlist would wave through. The same arm asserts each site's channel argument is the
/// `NonZeroU8`-bound value from the single `pub_ch` computation, so "the MC-publish guard survives
/// STEP T's rewrite" is a red gate rather than a review promise. The two sites today are the #51
/// claim publish and #114 H2's re-assert over a higher id.
#[cfg(feature = "wifi")]
#[allow(clippy::too_many_arguments)]
async fn mqtt_session(
    // #335 STEP T: `(iface, device, sockets, tcp_handle)` — four objects that only ever
    // travelled together — collapse to the one socket they existed to address. The
    // interface and socket-set now live inside embassy-net, pumped by `net_task`.
    sock: &mut embassy_net::tcp::TcpSocket<'_>,
    node_id: u8,
    telemetry: &[(u8, &[u8])],
    // #335 STEP T: RETAINED as `_src_port` rather than deleted, and this is a behavioural
    // note rather than a tidy-up. Pre-T this RNG-drawn ephemeral port was passed to
    // smoltcp's `connect(.., src_port)`; embassy-net's `TcpSocket::connect` takes the
    // remote endpoint ONLY and draws the local port from the stack's own allocator
    // (embassy-net-0.9.1 tcp.rs:247, `i.get_local_port()`), which is seeded by the DR-M3
    // per-boot seed handed to `embassy_net::new`. So the property this argument bought —
    // a per-boot-varying source port, so a rapid reconnect does not collide with the
    // broker's TIME_WAIT for the previous 4-tuple — is still bought, by the seed instead.
    // The parameter stays so the 7 call sites keep their shape in this already-large diff.
    _src_port: u16,
    batt: &mut crate::batt::BattCache,
    grid: &mut crate::grid::GridCache,
    elect: &mut MeshElect,
    // #6 OTA: filled with a GATED (build>running, host-allowed, size-ok) retained
    // announce if one is present for this board; the caller then triggers the fetch.
    ota_offer: &mut Option<crate::ota::Announce>,
    // #21 node-manager: filled with the parsed retained default-screen command for
    // this board (Set/Clear), if present + valid; None = absent/invalid (keep current).
    config_offer: &mut Option<crate::app::DefaultScreen>,
    // #48 GwOwnCfg: filled with the GATEWAY's OWN keyed configs (led, +units/plugins later) read
    // from its own MQTT topics this burst; `service()` injects them into the gateway's CfgTracker.
    gw_own: &mut GwOwnCfg,
    // #52 remote reboot: filled with the reset COMMANDS seen on the transient `smol/+/cmd/reset`
    // topics this burst; `service()` fires a one-shot `<id>R` relay per target (NEVER cached) +
    // self-reboots if own. Separate from `gw_own` because R is a COMMAND, not a cached config.
    reset_req: &mut ResetReq,
    // #33 HA Update entity: set true iff a retained `install` command is present for this
    // board (the native Install button) — the caller AND-gates the fetch on it.
    install_requested: &mut bool,
    // #40 #1: set true iff a retained `smol/<leaf>/ota/install` for ANOTHER node is SEEN this
    // burst (install-seen, independent of whether it armed — arming needs the cached staged
    // image). The gateway flush latches `leaf_ota_pending` on this so its OWN self-OTA is
    // suppressed the moment a leaf install exists, closing the self-OTA-first race.
    leaf_install_seen: &mut bool,
    // #329 B1: set true iff the #111 version-flip sweep below CONFIRMED a leaf reached the staged
    // build this burst. The caller clears `leaf_ota_pending` on it — see the sweep for the safety
    // argument, and `RadioManager` for the ordering requirement (this must be applied AFTER the
    // install-seen latch, which is necessarily set in the same flush).
    leaf_flip_confirmed: &mut bool,
    // #329 F2: the crown's OWN self-install SUPPRESSION latches, snapshotted by the caller
    // before its disjoint `&mut self.*` borrows. Bit 0 = `leaf_ota_pending`, bit 1 =
    // `leaf_installs_outstanding` — the SAME bit meaning as `sog` in
    // `RadioManager::diag_record`, so the two records can be cross-read. Published in the
    // gateway ARMDIAG below and used for nothing else. `install_requested` (above) is the
    // third gate bit and already arrives on its own parameter. `0` off-gateway (no armdiag).
    gate_latches: u8,
    // #27: this node's serialized roster (`PEERS|…`); published retained to
    // `smol/<node_id>/peers` after the telemetry loop iff non-empty.
    peers: &[u8],
    // #50: this node's live `STAT|<screen>:<page>` (from `App::live_screen`) → retained
    // `smol/<node_id>/status`. Empty ⇒ skipped. (Built once; carries build#/installed for
    // #40 Tier-2 later.)
    status: &[u8],
    // #21 leaf-relay: `Some` on a GATEWAY flush → subscribe the wildcard
    // `smol/+/config/default_screen` and cache every OTHER leaf's value here for the
    // ESP-NOW relay. `None` on boot/leaf/election bursts (no relay duty).
    mut cfg_cache: Option<&mut CfgCache>,
    // #50b leaf-status uplink: `Some` on a GATEWAY flush → after publishing THIS node's
    // own status, republish each CACHED leaf status as retained `smol/<leaf>/status`.
    // `None` on boot/leaf/election bursts (no republish duty). Read-only (the cache is
    // filled by the ESP-NOW `SMOLv1 STAT` service arm, not here).
    stat_cache: Option<&CfgCache>,
    // #70/#49: this node's OWN compact DIAG record → retained `smol/<node_id>/diag`. Empty ⇒
    // skipped (boot/election bursts). Built by `RadioManager::diag_record` (uptime, boot-count,
    // reset reason, boot slot, otadata state, heap, flush/verify counters, button counts).
    diag: &[u8],
    // #70/#49: `Some` on a GATEWAY flush → after publishing THIS node's own diag, republish each
    // CACHED relayed-node DIAG record as retained `smol/<id>/diag` (leaves have no MQTT). F6
    // freshness-gated (an off-air node ages out, no ghost). `None` off-gateway. Read-only.
    diag_cache: Option<&RelayCache<DIAG_CACHE_VALUE_MAX>>,
    // #71: this node's OWN one-shot WiFi-scan record → retained `smol/<node_id>/scan`. Empty ⇒
    // skipped (the common case — a scan is only produced when a `W` command fired). Twin of `diag`.
    scan: &[u8],
    // #71: `Some` on a GATEWAY flush → republish each CACHED relayed-node SCAN record as retained
    // `smol/<id>/scan` (F6-gated). `None` off-gateway. Twin of `diag_cache`.
    scan_cache: Option<&RelayCache>,
    // #71: filled with the scan COMMANDS seen on the transient `smol/+/cmd/scan` topics this burst
    // (leaf targets to one-shot-relay `<id>W` + own flag). Twin of `reset_req`; NEVER cached.
    scan_req: &mut ScanReq,
    // #197 herald: filled with the notify COMMAND (target + message) seen on the transient
    // `smol/+/notify` topics this burst → a one-shot `<id>M` relay + own self-toast after the
    // burst. Twin of `scan_req` (carries a message value); NEVER cached.
    notify_req: &mut NotifyReq,
    // #40 leaf-mesh-OTA: on a GATEWAY flush, filled with `(leaf_id, raw staged announce)`
    // when a retained `smol/<leaf>/ota/install = INSTALL` is present for a leaf id ≠ self
    // AND a staged image is available — the caller then relays it over ESP-NOW. The retained
    // cmd is CLEARED here (consumed) so an HA reload can't replay it. `&mut None` off-gateway.
    leaf_ota: &mut Option<(u8, crate::ota::Announce)>,
    // #40: PERSISTENT (caller-owned, survives across flushes) last raw staged announce. The
    // staged arm updates it when drained; the leaf-install pairing reads it — so a pair works
    // even if the staged retained wasn't re-drained in the SAME flush that consumed the
    // install (the race that left the install consumed but the relay never armed). `&mut None`
    // on boot/leaf bursts (no persistence needed).
    staged_raw: &mut Option<crate::ota::Announce>,
    // #40 headless diag + clear/retry: the last relay attempt's `(leaf_id, phase, clear)`.
    // PUBLISHED to `smol/<leaf>/ota/diag` here, and drives the retained-install clear (on a
    // terminal/exhausted phase) vs retry (transient). Consumed (set None) after publish.
    // `&mut None` off-gateway.
    leaf_diag: &mut Option<(u8, &'static str, bool, u8, u8)>,
    // #3 RELAY RX-DIAG: the last relay's `(leaf_id, rx_any, otan_valid, last_wb, total)`.
    // PUBLISHED to retained `smol/<leaf>/ota/relaydiag` here, consumed after. `&mut None` off-gw.
    leaf_relay_rx: &mut Option<RelayDiag>,
    // #139-followup: on a failed SELF-fetch, `(chunk_k, chunk_n, retries, stalls, where)` → formatted +
    // published retained to `smol/<id>/ota/diag` (gateway-only; consumed once). `&mut None` otherwise.
    // #147: `where` = the `ota_fail::*` code for the exact stage that died (self-describing diag).
    ota_self_fail: &mut Option<(u32, u32, u32, u32, u32)>,
    deadline: Instant,
    tick: &mut dyn FnMut() -> bool,
) -> bool {
    // #100: broker = the ACTIVE slot's own-VLAN leg (runtime, from the NVS net-record).
    let (broker_ip, broker_port) = active_broker();
    let broker = (IpAddress::Ipv4(broker_ip), broker_port);
    // #21 per-board node-manager config topic (retained default-screen command).
    let mut cfg_topic = MqttScratch::new();
    let _ = write!(cfg_topic, "smol/{}/config/default_screen", node_id);
    // #33 Model-A per-board OTA install command topic (native HA Update button → INSTALL).
    let mut cmd_topic = MqttScratch::new();
    let _ = write!(cmd_topic, "smol/{}/ota/install", node_id);

    // #349: this board's per-chip staged topic. Built once per session, beside the other
    // scratch topics, and used for BOTH the subscribe and the receive-side exact compare — one
    // construction site, so the filter we ask for and the topic we match cannot diverge.
    let staged_chip_topic = ota_staged_chip_topic();
    // #26 cast: this board's retained cast-enable topic (payload ON/OFF). feature=cast.
    #[cfg(feature = "cast")]
    let mut cast_topic = MqttScratch::new();
    #[cfg(feature = "cast")]
    let _ = write!(cast_topic, "smol/{}/cast", node_id);

    // --- TCP connect ---
    // #335 STEP T: pre-T this was a non-blocking `connect()` followed by a hand-rolled
    // spin that pumped `iface.poll` and watched `state()` for Established/Closed.
    // embassy-net's `connect` IS that wait, so the spin collapses into it — but it has no
    // deadline of its own and no notion of the #20 button, so both bounds are re-imposed
    // here by racing it. Losing either one would strand a boot on an unreachable broker.
    {
        let connect = sock.connect(broker);
        let abort = async {
            loop {
                if tick() {
                    return true; // #20 abort during TCP connect wait
                }
                embassy_time::Timer::after(ABORT_POLL_SLICE).await;
                if Instant::now() > deadline {
                    return false;
                }
            }
        };
        match embassy_futures::select::select(connect, abort).await {
            embassy_futures::select::Either::First(Ok(())) => {}
            embassy_futures::select::Either::First(Err(_)) => {
                log::warn!("smol: MQTT TCP connect failed/timeout");
                return false;
            }
            // The abort arm won: either the button (true) or the deadline (false). Both
            // end the session; only the deadline case keeps the pre-T log line, because a
            // deliberate long-press is not a fault to warn about.
            embassy_futures::select::Either::Second(aborted) => {
                if !aborted {
                    log::warn!("smol: MQTT TCP connect failed/timeout");
                }
                return false;
            }
        }
    }

    // F1 (oracle): 320→512. The full #12 discovery PUBLISH packet (topic ~38 B +
    // ~377 B JSON + MQTT framing ≈ 420 B) overflowed the old 320 B `pkt` →
    // `encode_publish` returned None → the publish was SILENTLY DROPPED (typed
    // entities never created). 512 holds it with margin (+ #27 peers + #21 CFG).
    // #309: named so `DISCOVERY_BUDGET` — and therefore every discovery bound asserted against it —
    // derives from the SAME number this buffer is declared with, not a copy of it that can drift.
    let mut pkt = [0u8; MQTT_PKT_CAP];
    // F4: 512-B inbound accumulator in a `.bss` static (`MQTT_ACC`), NOT on the stack —
    // 256 overflowed on a long-url/signed OTA announce → the PUBLISH never accumulated →
    // announce silently never read. Static keeps the +256 off the mqtt_session frame.
    let acc: &mut [u8; 512] = unsafe { &mut *core::ptr::addr_of_mut!(MQTT_ACC) };
    let mut acc_len = 0usize;

    // --- CONNECT ---
    {
        let mut cid = MqttScratch::new();
        let _ = write!(cid, "smol-{}", node_id);
        let Some(n) = crate::net::mqtt::encode_connect(
            &mut pkt,
            cid.as_bytes(),
            crate::secrets::MQTT_USER.as_bytes(),
            crate::secrets::MQTT_PASS.as_bytes(),
        ) else {
            return false;
        };
        if !tcp_send(sock, &pkt[..n], deadline, tick).await {
            return false;
        }
    }

    // --- CONNACK (require rc=0) ---
    let mut connected = false;
    while !connected {
        if tick() {
            return false; // #20 abort during CONNACK wait (not yet connected)
        }
        recv_into(sock, &mut acc[..], &mut acc_len).await;
        loop {
            // Extract Copy scalars inside the match so the borrow of `acc` (via the
            // parsed packet) is released before the `copy_within` compaction below.
            let (consumed, ok, fail) = match crate::net::mqtt::parse_packet(&acc[..acc_len]) {
                None => break,
                Some((crate::net::mqtt::Incoming::ConnAck { return_code }, consumed)) => {
                    (consumed, return_code == 0, return_code != 0)
                }
                Some((_, consumed)) => (consumed, false, false),
            };
            acc.copy_within(consumed..acc_len, 0);
            acc_len -= consumed;
            if fail {
                log::warn!("smol: MQTT CONNACK rejected");
                return false;
            }
            if ok {
                connected = true;
                break;
            }
        }
        if Instant::now() > deadline {
            log::warn!("smol: MQTT CONNACK timeout");
            return false;
        }
    }

    // --- SUBSCRIBE order (subscribe before publishing so the broker queues the RETAINED
    // downlink payloads while we publish; all drained after the publishes, below) ---
    // #100 DRAIN-ORDER FIX (HW canary #110): the batt/grid/mc primary-downlink SUBSCRIBEs
    // (pids 1/2/3) are deferred to the END of the subscribe sequence — see the block just
    // before the PUBLISH loop. The retained-drain loop breaks on `got_batt && got_grid &&
    // got_mc && <400ms quiet>`; a broker delivers retained in SUBSCRIBE order, so subscribing
    // these three FIRST completed the break-gate before the later config retained (net/broker/
    // ota, pids 16-21) arrived in a subsequent TCP-window chunk >400ms later → the drain exited
    // and CFG-B/O never applied (deterministic miss, HW-observed). Subscribing them LAST makes
    // the gate structurally unable to trip until the whole config backlog is drained — order-
    // and buffer-size-independent. (The "subscribe before publish" priority is preserved: all
    // subscribes, batt/grid/mc included, still precede the telemetry PUBLISH.)
    // #33 Model-A: subscribe the ONE retained fleet STAGING topic (packet-id 4) as the
    // latest_version source + fetch target. No per-id announce-act topic exists (dropped
    // — the #32 closure): staging only advertises "update available"; it never fetches.
    if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 4, OTA_STAGED_TOPIC) {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }
    // #349: ALSO subscribe this board's PER-CHIP staged topic (pid 30 — the first free id; ids
    // 1-29 are taken, and two in-flight SUBSCRIBEs sharing one is an MQTT-3.1.1 violation).
    // Placed here, well above the batt/grid/mc trio, because the drain's break-gate keys on
    // those three retained topics: a subscribe emitted after them can have its retained payload
    // land past the gate and be silently dropped (the #100 drain-order defect, HW-observed).
    if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 30, staged_chip_topic.as_bytes()) {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }
    // #21 node-manager: subscribe this board's retained default-screen config (pid 6).
    if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 6, cfg_topic.as_bytes()) {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }
    // #33 HA Update entity: subscribe this board's OTA command topic (pid 7).
    if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 7, cmd_topic.as_bytes()) {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }
    // #26 cast: subscribe this board's retained cast-enable topic (pid 5). Reset the
    // flag to OFF FIRST so an absent / cleared retained topic reads as disabled — the
    // retained ON (if present) re-enables it during the drain below.
    #[cfg(feature = "cast")]
    {
        crate::net::cast::set_enabled(false);
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 5, cast_topic.as_bytes()) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
    }
    // #21 leaf-relay: a GATEWAY (cfg_cache = Some) also subscribes the WILDCARD leaf
    // config topic (pid 8) so it caches every leaf's default-screen to relay over
    // ESP-NOW. `+` is a single-level MQTT wildcard → matches `smol/<any>/config/
    // default_screen`. The board's OWN config still arrives via `cfg_topic` (pid 6,
    // matched first below) → self-apply; the wildcard feeds ONLY other ids (§2).
    if cfg_cache.is_some() {
        if let Some(n) =
            crate::net::mqtt::encode_subscribe(&mut pkt, 8, b"smol/+/config/default_screen")
        {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #40 leaf-mesh-OTA (§B3): a GATEWAY also wildcard-subscribes the leaf OTA install
        // command (pid 9), twin of the config wildcard above → it acts on a leaf's native
        // HA Update Install button (`smol/<leaf>/ota/install = INSTALL`) by relaying the
        // staged image over ESP-NOW. The board's OWN install still arrives via `cmd_topic`
        // (pid 7) → self-OTA; the wildcard feeds ONLY other leaf ids.
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 9, b"smol/+/ota/install") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #48 blue-LED mode (pid 10): wildcard-subscribe every leaf's retained led config so the
        // gateway caches + relays it (key `L`) over ESP-NOW, twin of the default_screen wildcard.
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 10, b"smol/+/config/led") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #43 display units (pid 11): the GLOBAL retained units topic `smol/config/units` (NO id
        // — one setting for the whole fleet, so NOT a `smol/+/…` wildcard). The gateway caches it
        // under the broadcast target CFG_TARGET_ALL (255) so ONE relayed `<255>U<val>` frame
        // reaches every leaf, and self-applies its own display units (gw_own.units) below.
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 11, b"smol/config/units") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #gateway-election all-nodes-WiFi debug flag (pid 27): the GLOBAL retained
        // `smol/config/wifi_all` (`0`/`1`, no id). The crown caches it under CFG_TARGET_ALL so ONE
        // relayed `<255>A<val>` frame reaches every leaf (they enable their own WiFi bursts without
        // needing to read the broker themselves), and self-applies its own flag (gw_own.wifi_all).
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 27, b"smol/config/wifi_all") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #55 plugin visibility (pid 12): wildcard-subscribe every leaf's retained plugin mask so
        // the gateway caches + relays it (key `P`) over ESP-NOW, twin of the led wildcard.
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 12, b"smol/+/config/plugins") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #52 remote reboot (pid 13): wildcard-subscribe the TRANSIENT `smol/+/cmd/reset` COMMAND
        // topic (retain:false → seen only while we're connected, never replayed). On receipt the
        // gateway fires a ONE-SHOT `<id>R` relay (never cached — anti-reboot-loop); own id → self.
        if let Some(n) = crate::net::mqtt::encode_subscribe_qos1(&mut pkt, 13, b"smol/+/cmd/reset") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #71 on-demand scan (pid 14): wildcard-subscribe the TRANSIENT `smol/+/cmd/scan` COMMAND
        // topic (retain:false). On receipt the gateway fires a ONE-SHOT `<id>W` relay (never cached
        // — a periodic scan is the coexist hazard); own id → self-scan. Twin of the pid-13 reset arm.
        if let Some(n) = crate::net::mqtt::encode_subscribe_qos1(&mut pkt, 14, b"smol/+/cmd/scan") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #45 Custom screen (pid 15): wildcard-subscribe every leaf's retained custom-screen layout
        // so the gateway caches + relays it (key `Y`) over ESP-NOW, twin of the led/plugins wildcard.
        // (pid 15 — #71's scan took 14 in the merge; distinct pid per concurrent SUBSCRIBE.)
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 15, b"smol/+/config/custom") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #303 Bard story prompt (pid 28): wildcard-subscribe every leaf's retained story opening
        // so the crown can relay it over ESP-NOW. `bard`-gated: a build without the Bard has the
        // CfgTracker slot (see CFG_APPLY_KEYS) but never feeds it, so the slot stays inert.
        #[cfg(feature = "bard")]
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 28, b"smol/+/config/tale") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #302 Bard delivery (pid 29): the reveal pace + inf/page mode, same relay path as `tale`.
        #[cfg(feature = "bard")]
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 29, b"smol/+/config/delivery") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #100 network-switch (pid 16 per-node + pid 17 fleet-wide): the retained active-slot index.
        // CONFIG/CACHED (key `N`, relayed like S/L/U/P/Y). Per-node `smol/<id>/config/net` + the
        // global `smol/config/net` (→ target 255). Applying it writes the NVS net-record + reboots
        // into the slot, edge-triggered on a commanded-slot CHANGE (a re-read is a no-op → no loop).
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 16, b"smol/+/config/net") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 17, b"smol/config/net") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #100 Stage 2 broker override (pid 18 per-node + pid 19 fleet-wide): the retained broker leg.
        // Twin of net (key `B`, relayed + cached + edge-triggered reboot). Applying it writes the NVS
        // net-record + reboots onto the new broker; a wrong value self-heals via the CONNACK fallback.
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 18, b"smol/+/config/broker") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 19, b"smol/config/broker") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #100 Stage 3 OTA-host override (pid 20 per-node + pid 21 fleet-wide): one extra RFC1918 image
        // host (key `O`, relayed + cached). Applied WITHOUT reboot — the allowlist is read at fetch time.
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 20, b"smol/+/config/ota_host") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 21, b"smol/config/ota_host") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #72 IO registry (pid 22): wildcard-subscribe every node's retained pin-map so the
        // gateway caches + relays it (key `G`) over ESP-NOW, twin of the custom/led wildcard.
        // `io`-gated (⊃ espnow) → non-io builds emit no SUBSCRIBE. (pids 18-21 are #100/#110's
        // broker/ota_host per-node+global — #72 is last on the merge ladder, so it takes 22/23.)
        // Kept BEFORE the batt/grid/mc drain-gate below (that ordering is load-bearing — see #110).
        #[cfg(feature = "io")]
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 22, b"smol/+/config/io") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #72 IO output control (pid 23): every node's retained output-states topic (key `g`).
        #[cfg(feature = "io")]
        if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 23, b"smol/+/io/set") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #197 herald: wildcard-subscribe the TRANSIENT `smol/+/notify` toast command (pid 24, QoS 1
        // like cmd/reset|scan — a transient command must not be silently dropped). The gateway relays
        // a captured toast to the target leaf (one-shot `<id>M`) after the burst; 255 = fleet.
        if let Some(n) = crate::net::mqtt::encode_subscribe_qos1(&mut pkt, 24, b"smol/+/notify") {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
    }

    // #100 DRAIN-ORDER FIX (HW canary #110): the batt/grid/mc primary downlinks are the
    // retained-drain break-gate (`got_batt && got_grid && got_mc && <quiet>`), so they MUST be
    // the LAST retained to arrive — subscribe them AFTER every config topic above. A broker sends
    // retained in SUBSCRIBE order, so the gate now cannot complete until the whole config backlog
    // (screen/led/…/net/broker/ota/io, pids 6-23) has been delivered and drained → CFG reliably
    // applies. (Boot burst: cfg_cache=None skips the gateway block, so these are effectively first,
    // as before — mc is usually absent at boot, so that path still drains to the deadline.) Pids
    // stay 1/2/3 (identifiers, not order); only the SEND order moved. Still before the PUBLISH loop.
    if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 1, BATT_TOPIC) {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }
    if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 2, GRID_TOPIC) {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }
    // #23 election: subscribe the retained single-gateway topic (packet-id 3).
    if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 3, MESH_CHANNEL_TOPIC) {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }
    // #155 channel-drag operator lever: subscribe the retained channel-hint (packet-id 25). NOTE:
    // this was originally 13, which COLLIDES with the QoS-1 `smol/+/cmd/reset` subscribe (pids
    // 13/14 are cmd/reset|cmd/scan via `encode_subscribe_qos1`, missed by #155's original
    // uniqueness check — that grep only matched `encode_subscribe(`). Two in-flight SUBSCRIBEs
    // sharing a packet id is an MQTT-3.1.1 violation; moved to 25 (13/14 = cmd/reset|scan, 24 =
    // #197 herald notify, 25 = first free above that). Sent right after the election topic so its
    // retained value rides the SAME broker burst as `MC` and is captured before the resolver runs
    // (the settle window after the primary downlinks catches it, like the OTA/config retained topics).
    if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 25, MESH_CHANNEL_HINT_TOPIC) {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }
    // #gateway-election: subscribe the retained best-gateway metric (packet-id 26 — next free above
    // #155's 25). Rides the SAME broker burst as MC/channel_hint so the resolver reads the operator's
    // metric BEFORE it claims (the settle window after the primary downlinks catches it).
    if let Some(n) = crate::net::mqtt::encode_subscribe(&mut pkt, 26, MESH_ELECT_TOPIC) {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }

    // --- PUBLISH telemetry (transient) + discovery config (retained) per node ---
    for &(id, line) in telemetry {
        if Instant::now() > deadline {
            break;
        }
        // Telemetry: bare line to smol/<id>/telemetry (topic carries the id).
        let mut topic = MqttScratch::new();
        let _ = write!(topic, "smol/{}/telemetry", id);
        if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, topic.as_bytes(), line, false) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #12: THREE TYPED discovery configs (retained) instead of the old single
        // `telemetry/config`. The old single config (name "smol <id>" + no
        // has_entity_name) made HA concatenate the device name → the doubled
        // `sensor.smol_<id>_dominion_smol_<id>`. Each typed config carries
        // has_entity_name + a terse name + an explicit default_entity_id (#322: `object_id` never pinned the id; this does)
        // + the SAME device block (grouped under the one device) + a value_template
        // that extracts one field from the UNCHANGED space-positional telemetry line
        // (`<tempInt>F <volt.1f>V <status…>`) — CONFIG-ONLY, no payload change.
        // Templates use single quotes internally → no `\"`-escaping; they're passed as
        // `&str` args so their Jinja `{ }` need no `{{`/`}}` escaping. All length-guarded
        // → a short/garbage line yields "" (never an HA template error).
        // luna #2: the FULL sigil, adjective included. Nouns COLLIDE — id9 Jade Herald, id42
        // Celestial Herald and id236 Radiant Herald all published as bare "Herald", so three boards
        // were indistinguishable in the dashboard. Renaming a device does not re-derive existing
        // entity_ids (HA's registry is sticky), so this is cosmetic-safe, and luna's parser takes
        // whatever follows `smol <id> ` — the adjective appears with no dashboard change.
        let (adj, noun) = crate::net::names::name_for_id(id);
        // 5th field = the DEVICE-block extras, and it is carried by exactly ONE of the three
        // configs. HA merges device blocks across discovery messages that share `identifiers`,
        // so `model`/`manufacturer` only need to arrive once — but they were being repeated in
        // all three, which cost 3 ⨯ 48 B and put 29 of the 256 possible ids OVER the 512 B
        // `pkt` buffer. Over-budget is not truncation: `encode_publish` returns None and the
        // entity is NEVER CREATED (see DISCOVERY_BUDGET). `status` carries them because it has
        // the shortest template and no `extra`, so it has the most room to spare.
        let cfgs: [(&str, &str, &str, &str, &str); 3] = [
            (
                "temp", "Temp",
                "{% set p = value.split(' ') %}{{ p[0][:-1] if p|length>0 and p[0].endswith('F') else '' }}",
                ",\"unit_of_measurement\":\"°F\",\"device_class\":\"temperature\"",
                "",
            ),
            (
                "voltage", "Voltage",
                "{% set p = value.split(' ') %}{{ p[1][:-1] if p|length>1 and p[1].endswith('V') else '' }}",
                ",\"unit_of_measurement\":\"V\",\"device_class\":\"voltage\"",
                "",
            ),
            (
                "status", "Status",
                "{% set p = value.split(' ') %}{{ p[2:]|join(' ') if p|length>2 else '' }}",
                "",
                device_extras(),
            ),
        ];
        for (field, name, tmpl, extra, dev_extra) in cfgs {
            if Instant::now() > deadline {
                break;
            }
            let mut dtopic = MqttScratch::new();
            let _ = write!(dtopic, "homeassistant/sensor/smol{}/{}/config", id, field);
            // F1: build the ~420-B config in the `.bss` static JsonScratch (512), NOT a
            // stack MqttScratch — keeps the oversized payload off the mqtt_session frame.
            // Single-caller → the &'static mut borrow is alias-safe; clear() per config.
            let json = unsafe { &mut *core::ptr::addr_of_mut!(MQTT_JSON) };
            json.clear();
            // 2026-07-28: DO NOT ASSERT A MODEL FOR A BOARD THAT ISN'T US. This loop is
            // `for &(id, line) in telemetry` — the gateway publishes discovery for every id whose
            // telemetry it relays, which includes the C6 watches. Attaching our own
            // DEVICE_EXTRAS to all of them made a C3 crown declare `model: smol ESP32-C3` for a
            // C6 watch, and `model` is the FIRST field anyone checks when asking what a device is.
            // It cost real time: a registry-based identification of id122/id236 concluded twice
            // that they were C3 fleet nodes, and the only discriminator left was a DIAG format
            // literal in another repo (`slot=ota_0` + `rst=unknown`) — which that repo is free to
            // change. The watch publishes its OWN correct block
            // (esp32c6-watch/src/net/mqtt_ha.rs: "model":"ESP32-C6-Touch-AMOLED-2.06"), so the
            // relayed claim was not just wrong, it was overwriting a right answer.
            // HA merges device blocks by `identifiers`, which is exactly why the extras ride one
            // config in the first place — so omitting them for a relayed id is safe: the subject
            // supplies its own if it can, and if it can't, HA shows no model. No model is honest;
            // the wrong model is not.
            let dev_extra = if id == crate::node_id() { dev_extra } else { "" };
            let _ = write!(
                json,
                // #228: device block enriched with model/manufacturer/sw_version so HA groups
                // every entity under one device card with the running sigil version shown.
                // sw_version = "v<build#> <forge-noun>" — e.g. build 345 → "v345 Furnace"
                // (`FORGE.nouns[n % 20]`, NOT the `>>8` formula). None of these are secret.
                "{{\"unique_id\":\"smol{}_{}\",\"default_entity_id\":\"sensor.smol_{}_{}\",\"has_entity_name\":true,\"name\":\"{}\",\"state_topic\":\"smol/{}/telemetry\",\"value_template\":\"{}\"{},\"expire_after\":300,\"device\":{{\"identifiers\":[\"smol{}\"],\"name\":\"smol {} {} {}\"{},\"sw_version\":\"v{} {}\"}}}}",
                id, field, id, field, name, id, tmpl, extra, id, id, adj, noun, dev_extra, env!("BUILD_NUMBER"), crate::net::names::version_name().1
            );
            if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, dtopic.as_bytes(), json.as_bytes(), true) {
                let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
            }
        }
    }

    // #64: publish THIS gateway's WiFi-uplink RSSI (RSSI-to-AP). Only the associated
    // gateway has it — leaves are ESP-NOW-only — so it's published for `node_id` (self)
    // alone, not per queued leaf. `elect.my_rssi` carries the caller's last-good capture;
    // -99 = "never associated" sentinel → skip (a real gateway link is never that weak).
    // Transient value topic + a RETAINED discovery config auto-creates
    // `sensor.smol_<id>_uplink`; `expire_after` clears a demoted node's stale reading, so
    // the value follows the crown across #51 role swaps with no dynamic-owner template.
    if elect.my_rssi > -99 {
        let mut utopic = MqttScratch::new();
        let _ = write!(utopic, "smol/{}/uplink", node_id);
        let mut uval = MqttScratch::new();
        let _ = write!(uval, "{}", elect.my_rssi);
        if let Some(n) =
            crate::net::mqtt::encode_publish(&mut pkt, utopic.as_bytes(), uval.as_bytes(), false)
        {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        let mut dtopic = MqttScratch::new();
        let _ = write!(dtopic, "homeassistant/sensor/smol{}/uplink/config", node_id);
        let (uadj, unoun) = crate::net::names::name_for_id(node_id);
        // F1 discipline: build the config in the .bss JsonScratch (512), not on-stack.
        let json = unsafe { &mut *core::ptr::addr_of_mut!(MQTT_JSON) };
        json.clear();
        let _ = write!(
            json,
            // Mirror the telemetry discovery pattern EXACTLY (terse name + default_entity_id, NO
            // entity_category) so HA derives the clean entity_id `sensor.smol_<id>_uplink`
            // from default_entity_id instead of the device-name-concatenated form. unique_id bumped
            // (_uplk) to force HA to re-derive the entity_id for the corrected config.
            // #325: model/manufacturer via device_extras(), NOT inline — this config is
            // self-only (the uplink sensor is the gateway's own), it is RETAINED, and it is
            // published AFTER the status config in the same session, so a hardcoded model
            // here deterministically WINS HA's device-block merge and overwrites the correct
            // per-variant label the status config just published. Worst-case size with the
            // longest extras variant measured 372 B vs the 448 B DISCOVERY_BUDGET.
            "{{\"unique_id\":\"smol{}_uplk\",\"default_entity_id\":\"sensor.smol_{}_uplink\",\"has_entity_name\":true,\"name\":\"Uplink\",\"state_topic\":\"smol/{}/uplink\",\"unit_of_measurement\":\"dBm\",\"device_class\":\"signal_strength\",\"expire_after\":120,\"device\":{{\"identifiers\":[\"smol{}\"],\"name\":\"smol {} {} {}\"{},\"sw_version\":\"v{} {}\"}}}}",
            node_id, node_id, node_id, node_id, node_id, uadj, unoun, device_extras(), env!("BUILD_NUMBER"), crate::net::names::version_name().1
        );
        if let Some(n) =
            crate::net::mqtt::encode_publish(&mut pkt, dtopic.as_bytes(), json.as_bytes(), true)
        {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
    }

    // #27: publish this node's serialized roster as RETAINED `smol/<id>/peers`, if any.
    // GATEWAY-primary — the caller (`flush_telemetry`) serializes the roster and passes
    // it; leaves / the boot + election-only bursts pass an empty slice (skipped here).
    // One retained publish per flush ≈ the ~30 s topology heartbeat; identical
    // encode_publish/tcp_send path as the discovery configs above.
    if !peers.is_empty() {
        let mut ptopic = MqttScratch::new();
        let _ = write!(ptopic, "smol/{}/peers", node_id);
        if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, ptopic.as_bytes(), peers, true) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // luna #3: the SAME payload on the fixed mesh-wide topic, so the dashboard has one place to
        // read the roster from regardless of which board holds the crown. Only a crown reaches here
        // with a non-empty roster (a leaf passes an empty slice), so the fixed topic is written by
        // exactly one publisher at a time and a crown handover simply overwrites it — retained, so a
        // dashboard restart sees the last roster rather than nothing.
        if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, MESH_PEERS_TOPIC, peers, true) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
    }

    // #50: publish this node's LIVE screen:page as RETAINED `smol/<id>/status`, if any.
    // Same path as peers — the caller passes `STAT|<screen>:<page>` from the live render
    // state (`App::live_screen`, captures manual BOOT-nav); empty ⇒ skipped (boot/election
    // bursts). Backward-compat: purely additive, a new topic (old HA/fw ignore it).
    if !status.is_empty() {
        let mut stopic = MqttScratch::new();
        let _ = write!(stopic, "smol/{}/status", node_id);
        if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, stopic.as_bytes(), status, true) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
    }

    // #50b: republish each CACHED leaf status (filled by the ESP-NOW `SMOLv1 STAT` service
    // arm — leaves have no MQTT) as RETAINED `smol/<leaf>/status`. Skip our OWN id (self-
    // published just above via #50a) and empty values. Prepend `STAT|` so EVERY status
    // topic is uniform (`STAT|<screen>:<page>`), self + leaves, for the one HA template.
    if let Some(sc) = stat_cache {
        // #68 F6: freshness-gate the status republish. An off-air leaf's entry goes stale →
        // its retained smol/<id>/status STOPS refreshing → HA sees it age out instead of a
        // perpetually-fresh ghost (the ghost that faked id8-alive + masked id9's floor-wipe).
        let now_ms = Instant::now().duration_since_epoch().as_millis();
        for i in 0..sc.count() {
            // #68 F6 freshness gate; #56: the stat cache is single-channel, key column inert here.
            if let Some((lid, val)) = sc.entry_fresh(i, now_ms, STAT_FRESH_MS) {
                if lid == node_id || val.is_empty() {
                    continue;
                }
                let mut ltopic = MqttScratch::new();
                let _ = write!(ltopic, "smol/{}/status", lid);
                let mut sbuf = [0u8; 5 + CFG_VALUE_MAX];
                sbuf[..5].copy_from_slice(b"STAT|");
                let m = val.len().min(CFG_VALUE_MAX);
                sbuf[5..5 + m].copy_from_slice(&val[..m]);
                if let Some(n) =
                    crate::net::mqtt::encode_publish(&mut pkt, ltopic.as_bytes(), &sbuf[..5 + m], true)
                {
                    let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
                }
            }
        }
    }

    // #70/#49: publish this node's OWN compact DIAG record as RETAINED `smol/<id>/diag`, if any.
    // ONE record — HA parses it package-side (no per-signal discovery, per the #70 contract).
    if !diag.is_empty() {
        let mut dtopic = MqttScratch::new();
        let _ = write!(dtopic, "smol/{}/diag", node_id);
        if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, dtopic.as_bytes(), diag, true) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
    }

    // #70/#49: republish each CACHED relayed-node DIAG record (filled by the ESP-NOW `SMOLv1 DIAG`
    // service arm — leaves have no MQTT) as RETAINED `smol/<id>/diag`. Skip our OWN id (published
    // just above) + empty values. Verbatim (the node already formatted the key=val record). #68 F6
    // freshness-gated: an off-air node's entry ages out → its retained diag stops refreshing.
    if let Some(dc) = diag_cache {
        let now_ms = Instant::now().duration_since_epoch().as_millis();
        for i in 0..dc.count() {
            // #70 F6: DIAG's own (longer) freshness window — the ~60 s diag cadence would flicker
            // stale under STAT's 45 s gate. A node that missed ~2 diags is genuinely gone.
            if let Some((nid, val)) = dc.entry_fresh(i, now_ms, DIAG_FRESH_MS) {
                if nid == node_id || val.is_empty() {
                    continue;
                }
                let mut dtopic = MqttScratch::new();
                let _ = write!(dtopic, "smol/{}/diag", nid);
                if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, dtopic.as_bytes(), val, true)
                {
                    let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
                }
            }
        }
    }

    // #309: RETAINED HA discovery configs for the DIAG fields — one entity per field per node, so a
    // board's health shows up in the dashboard because the FIRMWARE says the board exists, not
    // because somebody hand-wrote a stanza for its id in `ha/packages/smol_mesh.yaml`. That file only
    // ever covered the ids someone happened to type out: 50/51/122 were on the mesh with nothing
    // drawn, while dead families for 7/9 kept rendering. See [`DIAG_DISCOVERY`] for the full contract
    // — including why this cannot cost the DIAG record a single byte on either path.
    //
    // The node set is exactly "who has a `smol/<id>/diag` topic": self (when we published one just
    // above) plus every FRESH `diag_cache` entry, reusing the same #68 F6 gate as the republish — so a
    // node that ages out stops having its configs refreshed as well. That set IS the self-reported
    // manifest; a newly-provisioned id gets entities the moment it is first heard.
    {
        let mut ids = [0u8; 1 + RELAY_CACHE_CAP];
        let mut n_ids = 0usize;
        if !diag.is_empty() {
            ids[0] = node_id;
            n_ids = 1;
        }
        if let Some(dc) = diag_cache {
            let now_ms = Instant::now().duration_since_epoch().as_millis();
            for i in 0..dc.count() {
                if let Some((nid, val)) = dc.entry_fresh(i, now_ms, DIAG_FRESH_MS) {
                    if nid == node_id || val.is_empty() || n_ids >= ids.len() {
                        continue;
                    }
                    ids[n_ids] = nid;
                    n_ids += 1;
                }
            }
        }
        if n_ids > 0 {
            let cursor = unsafe { DIAG_DISCOVERY_CURSOR };
            'rotate: for step in 0..DIAG_DISCOVERY_PER_FLUSH {
                let (key, obj, uid, comp, extra) =
                    DIAG_DISCOVERY[(cursor + step) % DIAG_DISCOVERY.len()];
                for &id in &ids[..n_ids] {
                    if Instant::now() > deadline {
                        break 'rotate;
                    }
                    let mut dtopic = MqttScratch::new();
                    let _ = write!(dtopic, "homeassistant/{}/smol{}/{}/config", comp, id, obj);
                    // F1 discipline: build the config in the `.bss` JsonScratch, never on this frame.
                    let json = unsafe { &mut *core::ptr::addr_of_mut!(MQTT_JSON) };
                    json.clear();
                    // `value.split('|<key>=')`, then take up to the next `|`. Jinja `None` when the
                    // key is absent → HA state `unknown`, NEVER 0. `broadcast_diag` cuts a leaf record
                    // on a field boundary, so a field that survives is always whole — a partial value
                    // cannot reach this template, which is what makes the by-key parse safe.
                    //
                    // ⚠️ NO `device` BLOCK, NO `object_id`, NO `has_entity_name` — and every one of
                    // those omissions is load-bearing. MEASURED on the live broker (throwaway id254,
                    // four variants, cleaned up afterwards), because the first shipped version of this
                    // got it wrong on exactly this point:
                    //
                    //   has_entity_name + object_id + device  -> sensor.smol_254_<devicename>_probe_a
                    //   full name + object_id + device        -> sensor.smol_254_<devicename>_smol_254_probe_b
                    //   full name, no object_id, device       -> same doubling
                    //   full name, NO DEVICE BLOCK            -> sensor.smol_254_probe_d   ✅
                    //
                    // **HA ignores `object_id` and prefixes the DEVICE NAME into the entity_id.** The
                    // retained JSON was read back off the broker to prove `object_id` was present and
                    // well-formed, so this is HA's behaviour, not our serialisation. Attaching a device
                    // therefore COSTS the entity_id, and the entity_id is the whole contract: the
                    // dashboard probes `sensor.smol_<id>_heap_free` and the registry rows these must
                    // reclaim are keyed to it. Grouping under the device card is not worth that — and
                    // it is no regression, because the hand-written YAML entities this replaces were
                    // never device-grouped either. The device/fleet manifest still comes from the
                    // telemetry configs, so 439fb95 is untouched.
                    //
                    // The name is DERIVED from `obj` by mapping '_' -> ' ', so the entity_id HA slugs
                    // back out of it is `smol_<id>_<obj>` BY CONSTRUCTION. That is why there is no
                    // `name` column to disagree with the object_id stem.
                    let _ = write!(json, "{{\"unique_id\":\"smol_{}_{}\",\"name\":\"smol {} ", id, uid, id);
                    for &b in obj.as_bytes() {
                        let _ = json.write_char(if b == b'_' { ' ' } else { b as char });
                    }
                    let _ = write!(
                        json,
                        "\",\"state_topic\":\"smol/{}/diag\",\"value_template\":\"{{% set p=value.split('|{}=') %}}{{{{ p[1].split('|')[0] if p|length>1 else None }}}}\"{},\"expire_after\":900}}",
                        id, key, extra
                    );
                    // Fail closed. A truncated build is still a perfectly sendable packet, and HA
                    // would reject the malformed JSON for good; skipping lets the rotation retry it.
                    if json.overflowed() {
                        log::warn!(
                            "smol #309: DIAG discovery config for id{} `{}` overflowed {} B — skipped",
                            id,
                            key,
                            json.as_bytes().len()
                        );
                        continue;
                    }
                    if let Some(n) = crate::net::mqtt::encode_publish(
                        &mut pkt,
                        dtopic.as_bytes(),
                        json.as_bytes(),
                        true,
                    ) {
                        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
                    }
                }
            }
            unsafe {
                DIAG_DISCOVERY_CURSOR = (cursor + DIAG_DISCOVERY_PER_FLUSH) % DIAG_DISCOVERY.len();
            }
        }
    }

    // #71: publish this node's OWN one-shot WiFi-scan record as RETAINED `smol/<id>/scan`, if a
    // scan was produced this cycle (empty = no scan → skipped). Twin of the diag own-publish.
    if !scan.is_empty() {
        let mut stopic = MqttScratch::new();
        let _ = write!(stopic, "smol/{}/scan", node_id);
        if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, stopic.as_bytes(), scan, true) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
    }

    // #71: republish each CACHED relayed-node SCAN record (filled by the `SMOLv1 SCAN` service
    // arm — leaves have no MQTT) as RETAINED `smol/<id>/scan`. Skip OWN id + empty. Twin of the
    // diag republish, F6-gated on DIAG_FRESH_MS (a scan is one-shot + on-demand, so an old cached
    // scan aging out is correct — it reflects the last-heard environment, not a live stream).
    if let Some(sc) = scan_cache {
        let now_ms = Instant::now().duration_since_epoch().as_millis();
        for i in 0..sc.count() {
            if let Some((nid, val)) = sc.entry_fresh(i, now_ms, DIAG_FRESH_MS) {
                if nid == node_id || val.is_empty() {
                    continue;
                }
                let mut stopic = MqttScratch::new();
                let _ = write!(stopic, "smol/{}/scan", nid);
                if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, stopic.as_bytes(), val, true)
                {
                    let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
                }
            }
        }
    }

    // #74 stage-2 display mirror: publish the gateway's OWN glass as a 64×32 1-bit BMP (base64) to
    // RETAINED `smol/<id>/screen` for HA to render as an `mqtt image`. `cast`-only — it reuses the
    // #26 Cast tee's live `Mirror` (the tee already snapshots the glass every render tick, so there
    // is NO new draw-path tap; the invasive per-plugin text approach was deliberately not taken).
    // GATEWAY-only v1: leaves have no MQTT (Cast is a gateway-role activity) — a leaf-screen mirror
    // is a mesh-frame follow-on. The b64 BMP is ~424 B → fits the 512 B `pkt` packet with margin.
    #[cfg(feature = "cast")]
    {
        let mut sctopic = MqttScratch::new();
        let _ = write!(sctopic, "smol/{}/screen", node_id);
        // #335 STEP T: `with_screen_b64` takes a SYNCHRONOUS `FnOnce`, so the send cannot
        // live inside it any more. ENCODE inside the borrow (which is all the closure was
        // ever needed for — it lends the base64 of the mirrored screen out of a static) and
        // SEND after it ends. The alternative, holding the borrow across an `.await`, is
        // exactly what that helper's SAFETY note forbids: "no reference to them outlives
        // this call."
        let encoded = crate::net::cast::with_screen_b64(|b64| {
            crate::net::mqtt::encode_publish(&mut pkt, sctopic.as_bytes(), b64, true)
        });
        if let Some(n) = encoded {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
    }

    // --- Receive the retained battery + grid payloads (both SUBSCRIBEs above) ---
    // Wait until BOTH retained downlinks land (they arrive back-to-back after the
    // subscribes) or the deadline — whichever first. A topic with no retained message
    // on the broker (e.g. GRID before HA first publishes it) simply never sets its
    // flag, and we time out keeping that cache's prior value — not a failure, a miss.
    let mut got_batt = false;
    let mut got_grid = false;
    // #23 election: capture the retained MC|owner|ch|seq (None = topic empty/absent).
    let mut got_mc = false;
    let mut mc: Option<(u8, u8, u32)> = None;
    // #6/#21 FIX (reboot-free OTA + running-gateway config): after the primary downlinks
    // (batt/grid/mc) are in, keep draining for a bounded SETTLE window so the retained
    // OTA announce + node-manager config — subscribed AFTER mc (pids 4/5/6), so they
    // arrive slightly later in the SAME broker burst — are captured on a RUNNING gateway
    // too. Previously the loop exited the instant batt/grid/mc landed (all retained +
    // instant on a live gateway), draining neither; they were only ever seen at BOOT,
    // where an absent retained MC made the loop wait to `deadline` and drain them
    // incidentally. Bounded → an ABSENT announce/config costs only the settle window,
    // never the full session budget.
    // #40 QUIET-PERIOD (settle-break truncation fix): the drain must not exit until the retained
    // backlog is COMPLETE. The batt/grid/mc "downlink complete" flags key on three RETAINED
    // topics the broker delivers instantly on SUBACK, so a FIXED window from "3 flags complete"
    // broke BEFORE the rest of the retained burst (staged/install/cfg) arrived → truncated them
    // (armdiag staged_raw/install-caught/cfg_cache all none; the arm only fired on the rare burst
    // ordering that front-loaded the OTA topics → the ~30-min "slow arm"). Fix: break only after
    // the 3 flags AND a QUIET GAP — no new packet for DOWNLINK_SETTLE — so the drain rides out the
    // whole retained burst regardless of order. `last_msg` resets on every parsed packet below.
    const DOWNLINK_SETTLE: Duration = Duration::from_millis(400);
    let mut last_msg: Instant = Instant::now();
    // #40: the RAW (ungated) staged announce + a leaf id whose retained install cmd is
    // present. Paired AFTER the drain (both are retained → arrive in the same broker burst)
    // → `*leaf_ota`. The staged is the caller-PERSISTED `staged_raw` (updated below when a
    // staged retained is drained), so an install is paired with the last-known staged even
    // if THIS flush didn't re-drain it. Raw (not the gate()d `ota_offer`) because the LEAF,
    // not the gateway, owns the freshness gate (the OTAM handler rejects `build ≤ leaf.build`);
    // the gateway may be NEWER than the leaf's target, so a gateway-build gate would drop it.
    let mut pending_leaf: Option<u8> = None;
    // #111: every leaf id whose retained `smol/<id>/ota/install=INSTALL` was SEEN this burst
    // (deduped, bounded). Unlike `pending_leaf` (last-wins, one relay/burst) this is the FULL
    // armed set — the version-flip cleanup below clears a completed leaf's order even when it is
    // not the one being relayed this burst (e.g. it installed under a PRIOR crown tenure). Dropped
    // extras are re-seen next burst (retained), so an 8-slot cap never loses an order.
    let mut armed_installs = [0u8; RESET_REQ_MAX];
    let mut armed_n = 0usize;
    // #329 D3: true iff the staged announce drained this burst was refused as `NotNewer`, i.e.
    // this board is ALREADY at or above it. That makes our own retained install SATISFIED rather
    // than refused, which the clear below distinguishes. Stays false when no staged line arrived
    // (unknown ⇒ preserve the order, same fail-safe direction as every other gate here).
    let mut staged_satisfied = false;
    loop {
        if tick() {
            break; // #20 abort during downlink wait → fall through to clean DISCONNECT
        }
        recv_into(sock, &mut acc[..], &mut acc_len).await;
        loop {
            let (consumed, puback_id) = match crate::net::mqtt::parse_packet(&acc[..acc_len]) {
                None => break,
                Some((crate::net::mqtt::Incoming::Publish { topic, payload, packet_id }, consumed)) => {
                    // #26 cast: precompute the cast-topic match as a plain bool (avoids a
                    // block-in-`if`-condition; `false` in non-cast builds, where `cast_topic`
                    // does not exist, so the arm below is inert there).
                    #[cfg(feature = "cast")]
                    let is_cast_topic = topic == cast_topic.as_bytes();
                    #[cfg(not(feature = "cast"))]
                    let is_cast_topic = false;
                    if topic == BATT_TOPIC {
                        let now = Instant::now().duration_since_epoch().as_millis();
                        batt.store(payload, now); // memcpy out before we compact `acc`
                        got_batt = true;
                        log::info!("smol: MQTT batt downlink cached ({} B)", payload.len());
                    } else if topic == GRID_TOPIC {
                        let now = Instant::now().duration_since_epoch().as_millis();
                        grid.store(payload, now); // twin of batt (issue #16)
                        got_grid = true;
                        log::info!("smol: MQTT grid downlink cached ({} B)", payload.len());
                    } else if topic == MESH_CHANNEL_TOPIC {
                        mc = parse_mesh_channel(payload); // #23 election record
                        got_mc = true; // present (unparseable → treated as claimable below)
                    } else if topic == MESH_CHANNEL_HINT_TOPIC {
                        // #155: capture the operator's retained channel hint into the election
                        // record; the claim gate (below, next to the #146 guard) honors it. An
                        // empty/garbage payload parses to None → no hint → unchanged election.
                        elect.channel_hint = parse_channel_hint(payload);
                        if let Some(h) = elect.channel_hint {
                            log::info!("smol: #155 channel_hint = ch{} (retained)", h);
                        }
                    } else if topic == MESH_ELECT_TOPIC {
                        // #gateway-election: capture the operator's best-gateway metric into the
                        // election record. Empty/garbage → BestGateway(DEFAULT) (on-by-default);
                        // `legacy` → the escape hatch. The recovery-backoff + empty-MC-deferral arms
                        // dispatch on it. Consumed in THIS burst (no CFG-relay round-trip).
                        elect.elect_cfg = crate::net::election::parse_elect_config(
                            payload,
                            crate::net::election::FOLLOW_ENABLED,
                        );
                        match elect.elect_cfg {
                            crate::net::election::ElectConfig::Legacy => {
                                log::info!("smol: #gateway-election metric = LEGACY (lowest-id, retained)")
                            }
                            crate::net::election::ElectConfig::BestGateway(w) => log::info!(
                                // #269: `n` prints as a literal 0, and that is not a compatibility
                                // courtesy — it is ACCURATE. The effective weight of the ntp input
                                // is zero permanently, by construction, so 0 IS the applied state.
                                //
                                // INVARIANT worth preserving if this line ever changes: this
                                // readback reports the APPLIED weights, never the SENT ones. An
                                // operator who sends `n50` reads back `n0` and learns immediately
                                // that their knob did nothing. Echoing `n50` would claim an
                                // application that never happened; dropping the slot would tell
                                // them nothing at all. Keeping the `c<n>r<n>n<n>u<n>` shape they
                                // can still send makes the gap between typed and applied visible
                                // at a glance.
                                "smol: #gateway-election metric = best-gateway c{} r{} n0 u{} (retained)",
                                w.co_channel,
                                w.rssi,
                                w.uptime
                            ),
                        }
                    } else if topic == OTA_STAGED_TOPIC || topic == staged_chip_topic.as_bytes() {
                        // #33 Model-A: parse + GATE the retained STAGED line (monotonicity +
                        // host allowlist + size). A gate-passing staged build becomes the
                        // latest_version + fetch TARGET (ota_offer) — but it does NOT fetch;
                        // the fetch is AND-gated on this board's own `install` command below.
                        // Stale/foreign/oversize → ignored (up-to-date; no offer).
                        //
                        // #349: the fleet-wide and per-chip topics feed the SAME parse+gate on
                        // purpose. Whichever arrives, the monotonicity gate decides — so during
                        // the migration a board may see both a legacy `OTA|` line and an
                        // `OTA2|` line for the same build, and simply takes whichever is newer
                        // than what it runs. Nothing needs to know which topic it came from.
                        match crate::ota::parse_announce(payload) {
                            Some(a) => {
                                // #40: PERSIST the RAW announce (pre-gate) for a possible leaf
                                // relay — the leaf owns its own freshness gate, so a
                                // gateway-build gate must NOT drop it here.
                                *staged_raw = Some(a);
                                match crate::ota::gate(&a) {
                                    Ok(()) => {
                                        log::info!(
                                            "smol OTA: staged build {} available (running {})",
                                            a.build,
                                            crate::ota::BUILD_NUMBER
                                        );
                                        *ota_offer = Some(a);
                                        // #329 D3: keep the verdict a faithful mirror of the LAST
                                        // gate result, so a passing staged line can never leave a
                                        // stale `satisfied` behind from an earlier one this burst.
                                        staged_satisfied = false;
                                    }
                                    Err(why) => {
                                        // #329 D3: distinguish SATISFIED from REFUSED. `NotNewer`
                                        // means this board is already AT or ABOVE the staged build
                                        // — the order has been FULFILLED — whereas
                                        // BadUrl/HostNotAllowed/BadSize mean the staging itself is
                                        // unusable. #147 preserves the retained order across the
                                        // latter (a bad staging must not burn an operator's order);
                                        // it never meant to preserve it across the former. The
                                        // verdict is carried out of `gate()` rather than
                                        // re-derived at the clear site, so the monotonicity rule
                                        // has exactly one home.
                                        staged_satisfied = why == crate::ota::Reject::NotNewer;
                                        log::info!(
                                            "smol OTA: staged build {} not newer/ineligible ({:?})",
                                            a.build,
                                            why
                                        )
                                    }
                                }
                            }
                            None => log::warn!("smol OTA: malformed staged line ignored"),
                        }
                    } else if topic == cfg_topic.as_bytes() {
                        // #21: parse the retained default-screen command (panic-free).
                        // Some(Set/Clear) → offer to `main`; None → invalid/unknown/
                        // wrong-tier → keep current (never apply garbage; the payload is
                        // an untrusted retained value = boot-loop-brick class).
                        *config_offer = crate::app::parse_default_screen(payload);
                        match config_offer {
                            Some(_) => log::info!("smol #21: default-screen config accepted"),
                            None => log::info!("smol #21: default-screen config absent/invalid — keeping current"),
                        }
                    } else if topic == cmd_topic.as_bytes() {
                        // #33 Model-A: the native HA Update INSTALL command. PANIC-FREE
                        // exact byte compare only (untrusted RETAINED payload = boot-loop-
                        // brick class): `INSTALL` → arm the flag (the caller AND-gates the
                        // fetch on the already-`gate()`d staged target — this bool never
                        // itself touches flash); any other bytes → ignore. Cleared (empty
                        // retained publish) below so it can't replay next boot.
                        if payload == b"INSTALL" {
                            *install_requested = true;
                            log::info!("smol #33: OTA install command received");
                        }
                    } else if is_cast_topic {
                        // Untrusted RETAINED payload → exact byte compare only (same
                        // discipline as the OTA install arm): ON/on/1 enables the WLED
                        // pixel-stream for this gateway's flush; anything else disables.
                        #[cfg(feature = "cast")]
                        {
                            let on = payload == b"ON" || payload == b"on" || payload == b"1";
                            crate::net::cast::set_enabled(on);
                            log::info!("smol #26: cast {}", if on { "ENABLED" } else { "disabled" });
                        }
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/config/default_screen") {
                        // #21 leaf-relay: a wildcard-delivered OTHER leaf's config. Cache
                        // the verbatim value bytes for the ESP-NOW relay (mode.rs
                        // broadcast_cached_configs). `leaf_id == node_id` is the gateway's
                        // OWN config — already handled by the `cfg_topic` arm above; guard
                        // anyway. Only present when cfg_cache = Some (gateway flush).
                        if leaf_id != node_id {
                            if let Some(cache) = cfg_cache.as_deref_mut() {
                                // #56: `default_screen` is the SCREEN channel → cache under key
                                // `S` (#48 led / #43 units / #55 plugins add their own topic + fill
                                // site; the relay machinery is already key-generic).
                                // #68: cfg_cache is DOWNLINK (never mac-queried) → zero MAC; the
                                // timestamp is set for API uniformity (cfg_cache isn't freshness-gated).
                                let now = Instant::now().duration_since_epoch().as_millis();
                                cache.set(leaf_id, CFG_KEY_SCREEN, payload, [0u8; 6], now);
                                log::info!(
                                    "smol #21/#56: cached leaf id{} screen config for relay ({} B)",
                                    leaf_id,
                                    payload.len()
                                );
                            }
                        }
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/config/led") {
                        // #48 blue-LED mode: twin of the default_screen arm. OTHER leaf → cache
                        // under key `L` for the ESP-NOW relay; OUR OWN id → capture into gw_own so
                        // `service()` self-applies it (the gateway reads its own led directly, not
                        // relayed). Verbatim bytes; the leaf's LedMode::from_wire validates.
                        if leaf_id != node_id {
                            if let Some(cache) = cfg_cache.as_deref_mut() {
                                let now = Instant::now().duration_since_epoch().as_millis();
                                cache.set(leaf_id, CFG_KEY_LED, payload, [0u8; 6], now);
                                log::info!(
                                    "smol #48: cached leaf id{} led config for relay ({} B)",
                                    leaf_id,
                                    payload.len()
                                );
                            }
                        } else {
                            gw_own.led = Some(GwOwnCfg::val(payload));
                            log::info!("smol #48: gateway own led config captured ({} B)", payload.len());
                        }
                    } else if topic == b"smol/config/units" {
                        // #43 display units — GLOBAL (no id in the topic → an exact match, not the
                        // `smol/<id>/…` wildcard parse). TWO effects, mirroring the own-led branch
                        // above but fleet-wide: (1) cache under the broadcast target CFG_TARGET_ALL
                        // so ONE relayed `<255>U<val>` frame reaches every leaf; (2) capture into
                        // gw_own so `service()` self-applies the gateway's OWN display units. The
                        // bytes are opaque here — the leaf's `Units::from_wire` validates them
                        // (garbage/partial → keep current, #46 clamp).
                        if let Some(cache) = cfg_cache.as_deref_mut() {
                            let now = Instant::now().duration_since_epoch().as_millis();
                            cache.set(CFG_TARGET_ALL, CFG_KEY_UNITS, payload, [0u8; 6], now);
                        }
                        gw_own.units = Some(GwOwnCfg::val(payload));
                        log::info!(
                            "smol #43: global display units captured ({} B) — cached (255,U) + self",
                            payload.len()
                        );
                    } else if topic == b"smol/config/wifi_all" {
                        // #gateway-election all-nodes-WiFi DEBUG flag — GLOBAL (no id). Twin of the
                        // units branch: (1) cache under CFG_TARGET_ALL so ONE relayed `<255>A<val>`
                        // frame reaches every leaf; (2) capture into gw_own so `service()` self-applies
                        // the crown's own flag. Value is `0`/`1` (parsed at apply time in main).
                        if let Some(cache) = cfg_cache.as_deref_mut() {
                            let now = Instant::now().duration_since_epoch().as_millis();
                            cache.set(CFG_TARGET_ALL, CFG_KEY_WIFI_ALL, payload, [0u8; 6], now);
                        }
                        gw_own.wifi_all = Some(GwOwnCfg::val(payload));
                        log::info!(
                            "smol #gateway-election: all-nodes-WiFi flag captured ({} B) — cached (255,A) + self",
                            payload.len()
                        );
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/config/plugins") {
                        // #55 plugin visibility: twin of the led arm. OTHER leaf → cache under key
                        // `P` for the ESP-NOW relay; OUR OWN id → capture into gw_own so `service()`
                        // self-applies it. Verbatim bytes; the leaf's `parse_plugin_mask` validates
                        // (bad/partial hex → keep current mask, never a blank menu).
                        if leaf_id != node_id {
                            if let Some(cache) = cfg_cache.as_deref_mut() {
                                let now = Instant::now().duration_since_epoch().as_millis();
                                cache.set(leaf_id, CFG_KEY_PLUGINS, payload, [0u8; 6], now);
                                log::info!(
                                    "smol #55: cached leaf id{} plugin mask for relay ({} B)",
                                    leaf_id,
                                    payload.len()
                                );
                            }
                        } else {
                            gw_own.plugins = Some(GwOwnCfg::val(payload));
                            log::info!("smol #55: gateway own plugin mask captured ({} B)", payload.len());
                        }
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/config/custom") {
                        // #45 Custom screen: twin of the led/plugins arm. OTHER leaf → cache under
                        // key `Y` for the ESP-NOW relay; OUR OWN id → capture into gw_own so
                        // `service()` self-applies it. Verbatim RESOLVED bytes (entities already
                        // substituted HA-side); the Custom plugin parses the layout wire panic-free.
                        if leaf_id != node_id {
                            if let Some(cache) = cfg_cache.as_deref_mut() {
                                let now = Instant::now().duration_since_epoch().as_millis();
                                cache.set(leaf_id, CFG_KEY_CUSTOM, payload, [0u8; 6], now);
                                log::info!(
                                    "smol #45: cached leaf id{} custom screen for relay ({} B)",
                                    leaf_id,
                                    payload.len()
                                );
                            }
                        } else {
                            gw_own.custom = Some(GwOwnCfg::val(payload));
                            log::info!("smol #45: gateway own custom screen captured ({} B)", payload.len());
                        }
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/config/tale") {
                        // #303 Bard story prompt: twin of the custom-screen arm. OTHER leaf → cache
                        // under key `T` for the ESP-NOW relay; OUR OWN id → gw_own so `service()`
                        // self-applies. The bytes are NOT validated here: validation needs the
                        // model's tokenizer, which lives on the node that will use it, so the leaf
                        // refuses a bad prompt itself (bard::set_prompt) and keeps its previous one.
                        #[cfg(feature = "bard")]
                        if leaf_id != node_id {
                            if let Some(cache) = cfg_cache.as_deref_mut() {
                                let now = Instant::now().duration_since_epoch().as_millis();
                                cache.set(leaf_id, CFG_KEY_TALE, payload, [0u8; 6], now);
                                log::info!(
                                    "smol #303: cached leaf id{} story prompt for relay ({} B)",
                                    leaf_id,
                                    payload.len()
                                );
                            }
                        } else {
                            gw_own.tale = Some(GwOwnCfg::val(payload));
                            log::info!("smol #303: gateway own story prompt captured ({} B)", payload.len());
                        }
                        #[cfg(not(feature = "bard"))]
                        let _ = leaf_id;
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/config/delivery")
                    {
                        // #302 Bard delivery (key `V`): twin of the `tale` arm above. Not parsed
                        // here either — the node clamps and validates it (`bard::set_delivery`), so
                        // one implementation of the format lives on the side that has to honour it.
                        #[cfg(feature = "bard")]
                        if leaf_id != node_id {
                            if let Some(cache) = cfg_cache.as_deref_mut() {
                                let now = Instant::now().duration_since_epoch().as_millis();
                                cache.set(leaf_id, CFG_KEY_DELIVERY, payload, [0u8; 6], now);
                                log::info!(
                                    "smol #302: cached leaf id{} bard delivery for relay ({} B)",
                                    leaf_id,
                                    payload.len()
                                );
                            }
                        } else {
                            gw_own.delivery = Some(GwOwnCfg::val(payload));
                            log::info!(
                                "smol #302: gateway own bard delivery captured ({} B)",
                                payload.len()
                            );
                        }
                        #[cfg(not(feature = "bard"))]
                        let _ = leaf_id;
                    } else if topic == b"smol/config/net" {
                        // #100 GLOBAL network-switch (no id) → cache under the broadcast target 255
                        // so ONE relayed `<255>N<slot>` frame reaches every leaf, + gw_own.net for the
                        // gateway's own self-apply. Value = one ASCII slot digit; the apply validates.
                        if let Some(cache) = cfg_cache.as_deref_mut() {
                            let now = Instant::now().duration_since_epoch().as_millis();
                            cache.set(CFG_TARGET_ALL, CFG_KEY_NET, payload, [0u8; 6], now);
                        }
                        gw_own.net = Some(GwOwnCfg::val(payload));
                        log::info!(
                            "smol #100: global net-slot captured ({} B) — cached (255,N) + self",
                            payload.len()
                        );
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/config/net") {
                        // #100 PER-NODE network-switch: twin of the led/plugins arm. OTHER leaf →
                        // cache under key `N` for the ESP-NOW relay; OUR OWN id → gw_own.net. The apply
                        // (main) writes the NVS net-record + reboots into the slot, edge-triggered on a
                        // commanded-slot CHANGE (a re-read of the same retained value is a no-op → no loop).
                        if leaf_id != node_id {
                            if let Some(cache) = cfg_cache.as_deref_mut() {
                                let now = Instant::now().duration_since_epoch().as_millis();
                                cache.set(leaf_id, CFG_KEY_NET, payload, [0u8; 6], now);
                                log::info!(
                                    "smol #100: cached leaf id{} net-slot for relay ({} B)",
                                    leaf_id,
                                    payload.len()
                                );
                            }
                        } else {
                            gw_own.net = Some(GwOwnCfg::val(payload));
                            log::info!("smol #100: gateway own net-slot captured ({} B)", payload.len());
                        }
                    } else if topic == b"smol/config/broker" {
                        // #100 Stage 2 GLOBAL broker override (no id) → cache under target 255 + gw_own.
                        // Twin of the global-net arm. Opaque bytes; the apply (main) RFC1918-validates.
                        if let Some(cache) = cfg_cache.as_deref_mut() {
                            let now = Instant::now().duration_since_epoch().as_millis();
                            cache.set(CFG_TARGET_ALL, CFG_KEY_BROKER, payload, [0u8; 6], now);
                        }
                        gw_own.broker = Some(GwOwnCfg::val(payload));
                        log::info!(
                            "smol #100: global broker override captured ({} B) — cached (255,B) + self",
                            payload.len()
                        );
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/config/broker") {
                        // #100 Stage 2 PER-NODE broker override: twin of the per-node net arm. OTHER
                        // leaf → cache under key `B` for the ESP-NOW relay; OUR OWN id → gw_own.broker.
                        if leaf_id != node_id {
                            if let Some(cache) = cfg_cache.as_deref_mut() {
                                let now = Instant::now().duration_since_epoch().as_millis();
                                cache.set(leaf_id, CFG_KEY_BROKER, payload, [0u8; 6], now);
                                log::info!(
                                    "smol #100: cached leaf id{} broker override for relay ({} B)",
                                    leaf_id,
                                    payload.len()
                                );
                            }
                        } else {
                            gw_own.broker = Some(GwOwnCfg::val(payload));
                            log::info!("smol #100: gateway own broker override captured ({} B)", payload.len());
                        }
                    } else if topic == b"smol/config/ota_host" {
                        // #100 Stage 3 GLOBAL OTA-host override (no id) → cache under target 255 + gw_own.
                        // Twin of the global-net arm. Opaque bytes; the apply (main) RFC1918-validates.
                        if let Some(cache) = cfg_cache.as_deref_mut() {
                            let now = Instant::now().duration_since_epoch().as_millis();
                            cache.set(CFG_TARGET_ALL, CFG_KEY_OTA, payload, [0u8; 6], now);
                        }
                        gw_own.ota = Some(GwOwnCfg::val(payload));
                        log::info!(
                            "smol #100: global OTA-host override captured ({} B) — cached (255,O) + self",
                            payload.len()
                        );
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/config/ota_host") {
                        // #100 Stage 3 PER-NODE OTA-host override: twin of the per-node net arm. OTHER
                        // leaf → cache under key `O` for the ESP-NOW relay; OUR OWN id → gw_own.ota.
                        if leaf_id != node_id {
                            if let Some(cache) = cfg_cache.as_deref_mut() {
                                let now = Instant::now().duration_since_epoch().as_millis();
                                cache.set(leaf_id, CFG_KEY_OTA, payload, [0u8; 6], now);
                                log::info!(
                                    "smol #100: cached leaf id{} OTA-host override for relay ({} B)",
                                    leaf_id,
                                    payload.len()
                                );
                            }
                        } else {
                            gw_own.ota = Some(GwOwnCfg::val(payload));
                            log::info!("smol #100: gateway own OTA-host override captured ({} B)", payload.len());
                        }
                    } else if let Some(_leaf_id) = parse_leaf_config_topic(topic, b"/config/io") {
                        // #72 IO registry pin-map: twin of the custom/net arms. OTHER node →
                        // cache under key `G` for the ESP-NOW relay; OUR OWN id → gw_own.io for
                        // self-apply. Verbatim bytes; the node's `io::apply_wire` validates + binds
                        // (unknown type / reserved pin rejected, #46 clamp). Body is `io`-gated
                        // (the arm CONDITION matches the cast-arm precedent above — a feature's
                        // topic string in the always-compiled match, io-specific work cfg-gated).
                        #[cfg(feature = "io")]
                        {
                            let leaf_id = _leaf_id;
                            if leaf_id != node_id {
                                if let Some(cache) = cfg_cache.as_deref_mut() {
                                    let now = Instant::now().duration_since_epoch().as_millis();
                                    cache.set(leaf_id, CFG_KEY_IO, payload, [0u8; 6], now);
                                    log::info!(
                                        "smol #72: cached leaf id{} io-map for relay ({} B)",
                                        leaf_id,
                                        payload.len()
                                    );
                                }
                            } else {
                                gw_own.io = Some(GwOwnCfg::val(payload));
                                log::info!("smol #72: gateway own io-map captured ({} B)", payload.len());
                            }
                        }
                    } else if let Some(_leaf_id) = parse_leaf_config_topic(topic, b"/io/set") {
                        // #72 IO output states: twin of the config/io arm. OTHER node → cache under
                        // key `g` for the ESP-NOW relay; OUR OWN id → gw_own.io_set for self-apply.
                        // Verbatim bytes; `io::apply_set` drives the named OUTPUT slots (no-op on an
                        // unbound / input slot). Body `io`-gated (arm matches the cast-arm precedent).
                        #[cfg(feature = "io")]
                        {
                            let leaf_id = _leaf_id;
                            if leaf_id != node_id {
                                if let Some(cache) = cfg_cache.as_deref_mut() {
                                    let now = Instant::now().duration_since_epoch().as_millis();
                                    cache.set(leaf_id, CFG_KEY_IO_SET, payload, [0u8; 6], now);
                                    log::info!(
                                        "smol #72: cached leaf id{} io-set for relay ({} B)",
                                        leaf_id,
                                        payload.len()
                                    );
                                }
                            } else {
                                gw_own.io_set = Some(GwOwnCfg::val(payload));
                                log::info!("smol #72: gateway own io-set captured ({} B)", payload.len());
                            }
                        }
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/cmd/reset") {
                        // #52 remote reboot — a COMMAND on a TRANSIENT topic (retain:false), so we
                        // only see it when HA publishes DURING this session. NEVER cache it (a
                        // cached/rebroadcast reboot = a permanent ~10 s reboot-loop soft-brick):
                        // capture into `reset_req` for a ONE-SHOT relay after the burst. The topic
                        // IS the command — any payload (incl. empty) triggers. OWN id → self-reboot
                        // (routed through our CfgTracker below → the boot-debounced apply in main).
                        if leaf_id == node_id {
                            reset_req.set_own();
                            log::info!("smol #52: OWN reset command — self-reboot after burst");
                        } else {
                            reset_req.push_leaf(leaf_id);
                            log::info!("smol #52: leaf id{} reset command — one-shot relay queued", leaf_id);
                        }
                    } else if let Some(leaf_id) = parse_leaf_config_topic(topic, b"/cmd/scan") {
                        // #71 on-demand WiFi scan — a COMMAND on a TRANSIENT topic (retain:false),
                        // twin of the reset arm above. NEVER cached (a cached scan = periodic
                        // off-channel excursion, the #71 coexist hazard): capture into `scan_req`
                        // for a ONE-SHOT `<id>W` relay after the burst. The topic IS the command
                        // (any payload triggers). OWN id → self-scan (routed through our CfgTracker
                        // → main's take_cfg_offer(W) → run_scan → publish smol/<id>/scan).
                        if leaf_id == node_id {
                            scan_req.set_own();
                            log::info!("smol #71: OWN scan command — self-scan after burst");
                        } else {
                            scan_req.push_leaf(leaf_id);
                            log::info!("smol #71: leaf id{} scan command — one-shot relay queued", leaf_id);
                        }
                    } else if let Some(target) = parse_leaf_config_topic(topic, b"/notify") {
                        // #197 herald toast — a COMMAND on a TRANSIENT topic (retain:false), twin of
                        // reset/scan but the PAYLOAD IS the message (`[~<dur>]<msg>`). NEVER cached (a
                        // cached toast re-shows on every boot). Capture into `notify_req` for a
                        // one-shot `<id>M` relay after the burst. `target` may be our own id (self-
                        // toast) or `CFG_TARGET_ALL`=255 (fleet: self + relay to all leaves); the
                        // own/leaf routing is decided in `NotifyReq::set`.
                        notify_req.set(target, node_id, payload);
                        log::info!("smol #197: notify target{} captured ({} B)", target, payload.len());
                    } else if let Some(leaf_id) = parse_leaf_install_topic(topic) {
                        // #40 (§B3): a wildcard-delivered leaf OTA install command. On a
                        // GATEWAY flush (cfg_cache = Some), an `INSTALL` for a leaf id ≠ self
                        // arms a mesh-OTA relay to that leaf (paired with `raw_staged` after
                        // the drain). PANIC-FREE exact byte compare (untrusted retained). NOTE:
                        // the retained cmd is CLEARED only AFTER a successful pair (below), NOT
                        // here — else an install drained in a session with no staged image
                        // (a drain-timing miss) would be consumed+lost without ever arming.
                        if leaf_id != node_id && cfg_cache.is_some() && payload == b"INSTALL" {
                            // Surface this leaf's install (last-wins among concurrent retained
                            // installs). Round-robin fairness across >1 leaf was REVERTED out of
                            // this critical path (it rotated the surfaced leaf each burst, halving
                            // the audible leaf's service rate → slow-arm); it rides the #68 pass.
                            pending_leaf = Some(leaf_id);
                            *leaf_install_seen = true; // #40 #1: install-SEEN (pre-arm) → gateway suppresses its own self-OTA
                            // #111: record it in the armed set (deduped) for the version-flip cleanup.
                            if armed_n < armed_installs.len() && !armed_installs[..armed_n].contains(&leaf_id) {
                                armed_installs[armed_n] = leaf_id;
                                armed_n += 1;
                            }
                            log::info!("smol #40: leaf id{} OTA install command received", leaf_id);
                        }
                    }
                    // #101: a QoS1 command (cmd/reset / cmd/scan) carries a packet id → PUBACK it
                    // below (after the acc compaction) so the broker drops the one-shot command.
                    (consumed, packet_id)
                }
                Some((_, consumed)) => (consumed, None),
            };
            // #40 QUIET-PERIOD: a packet was parsed (the `None` arm broke above) → reset the
            // quiet timer so an in-flight retained burst keeps the drain alive.
            last_msg = Instant::now();
            acc.copy_within(consumed..acc_len, 0);
            acc_len -= consumed;
            // #101: PUBACK a delivered QoS1 command so the broker drops it from our (now persistent)
            // session — else it redelivers on every reconnect → reboot loop (the soft-brick the
            // retain:false choice avoided). Sent AFTER the compaction so the `acc` borrow is
            // released; reuses the same pkt/tcp_send/deadline/tick handles as the SUBSCRIBEs above.
            // ACK-THEN-ACT egress guarantee (the crux): this PUBACK is pushed to the wire HERE
            // (tcp_send + this loop's iface.poll), and the reset never fires in-handler — the only
            // software_reset() is in main, AFTER flush_telemetry returns, i.e. AFTER the GRACEFUL
            // DISCONNECT + `socket.close()` below (smoltcp close() = FIN with the TX buffer DRAINED,
            // NOT abort()/RST that would discard a still-buffered PUBACK). Even an operator
            // long-press abort BREAKS to that same clean DISCONNECT. So the ack always egresses
            // before the post-flush reboot → the redelivery loop physically cannot occur.
            if let Some(pid) = puback_id {
                if let Some(n) = crate::net::mqtt::encode_puback(&mut pkt, pid) {
                    let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
                }
            }
        }
        // #40 QUIET-PERIOD break: exit once the 3 downlink flags are in AND no new packet has
        // arrived for DOWNLINK_SETTLE. The retained backlog (staged/install/cfg) arrives as a
        // contiguous SUBACK burst, so a quiet gap means it's fully drained — order-independent,
        // unlike the old fixed window that truncated a late-arriving OTA topic. If batt/grid/mc
        // never all arrive (e.g. absent MC at boot), fall through to the `deadline` break — which
        // still drains ota/config during the wait (the original boot behaviour).
        if got_batt && got_grid && got_mc && Instant::now() >= last_msg + DOWNLINK_SETTLE {
            break;
        }
        if Instant::now() > deadline {
            log::info!("smol: MQTT downlink(s) not all received in budget (keeping cache)");
            break;
        }
    }

    // #204 2a: crown dead-downstream detector (measurement only). Record whether this burst
    // received ANY of its own retained downstream (MC/batt/grid). got_mc is the primary signal —
    // the crown always retains its OWN MC, so a healthy crown gets it back on every flush; a
    // downstream-deaf crown gets nothing. batt/grid strengthen confidence but aren't required. The
    // caller (flush_telemetry) turns a CONNECTED-but-downstream-dry gateway flush into a
    // `crown_deaf_streak` tick. ⚠️ #204 partial-heal caveat: these are small retained TCP frames,
    // so a STREAK (not one-shot) guards a lucky small-frame while bulk stays dead (rung-2 = bulk probe).
    elect.downstream_seen = got_mc || got_batt || got_grid;

    // #40 ARMDIAG: snapshot whether THIS flush caught an install (before the diag block below
    // may null `pending_leaf`) — dumped to `smol/<gw>/ota/armdiag` after the arm, so one
    // reflash shows EXACTLY which arm-chain link is null (headless arm trace).
    let install_caught = pending_leaf;

    // #40 DIAG + clear/retry (from the PRIOR attempt, recorded by `main` after the relay):
    // publish the phase to retained `smol/<leaf>/ota/diag` (headless observability — the
    // mesh-only leaf has no serial), then either CLEAR the retained install (terminal phase
    // = the leaf installed/rolled-back, or the transient-retry cap was hit) or LEAVE it
    // retained to retry. On a clear, also null `pending_leaf` for THIS flush so we don't
    // re-arm a just-finished leaf. Runs BEFORE the arm below. Consumed after publish.
    if let Some((lid, phase, clear, retry, src)) = *leaf_diag {
        let mut dtopic = MqttScratch::new();
        let _ = write!(dtopic, "smol/{}/ota/diag", lid);
        // #134: surface the consecutive-failure count in the retained payload ("fetch-failed
        // retry=3") so a stuck fetch is VISIBLE headlessly instead of silently burning the order.
        // retry == 0 (a terminal / first attempt) → just the bare phase, unchanged from before.
        let mut dpayload = MqttScratch::new();
        if retry > 0 {
            let _ = write!(dpayload, "{} retry={}", phase, retry);
        } else {
            let _ = write!(dpayload, "{}", phase);
        }
        // #237 (spec §8.1 item 8): append the serve SOURCE — `src=gw` (the crown WiFi-fetched or
        // fell back to it) vs `src=id<n>` (a peer HOLDER served it over ESP-NOW, zero bulk fetch).
        // That distinction is the metric proving peer-sourcing actually saved a fetch.
        if src == 0 {
            let _ = write!(dpayload, " src=gw");
        } else {
            let _ = write!(dpayload, " src=id{}", src);
        }
        if let Some(n) =
            crate::net::mqtt::encode_publish(&mut pkt, dtopic.as_bytes(), dpayload.as_bytes(), true)
        {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        log::info!("smol #40: published smol/{}/ota/diag = {} retry={} (clear={})", lid, phase, retry, clear);
        if clear {
            let mut itopic = MqttScratch::new();
            let _ = write!(itopic, "smol/{}/ota/install", lid);
            if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, itopic.as_bytes(), b"", true) {
                let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
            }
            if pending_leaf == Some(lid) {
                pending_leaf = None; // don't re-arm a leaf we just consumed
            }
        }
        *leaf_diag = None; // consumed — published once
    }

    // #139-followup: publish this node's OWN failed-self-fetch record to retained
    // `smol/<id>/ota/diag` (#135 armdiag pattern). Release images are serial-silent, so a self-OTA
    // that dies mid-download is otherwise INVISIBLE on the fleet — the blindness that turned
    // tonight's mid-body deaths into a three-hour diagnosis. `chunk=k/n` = how far the download got
    // (0/0 ⇒ died before the download: assoc/DHCP/slot); `retry`/`stall` = transfer trouble.
    // Consumed after publish (set None) so it isn't re-emitted every flush.
    if let Some((k, n, r, s, w)) = *ota_self_fail {
        let mut dtopic = MqttScratch::new();
        let _ = write!(dtopic, "smol/{}/ota/diag", node_id);
        let mut dval = MqttScratch::new();
        // #147: `at=<label>` names the exact stage that died (handshake / recv / verify / …) so a
        // failure is self-describing on the wire — release images are serial-silent.
        let _ = write!(
            dval,
            "self-fetch-failed chunk={}/{} retry={} stall={} at={}",
            k, n, r, s, ota_fail::label(w)
        );
        if let Some(np) =
            crate::net::mqtt::encode_publish(&mut pkt, dtopic.as_bytes(), dval.as_bytes(), true)
        {
            let _ = tcp_send(sock, &pkt[..np], deadline, tick).await;
        }
        log::info!(
            "smol #139/#147: published smol/{}/ota/diag = self-fetch-failed chunk={}/{} retry={} stall={} at={}",
            node_id, k, n, r, s, ota_fail::label(w)
        );
        *ota_self_fail = None; // consumed — published once
    }

    // #111: CROWN-PORTABLE install cleanup — clear a leaf's retained `ota/install` once its FRESH
    // STAT confirms the version-flip (reported build >= the staged build). This is the SUCCESS
    // clear that survives a crown handover: the old design cleared only on the RELAY outcome
    // (`record_leaf_ota`, in-RAM, dies with the gateway tenure), so an install caught by one crown
    // and completed under another was never cleared here — it re-armed forever OR (worse, paired
    // with the eager self-clear) evaporated. Now ANY crown that sees the flip clears it. The
    // freshness gate (`entry_fresh`) IS the "seen a STAT since staging" guard: a stale/absent STAT
    // → unknown build → left retained (unknown != completed). A fresh-but-old STAT has build <
    // staged → also left (not flipped yet). Only armed ids (seen via the wildcard this burst) are
    // considered, ≤1 clear/burst (extras re-clear next burst). `record_leaf_ota`'s retry-cap /
    // rolled-back clear stays as the DOOMED-install backstop (a rollback never version-flips).
    if let (Some(sc), Some(staged)) = (stat_cache, *staged_raw) {
        let now_ms = Instant::now().duration_since_epoch().as_millis();
        'flip: for i in 0..sc.count() {
            let Some((lid, val)) = sc.entry_fresh(i, now_ms, STAT_FRESH_MS) else {
                continue;
            };
            if lid == node_id || !armed_installs[..armed_n].contains(&lid) {
                continue;
            }
            // Build = the last '|'-segment of the STAT value (mirrors `ota_mesh::stat_build`,
            // inlined so this wifi-tier path carries no espnow-only dependency).
            let flipped = core::str::from_utf8(val)
                .ok()
                .and_then(|s| s.rsplit('|').next())
                .and_then(|b| b.parse::<u32>().ok())
                .is_some_and(|b| b >= staged.build);
            if flipped {
                let mut itopic = MqttScratch::new();
                let _ = write!(itopic, "smol/{}/ota/install", lid);
                if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, itopic.as_bytes(), b"", true) {
                    let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
                }
                log::info!(
                    "smol #111: leaf id{} version-flipped (>= staged {}) — cleared retained install",
                    lid, staged.build
                );
                if pending_leaf == Some(lid) {
                    pending_leaf = None; // don't re-arm a leaf that already completed
                }
                // #329 B1: this same edge also BOUNDS `leaf_ota_pending`. Today that latch is
                // cleared in exactly one place — `record_leaf_ota` under `if clear`
                // (mode.rs:4257) — and a POST-HANDOFF transient (`RelayFailed`/`Timeout` with
                // `reached_leaf()==true`) deliberately sets `clear=false`, because the RETAINED
                // ORDER must survive for a retry. That is right for the order and wrong for the
                // suppression: one bool is doing two jobs whose lifetimes differ, so a single
                // failed relay outcome can hold the crown's OWN install for its entire tenure
                // even though the leaf installed perfectly. That is the id5 wedge in #329 — three
                // leaves updated, the crown refused its own order all night, and only a panic
                // reboot cleared it.
                //
                // WHY THIS IS SAFE WITHOUT A TIMEOUT, and the reason it is a proof rather than a
                // tuned constant: the predicate guarding this branch is "a leaf has REPORTED a
                // build >= the staged build, from a STAT fresher than STAT_FRESH_MS". A leaf that
                // is mid-OTA has not flipped — it is still running its OLD image and its STAT
                // still carries the OLD build (parsed above from the last '|' segment), so this
                // edge CANNOT fire inside the window the latch protects. It fires only after the
                // leaf has demonstrably finished. That is strictly stronger than "not mid-OTA",
                // so no live relay can be disrupted by it: there is no interval in which the
                // predicate is true and the protection is still needed.
                //
                // What the latch protects, for the record, is two ONE-flush windows: the #40 #1
                // see->arm race (mode.rs:5361) and the #3 terminal->next-flush gap
                // (mode.rs:5370). Neither wants an unbounded hold; the unboundedness was an
                // artefact, not a requirement.
                //
                // SCOPE: latch only. The retained order is already cleared just above by #111's
                // own rule, and `leaf_ota_mac` is left alone — that is relay-session state with a
                // different owner (`record_leaf_ota`), and re-homing a leaf is not this edge's
                // business.
                *leaf_flip_confirmed = true;
                break 'flip; // ≤1 clear/burst
            }
        }
    }

    // #3 RELAY RX-DIAG: publish the last relay attempt's RX evidence to retained
    // `smol/<leaf>/ota/relaydiag` (headless #3 disambiguation). rx=0 → gateway heard NOTHING
    // from the leaf (leaf offline / OTAD not landing); rx>0 & otan=0 → leaf alive but never
    // NAK'd this session; otan>0 & last_wb<total → chunk-loss stall. Consumed after publish.
    if let Some(d) = *leaf_relay_rx {
        let mut rtopic = MqttScratch::new();
        let _ = write!(rtopic, "smol/{}/ota/relaydiag", d.leaf_id);
        let mut rval = MqttScratch::new();
        // Gateway RX evidence + the leaf's own LDBG self-report. `leaf=none` ⇒ no LDBG captured
        // (old leaf fw / leaf off-air during the relay); else `H<heard>V<verdict>N<sent>`.
        // #397 STEP B2: `otam_to` is appended as its OWN key rather than widening `otam_tx=N/M`
        // into `N/M/T`. Additive keeps every existing consumer working — the HA control-room card
        // reads this topic, docs/protocol.md documents the format, and live-vs-repo drift is a
        // standing problem here, so a format CHANGE would need all three to move together for no
        // gain. The packet has room: this record is ~60 B against the ~490 B publish cap.
        let _ = write!(rval, "rx={} otan={} last_wb={}/{} otam_tx={}/{} otam_to={} settle={} leaf=",
            d.rx_any, d.otan_valid, d.last_wb, d.total, d.otam_tx, d.otam_ok, d.otam_to, d.settle);
        if d.leaf_verdict == 255 {
            let _ = write!(rval, "none");
        } else {
            let _ = write!(rval, "H{}V{}N{}ch{}", d.leaf_heard, d.leaf_verdict, d.leaf_sent, d.leaf_ch);
        }
        if let Some(n) =
            crate::net::mqtt::encode_publish(&mut pkt, rtopic.as_bytes(), rval.as_bytes(), true)
        {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        log::info!(
            "smol #3: relaydiag id{} rx={} otan={} last_wb={}/{} leafV={}",
            d.leaf_id, d.rx_any, d.otan_valid, d.last_wb, d.total, d.leaf_verdict
        );
        *leaf_relay_rx = None; // consumed — published once
    }

    // #40: ARM a pending leaf install by pairing it with the (persisted) staged image. Does
    // NOT clear the install here — the clear is OUTCOME-driven (the diag block above, once
    // `main` reports the relay result), so a mac-unknown / fetch-fail / relay-fail LEAVES the
    // install retained → the next flush retries (bounded by LEAF_OTA_MAX_RETRIES). `Announce`
    // is `Copy`, so the pair moves out cleanly.
    match (pending_leaf, *staged_raw) {
        // #465: REFUSE to relay an announce that states NO TARGET.
        //
        // `ota::gate` runs #349's pre-fetch suitability check only `if let Some(t) = a.target`. A
        // legacy `OTA|` line carries none, and that asymmetry is deliberate — "this staging did not
        // say" is not "suitable for anyone", so a board judging its OWN self-fetch falls back to the
        // post-download descriptor read and a new publisher can coexist with an un-rolled fleet.
        //
        // That reasoning does NOT survive being inherited by the relay path, and it was inherited
        // silently. For a self-fetch the board spends ITS OWN airtime and flash-write budget on an
        // image it will judge at finalize. For a relay the crown spends a DIFFERENT board's, on an
        // image the leaf is structurally unable to refuse until the whole thing has arrived. The
        // cost moved to a third party and the justification did not move with it.
        //
        // This is the measured incident, not a hypothetical: a v922 crown (pre-#349, so its
        // `staged_raw` was a target-less `OTA|` announce) relayed a 1,031,008 B C3 image at the S3
        // leaf id162, which could only refuse at the finalize descriptor read — a full megabyte of
        // ESP-NOW airtime, ×3 under `LEAF_OTA_MAX_RETRIES`.
        //
        // Refusing here RESTORES the leaf's pre-fetch veto by construction: the only announces we
        // relay are ones the leaf can judge before a single body byte moves.
        //
        // The install is deliberately NOT cleared. This is a property of the ANNOUNCE we currently
        // hold, not a verdict on the leaf — when `staged_raw` refreshes to an `OTA2|` line the next
        // flush arms normally. Clearing would turn a recoverable staleness into a lost install.
        (Some(leaf_id), Some(ann)) if ann.target.is_none() => {
            log::warn!(
                "smol #465: NOT relaying build {} to leaf id{} — the announce states no target, so the leaf could not refuse it until the whole image had arrived (legacy OTA| line; install left retained for a targeted staging)",
                ann.build,
                leaf_id
            );
        }
        // #465 defence in depth: an announce for a chip that is not even OURS has no business
        // being served onward. Near-tautological today — post-#464 a crown only sees its own
        // chip's staged line — which is exactly why it is worth asserting rather than assuming:
        // #464 is a property of the PUBLISHER, and this is the consumer that would pay for the
        // publisher changing. Unlike the arm above, this one cannot save the observed megabyte
        // (there the image WAS the crown's chip and the leaf's was different, which the crown
        // cannot know — see #510 rider 4 for the frame that would tell it).
        (Some(leaf_id), Some(ann))
            if ann.target.map(|t| t.chip) != Some(crate::net::target::SELF.chip) =>
        {
            log::warn!(
                "smol #465: NOT relaying build {} to leaf id{} — image targets chip {} but this crown is {}",
                ann.build,
                leaf_id,
                crate::net::target::chip_name(ann.target.map(|t| t.chip).unwrap_or(0)),
                crate::net::target::chip_name(crate::net::target::SELF.chip)
            );
        }
        (Some(leaf_id), Some(ann)) => {
            *leaf_ota = Some((leaf_id, ann));
            log::info!("smol #40: ARMED relay for leaf id{} (staged build {})", leaf_id, ann.build);
        }
        (Some(leaf_id), None) => {
            log::warn!(
                "smol #40: leaf id{} install pending but NO staged image known yet — leaving retained for the next flush to arm",
                leaf_id
            );
        }
        _ => {}
    }

    // #40 ARMDIAG — dump the arm-chain state EVERY gateway flush to retained
    // `smol/<gw>/ota/armdiag`, so ONE reflash shows exactly which link is null (the C3 gives
    // no serial). `install-caught` = an INSTALL for a leaf hit this flush; `staged_raw` = the
    // persisted staged build; `leaf_ota` = the pair armed. If install-caught=<id> +
    // staged_raw=<b> + leaf_ota=1 → armed (issue is downstream, in the relay). If
    // staged_raw=none → the persist path never wrote it. If install-caught=none → the wildcard
    // sub / arm never fired. Gateway-only (cfg_cache = Some).
    //
    // #329 F2 — the four fields above describe the LEAF-RELAY chain only, and that gap cost a
    // whole night: id5 refused its OWN install while relaying three leaf installs fine, and the
    // armdiag's `leaf_ota=0` was read as "no leaf pin held it" when the field says nothing of the
    // sort. `main`'s self-install gate is `!leaf_ota_pending && !leaf_installs_outstanding &&
    // take_install_request()` (main.rs:1224) and it short-circuits BEFORE the take — so a
    // suppressed order keeps its RAM arm, silently, while its retained topic is already gone
    // (cleared at catch by #111). Three theories were argued from the wire because none of the
    // three inputs to that gate were ON it. They are now, appended so existing readers are
    // unaffected:
    //   install_requested          — a retained INSTALL for THIS board was caught this flush
    //   leaf_ota_pending           — the sticky relay latch (mode.rs:4265 set / :4257 cleared)
    //   leaf_installs_outstanding  — a leaf install is still unresolved
    // Any `1` in the last two SUPPRESSES an own-install; `install_requested=1` with both `0`
    // means it will fire. Same bits, same meaning, as the sheddable `sog=` in the DIAG record —
    // but here in a small dedicated record that can never shed them.
    //
    // NB for parsers: `leaf_ota_pending=` has `leaf_ota` as a prefix, so match these fields
    // ANCHORED ON THE `=` (`leaf_ota=` vs `leaf_ota_pending=`), exactly as ota_verify.sh
    // anchors `tsrc=` against `src=`. Append-only: nothing above was renamed or reordered.
    if cfg_cache.is_some() {
        let mut adtopic = MqttScratch::new();
        let _ = write!(adtopic, "smol/{}/ota/armdiag", node_id);
        let mut adval = MqttScratch::new();
        let _ = write!(adval, "install-caught=");
        match install_caught {
            Some(x) => { let _ = write!(adval, "{}", x); }
            None => { let _ = write!(adval, "none"); }
        }
        let _ = write!(adval, " pending=");
        match pending_leaf {
            Some(x) => { let _ = write!(adval, "{}", x); }
            None => { let _ = write!(adval, "none"); }
        }
        let _ = write!(adval, " staged_raw=");
        match staged_raw.as_ref() {
            Some(a) => { let _ = write!(adval, "{}", a.build); }
            None => { let _ = write!(adval, "none"); }
        }
        let _ = write!(adval, " leaf_ota={}", if leaf_ota.is_some() { 1 } else { 0 });
        // #329 F2 gate bits. Worst case this whole record is ~130 B — well inside the 320-B
        // `MqttScratch` (which TRUNCATES SILENTLY when full, so the bound is load-bearing) and
        // inside the 512-B `MQTT_PKT_CAP` less framing and the 20-B topic. No shedding needed.
        let _ = write!(
            adval,
            " install_requested={} leaf_ota_pending={} leaf_installs_outstanding={}",
            *install_requested as u8,
            gate_latches & 1,
            (gate_latches >> 1) & 1
        );
        if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, adtopic.as_bytes(), adval.as_bytes(), true) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
    }

    // --- #23 single-gateway ELECTION with RUNTIME re-decision + stale-owner takeover ---
    // (Fixes oracle #1 dead-owner wedge + #2 split-brain: the decision here flows BACK to
    // the live role via `elect`, and a frozen `seq` lets a dead owner be taken over.)
    //
    // 1. Refresh the persistent staleness observation: a *changed* (owner,seq) resets the
    //    "first seen" clock (fresh liveness); an unchanged pair keeps it (staleness accrues).
    // 2. TWO election rules, selected by `elect.recovery`:
    //    * boot / gateway-flush (`recovery == false`): the ORIGINAL, hardware-validated
    //      lowest-id election — adopt a LIVE lower-id owner, else claim. UNCHANGED, so
    //      cold-start stays fast + #2 split-brain resolution stays as-verified.
    //    * #51 LEAF RECOVERY (`recovery == true`): WiFi-strength election — NEVER override a
    //      LIVE owner (sticky), and take over a DEAD owner only after this board's
    //      RSSI-weighted backoff, so the strongest-uplink survivor wins (node-id breaks
    //      ties). `channel` stays 0 (advisory; leaves discover it by scanning the HELLO).
    // NB: the "same owner we're waiting out" vs "a live owner to grace" distinction is now made
    // by `reset` (owner-changed OR seq-advanced this burst — see the alive branch + #114 churn
    // residual note), so no separate pre-observation snapshot of `seen_owner` is needed here.
    // #gateway-election LAYER 2 (regression fix): make `co_channel` AUTHORITATIVE at election time.
    // The BOOT election runs inside `burst_ntp` BEFORE `my_ap_channel` is refreshed (mode.rs seeds it
    // AFTER burst_ntp), so the boot resolver saw co_channel=FALSE and could never fire the co-channel
    // seize — the node deferred to the off-channel owner, then a happy leaf (ESP-NOW-locked to that
    // owner's channel, hearing its HELLO → owner-silence never accrues) never re-elected, so the
    // seize never ran again. Fix: we ARE associated in EVERY broker burst (boot/recovery/flush), so
    // read the LIVE AP channel here (`esp_wifi_sta_get_ap_info`) and recompute co_channel vs the
    // seeded mesh channel — and LOG it so the co-channel decision is visible on serial. espnow-only
    // (current_ap_info is espnow-gated); a wifi-only build keeps the caller's seed (no mesh/election).
    // RELIABILITY: `esp_wifi_sta_get_ap_info` can transiently return None / a 0 primary channel in the
    // first moments after association (the ~1/3 racy-seize cause). RETRY a bounded number of times
    // (polling the iface to let the association settle) for a NONZERO channel; and on a persistent
    // transient DON'T clobber co_channel to false — keep the caller's seed (recovery/flush seed it
    // accurately from my_ap_channel; boot falls back to the leaf-lock guard, which keeps re-electing).
    #[cfg(feature = "espnow")]
    if elect.mesh_channel != 0 {
        let mut ap_ch = 0u8;
        let mut ap_rssi = 0i8;
        for _ in 0..24 {
            if let Some((c, r, _)) = crate::net::current_ap_info() {
                if c != 0 {
                    ap_ch = c;
                    ap_rssi = r;
                    break;
                }
            }
            // #335 STEP T: pre-T this `iface.poll` was not draining sockets — the comment
            // says what it was for, and it was the only thing in this loop that let time
            // pass while the association settled. Deleting it (as the poll-before-recv
            // sites were deleted) would turn this into an unyielding hot spin that starves
            // `net_task` and never lets the AP info arrive. So it becomes an explicit
            // yield, which is what it always actually was.
            embassy_time::Timer::after(ABORT_POLL_SLICE).await;
        }
        if ap_ch != 0 {
            elect.co_channel = ap_ch == elect.mesh_channel;
            elect.co_channel_known = true;
            log::info!(
                "smol: #gateway-election AP ch={} rssi={} mesh_ch={} -> co_channel={}",
                ap_ch,
                ap_rssi,
                elect.mesh_channel,
                elect.co_channel
            );
        } else {
            log::info!(
                "smol: #gateway-election — AP channel unknown after retries (transient) — keeping co_channel={} (leaf-lock guard will re-elect)",
                elect.co_channel
            );
        }
    }
    let claim_seq: Option<u32> = match mc {
        Some((owner, mc_ch, seq)) => {
            // Refresh the staleness observation: a *changed* (owner,seq) resets the first-seen
            // clock. Same rule on BOTH paths — an ADVANCING seq is the authoritative
            // broker-liveness signal (a dead board can't publish), so it MUST reset "alive"
            // even in recovery. That's the split-brain guard: an owner we lost on the mesh
            // (HELLO) but is still flushing MC (seq climbing) is ALIVE → we adopt, never take
            // over. Recovery differs ONLY in the shorter `RECOVERY_STALE_MS` window (a frozen
            // seq is confidently dead sooner, because HELLO-silence already corroborates).
            let reset = owner != elect.seen_owner || seq != elect.seen_seq;
            if reset {
                elect.seen_ms = elect.now_ms;
            }
            elect.seen_owner = owner;
            elect.seen_seq = seq;
            // #gateway-election reliability: record the owner's MC channel so the caller knows whether
            // the (adopted/deferred) owner is off-channel — read only when !i_am_owner (leaf).
            elect.owner_channel = mc_ch;
            // #114 H3 (stale-self-reclaim fix): choose the dead-owner window by CORROBORATION.
            // `owner_never_heard` was introduced by H1 to mean "a forged/phantom retained MC no
            // board ever heard — take it over promptly". But it is ALSO true for EVERY freshly
            // booted (or freshly roamed) leaf in its first seconds of life: it hasn't had a chance
            // to hear the LIVE owner's HELLO yet. So a short window here let a just-booted board
            // seize the crown from a healthy, actively-flushing owner it simply hadn't heard —
            // the H3 sighting (`MC|<self>|0|seq+N` over a live foreign owner). The seq is the only
            // signal that disambiguates a phantom from a not-yet-heard live owner: a live gateway
            // flushes MC every <=RELAY_FLUSH_INTERVAL_MS (30s) so its seq advances (→ our anchor
            // resets → `alive`), while a phantom's seq is frozen forever. So require the CONSERVATIVE
            // MC_STALE_MS (90s = 3 missed flushes) freeze before taking over an owner we've NEVER
            // heard: a live owner provably bumps its seq ~3x inside that window and is adopted, and
            // only a genuinely-dead phantom survives to be taken over (still heals the H1 standoff,
            // just at 90s instead of 35s — election stability > speed). A HEARD-then-lost owner keeps
            // the fast RECOVERY_STALE_MS (35s): the owner-HELLO silence that opened this recovery is
            // independent corroboration of death, so no live board can be misjudged there.
            // #136: the HEARD-then-lost window is floored at the worst-case gap between a LIVE
            // owner's OBSERVED seq advances (`recovery_stale_floor_ms` = flush interval + a slow
            // flush bounded by RELAY_FLUSH_BUDGET, seeded by the caller). At today's 30 s flush that
            // lifts the effective window 35→45 s so a budget-edge re-assoc flush (seq merely delayed,
            // not frozen) can't cross it — the owner advances its seq and is adopted, never taken
            // over (#136 canary 1). A genuinely-dead owner's seq is frozen forever, so it is still
            // taken over at the window (#136 canary 2). Tracks #122 B1 automatically (at F=20 the
            // floor is 20+15=35, already covered). NEVER-heard keeps MC_STALE_MS (3×F, ≥ the floor).
            // #gateway-election LAYER 2: a never-heard owner is normally taken over only after the
            // CONSERVATIVE MC_STALE_MS (90 s = 3 missed flushes) so a live-but-unheard owner is never
            // misjudged. But a CO-CHANNEL board is the legitimate best gateway — when it can't hear
            // the named owner (ghost / off-channel incumbent it can't reach on ch6), it takes over on
            // the FASTER RECOVERY_STALE_MS window (still frozen-seq-gated: a live owner's advancing
            // seq resets `alive` and is adopted). Halves the "scanning for a dead owner" limbo.
            let stale_limit = if elect.recovery {
                if elect.owner_never_heard && !elect.co_channel {
                    MC_STALE_MS
                } else {
                    RECOVERY_STALE_MS.max(elect.recovery_stale_floor_ms)
                }
            } else {
                MC_STALE_MS
            };
            let alive = elect.now_ms.saturating_sub(elect.seen_ms) < stale_limit;
            // #gateway-election LAYER 2 OVERRIDE (the crown-migration fix): a CO-CHANNEL board seizes
            // an owner PROVEN off-channel (its retained MC `<ch>` is KNOWN and != the mesh channel)
            // IMMEDIATELY — an off-channel crown is the OTA-deaf WRONG gateway (the whole #204/#217
            // disease), so the better board must win + hold, not defer to it (the id5-was-ch1-crown
            // ghost). Bypasses the boot-defer + sticky-live-owner arms (it fires even against an
            // "alive" off-channel owner — that IS the intended preemption). Once it crowns it publishes
            // `MC|self|<mesh-ch>`, and no OTHER co-channel board preempts a co-channel owner → STABLE,
            // no flap. Guarded: only a co-channel board (`co_channel`) with a KNOWN mesh channel, only
            // a KNOWN-off-channel owner, never self. A live co-channel owner (MC `<ch> == mesh`) or an
            // unknown-channel owner (`mc_ch == 0`) is untouched → resolved by the normal arms below.
            let owner_off_channel = crate::net::election::seize_off_channel_owner(
                elect.co_channel,
                elect.mesh_channel,
                node_id,
                owner,
                mc_ch,
            );
            if owner_off_channel {
                log::info!(
                    "smol: #gateway-election LAYER 2 — co-channel (ch{}) SEIZING off-channel owner id{} (its ch{}) — crown migration",
                    elect.mesh_channel,
                    owner,
                    mc_ch
                );
                elect.owner_alive = false;
                elect.i_am_owner = true;
                elect.owner_id = node_id;
                Some(seq.wrapping_add(1))
            } else if crate::net::election::yield_to_co_channel_owner(
                elect.co_channel_known,
                elect.co_channel,
                elect.mesh_channel,
                node_id,
                owner,
                mc_ch,
                alive,
            ) {
                // #gateway-election LAYER 2 (symmetric YIELD — makes the seize STICK): an OFF-channel
                // board ADOPTS a LIVE co-channel owner (MC <ch> == mesh) regardless of id, instead of
                // re-claiming via the lowest-id rule below. Without this a LOWER-id off-channel crown
                // (id5) would re-take the crown from the co-channel board (id7) every flush → endless
                // flap; with it the off-channel crown yields and the co-channel seize converges stable.
                log::info!(
                    "smol: #gateway-election LAYER 2 — off-channel YIELDING to co-channel owner id{} (its ch{}, mesh ch{})",
                    owner,
                    mc_ch,
                    elect.mesh_channel
                );
                elect.owner_alive = true;
                elect.i_am_owner = false;
                elect.owner_id = owner;
                None
            } else if elect.boot && owner != node_id {
                // #51 return-flap fix: a FRESH-booting board never displaces a DIFFERENT owner
                // already in the retained MC. Come up as a leaf and defer — leaf-scan locks a
                // LIVE owner's HELLO in seconds (no re-claim bounce), and the recovery election
                // takes over a genuinely DEAD one after its window. (At boot we have only ONE
                // MC sample so we can't tell live from dead here; deferring lets the fast HELLO
                // path decide. The COMMON cold-boot has no delay: the prior gateway reads
                // owner==self below and re-claims its own record immediately; only peers defer.)
                elect.owner_alive = alive;
                elect.i_am_owner = false;
                elect.owner_id = owner;
                None
            } else if !elect.recovery {
                elect.owner_alive = alive;
                // BOOT (empty/own MC) / gateway-flush — original lowest-id rule (as verified).
                if owner < node_id && alive {
                    elect.i_am_owner = false;
                    elect.owner_id = owner;
                    None
                } else {
                    // id >= mine, or a STALE (dead) lower-id owner → claim / take over.
                    elect.i_am_owner = true;
                    elect.owner_id = node_id;
                    Some(seq.wrapping_add(1))
                }
            } else if owner == node_id {
                // #51 recovery: our own retained record → hold ownership.
                elect.owner_alive = false;
                elect.i_am_owner = true;
                elect.owner_id = node_id;
                Some(seq.wrapping_add(1))
            } else if alive {
                // #51 recovery: a LIVE owner (any id) is sticky — never override it. This is
                // what makes the strongest board, once it claims, stay owner as the weaker
                // survivors observe its fresh MC and adopt it.
                //
                // #114 churn residual (issue #122, item 2): `owner_alive` grace-resets the caller's
                // owner-silence clock (mode.rs). It was `owner != lost_owner` (a DIFFERENT owner
                // only), so a leaf re-adopting the SAME live owner NEVER reset the clock → it
                // re-elected every REELECT_RETRY_MS forever, and each recovery burst re-associates
                // OFF the ESP-NOW channel, starving its own HELLO lock (owner_hello_seen stays
                // false) — the perpetual recovery-burst churn. Fix: reset on FRESH liveness
                // evidence = `reset` (a DIFFERENT owner — a successor to follow — OR the SAME owner
                // whose seq ADVANCED this burst, i.e. it published a new MC since our last read →
                // provably alive NOW). Each genuine seq advance pauses the redundant bursts, giving
                // the leaf on-channel time to lock the owner's HELLO, which then ends recovery.
                //
                // NO liveness blind spot — this SUPERSEDES the old "first-burst baseline" worry:
                // `owner_alive`/`last_owner_heard_ms` gates only WHEN recovery bursts FIRE, NOT the
                // takeover ANCHOR. The takeover window is measured from `seen_ms`, which the `reset`
                // arm above sets INDEPENDENTLY of `owner_alive`. So a genuinely-dead owner (seq
                // frozen ⇒ reset=false after at most ONE first-burst catch-up) still accrues to
                // takeover on `seen_ms` and is taken over on schedule; a same-owner reset only ever
                // pauses bursts by < REELECT_SILENCE_MS (15s) — far inside the stale window — so it
                // has ZERO net effect on failover timing. A live owner (seq advancing) is correctly
                // never taken over. The dead-but-inside-backoff path (the `else` arm) still sets
                // owner_alive=false, so a deferred takeover keeps firing on cadence, unchanged.
                elect.owner_alive = reset;
                elect.i_am_owner = false;
                elect.owner_id = owner;
                None
            } else {
                // #51 recovery: owner is DEAD (its seq stayed frozen past `stale_limit` — 35s if
                // we HEARD-then-lost it, 90s if we NEVER heard it; see the H3 note above). Take
                // over once past that window PLUS our stagger backoff — the best survivor crosses
                // first; the others read its fresh MC and adopt it.
                elect.owner_alive = false;
                // #114 H1: a dead owner this leaf NEVER heard a HELLO from is a forged / phantom
                // retained MC (the standoff) confirmed dead by the conservative 90s freeze above —
                // there is no live board to RSSI-stagger against, so use a small id-only tiebreak
                // (lowest id first) rather than the RSSI ladder. A heard-then-died owner keeps the
                // RSSI-weighted stagger (pick the best survivor).
                let backoff = if elect.owner_never_heard {
                    (node_id as u64) * 200
                } else {
                    // #gateway-election: the dead-owner takeover stagger is now the CONFIGURABLE
                    // best-gateway fitness backoff (co-channel-dominant by default) — so the
                    // best-gateway survivor (co-channel > strong-RSSI > NTP > uptime) claims the
                    // vacated crown FIRST and weaker survivors adopt its fresh MC. `Legacy` restores
                    // the historical RSSI-only stagger byte-for-byte.
                    match elect.elect_cfg {
                        crate::net::election::ElectConfig::BestGateway(w) => {
                            crate::net::election::elect_backoff_ms(&elect.fitness_inputs(), &w, node_id)
                        }
                        crate::net::election::ElectConfig::Legacy => {
                            crate::net::election::legacy_recovery_backoff_ms(elect.my_rssi, node_id)
                        }
                    }
                };
                // #114 H3: gate on `stale_limit` (not a hardcoded RECOVERY_STALE_MS) so the
                // never-heard takeover honours the SAME conservative 90s window used for `alive`
                // above — otherwise a never-heard owner could re-enter here and claim at 35s.
                if elect.now_ms.saturating_sub(elect.seen_ms)
                    >= stale_limit.saturating_add(backoff)
                {
                    elect.i_am_owner = true;
                    elect.owner_id = node_id;
                    Some(seq.wrapping_add(1))
                } else {
                    // Dead, but still inside OUR backoff → defer so a stronger board claims
                    // first. owner_alive already false → caller keeps the silence anchor.
                    elect.i_am_owner = false;
                    elect.owner_id = owner;
                    None
                }
            }
        }
        None => {
            // Empty/absent/unparseable topic → the crown is VACANT.
            elect.owner_alive = false;
            // #gateway-election: best-gateway DEFERS an empty-slot claim until this board's uptime
            // clears its fitness backoff, so a co-channel board (short/zero backoff) crowns FIRST at
            // cold boot and a weaker board re-reads its now-populated MC next burst and ADOPTS it —
            // no #204/#217 shed cycle needed to migrate off a bad crown. STATELESS (uptime = now_ms);
            // BOUNDED (MAX_ELECT_TIERS ⇒ ≤30 s) so a SOLE board still claims → never crownless. A
            // long-lived board (high uptime) has a tiny backoff, so a running gateway re-claims a
            // freshly-cleared MC without delay (the defer self-limits to boot-fresh boards). `Legacy`
            // claims immediately (the historical fast cold-start).
            // FAIL-OPEN: only defer once our AP channel is KNOWN (co_channel is trustworthy) — a
            // pre-scan boot board claims immediately (fast cold-start, #155-style fail-open).
            let defer = elect.co_channel_known
                && match elect.elect_cfg {
                    crate::net::election::ElectConfig::BestGateway(w) => {
                        elect.now_ms
                            < crate::net::election::elect_backoff_ms(
                                &elect.fitness_inputs(),
                                &w,
                                node_id,
                            )
                    }
                    crate::net::election::ElectConfig::Legacy => false,
                };
            if defer {
                // Stay leaf this burst; owner_id == node_id (no foreign owner) → leaf-reelect retries
                // on cadence until we claim (uptime clears backoff) or adopt a board that crowned.
                elect.i_am_owner = false;
                log::info!(
                    "smol: best-gateway — deferring empty-MC claim (uptime {} ms < backoff, co_channel={})",
                    elect.now_ms,
                    elect.co_channel
                );
                None
            } else {
                elect.i_am_owner = true;
                elect.owner_id = node_id;
                Some(1)
            }
        }
    };
    // #146 CLAIM guard: a board that abdicated on sustained flush failure (its WiFi uplink is
    // PROVEN unable to complete a broker flush) must participate as LEAF ONLY — it may adopt an
    // owner but must never (re)claim the crown, not even its own stale retained `MC`. Suppress the
    // claim HERE, before any MC publish, so the retained record is left to FREEZE and the H1/H2
    // takeover machinery elects a flush-capable board off that frozen seq. `i_am_owner == true`
    // iff `claim_seq.is_some()` on every arm above, so clearing it here is exactly the claim set.
    // Composes with #137: a live, actively-FLUSHING owner is never latched (its flushes succeed →
    // the latch is clear), so this is a no-op for a healthy fleet — zero behavior change.
    let claim_seq = if elect.flush_incapable {
        if claim_seq.is_some() {
            elect.i_am_owner = false;
            log::warn!(
                "smol: #146 election — flush-incapable, refusing to claim (leaf-only until a flush succeeds)"
            );
        }
        None
    } else {
        claim_seq
    };
    // #155 channel-drag OPERATOR LEVER: honor the retained `smol/mesh/channel_hint`. The mesh
    // channel is PHYSICALLY the crown's AP channel (coexist single-radio), so a hint can only steer
    // WHICH board holds the crown: a candidate whose OWN channel is KNOWN (non-zero) and != the
    // hint must not claim, so the (re)election converges onto a board already on the hinted channel
    // and the fleet stops being dragged onto a weak AP. Same claim-guard SHAPE as #146 above —
    // suppress the claim HERE, before the MC publish, so the retained record is left to freeze and
    // a hinted-channel board takes over off that frozen seq. `hint_blocked` tells the caller
    // (mode.rs flush) to go HELLO-silent on a hint-driven yield so a SITTING crown vacates promptly.
    // FAIL-OPEN on an unknown own-channel (`my_channel == 0`): a not-yet-learned board claims as
    // before (never a crownless mesh while a channel is still being learned). No hint ⇒ no-op.
    let claim_seq = match (claim_seq, elect.channel_hint) {
        (Some(_), Some(h)) if elect.my_channel != 0 && elect.my_channel != h => {
            elect.i_am_owner = false;
            elect.hint_blocked = true;
            log::info!(
                "smol: #155 channel_hint ch{} != my ch{} — yielding crown (leaf until on-hint)",
                h,
                elect.my_channel
            );
            None
        }
        (cs, _) => cs,
    };
    // #gateway-election LAYER 2: a CO-CHANNEL crown MUST advertise the MESH channel in its MC
    // <ch> (not the possibly-still-0 learned ESP-NOW channel), so an OFF-channel board recognizes
    // it as co-channel and YIELDS (yield_to_co_channel_owner) instead of re-claiming via lowest-id
    // — THAT is what makes the seize STICK (id5 yields to id7 → no flap). A non-co-channel
    // claimant keeps its real learned channel (#29 unchanged when co_channel is false/unknown).
    //
    // #403 — AN UNKNOWN CHANNEL IS NOT A CHANNEL. `my_channel` is legitimately 0 until a frame's
    // rx_control is learned (:249), and #155's claim gate FAILS OPEN on that 0 by design, so a
    // board that reboots off the panic path can become crown before it knows its channel and then
    // announce `MC|<id>|0|<seq>` as fact. Measured consequence, not theory: every leaf whose only
    // MQTT path is crown relay was stranded for 4 h (#403). The `!= 0` guard already existed on the
    // `mesh_channel` branch and was simply absent from its sibling.
    //
    // The guard is a TYPE, at the COMPUTATION, and both of those are deliberate:
    //   * at the computation, because there are TWO publish sites (this claim and #114 H2's
    //     re-assert below) reading this one binding — a `!= 0` at one site leaves the other live,
    //     which would reproduce this issue's own shape inside the fix for it;
    //   * a type rather than an `if`, because STEP T (#335) rewrites this ~2,000-line function
    //     wholesale. A type constraint survives a rewrite — T's new code must CONSTRUCT the value
    //     and the constructor refuses 0 — whereas one lost `!= 0` among 2,000 rewritten lines is
    //     exactly what no reviewer catches. `tools/check_elect_send_path.py`'s MC-PUBLISH-SITES arm
    //     holds the structural half.
    // #155's cold-start fail-open (:4681) is untouched ON PURPOSE: a board may still CLAIM without
    // a learned channel; it may no longer ANNOUNCE that unknown channel as the fleet's rendezvous.
    let pub_ch = core::num::NonZeroU8::new(if elect.co_channel && elect.mesh_channel != 0 {
        elect.mesh_channel
    } else {
        elect.my_channel
    });
    if claim_seq.is_some() && pub_ch.is_none() {
        // #403 reuses #51 A2's DISPOSITION (below) — not a provable owner ⇒ stay leaf, retry next
        // burst — but NOT its message. A2 says "MC publish FAILED", which here would be false: we
        // did not fail to publish, we DECLINED to, and an operator reading a publish failure hunts
        // a broker/uplink fault that does not exist. Its own words also make the precondition
        // WITNESSABLE for the first time: #403's trigger (a panic-path reboot that claims before
        // learning a channel) is otherwise unobservable from outside, so "does this still happen?"
        // had no instrument that could answer it.
        elect.i_am_owner = false;
        log::warn!("smol #403: channel unknown (my_ch=0) — declining MC announce, staying leaf");
    }
    if let (Some(newseq), Some(pub_ch)) = (claim_seq, pub_ch) {
        // Record my own ownership locally so my seq counts as "fresh" next read, then
        // publish the retained record (the liveness heartbeat other boards watch).
        elect.seen_owner = node_id;
        elect.seen_seq = newseq;
        elect.seen_ms = elect.now_ms;
        let mut mcp = MqttScratch::new();
        let _ = write!(mcp, "MC|{}|{}|{}", node_id, pub_ch, newseq); // #29/#gateway-election: co-channel crown advertises mesh ch
        // #51 A2 — CLAIM-AFTER-PUBLISH: only actually hold ownership if the retained MC
        // write reached the broker (proof our uplink is alive). If the publish fails, we
        // are NOT a valid owner — revert to leaf so ownership can't land on a board whose
        // broker link just died (prevents a dead-uplink board re-pinning the mesh).
        let published = match crate::net::mqtt::encode_publish(
            &mut pkt,
            MESH_CHANNEL_TOPIC,
            mcp.as_bytes(),
            true,
        ) {
            Some(n) => tcp_send(sock, &pkt[..n], deadline, tick).await,
            None => false,
        };
        if !published {
            elect.i_am_owner = false; // couldn't prove uplink → stay leaf, retry next burst
            log::warn!("smol: mesh election — MC publish FAILED, not claiming ownership");
        }
        // #114 H2: seq-claim RACE tie-break. Two candidates that hit an EMPTY MC simultaneously both
        // claim seq=1 (last-write-wins on the broker) and both would burst as gateway — a split-brain
        // that today only reconverges via the lowest-id flush resolver (~1–2 flushes). After OUR claim
        // publish, briefly re-read the retained MC: a DIFFERENT owner appearing means a concurrent
        // claim landed → resolve DETERMINISTICALLY by lowest id (the HIGHER id always YIELDS; a lower
        // id re-asserts seq+1 so the retained record names it). Bounded (≤400 ms, tick-abortable) +
        // FAIL-SAFE: a timeout / parse-miss keeps our original verdict (never a regression), and we
        // never yield to — nor claim over — an owner we haven't out-ranked by id.
        if elect.i_am_owner && published {
            let reread_deadline = Instant::now() + Duration::from_millis(400);
            let mut competitor: Option<(u8, u8, u32)> = None;
            while Instant::now() < reread_deadline {
                if tick() {
                    break;
                }
                recv_into(sock, &mut acc[..], &mut acc_len).await;
                loop {
                    match crate::net::mqtt::parse_packet(&acc[..acc_len]) {
                        Some((crate::net::mqtt::Incoming::Publish { topic, payload, .. }, consumed)) => {
                            if topic == MESH_CHANNEL_TOPIC {
                                if let Some(mc2) = parse_mesh_channel(payload) {
                                    competitor = Some(mc2);
                                }
                            }
                            acc.copy_within(consumed..acc_len, 0);
                            acc_len -= consumed;
                        }
                        Some((_, consumed)) => {
                            acc.copy_within(consumed..acc_len, 0);
                            acc_len -= consumed;
                        }
                        None => break,
                    }
                }
                // Stop as soon as we've seen a competing owner (a concurrent claim landed).
                if competitor.map(|(o, _, _)| o != node_id).unwrap_or(false) {
                    break;
                }
            }
            if let Some((owner2, _ch2, seq2)) = competitor {
                if owner2 > node_id {
                    // A HIGHER id overwrote our claim, but we out-rank it → re-assert with seq+1 so
                    // the retained record names us (the lowest); it yields when it re-reads.
                    let reseq = seq2.wrapping_add(1);
                    let mut mcp2 = MqttScratch::new();
                    let _ = write!(mcp2, "MC|{}|{}|{}", node_id, pub_ch, reseq); // #gateway-election: co-channel crown advertises mesh ch
                    if let Some(n) =
                        crate::net::mqtt::encode_publish(&mut pkt, MESH_CHANNEL_TOPIC, mcp2.as_bytes(), true)
                    {
                        if tcp_send(sock, &pkt[..n], deadline, tick).await {
                            elect.seen_seq = reseq;
                            log::info!("smol: #114 H2 — re-asserted claim over higher-id {} (seq {})", owner2, reseq);
                        }
                    }
                } else if owner2 < node_id {
                    // A LOWER id also claimed and holds the slot → YIELD (no duplicate gateway).
                    elect.i_am_owner = false;
                    elect.owner_id = owner2;
                    elect.seen_owner = owner2;
                    elect.seen_seq = seq2;
                    elect.seen_ms = elect.now_ms;
                    log::info!("smol: #114 H2 — yielding to lower-id owner {} (claim race)", owner2);
                }
            }
        }
    }
    log::info!(
        "smol: mesh election -> {} (owner id{}, seen seq {})",
        if elect.i_am_owner { "OWNER/gateway" } else { "leaf" },
        elect.owner_id,
        elect.seen_seq
    );

    // #76 RETAINED-PEERS GHOST FIX (also closes the #68 retained-peers-cleanup item): the peers
    // publish above (retained `smol/<id>/peers`) only fires while this board is the OWNER. When it
    // DEMOTES to leaf it stops flushing, so its last `PEERS|G|…` persists on the broker forever as
    // a GHOST → observability shows a phantom extra gateway. This was the bulk of the #40-sweep
    // "election split-brain" (#76): the all-three-PEERS|G was largely these stale retained records,
    // not a live triple-claim (the election itself reconverged to a single owner post-bounce). So
    // the moment the election says we are NOT the owner, CLEAR our retained peers with an empty
    // payload (the board is still connected here — same free window the HA block below uses).
    // Idempotent: a steady leaf just re-clears an already-empty topic. Same retained-hygiene class
    // as F6 / stat_cache / armdiag — a demoted role must not leave a live-looking retained trace.
    if !elect.i_am_owner {
        let mut ptopic = MqttScratch::new();
        let _ = write!(ptopic, "smol/{}/peers", node_id);
        if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, ptopic.as_bytes(), b"", true) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
    }

    // --- #33 HA Update entity: self-publish retained discovery + state, clear the cmd ---
    // The board is still connected here (free). `installed_version` = our BUILD_NUMBER;
    // `latest_version` = the gated announce's build if one is present (`ota_offer`), else
    // our own build (= up-to-date). `title` carries the sigil forge name. `in_progress`
    // is true iff we just accepted an install this session (fetch fires right after).
    {
        let installed = crate::ota::BUILD_NUMBER;
        let latest = match ota_offer.as_ref() {
            Some(a) => a.build,
            None => installed,
        };
        // Discovery config (retained) — bound to the SAME device as telemetry via
        // identifiers:["smol<id>"], so Update lands on the existing device card.
        let mut dtopic = MqttScratch::new();
        let _ = write!(dtopic, "homeassistant/update/smol{}/config", node_id);
        let mut djson = MqttScratch::new();
        let _ = write!(
            djson,
            // #39: `retain:true` → HA publishes update.install (native tile + Lovelace update-action)
            // to cmd_t RETAINED, so the node catches it on its next ~2 s burst (the fw acts ONLY on a
            // retained install; a non-retained one is missed between bursts). Unifies Install into the
            // native Update tile and lets the HA-side retained install buttons retire.
            "{{\"~\":\"smol/{}/ota\",\"stat_t\":\"~/state\",\"cmd_t\":\"~/install\",\"pl_inst\":\"INSTALL\",\"retain\":true,\"dev_cla\":\"firmware\",\"name\":\"Update\",\"has_entity_name\":true,\"uniq_id\":\"smol{}_update\",\"default_entity_id\":\"update.smol_{}_update\",\"dev\":{{\"ids\":[\"smol{}\"]}}}}",
            node_id, node_id, node_id, node_id
        );
        if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, dtopic.as_bytes(), djson.as_bytes(), true) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // State JSON (retained): installed + latest + in_progress + title. installed/latest
        // stay NUMERIC (HA's version compare). #218: the title is the human DISPLAY — the
        // running build's honest stamp (with `+dev.<hash>` for a canary) when up-to-date,
        // else the update TARGET's sigil name ("v<latest> <Word>").
        let mut sjson = MqttScratch::new();
        // #329 D3 (half 2): `in_progress` means "a fetch WILL happen", not "an order exists".
        // It was `*install_requested` alone, which is true for an order that can never be acted
        // on — one refused as `NotNewer` (nothing to fetch) or held by the self-install gate
        // (`leaf_ota_pending` / `leaf_installs_outstanding`, see the armdiag). HA renders that as
        // a permanently "installing" Update entity on a board that finished minutes ago; #329
        // recorded 553 s of it. AND-ing with `ota_offer.is_some()` — the thing `main` actually
        // fetches via `take_ota_offer` — makes an unsatisfiable order render honestly as idle.
        // A genuine install is unaffected: the offer is Some exactly while a newer build is
        // staged and gated OK, and goes None after the reboot when installed == latest.
        let _ = write!(
            sjson,
            "{{\"installed_version\":\"{}\",\"latest_version\":\"{}\",\"in_progress\":{},\"title\":\"",
            installed, latest, *install_requested && ota_offer.is_some()
        );
        if latest == installed {
            crate::net::names::write_version(&mut sjson);
        } else {
            let _ = write!(sjson, "v{} {}", latest, crate::net::names::version_name_for(latest).1);
        }
        let _ = write!(sjson, "\"}}");
        let mut stopic = MqttScratch::new();
        let _ = write!(stopic, "smol/{}/ota/state", node_id);
        if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, stopic.as_bytes(), sjson.as_bytes(), true) {
            let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
        }
        // #111: clear our OWN retained install ONLY once the staged image is KNOWN (parsed this
        // session) — not merely because we caught the INSTALL. The old eager clear-on-catch lost the
        // order in the boot-race: a rebooting board caught its own retained INSTALL BEFORE it had
        // drained `ota/staged`, so `staged_raw` was None, `main` had nothing to fetch, yet the order
        // was cleared anyway (id7, 13:56). This stays a ONE-SHOT clear (fires at the install, not
        // after a version-flip), which is deliberate: the OWN self-OTA gate is `build > BUILD_NUMBER`
        // only (NOT floor-gated, unlike the leaf mesh path), so a version-flip-clear would re-fetch a
        // rolled-back image forever — clearing at install-time is what keeps a bad self-image one-shot.
        //
        // #147: gate the clear on `ota_offer.is_some()` (a GATE-PASSING staged target — the thing
        // `main` actually fetches via `take_ota_offer`), NOT `staged_raw.is_some()` (any staged line
        // that merely PARSED). A record that parsed but the gate REFUSED (monotonicity / host-
        // allowlist / bad size — `ota_offer` stays None) previously burned the paired install order
        // WITHOUT any fetch (an operator's bad-recovery staging killed the order). A pre-fetch refusal
        // must PRESERVE the order — the same never-clear semantics #135/#134 give pre-relay failures
        // (`reached_leaf()==false`) — so the next good staging (or the next crown) still installs.
        // `ota_offer.is_some()` ⟹ `staged_raw.is_some()`, so the boot-race guard above is unchanged.
        //
        // #329 D3 (half 1): ALSO clear when the order is SATISFIED. #147's preservation rule is
        // about a staging this board cannot use (bad url / host / size) — that must not burn an
        // operator's order. `NotNewer` is the opposite case: the board is already at or above the
        // staged build, so the order has been FULFILLED and there is nothing left to preserve it
        // for. Left retained it is re-caught every flush forever (wifi.rs, the `cmd_topic` arm),
        // re-setting `install_requested`, and `main` burns the arm each loop with nothing to
        // fetch — a permanently retained order plus, before half 2 above, a permanently
        // "installing" tile. The verdict comes from `gate()` via `staged_satisfied`, so
        // BadUrl/HostNotAllowed/BadSize keep preserving exactly as #147 intends.
        //
        // NB this publish is fire-and-forget (`let _ = tcp_send`), so a dropped clear still
        // leaves the order retained and reproduces the loop from a single arm. Half 2 is what
        // makes that benign; this half is what stops it recurring.
        if *install_requested && (ota_offer.is_some() || staged_satisfied) {
            if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, cmd_topic.as_bytes(), &[], true) {
                let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
            }
        }
    }

    // --- #40 §B2: publish each RELAYED LEAF's Update discovery + ota/state ON ITS BEHALF ---
    // A credential-less leaf never opens MQTT, so the gateway is its proxy (the same role it
    // plays for the leaf's telemetry/status relay). SAME `smol<leaf>_update` unique_id +
    // topics as self-OTA → ONE entity, device-merged onto the leaf's existing card; the
    // gateway keeps `installed_version` fresh from the RELAYED STAT build, so a leaf-mesh-OTA
    // result — the new build, or a self-test rollback to the old — shows in HA HEADLESS
    // (the whole point: the C3 USB-JTAG boards give no reliable headless serial). Gateway-only
    // (stat_cache = Some). Idempotent retained publishes, bounded to the heard-leaf set.
    #[cfg(feature = "espnow")]
    if let Some(sc) = stat_cache {
        // #465 half-1, invariant: A PROXY MUST NEVER OVERWRITE A PRINCIPAL'S OWN CLAIM.
        //
        // This block publishes each relayed leaf's `ota/state` ON ITS BEHALF, with
        // `latest_version` taken from THIS CROWN's staged announce. The premise, stated in the
        // comment above, is *"a credential-less leaf never opens MQTT, so the gateway is its
        // proxy"*. That premise is FALSE now — the S3/C5/C6 flavors have their own sessions and
        // publish the same retained topic. Both writers work as designed and the crown simply
        // writes last, every flush, forever. Measured on the #398 roll: `smol/162/ota/state`
        // `latest_version` went 1405 -> 922 AND STUCK. Not staleness — a clobber.
        //
        // The clean discriminator is a self-publishes bit in HELLO (filed as #510 rider 4), because
        // the crown has NO per-leaf chip or capability knowledge: `stat_cache` yields only
        // `(id, key, relayed-STAT)`, and STAT carries a build and a screen, never a chip. So the
        // ruled interim "skip leaves whose chip != canonical" is not computable here yet, and a
        // gate that cannot fire is worse than none — it reads as fixed.
        //
        // What IS computable is when this crown has no business making the claim AT ALL. A
        // target-less (legacy `OTA|`) announce means "this staging did not say" — see
        // `ota::Announce::target`. Asserting an unjudgeable build as a SPECIFIC leaf's
        // `latest_version` is claiming knowledge that does not exist, and it is exactly what
        // produced the 922 clobber. So: no target, no claim; the leaf's own retained value stands.
        //
        // Scope is narrow by construction — every post-#349 staging is an `OTA2|` line, so this
        // fires only for a pre-#349 crown, which is precisely the v922 case that was measured. It
        // does not change what a modern crown publishes for its credential-less same-chip leaves.
        let latest_staged = staged_raw.as_ref().map(|a| a.build);
        // TRUE only when this crown holds an announce it may legitimately assert OF A LEAF.
        let may_claim_for_leaves = match staged_raw.as_ref() {
            None => false,
            Some(a) if a.target.is_none() => {
                log::warn!(
                    "smol #465: NOT proxy-publishing ota/state for relayed leaves — staged build {} states no target, so it cannot be asserted of any particular leaf (legacy OTA| line)",
                    a.build
                );
                false
            }
            Some(_) => true,
        };
        for i in 0..sc.count() {
            // #56: the status cache is single-channel per leaf; its key column is inert here.
            let (lid, _key, val) = match sc.entry(i) {
                Some(x) => x,
                None => continue,
            };
            if lid == node_id {
                continue; // the gateway's own Update is self-published above
            }
            let (adj, noun) = crate::net::names::name_for_id(lid);
            // Discovery (retained) — the self-OTA template, for <leaf>. `cmd_t=~/install`
            // = `smol/<leaf>/ota/install`, which the gateway wildcard-subs → relay (§B3).
            let mut dtopic = MqttScratch::new();
            let _ = write!(dtopic, "homeassistant/update/smol{}/config", lid);
            let mut djson = MqttScratch::new();
            let _ = write!(
                djson,
                // #39: `retain:true` (see the gateway's own Update above) — HA publishes the leaf's
                // install retained → the gateway wildcard-subs it + relays (§B3), so the native tile
                // Install works for relayed leaves too, not just the retained HA-side buttons.
                "{{\"~\":\"smol/{}/ota\",\"stat_t\":\"~/state\",\"cmd_t\":\"~/install\",\"pl_inst\":\"INSTALL\",\"retain\":true,\"dev_cla\":\"firmware\",\"name\":\"Update\",\"has_entity_name\":true,\"uniq_id\":\"smol{}_update\",\"default_entity_id\":\"update.smol_{}_update\",\"dev\":{{\"ids\":[\"smol{}\"],\"name\":\"smol {} {} {}\"}}}}",
                lid, lid, lid, lid, lid, adj, noun
            );
            if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, dtopic.as_bytes(), djson.as_bytes(), true) {
                let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
            }
            // State (retained) ONLY if the leaf reported a build (STAT `|<build>` field) —
            // don't clobber a self-published value with "unknown" for a leaf on old firmware.
            // #465: `may_claim_for_leaves` gates the WHOLE publish, not just the value. Gating
            // only the value would leave `latest_staged.unwrap_or(installed)` writing the topic
            // anyway with "installed == latest" — a different wrong number, still overwriting a
            // self-publishing leaf's own claim, and one that additionally HIDES an available
            // update by rendering as up-to-date. Not writing is the only option that honours
            // "a proxy must never overwrite a principal's own claim"; the leaf's retained value
            // stands, which for a self-publishing flavor is the correct one and for a
            // credential-less leaf is the crown's own last good publish.
            if !may_claim_for_leaves {
                continue;
            }
            if let Some(installed) = crate::ota_mesh::stat_build(val) {
                let latest = latest_staged.unwrap_or(installed);
                let mut sjson = MqttScratch::new();
                // #218: carry the sigil forge name in the relayed leaf title too. The title must
                // match the self-published form ("v<N> <sigil>", NOT "smol v<N>") so a relayed leaf
                // and a self-publishing board render identically in HA/meshscope (live≠repo fix).
                let _ = write!(
                    sjson,
                    "{{\"installed_version\":\"{}\",\"latest_version\":\"{}\",\"in_progress\":false,\"title\":\"v{} {}\"}}",
                    installed, latest, latest, crate::net::names::version_name_for(latest).1
                );
                let mut stopic = MqttScratch::new();
                let _ = write!(stopic, "smol/{}/ota/state", lid);
                if let Some(n) = crate::net::mqtt::encode_publish(&mut pkt, stopic.as_bytes(), sjson.as_bytes(), true) {
                    let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
                }
            }
        }
    }

    // --- DISCONNECT (clean goodbye) + close the socket ---
    if let Some(n) = crate::net::mqtt::encode_disconnect(&mut pkt) {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }
    sock.close();
    // #335 STEP T: this replaces the pre-T `iface.poll()` nudge and is load-bearing — see
    // `CLOSE_FLUSH_BUDGET` for why dropping it would silently unsend the FIN.
    let _ = embassy_futures::select::select(
        sock.flush(),
        embassy_time::Timer::after(CLOSE_FLUSH_BUDGET),
    )
    .await;
    connected
}

/// Gateway flush → **MQTT burst** (`espnow` gateway only; v2 — this REPLACES the
/// retired UDP-to-collector egress). The caller has ALREADY triggered re-association
/// via `RadioManager::switch(Mode::WifiSta)`; here we build a fresh smoltcp stack on
/// the RETAINED STA device, wait for association + DHCP, then run ONE
/// [`mqtt_session`]: PUBLISH each queued telemetry to `smol/<id>/telemetry` + a
/// RETAINED discovery config, and SUBSCRIBE `smol/display/batt` to receive the
/// retained battery payload into `batt` (which `main` then re-broadcasts to leaves).
///
/// Returns whether we CONNECTED to the broker (CONNACK ok) — the "flush delivered"
/// signal for the caller's backoff. QoS0 publishes are fire-and-forget once
/// connected (like the old UDP sends), and a downlink miss is NOT a failure.
///
/// Single-radio airtime: this runs while the PHY is on the AP's channel, so the
/// mesh is deaf on the ESP-NOW channel for its duration — the documented cost,
/// bounded by `RELAY_FLUSH_BUDGET` (the MQTT session is a sub-bound within it, so
/// it does not extend the deaf window beyond the flush the mesh already pays for).
#[cfg(feature = "espnow")]
#[allow(clippy::too_many_arguments)] // +grid (issue #16) tips this to 8 params
pub async fn run_mqtt_burst(
    controller: &mut esp_radio::wifi::WifiController<'static>,
    // #335 STEP T: the smoltcp device is replaced by the ONE embassy-net stack, brought up
    // once at radio init (`net::bring_up_stack`) and pumped by `net_task`.
    stack: embassy_net::Stack<'static>,
    #[allow(unused_variables)] rng: Rng,
    node_id: u8,
    messages: &[(u8, &[u8])],
    batt: &mut crate::batt::BattCache,
    grid: &mut crate::grid::GridCache,
    // #23 fix: caller-OWNED election state (seeded from the live RadioManager role +
    // its persistent staleness observation), filled by `mqtt_session` and read BACK
    // by the caller so the role re-decides at runtime — not just at boot.
    elect: &mut MeshElect,
    // #6 OTA: filled with a gated retained announce, if one is present for this board.
    ota_offer: &mut Option<crate::ota::Announce>,
    // #21: filled with the parsed default-screen config for this board, if present.
    config_offer: &mut Option<crate::app::DefaultScreen>,
    // #48 GwOwnCfg: the gateway's own keyed configs (led/…) — forwarded to `mqtt_session`.
    gw_own: &mut GwOwnCfg,
    // #52 remote reboot: reset commands seen this burst — forwarded to `mqtt_session`.
    reset_req: &mut ResetReq,
    // #33: set true iff a retained OTA `install` command is present for this board.
    install_requested: &mut bool,
    // #40 #1: set true iff a retained leaf `install` (for another node) is seen this burst.
    leaf_install_seen: &mut bool,
    // #329 B1: set true iff the #111 version-flip sweep confirmed a leaf reached the staged build
    // this burst — the caller clears `leaf_ota_pending` on it (see `mqtt_session`).
    leaf_flip_confirmed: &mut bool,
    // #329 F2: the caller's snapshot of its OWN self-install suppression latches — bit 0 =
    // `leaf_ota_pending`, bit 1 = `leaf_installs_outstanding`. Forwarded verbatim to
    // `mqtt_session`, which publishes them in the gateway armdiag (see there). `0` off-gateway.
    gate_latches: u8,
    // #27: this node's serialized roster (`PEERS|…`) to publish retained as
    // `smol/<id>/peers`. Empty ⇒ nothing published (leaf / election-only burst).
    peers: &[u8],
    // #50: live `STAT|<screen>:<page>` → retained `smol/<id>/status` (empty ⇒ none).
    status: &[u8],
    // #21 leaf-relay: `Some` on a gateway flush → wildcard-subscribe + cache leaf
    // configs for the ESP-NOW relay; `None` otherwise (see `mqtt_session`).
    cfg_cache: Option<&mut CfgCache>,
    // #50b: `Some` on a gateway flush → republish cached leaf statuses (see `mqtt_session`);
    // `None` otherwise.
    stat_cache: Option<&CfgCache>,
    // #70/#49: this node's own DIAG record → retained `smol/<id>/diag` (empty ⇒ none; see `mqtt_session`).
    diag: &[u8],
    // #70/#49: `Some` on a gateway flush → republish cached relayed diags (see `mqtt_session`); `None` otherwise.
    diag_cache: Option<&RelayCache<DIAG_CACHE_VALUE_MAX>>,
    // #71: this node's own one-shot WiFi-scan record → retained `smol/<id>/scan` (empty ⇒ none).
    scan: &[u8],
    // #71: `Some` on a gateway flush → republish cached relayed scans; `None` otherwise.
    scan_cache: Option<&RelayCache>,
    // #71: filled with the scan commands seen on `smol/+/cmd/scan` this burst (one-shot relay below).
    scan_req: &mut ScanReq,
    // #197: filled with the notify command seen on `smol/+/notify` this burst (one-shot relay below).
    notify_req: &mut NotifyReq,
    // #40: on a gateway flush, filled with `(leaf_id, staged announce)` when a leaf install
    // is pending → the caller relays it over ESP-NOW. `&mut None` on boot/leaf bursts.
    leaf_ota: &mut Option<(u8, crate::ota::Announce)>,
    // #40: caller-persisted last raw staged announce (see `mqtt_session`). `&mut None` on
    // boot/leaf bursts.
    staged_raw: &mut Option<crate::ota::Announce>,
    // #40: last relay attempt's `(leaf_id, phase, clear)` → published to `smol/<leaf>/ota/diag`
    // (see `mqtt_session`). `&mut None` on boot/leaf bursts.
    leaf_diag: &mut Option<(u8, &'static str, bool, u8, u8)>,
    // #3: last relay attempt's RX evidence → published to `smol/<leaf>/ota/relaydiag` (see
    // `mqtt_session`). `&mut None` on boot/leaf bursts.
    leaf_relay_rx: &mut Option<RelayDiag>,
    // #139-followup: on a failed SELF-fetch, `(chunk_k, chunk_n, retries, stalls, where)` → formatted +
    // published retained to `smol/<id>/ota/diag` (see `mqtt_session`). `&mut None` otherwise.
    // #147: 5th field = the `ota_fail::*` code for the stage that died.
    ota_self_fail: &mut Option<(u32, u32, u32, u32, u32)>,
    tick: &mut dyn FnMut() -> bool,
) -> bool {
    // #335 STEP T: the per-burst smoltcp stack is GONE. `create_interface`, the
    // `SocketSet`, the DHCP socket and the TCP buffers all lived here because this
    // function built a whole IP stack every flush and tore it down again; embassy-net owns
    // one stack for the life of the boot and `net_task` pumps it. Two consequences worth
    // stating because they are behavioural, not cosmetic:
    //
    //   * the DHCP lease and the ARP/neighbour cache now PERSIST across bursts instead of
    //     being rebuilt per flush (see the lease wait and the retired warm-up below);
    //   * the ~2.6 KB of socket buffers this frame used to hold (2 × 512 TCP + the warm
    //     and cast UDP buffers + the storage array) move OUT of the stack frame into
    //     embassy-net's static `StackResources` — which is the term T-SCOPE §7.1's
    //     inequality turns on: bytes leaving the measured stack peak buy 4/3 of a byte
    //     each against the region floor.
    //
    // The TCP socket for the MQTT session is created from static buffers just below.

    // FINDING 1b (retained): bound the ENTIRE flush by the short RELAY_FLUSH_BUDGET,
    // not the 30 s NTP budget — a dead AP fails fast so the loop isn't frozen 30 s.
    let deadline = Instant::now() + RELAY_FLUSH_BUDGET;

    // The caller's switch(WifiSta) already issued connect(); wait for it — but a
    // gateway that ROAMED (lost its AP, e.g. JP's 1/6/11 hard-roam) while staying
    // POWERED would otherwise zombie here every flush until the deadline, wedging HA
    // telemetry. R-CONNECT (oracle audit-#1): re-issue connect() on a throttled cadence
    // so a dropped association self-recovers in seconds — this is what makes the roam
    // actually follow. Throttled to avoid connect() re-entrancy thrash (esp-wifi
    // dislikes back-to-back connect() calls); the initial switch()-issued attempt gets
    // one full RECONNECT_EVERY window before the first retry.
    const RECONNECT_EVERY: Duration = Duration::from_millis(2000);
    let mut next_reconnect = Instant::now() + RECONNECT_EVERY;
    while !controller.is_connected() {
        if tick() {
            return false; // #20 abort during flush re-association
        }
        if Instant::now() > next_reconnect {
            let _ = block_on(controller.connect_async());
            next_reconnect = Instant::now() + RECONNECT_EVERY;
        }
        if Instant::now() > deadline {
            log::warn!("smol: MQTT flush — WiFi connect timed out");
            return false;
        }
    }

    // FINDING N3b (retained): re-assert WiFi power-save OFF after re-association so
    // the AP delivers unicast immediately — the flush's disconnect()→connect()
    // resets the IDF ps state, and here the unicast that matters is the whole TCP /
    // MQTT stream (the old UDP path only needed the ARP reply). Same reasoning,
    // same placement (must be AFTER the reconnect). Tradeoff: higher idle draw.
    let _ = controller.set_power_saving(esp_radio::wifi::PowerSaveMode::None);
    crate::net::assert_max_tx_power(); // #141

    // #64: capture the WiFi-uplink RSSI HERE — the STA is confirmed connected (the loop
    // above waited for is_connected()==Ok(true)), so esp_wifi_sta_get_rssi has a live
    // association to read. The old #51 capture ran AFTER the whole burst returned, where
    // the STA state was unreliable, so it errored and my_rssi stayed at its -99 sentinel
    // (dead election tiebreak + no #64 publish). Set elect.my_rssi so mqtt_session
    // publishes it this same burst and the caller persists it for #51's tiebreak.
    if let Ok(r) = controller.rssi() {
        elect.my_rssi = r.clamp(-127, 0) as i8;
    }

    // #335 STEP T: wait for a v4 lease. Pre-T this said "Fresh DHCP lease each burst (the
    // interface was just rebuilt)" and drove a dhcpv4 socket by hand. embassy-net's DHCP
    // client lives in `net_task` and holds/renews ONE lease for the life of the boot, so on
    // every burst after the first this is already up and falls straight through — the
    // per-flush DORA round trip is simply gone.
    loop {
        if tick() {
            return false; // #20 abort during flush DHCP wait
        }
        if stack.is_config_up() {
            if let Some(cfg) = stack.config_v4() {
                log::info!("smol: MQTT flush DHCP {}", cfg.address);
            }
            break;
        }
        if Instant::now() > deadline {
            log::warn!("smol: MQTT flush — DHCP timed out");
            return false;
        }
        // Yield, or this spin starves the very task that has to run for the lease to land.
        embassy_time::Timer::after(ABORT_POLL_SLICE).await;
    }

    // #9 item-1 RETIRED BY CONSTRUCTION — recorded rather than silently dropped, because
    // deleting a latency workaround looks identical to forgetting it.
    //
    // That warm-up existed for one stated reason: "the interface is rebuilt each flush →
    // empty neighbour cache", so the first MQTT connect paid a cold ARP round trip that
    // occasionally overran the flush window and forced a 30 s retry. It sent a throwaway
    // datagram to the router's discard port to force neighbour discovery early.
    //
    // Under embassy-net the interface is NOT rebuilt each flush — one stack, one neighbour
    // cache, alive for the whole boot — so the cold-cache condition the workaround was
    // compensating for cannot arise after the first burst. The premise is gone, so the
    // workaround goes with it, taking its UDP socket (and therefore one `NET_SOCKETS`
    // slot — see `net::NET_SOCKETS`) and its four stack buffers with it.

    // One MQTT session: publish queued telemetry + discovery, receive the retained
    // battery downlink into the cache. Bounded within the overall flush `deadline`.
    //
    // #335 STEP T: the local TCP port is no longer drawn here — `TcpSocket::connect` takes
    // it from the stack's allocator, seeded per boot (see `mqtt_session`'s `_src_port`).
    let src_port = 0u16;

    // #335 STEP T: the session's TCP buffers, hoisted from this stack frame into `.bss`.
    //
    // This is the F2/`OTA_TCP_RX` precedent applied for the same reason and with the same
    // alias argument: `run_mqtt_burst` is called from the single main-loop flush path, is
    // never re-entered (the previous `TcpSocket` is dropped when this function returns,
    // before any next call can build one), and there is no second thread. The `#404`
    // hazard does not apply — that bug was a `SocketSet` whose *storage slots* were reused
    // without clearing; here `TcpSocket::new` initialises both buffers' ring state itself.
    //
    // It is also a deliberate §7.1 move: 1,024 B leave the measured stack peak for `.bss`,
    // and because the region floor is `ceil(peak × 4/3)`, a byte moved off the stack is
    // worth 4/3 of a byte against the shortfall.
    let tcp_rx: &'static mut [u8] = unsafe { &mut *core::ptr::addr_of_mut!(MQTT_TCP_RX) };
    let tcp_tx: &'static mut [u8] = unsafe { &mut *core::ptr::addr_of_mut!(MQTT_TCP_TX) };
    let mut sock = embassy_net::tcp::TcpSocket::new(stack, tcp_rx, tcp_tx);
    // #23: refresh election/liveness each flush — the caller's `elect` carries the
    // persistent (owner,seq,seen_ms) observation IN and the re-decided role OUT.
    // #26 cast: the result is bound (not tail-returned) so the cast stream can run
    // BETWEEN the session and the return; in a non-cast build that stream is cfg'd
    // away, leaving a `let … ; return` shape — a cfg-conditional `let_and_return`.
    #[allow(clippy::let_and_return)]
    let session_ok = mqtt_session(
        &mut sock,
        node_id,
        messages,
        src_port,
        batt,
        grid,
        elect,
        ota_offer,
        config_offer,
        gw_own, // #48: forward the gateway-own keyed-config capture
        reset_req, // #52: forward the remote-reboot command capture
        install_requested,
        leaf_install_seen, // #40 #1: forward the leaf-install-seen latch
        leaf_flip_confirmed, // #329 B1: forward the version-flip confirmation (bounds the latch)
        gate_latches, // #329 F2: forward the self-install gate latches for the armdiag
        peers, // #27: forward the caller's serialized roster to publish retained
        status, // #50: forward the live STAT|screen:page for smol/<id>/status
        cfg_cache, // #21: forward the gateway's leaf-config cache (or None)
        stat_cache, // #50b: forward the gateway's cached leaf statuses (or None)
        diag, // #70/#49: forward this node's own DIAG record (or empty)
        diag_cache, // #70/#49: forward the gateway's cached relayed diags (or None)
        scan, // #71: forward this node's own scan record (or empty)
        scan_cache, // #71: forward the gateway's cached relayed scans (or None)
        scan_req, // #71: forward the scan-command capture (one-shot relay)
        notify_req, // #197: forward the notify-command capture (one-shot relay)
        leaf_ota, // #40: forward the leaf-OTA install pairing (or &mut None)
        staged_raw, // #40: forward the persistent staged announce (or &mut None)
        leaf_diag, // #40: forward the diag/clear state (or &mut None)
        leaf_relay_rx, // #3: forward the relay RX-diag (or &mut None)
        ota_self_fail, // #139-followup: forward the self-fetch-fail snapshot (or &mut None)
        deadline,
        tick,
    ).await;

    // #100 Stage 2: feed the broker-override fallback. We only reach here AFTER the WiFi
    // association succeeded (the assoc wait above returns early on failure), so `session_ok`
    // reflects the broker CONNACK, not a WiFi flap. A no-op unless a CFG-`B` override is active.
    note_broker_connect(session_ok);

    // #26 cast: if HA enabled it (learned via the retained `smol/<id>/cast` topic during
    // the session above), stream the mirrored glass image to the WLED matrix over the
    // STILL-LIVE association — the MQTT DISCONNECT only closed the TCP socket, not the STA
    // link (the caller re-pins ESP-NOW after we return). Bounded + long-press-abortable.
    #[cfg(feature = "cast")]
    if crate::net::cast::is_enabled() {
        let cast_port = 49152 + (rng.random() % 16384) as u16;
        cast_stream(stack, cast_port, deadline, tick).await;
    }

    session_ok
}

/// #26 cast — hold the (already-associated) STA and stream the mirrored glass image to
/// the WLED matrix as DNRGB realtime UDP frames at ~10 fps for a bounded window. The
/// single radio is WiFi-committed (mesh-deaf) for the hold — the documented one-radio
/// cost, same as any burst — so it is short and long-press-abortable (`tick`). WLED
/// reverts to its normal render `DEFAULT_TIMEOUT_S` after the last frame, so simply
/// ceasing to stream releases the matrix; no explicit off-frame is needed. NOTE: `main`
/// is blocked in the flush while this runs, so the streamed image is the last-rendered
/// glass (a per-flush snapshot); continuous live-motion mirroring is the coexist
/// follow-on (it needs a persistent interleaved poll loop, which smol does not run).
#[cfg(feature = "cast")]
const CAST_HOLD: Duration = Duration::from_millis(3000);
/// ~10 fps — modest so the single radio isn't monopolised harder than a normal flush.
#[cfg(feature = "cast")]
const CAST_FRAME_INTERVAL: Duration = Duration::from_millis(100);

/// #335 STEP T: the cast socket's UDP buffers, hoisted from `run_mqtt_burst`'s frame into
/// `.bss` (same sizes as the arrays they replace: RX tiny — WLED never replies to realtime
/// frames — TX one full DNRGB chunk with margin). Same §7.1 trade as `MQTT_TCP_*`.
#[cfg(feature = "cast")]
static mut CAST_RX_META: [embassy_net::udp::PacketMetadata; 1] =
    [embassy_net::udp::PacketMetadata::EMPTY; 1];
#[cfg(feature = "cast")]
static mut CAST_TX_META: [embassy_net::udp::PacketMetadata; 4] =
    [embassy_net::udp::PacketMetadata::EMPTY; 4];
#[cfg(feature = "cast")]
static mut CAST_RX: [u8; 4] = [0; 4];
#[cfg(feature = "cast")]
static mut CAST_TX: [u8; 512] = [0; 512];

#[cfg(feature = "cast")]
async fn cast_stream(
    stack: embassy_net::Stack<'static>,
    src_port: u16,
    burst_deadline: Instant,
    tick: &mut dyn FnMut() -> bool,
) {
    use crate::net::cast;
    let cfg = cast::MatrixCfg {
        w: crate::secrets::WLED_CAST_W,
        h: crate::secrets::WLED_CAST_H,
        serpentine: crate::secrets::WLED_CAST_SERPENTINE,
        flip180: crate::secrets::WLED_CAST_FLIP180,
        thresh_pct: crate::secrets::WLED_CAST_THRESH_PCT,
        on: crate::secrets::WLED_CAST_ON,
        off: crate::secrets::WLED_CAST_OFF,
        timeout_s: cast::DEFAULT_TIMEOUT_S,
    };
    let host = crate::secrets::WLED_CAST_HOST;
    let dst = (
        IpAddress::Ipv4(Ipv4Addr::new(host[0], host[1], host[2], host[3])),
        cast::WLED_PORT,
    );

    // Bind the cast UDP socket once (ephemeral local port).
    // SAFETY (#335 STEP T): single-caller, main-thread, and this socket is dropped when
    // `cast_stream` returns — before any next flush can build another — so these `static
    // mut` borrows never overlap in time. Same argument as `MQTT_TCP_*`.
    let mut s = embassy_net::udp::UdpSocket::new(
        stack,
        unsafe { &mut *core::ptr::addr_of_mut!(CAST_RX_META) },
        unsafe { &mut *core::ptr::addr_of_mut!(CAST_RX) },
        unsafe { &mut *core::ptr::addr_of_mut!(CAST_TX_META) },
        unsafe { &mut *core::ptr::addr_of_mut!(CAST_TX) },
    );
    if s.bind(src_port).is_err() {
        log::warn!("smol #26: cast socket bind failed");
        return;
    }

    let hold_deadline = {
        let cap = Instant::now() + CAST_HOLD;
        if cap < burst_deadline {
            cap
        } else {
            burst_deadline
        }
    };
    let total = cfg.total();
    let mut next_frame = Instant::now();
    let mut frames = 0u32;
    loop {
        if tick() {
            break; // long-press → free the radio
        }
        if Instant::now() >= next_frame {
            // One frame = all DNRGB chunks covering LEDs 0..total.
            let mut start = 0usize;
            let mut pkt = [0u8; 4 + 3 * cast::MAX_LEDS_PER_PKT];
            while start < total {
                let Some((n, next)) =
                    cast::with_frame(|m| cast::pack_dnrgb(m, &cfg, start, &mut pkt))
                else {
                    break;
                };
                // #335 STEP T: `send_slice` + an `iface.poll` to "push the datagram out"
                // becomes one awaited `send_to` — net_task does the pushing. Bounded: a
                // full TX buffer must not hang the hold past its own deadline.
                if embassy_futures::select::select(
                    s.send_to(&pkt[..n], dst),
                    embassy_time::Timer::after(ABORT_POLL_SLICE),
                )
                .await
                .is_second()
                {
                    break; // TX backed up — drop the rest of this frame, try the next one
                }
                start = next;
            }
            frames += 1;
            next_frame = Instant::now() + CAST_FRAME_INTERVAL;
        }
        if Instant::now() >= hold_deadline {
            break;
        }
        // #335 STEP T: the deleted `iface.poll` was this loop's only yield; without one it
        // becomes a hot spin between frames that starves `net_task` and never sends.
        embassy_time::Timer::after(ABORT_POLL_SLICE).await;
    }
    log::info!(
        "smol #26: cast streamed {} frame(s) to WLED {}.{}.{}.{} ({}x{})",
        frames,
        host[0],
        host[1],
        host[2],
        host[3],
        cfg.w,
        cfg.h
    );
}

/// OTA download budget. Unlike a ~1 s telemetry flush, the OTA burst is mesh-DEAF for
/// the whole ~0.6 MB HTTP download (spec §6-R4), so the window is minutes-scale. It is
/// user/announce-initiated + abortable (`tick` long-press), never auto-fleet-wide.
#[cfg(feature = "espnow")]
// OTA throughput fix (lucid's OTA-proof: engine passed to the download, then the
// 655 KB body clipped the old 180 s budget at <3.6 KB/s — a WINDOW-bound throughput
// bug, not reachability). Root cause: the 1536 B rx SocketBuffer (below) advertised a
// tiny TCP window, so the transfer was round-trip-bound. Primary fix = the 4 KB rx
// window + a prompt post-recv poll (below); this raised budget is the BACKSTOP: at the
// expected post-fix rate (~10-18 KB/s) a full image lands in <70 s, so 300 s is a
// comfortable ~4-8× margin without being recklessly long for the mesh-deaf window.
const OTA_FETCH_BUDGET: Duration = Duration::from_secs(300);

/// Parse a dotted-quad IPv4 literal (the allowlist is IP-only → no DNS on-device).
#[cfg(feature = "espnow")]
fn parse_ipv4(host: &str) -> Option<smoltcp::wire::Ipv4Address> {
    let mut it = host.split('.');
    let a: u8 = it.next()?.parse().ok()?;
    let b: u8 = it.next()?.parse().ok()?;
    let c: u8 = it.next()?.parse().ok()?;
    let d: u8 = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None; // >4 octets
    }
    Some(smoltcp::wire::Ipv4Address::new(a, b, c, d))
}

/// #188: best-effort publish of ONE retained `smol/<id>/ota/progress` = `<done>|<total>|<phase>`
/// mid-fetch, so the visualizers animate live progress AND — the diagnostic we lacked all night —
/// the LAST retained value pins exactly WHERE a transfer died (vs hand-correlating server GET logs).
/// REUSES the fetch's tcp socket in its between-chunks idle window: abort → connect broker →
/// CONNECT/CONNACK → PUBLISH(retain) → close; the loop's #147 per-chunk recycle then re-cleans +
/// reconnects to the HTTP host (state-agnostic, so this can't corrupt the download). A short internal
/// deadline bounds a broker hiccup so telemetry NEVER stalls the fetch; ANY failure is swallowed
/// (progress is best-effort). Shares the fetch's `tick` so a long-press still aborts. Broker leg =
/// `active_broker()` (#100). espnow-only (the OTA fetch is).
#[cfg(feature = "espnow")]
#[allow(clippy::too_many_arguments)]
async fn publish_ota_progress(
    // #335 STEP T: still the FETCH's socket, reused in its between-chunks idle window —
    // the sharing this function is built around is unchanged, only its spelling.
    sock: &mut embassy_net::tcp::TcpSocket<'_>,
    #[allow(unused_variables)] src_port: u16,
    node_id: u8,
    done: u32,
    total: u32,
    phase: &str,
    tick: &mut dyn FnMut() -> bool,
) {
    let (bip, bport) = active_broker();
    let o = bip.octets();
    let broker = (IpAddress::Ipv4(smoltcp::wire::Ipv4Address::new(o[0], o[1], o[2], o[3])), bport);
    let deadline = Instant::now() + Duration::from_secs(3);
    // Force the (possibly lingering) socket to CLOSED, then open a fresh broker connection. The
    // fetch loop's per-chunk recycle re-cleans + reconnects to the HTTP host after we return.
    //
    // #335 STEP T: the pre-T "poll until state()==Closed" spin is `flush()`. embassy-net
    // documents this exact requirement on `abort()`: "callers should wait for a flush() to
    // complete before dropping or REUSING the socket" (tcp.rs:427-429) — and reusing it is
    // precisely what this function does. Bounded, since a dead peer must not eat the
    // fetch's idle window.
    sock.abort();
    let _ = embassy_futures::select::select(
        sock.flush(),
        embassy_time::Timer::after(CLOSE_FLUSH_BUDGET),
    )
    .await;
    {
        let connect = sock.connect(broker);
        let give_up = async {
            loop {
                if tick() {
                    return;
                }
                embassy_time::Timer::after(ABORT_POLL_SLICE).await;
                if Instant::now() > deadline {
                    return;
                }
            }
        };
        match embassy_futures::select::select(connect, give_up).await {
            embassy_futures::select::Either::First(Ok(())) => {}
            // Progress is best-effort by contract: every failure path here is a silent
            // return, exactly as the pre-T `Closed`/deadline/abort arms were.
            embassy_futures::select::Either::First(Err(_)) => return,
            embassy_futures::select::Either::Second(()) => return,
        }
    }
    let mut pkt = [0u8; 128];
    // CONNECT (client id distinct from the flush session's `smol-<id>` so the broker doesn't
    // take-over that session's connection).
    let mut cid = MqttScratch::new();
    let _ = write!(cid, "smol-{}op", node_id);
    // #335 STEP T: this was ONE match with the send in a GUARD
    // (`Some(n) if tcp_send(..) => {}` / `_ => return`). A match guard may not contain
    // `.await`, so the send moves into the arm BODY and the verdict is tested after.
    // Semantics are preserved exactly: the old `_` arm returned for BOTH a failed encode
    // and a failed send, which is what `false` from either branch now expresses.
    let sent = match crate::net::mqtt::encode_connect(
        &mut pkt,
        cid.as_bytes(),
        crate::secrets::MQTT_USER.as_bytes(),
        crate::secrets::MQTT_PASS.as_bytes(),
    ) {
        Some(n) => tcp_send(sock, &pkt[..n], deadline, tick).await,
        None => false,
    };
    if !sent {
        return;
    }
    // CONNACK (require rc=0) — small local accumulator. Copy scalars out of the match BEFORE the
    // `copy_within` compaction so the `acc` borrow (via the parsed packet) is released first.
    let mut acc = [0u8; 64];
    let mut acc_len = 0usize;
    let mut connected = false;
    while !connected {
        if tick() {
            return;
        }
        recv_into(sock, &mut acc, &mut acc_len).await;
        loop {
            let (consumed, ok, bad) = match crate::net::mqtt::parse_packet(&acc[..acc_len]) {
                None => break,
                Some((crate::net::mqtt::Incoming::ConnAck { return_code }, consumed)) => {
                    (consumed, return_code == 0, return_code != 0)
                }
                Some((_, consumed)) => (consumed, false, false),
            };
            acc.copy_within(consumed..acc_len, 0);
            acc_len -= consumed;
            if bad {
                return;
            }
            if ok {
                connected = true;
                break;
            }
        }
        if Instant::now() > deadline {
            return;
        }
    }
    // PUBLISH the retained progress line.
    let mut topic = MqttScratch::new();
    let _ = write!(topic, "smol/{}/ota/progress", node_id);
    let mut payload = MqttScratch::new();
    let _ = write!(payload, "{}|{}|{}", done, total, phase);
    if let Some(n) =
        crate::net::mqtt::encode_publish(&mut pkt, topic.as_bytes(), payload.as_bytes(), true)
    {
        let _ = tcp_send(sock, &pkt[..n], deadline, tick).await;
    }
    // Close cleanly; the loop's recycle will re-establish the HTTP connection for the next chunk.
    sock.close();
    // #335 STEP T: this replaces the pre-T `iface.poll()` nudge and is load-bearing — see
    // `CLOSE_FLUSH_BUDGET` for why dropping it would silently unsend the FIN.
    let _ = embassy_futures::select::select(
        sock.flush(),
        embassy_time::Timer::after(CLOSE_FLUSH_BUDGET),
    )
    .await;
}

/// #6 OTA FETCH burst (`espnow` gateway, triggered by a gated announce): stream the
/// announced image over plain HTTP/1.0 into the INACTIVE slot, hashing on the fly,
/// verify SHA-256 + size, then activate + reboot. The caller has ALREADY
/// `switch(Mode::WifiSta)`'d. `tick` keeps the UI alive + latches a long-press ABORT
/// (the whole download is mesh-deaf, §6-R4). Returns only on a NON-activating outcome
/// (failure/abort, good slot untouched); on SUCCESS it reboots inside `ota::activate`
/// and never returns.
#[cfg(feature = "espnow")]
#[allow(clippy::too_many_arguments)] // +fail diag (#139-followup) tips this to 8 params
pub async fn run_ota_fetch(
    controller: &mut esp_radio::wifi::WifiController<'static>,
    // #335 STEP T: the ONE embassy-net stack, in place of the per-fetch smoltcp device.
    stack: embassy_net::Stack<'static>,
    #[allow(unused_variables)] rng: Rng,
    announce: &crate::ota::Announce,
    tick: &mut dyn FnMut() -> bool,
    // #40 relay-mode: when true, stage+verify the image to the inactive slot but do NOT
    // activate — hand the staged slot back via `staged_slot` so a GATEWAY can relay FROM
    // it to a leaf (no gateway reboot). Self-OTA passes `false` + `&mut None` → the fetch
    // body is byte-identical, only the terminal action differs (activate-reboot vs return).
    relay_mode: bool,
    staged_slot: &mut Option<esp_bootloader_esp_idf::partitions::AppPartitionSubType>,
    // #139-followup observability: on a genuine self-fetch FAILURE (not a user abort), set to
    // `(chunk_k, chunk_n, retries, stalls)` — how far the download got + the transfer-trouble
    // counters. The self-OTA caller (`run_ota_update`) formats + publishes it retained to
    // `smol/<id>/ota/diag` (#135 armdiag pattern); release images are serial-silent, so this is
    // the ONLY fleet-visible signal of WHY a self-fetch failed.
    // #147: 5th field = the `ota_fail::*` code pinning the exact stage that died.
    fail: &mut Option<(u32, u32, u32, u32, u32)>,
    // #153: written each chunk so `main`'s OTA tick can paint the 1-px bottom progress
    // edge (bytes downloaded / image size). UI-agnostic: net/ only sets the counts, the
    // display lives in `main`. Shared by self-OTA and the gateway's relay-fetch phase.
    progress: &core::cell::Cell<crate::ota::OtaProgress>,
    // #188: Some(target_id) → publish a throttled retained `smol/<target_id>/ota/progress` during the
    // fetch (self id for a self-OTA; the LEAF id for a crown relay-fetch). None → no publish and the
    // fetch path is byte-identical to before (relay-unchanged / default-build invariant).
    progress_id: Option<u8>,
) -> bool {
    let Some((host, port, path)) = crate::ota::split_url(announce.url()) else {
        log::error!("smol OTA: malformed announce URL — aborting fetch");
        return false;
    };
    let Some(ip) = parse_ipv4(host) else {
        log::error!("smol OTA: host is not an IPv4 literal (allowlist is IP-only)");
        return false;
    };
    log::info!(
        "smol OTA: fetching build {} ({} B) from {}:{}{}",
        announce.build,
        announce.size,
        host,
        port,
        path
    );
    // #349: a genuine runtime READ of the embedded target descriptor. Two jobs, both
    // load-bearing. (a) It is the reference that stops `--gc-sections` from discarding the very
    // bytes every peer reads to identify our images — `#[used]` alone guards compiler DCE, not
    // linker GC. (b) It re-decodes them and compares against `SELF`, so a descriptor that is
    // present but wrong is announced HERE rather than being discovered by a peer refusing our
    // build. A gate whose own inputs are never checked is the failure mode this whole issue is
    // about; this is that check.
    if !crate::net::target::self_desc_present() {
        log::error!(
            "smol #349: this image's OWN target descriptor is missing or does not decode to SELF \
             — peers will report tgt-absent for builds from this commit (build problem, not a fleet one)"
        );
    }

    // OTA throughput fix: 4 KB rx window (was 1536 B). The download was round-trip-bound
    // — the server sent one window's worth then waited a full RTT for the window to
    // reopen on the next poll, capping throughput at ~1536 B / cycle. 4096 nearly triples
    // the in-flight window (→ ~2.6× fewer stalls). tx stays 512 B — the request is small.
    //
    // F2 (oracle): the 4 KB rx buffer lives in a `static`, NOT on the stack. On the stack
    // it + `ImageWriter.stage` (also now static) + tcp_tx + header_buf ≈ 9.2 KB overflowed
    // the 8 KB task stack on the download. `run_ota_fetch` is ONE-SHOT + single-caller
    // (mesh-deaf, reboots on success, never re-entered concurrently), so a `static mut`
    // buffer is alias-safe — the previous borrow always ends when the fn returns before
    // any next call. `addr_of_mut!` avoids the reference-to-`static mut` lint.
    //
    // #335 STEP T: the per-fetch smoltcp `Interface`, `SocketSet` and DHCP socket are gone
    // (embassy-net owns one of each for the boot). `tcp_tx` joins `OTA_TCP_RX` in `.bss`
    // for the §7.1 reason — this is the deepest-stack path in the firmware, so 512 B off
    // THIS frame is the most valuable 512 B in the tree.
    static mut OTA_TCP_RX: [u8; 4096] = [0; 4096];
    static mut OTA_TCP_TX: [u8; 512] = [0; 512];
    let tcp_rx: &'static mut [u8] = unsafe { &mut *core::ptr::addr_of_mut!(OTA_TCP_RX) };
    let tcp_tx: &'static mut [u8] = unsafe { &mut *core::ptr::addr_of_mut!(OTA_TCP_TX) };
    let mut sock = embassy_net::tcp::TcpSocket::new(stack, tcp_rx, tcp_tx);
    let deadline = Instant::now() + OTA_FETCH_BUDGET;

    // The caller's switch(WifiSta) already issued connect(); wait for association.
    while !controller.is_connected() {
        if tick() {
            return false;
        }
        if Instant::now() > deadline {
            *fail = Some((0, 0, 0, 0, ota_fail::ASSOC)); // #139/#147: died before the download (association)
            log::warn!("smol OTA: WiFi association timed out");
            return false;
        }
    }
    let _ = controller.set_power_saving(esp_radio::wifi::PowerSaveMode::None);
    crate::net::assert_max_tx_power(); // #141

    // #335 STEP T: wait for the lease. Pre-T this drove a per-fetch dhcpv4 socket because
    // the interface had just been rebuilt; embassy-net holds and renews ONE lease in
    // `net_task`, so by the time an OTA is triggered this is already up.
    loop {
        if tick() {
            return false;
        }
        if stack.is_config_up() {
            // #gateway-election fetch-leg diag: our DHCP IP + the server we're about to hit — so serial
            // confirms id7 landed on the right subnet to REACH the image host (rules out a routing/
            // firewall/VLAN mismatch as the byte-0 cause vs an on-air RX deafness).
            if let Some(cfg) = stack.config_v4() {
                log::info!(
                    "smol OTA: DHCP lease {:?} router {:?} — connecting {}:{}",
                    cfg.address,
                    cfg.gateway,
                    host,
                    port
                );
            }
            break;
        }
        if Instant::now() > deadline {
            *fail = Some((0, 0, 0, 0, ota_fail::DHCP)); // #139/#147: died before the download (DHCP)
            log::warn!("smol OTA: DHCP timed out");
            return false;
        }
        embassy_time::Timer::after(ABORT_POLL_SLICE).await;
    }

    // Open the inactive-slot writer ONCE (image is streamed here across chunks, never buffered
    // whole). `writer.written()` doubles as the RESUME cursor and the running-SHA position.
    // #267: pass (build, sha) so the writer can resume a same-boot prior burst's committed offset
    // instead of restarting the Range from byte 0 (see ImageWriter::begin / net::ota_resume).
    let Some(mut writer) = crate::ota::ImageWriter::begin(announce.build, &announce.sha256) else {
        *fail = Some((0, 0, 0, 0, ota_fail::SLOT)); // #139/#147: died before the download (slot open)
        log::error!("smol OTA: cannot open inactive slot (no OTA partition table?)");
        return false;
    };
    let target = writer.target();

    // #138: fetch the image as sequential HTTP Range chunks instead of one fragile minutes-long
    // GET. Each chunk is its own short HTTP/1.0 GET+`Range` on a FRESH connection (Connection:
    // close) — many reliable short transfers inside the socket window that demonstrably works
    // (seconds-long MQTT/DHCP on the same association are rock-solid; only the single long GET
    // died mid-body — nebula finding 1b / IDF esp_https_ota partial_http_download). The running
    // SHA-256 composes across chunks (the writer accumulates), so the verify gate below is
    // UNCHANGED. A broken chunk resumes from `writer.written()` rather than restarting the whole
    // image; `OTA_FETCH_BUDGET` stays the overall cap. `chunk_retries` is surfaced to serial
    // (the fetch reboots on success, so an in-RAM diag counter wouldn't survive — serial is the
    // rig's forensic sink).
    const OTA_CHUNK: u32 = 48 * 1024;
    /// Consecutive zero-progress attempts before giving up (livelock guard inside the budget).
    const OTA_MAX_STALL: u32 = 6;
    /// #147: bounded per-chunk connect+handshake window. Chunk N+1 reuses the smoltcp socket right
    /// after chunk N's `Connection: close`; if that reconnect wedges (SYN dropped / server still
    /// holding the old half-open / stack mid-recycle) the handshake wait must fail FAST into the
    /// stall guard and retry on a FRESH ephemeral port — NOT spin against the 300 s global budget.
    /// That was the #147 bug: one wedged chunk 2 ate the whole fetch (11 attempts, each 206-served
    /// chunk 1 then a budget death). 8 s ≫ a healthy LAN handshake, so a real slow assoc still wins.
    const OTA_CHUNK_CONNECT: Duration = Duration::from_secs(8);
    /// #217: per-body-progress stall window. On an RX-deaf fetch leg the connection never delivers
    /// bytes AND never RECEIVES the server's FIN/RST (RX is dead), so the body read would otherwise
    /// spin to the 300 s global budget. If zero body bytes advance for this window, break the chunk
    /// into the existing stall guard (→ `STALL` after `OTA_MAX_STALL`), so a byte-0 / mid-body hang
    /// classifies in ~seconds not minutes, and #217 rung-2C reassocs before the retry. 8 s ≫ any
    /// healthy inter-packet gap, so a slow-but-alive link (which keeps advancing) never false-trips.
    const OTA_BODY_STALL: Duration = Duration::from_secs(8);

    // Variable-width decimal into `out` (Range byte-positions must NOT be zero-padded for all
    // servers); returns the digit count. `v` is a u32 → at most 10 digits.
    fn write_dec(mut v: u32, out: &mut [u8]) -> usize {
        if v == 0 {
            out[0] = b'0';
            return 1;
        }
        let mut tmp = [0u8; 10];
        let mut i = 0;
        while v > 0 {
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
            i += 1;
        }
        for j in 0..i {
            out[j] = tmp[i - 1 - j];
        }
        i
    }

    let mut range_ok = true; // flips false if chunk 0 returns 200 (server ignored Range)
    let mut chunk_retries: u32 = 0; // re-requests forced by a short/failed chunk
    let mut stall: u32 = 0; // consecutive zero-progress attempts
    // #188: throttle for the live MQTT progress publish. Seeded to NOW so the first loop fires it
    // immediately (a fetch that dies fast still leaves a death-point); ~5 s cadence after that so the
    // telemetry never dominates the download's airtime.
    let mut next_progress_pub = Instant::now();
    let chunk_n = announce.size.div_ceil(OTA_CHUNK); // total chunks (for the #139-followup fail diag)
    // #147: the stage the CURRENT chunk attempt is in — advanced as we pass connect → handshake →
    // send → recv, so whatever return fires below carries the precise failure point in the diag.
    let mut fail_point: u32 = ota_fail::NONE;

    while writer.written() < announce.size {
        // #139-followup/#147: keep the fail-diag snapshot current so ANY failure return below carries
        // how far the download got + the trouble counters + the stage it died in (the self-OTA
        // caller publishes it retained to smol/<id>/ota/diag — release images are serial-silent, so
        // this is the fleet-visible why).
        *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, fail_point));
        // #153: surface live byte progress for the UI tick's bottom edge.
        progress.set(crate::ota::OtaProgress { done: writer.written(), total: announce.size });
        // #188: throttled live progress → retained MQTT (viz + the death-point diagnostic). Best-effort;
        // reuses the tcp socket in this between-chunks idle window (the per-chunk recycle below re-cleans
        // + reconnects to the HTTP host). None ⇒ skipped entirely (byte-identical to the pre-#188 path).
        if let Some(pid) = progress_id {
            if Instant::now() >= next_progress_pub {
                next_progress_pub = Instant::now() + Duration::from_secs(5);
                // #335 STEP T: no ephemeral-port draw — the stack's allocator picks the
                // local port on connect (see `publish_ota_progress`'s `src_port`).
                let phase = if relay_mode { "relayfetch" } else { "self" };
                publish_ota_progress(
                    &mut sock, 0, pid,
                    writer.written(), announce.size, phase, tick,
                ).await;
            }
        }
        if tick() {
            log::warn!("smol OTA: aborted by long-press (slot untouched)");
            return false;
        }
        if Instant::now() > deadline {
            *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, ota_fail::DEADLINE));
            log::warn!("smol OTA: download timed out (slot untouched)");
            return false;
        }
        let off = writer.written();
        let end = core::cmp::min(off + OTA_CHUNK, announce.size) - 1; // inclusive last byte

        // #147: recycle the socket to a genuinely connectable state before this chunk. smoltcp's
        // `abort()` sets CLOSED *synchronously* but leaves the RST queued (it egresses only on a
        // later poll) and the stale 4-tuple/buffers in place until `connect()`'s `reset()` wipes
        // them. On-air the single post-abort poll wasn't reliably draining that, so chunk 2+
        // reconnected on a half-recycled handle and wedged. Pump the interface until the socket
        // reports CLOSED (RST flushed) with a bounded wait; if it never does, count a stall and
        // retry the whole chunk (fresh abort + new port) rather than reconnect on a dirty handle.
        // #335 STEP T: the recycle's mechanism survives verbatim in a different spelling.
        // The pre-T comment describes smoltcp's `abort()` leaving the RST QUEUED until a
        // later poll, so a chunk that reconnected on a half-recycled handle wedged.
        // embassy-net has the identical hazard and documents the identical remedy on
        // `abort()`: "callers should wait for a flush() to complete before dropping or
        // reusing the socket" (tcp.rs:427-429). `flush()` IS the "pump until the RST is
        // out" loop, so the bounded wait is preserved rather than dropped — losing it
        // would reintroduce the #147 wedge on chunk 2+.
        fail_point = ota_fail::RECYCLE;
        sock.abort();
        let recycle_cap = core::cmp::min(Instant::now() + OTA_CHUNK_CONNECT, deadline);
        let recycled = !embassy_futures::select::select(
            sock.flush(),
            embassy_time::Timer::after(remaining(recycle_cap)),
        )
        .await
        .is_second();
        if !recycled {
            chunk_retries += 1;
            stall += 1;
            if stall >= OTA_MAX_STALL {
                *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, ota_fail::RECYCLE));
                log::error!("smol OTA: socket would not recycle to a connectable state — aborting (slot untouched)");
                return false;
            }
            continue; // fail_point=RECYCLE rides the loop-top snapshot on the retry
        }
        // #335 STEP T: pre-T drew a fresh ephemeral port per chunk to avoid TIME_WAIT /
        // server half-open collisions on reuse. embassy-net's `connect` draws the local
        // port from the stack's allocator, which advances on every connect — so the
        // per-chunk freshness this line bought is still bought, by the allocator.
        //
        // #147: BOUNDED handshake, and CONNECT vs HANDSHAKE stay DISTINCT fail points.
        // embassy-net folds "issue the connect" and "wait for the handshake" into one
        // future, which invites collapsing both codes into one — that would corrupt the
        // #147 diagnostic, whose entire value is telling "never established" apart from
        // "SYN-ACK never came". `ConnectError` keeps them separable: `TimedOut` is the
        // handshake wedge, anything else is the connect refusal.
        fail_point = ota_fail::CONNECT;
        {
            let chunk_connect_deadline = core::cmp::min(Instant::now() + OTA_CHUNK_CONNECT, deadline);
            enum GiveUp {
                Abort,
                Global,
                Window,
            }
            let connect = sock.connect((IpAddress::Ipv4(ip), port));
            let give_up = async {
                loop {
                    if tick() {
                        return GiveUp::Abort;
                    }
                    if Instant::now() > deadline {
                        return GiveUp::Global;
                    }
                    if Instant::now() > chunk_connect_deadline {
                        return GiveUp::Window;
                    }
                    embassy_time::Timer::after(ABORT_POLL_SLICE).await;
                }
            };
            let mut window_elapsed = false;
            match embassy_futures::select::select(connect, give_up).await {
                embassy_futures::select::Either::First(Ok(())) => {}
                embassy_futures::select::Either::First(Err(e)) => {
                    // TimedOut ⇒ the handshake wedged; everything else ⇒ connect refused,
                    // which is the `CONNECT` marker set above and left standing here.
                    if matches!(e, embassy_net::tcp::ConnectError::TimedOut) {
                        fail_point = ota_fail::HANDSHAKE;
                    }
                    chunk_retries += 1;
                    stall += 1;
                    if stall >= OTA_MAX_STALL {
                        *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, fail_point));
                        log::error!("smol OTA: repeated TCP connect/handshake failures — aborting (slot untouched)");
                        return false;
                    }
                    continue;
                }
                embassy_futures::select::Either::Second(GiveUp::Abort) => return false,
                embassy_futures::select::Either::Second(GiveUp::Global) => {
                    fail_point = ota_fail::HANDSHAKE;
                    *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, fail_point));
                    log::warn!("smol OTA: TCP connect timed out (slot untouched)");
                    return false;
                }
                embassy_futures::select::Either::Second(GiveUp::Window) => {
                    window_elapsed = true;
                }
            }
            if window_elapsed {
                fail_point = ota_fail::HANDSHAKE;
                chunk_retries += 1;
                stall += 1;
                if stall >= OTA_MAX_STALL {
                    *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, ota_fail::HANDSHAKE));
                    log::error!("smol OTA: repeated TCP handshake wedges — aborting (slot untouched)");
                    return false;
                }
                continue;
            }
        }

        // Request the byte range [off, end]. Sent in pieces (no format buffer; « the 512 B tx ring).
        // `Range: bytes=<off>-<end>` — a 206-capable server returns exactly that slice; a server
        // that ignores Range answers 200 with the whole body (handled as a fallback on chunk 0).
        let mut rbuf = [0u8; 32];
        let mut rl = 6;
        rbuf[..6].copy_from_slice(b"bytes=");
        rl += write_dec(off, &mut rbuf[rl..]);
        rbuf[rl] = b'-';
        rl += 1;
        rl += write_dec(end, &mut rbuf[rl..]);
        {
            fail_point = ota_fail::SEND;
            // #335 STEP T: the same seven pieces, in the same order, through the same
            // short-circuiting `&&` — `tcp_send` (already deadline- and abort-bounded)
            // stands in for the non-blocking `send_slice`, which could only fail on a
            // dead socket because the request is far smaller than the tx ring.
            let ok = tcp_send(&mut sock, b"GET ", deadline, tick).await
                && tcp_send(&mut sock, path.as_bytes(), deadline, tick).await
                && tcp_send(&mut sock, b" HTTP/1.0\r\nHost: ", deadline, tick).await
                && tcp_send(&mut sock, host.as_bytes(), deadline, tick).await
                && tcp_send(&mut sock, b"\r\nRange: ", deadline, tick).await
                && tcp_send(&mut sock, &rbuf[..rl], deadline, tick).await
                && tcp_send(&mut sock, b"\r\nConnection: close\r\n\r\n", deadline, tick).await;
            if !ok {
                chunk_retries += 1;
                stall += 1;
                if stall >= OTA_MAX_STALL {
                    *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, ota_fail::SEND));
                    log::error!("smol OTA: repeated request-send failures — aborting (slot untouched)");
                    return false;
                }
                continue;
            }
        }

        // #gateway-election fetch-leg instrumentation: the handshake COMPLETED (may_send true above),
        // so a byte-0 failure is post-connect — log that the request went out so serial shows whether
        // the RESPONSE arrives (rx_total below) vs the handshake (which we already passed).
        log::info!(
            "smol OTA: chunk range {}-{} GET sent (TCP up) — awaiting 206",
            off,
            end
        );
        // Drain this chunk's response into the writer (streaming; headers validated once/chunk).
        let chunk_start = writer.written();
        let mut header_buf = [0u8; 512];
        let mut header_len = 0usize;
        let mut headers_done = false;
        let mut bad = false;
        // #gateway-election fetch-leg RX instrumentation: total bytes the socket delivered this chunk.
        // 0 at break ⇒ RX-DEAF (handshake ok but no response bytes — the coexist/RF starvation);
        // >0 with bad ⇒ a NON-206 / garbled response (logged verbatim below). Distinguishes the two.
        let mut rx_total = 0usize;
        // #217: per-body-progress stall timer (see OTA_BODY_STALL). Tracks body advance so a byte-0
        // hang on an RX-deaf, never-closing connection falls through to the outer stall guard FAST
        // instead of spinning to the global DEADLINE.
        let mut last_body_advance = Instant::now();
        let mut body_seen = writer.written();
        loop {
            if tick() {
                log::warn!("smol OTA: aborted by long-press (slot untouched)");
                return false;
            }
            let mut closed = false;
            {
                // #335 STEP T: `iface.poll` + `can_recv()` becomes a BOUNDED readability
                // wait. Bounded, not a bare `read().await`, because this loop still has to
                // re-poll the #20 button and run the #217 body-stall timer below — the
                // whole point of that timer is that an RX-deaf peer never closes and never
                // sends, which is exactly the case where an unbounded await never returns.
                let ready = !embassy_futures::select::select(
                    sock.wait_read_ready(),
                    embassy_time::Timer::after(ABORT_POLL_SLICE),
                )
                .await
                .is_second();
                if ready {
                    // smoltcp's `recv(f)` and embassy-net's `read_with(f)` take the same
                    // `FnOnce(&mut [u8]) -> (consumed, R)` shape, so the drain closure below
                    // is carried over unchanged.
                    let outcome = sock.read_with(|data| {
                        rx_total += data.len(); // #gateway-election: count every delivered byte
                        if !headers_done {
                            let take = core::cmp::min(header_buf.len() - header_len, data.len());
                            if take == 0 {
                                bad = true;
                                return (0, false); // headers exceed the buffer → give up
                            }
                            header_buf[header_len..header_len + take]
                                .copy_from_slice(&data[..take]);
                            header_len += take;
                            if let Some(bstart) = crate::net::http::header_end(&header_buf[..header_len]) {
                                // #gateway-election byte-0 FIX: parse the HEADER SLICE (`..bstart`),
                                // NOT the whole buffer — when the header + start of the binary body
                                // coalesce into one segment, feeding the body to from_utf8 made the
                                // status parse None → the fetch died at byte 0 on a perfectly good 206.
                                match crate::net::http::status_code(&header_buf[..bstart]) {
                                    Some(206) => {} // Partial Content — Range honoured
                                    Some(200) if off == 0 => {
                                        // Server ignored Range → full-body fallback (the old
                                        // single-GET path). Validate Content-Length == size as
                                        // before; this GET is NOT resumable (checked after drain).
                                        range_ok = false;
                                        if let Some(cl) =
                                            crate::net::http::content_length(&header_buf[..bstart])
                                        {
                                            if cl != announce.size {
                                                bad = true;
                                                return (take, false); // length mismatch → abort
                                            }
                                        }
                                    }
                                    other => {
                                        // #gateway-election fetch-leg diag: log the ACTUAL status + the
                                        // raw response head so serial shows whether the server sent a
                                        // non-206 (404/416/…) or a GARBLED header (partial RX). This is
                                        // the definitive RX-deaf-vs-parse discriminator team-lead needs.
                                        let n = header_len.min(96);
                                        log::error!(
                                            "smol OTA: NON-206 st={:?} range {}-{} rx={}B — head: {:?}",
                                            other,
                                            off,
                                            end,
                                            rx_total,
                                            core::str::from_utf8(&header_buf[..n]).unwrap_or("<non-utf8>")
                                        );
                                        bad = true; // non-206 range reply (or 200 mid-stream)
                                        return (take, false);
                                    }
                                }
                                headers_done = true;
                                let fed = writer.feed(&header_buf[bstart..header_len]);
                                if !fed {
                                    bad = true; // flash write error
                                }
                                return (take, fed);
                            }
                            (take, true) // headers still arriving
                        } else {
                            let fed = writer.feed(data);
                            if !fed {
                                bad = true; // flash write error
                            }
                            (data.len(), fed)
                        }
                    }).await;
                    match outcome {
                        Ok(true) => {}
                        Ok(false) => closed = true, // bad header / flash error → end this chunk
                        Err(_) => closed = true,
                    }
                } else if !sock.may_recv() {
                    closed = true; // peer closed (Connection: close) + rx drained → chunk complete
                }
            }
            // #335 STEP T: the pre-T "poll AGAIN right after draining" existed to push the
            // reopened receive window (+ its ACK) onto the wire in the SAME iteration,
            // halving the window-closed gap that made the transfer RTT-bound. `net_task`
            // now owns that egress and is runnable the moment this task next awaits — the
            // bounded readability wait at the top of the loop is that yield. The property
            // the line bought is therefore kept; only the mechanism moved.
            // #217: fetch-leg stall detection (see OTA_BODY_STALL init above). Body advanced → reset
            // the timer; else if it has been silent for OTA_BODY_STALL, break the chunk so the outer
            // stall guard counts a zero-progress attempt → STALL fast (not a 300 s DEADLINE spin).
            if writer.written() > body_seen {
                body_seen = writer.written();
                last_body_advance = Instant::now();
            } else if Instant::now() > last_body_advance + OTA_BODY_STALL {
                break;
            }
            if writer.written() >= announce.size {
                break; // whole image done
            }
            if closed {
                break; // this chunk's connection ended → outer loop resumes from written()
            }
            if Instant::now() > deadline {
                *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, ota_fail::DEADLINE));
                log::warn!("smol OTA: download timed out (slot untouched)");
                return false;
            }
        }

        // #gateway-election fetch-leg RX instrumentation: the decisive line. rx=0 ⇒ handshake ok but
        // ZERO response bytes = RX-DEAF (coexist/RF starvation — the fetch-leg deafness). rx>0 + bad ⇒
        // a real non-206/garbled reply (logged verbatim above). rx>0 + !headers_done ⇒ a truncated
        // header (partial RX). Lets serial pinpoint the failure without a pcap.
        log::info!(
            "smol OTA: chunk drained — rx={}B body={}B headers_done={} bad={}",
            rx_total,
            writer.written().saturating_sub(chunk_start),
            headers_done,
            bad
        );
        if bad {
            *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, ota_fail::STATUS));
            log::error!("smol OTA: bad HTTP status/length on range {off}-{end} (slot untouched)");
            return false;
        }
        if !range_ok && writer.written() < announce.size {
            // A 200 server re-sends from 0, so an incomplete full-body GET can't be resumed
            // (that's the OLD failure mode). Fail cleanly rather than double-write.
            *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, ota_fail::FALLBACK));
            log::error!(
                "smol OTA: server ignored Range (200) and the single GET died mid-body — not resumable"
            );
            return false;
        }
        // Progress accounting: a chunk that advanced resets the stall guard; a chunk that
        // delivered fewer bytes than requested (broke early) forces re-requesting the remainder.
        if writer.written() > chunk_start {
            stall = 0;
            if range_ok && writer.written() <= end && writer.written() < announce.size {
                chunk_retries += 1; // short chunk → remainder re-requested next iteration
            }
        } else {
            chunk_retries += 1;
            stall += 1;
            if stall >= OTA_MAX_STALL {
                *fail = Some((writer.written() / OTA_CHUNK, chunk_n, chunk_retries, stall, ota_fail::STALL));
                log::error!(
                    "smol OTA: {OTA_MAX_STALL} zero-progress attempts at offset {off} — aborting (slot untouched)"
                );
                return false;
            }
        }
    }

    log::info!(
        "smol OTA: image received — {} B over Range chunks ({} chunk retries)",
        writer.written(),
        chunk_retries
    );

    // Integrity gate (exact size + SHA-256) AND #32 authenticity gate (Ed25519 over the
    // signed manifest "build|size|sha256hex"). BOTH must pass before otadata is touched;
    // either failure discards with the good slot still active. `finalize` runs FIRST
    // (flushes the last stage → the integrity proof); `verify_signature` is a pure,
    // fail-closed, panic-free check. Coverage: reaching here at all requires a 5-field
    // signed announce (`parse_announce` `splitn(5)`) → a MISSING sig is a 4-field announce
    // that never parses → never fetched (reject-missing = the parser). This gate is the
    // reject-BAD-sig half. Together: accept-good only. (#32 always-enforces — with strict
    // `splitn(5)` a require-off flag would only fail-OPEN on a bad 5-field sig, pointless;
    // the "deliver #32 UNSIGNED" rollout is a publish-format choice — a 4-field announce
    // pre-#32 boards parse — not a board flag.)
    // #349: `finalize` now returns WHICH gate refused — integrity, or suitability (the image is
    // intact and authentic but built for a different board). Both still leave otadata untouched,
    // so the good slot boots either way; they are separated only so the retained diag can name
    // the real problem.
    let outcome = writer.finalize(announce.size, &announce.sha256);
    if outcome.is_ok() && crate::ota::verify_signature(announce.signed_msg(), announce.sig()) {
        // #188 follow-up: publish ONE final progress line at `done == total`, so the retained topic
        // describes the most recent OUTCOME rather than the most recent FAILURE.
        //
        // Without it a successful fetch leaves the last THROTTLED value (up to 5 s / one chunk short
        // of complete) retained for ever, and a subscriber replaying it sees a transfer that appears
        // to have stopped mid-image. That ghost cost real debugging today: a leftover 1228800/1435280
        // from the 906 roll read as a live death-point on boards that had already completed 907 — and
        // a retained value satisfies a "frozen for 30 s" test for free, because it never changes.
        //
        // It is free of the thing the 5 s throttle exists to protect: this runs AFTER the last byte is
        // downloaded and verified, so it cannot take airtime from a download. One publish per
        // successful fetch, best-effort, swallowed on failure like the throttled one.
        //
        // Placed AFTER the verify gate deliberately — publishing `done == total` on bytes that then
        // failed SHA/ed25519 would just be a better-dressed lie. A verify failure keeps its own
        // `at=verify` fail-diag and leaves progress showing how far it really got.
        //
        // Keeps the existing `relayfetch`/`self` phase tokens rather than inventing a `done` phase, so
        // no consumer's parser has to learn a new value: `done == total` IS the completion signal.
        if let Some(pid) = progress_id {
            // #335 STEP T: see above — the local port comes from the stack's allocator.
            let phase = if relay_mode { "relayfetch" } else { "self" };
            publish_ota_progress(
                &mut sock, 0, pid,
                announce.size, announce.size, phase, tick,
            ).await;
        }
        if relay_mode {
            // #40: the gateway staged+verified a leaf's image into ITS inactive slot; do
            // NOT activate (this board isn't the one being updated). Hand back the slot so
            // the relay reads it back chunk-by-chunk over ESP-NOW.
            log::info!("smol #40: relay image staged+VERIFIED in the inactive slot (not activated)");
            *staged_slot = Some(target);
            return true;
        }
        log::info!("smol OTA: image VERIFIED (SHA-256 + ed25519) — activating the new slot");
        crate::ota::activate(target, announce.build, false); // self-OTA → confirm via DHCP
        false // reached only if the otadata write failed
    } else if let Err(crate::ota::FinalizeFail::Target(why)) = outcome {
        // #349: the download completed, the bytes are intact — and the image is not for this
        // board. `smol/ota/staged` is retained FLEET-WIDE, so every board sees every
        // announcement; with the fleet spanning C3-OLED / C3-SuperMini / C6 / S3 this is the
        // ordinary way a board meets an image it must not install, not an exotic one. Reported
        // at its own `at=tgt-*` code rather than as `verify`, because "someone staged the wrong
        // image" and "the transfer corrupted" want completely different operator responses.
        *fail = Some((
            chunk_n,
            chunk_n,
            chunk_retries,
            stall,
            ota_fail::TARGET_BASE + why.code() as u32,
        ));
        log::error!(
            "smol #349: image REFUSED — intact and authentic, but not for this board ({}) — discarded (good slot intact)",
            why.label()
        );
        false
    } else {
        // #139-followup: the download COMPLETED but the integrity/authenticity gate rejected it
        // (corrupt/truncated/bad-sig). Record K=N (all chunks fetched) + at=verify so the fleet diag
        // distinguishes a verify failure from a mid-download death.
        *fail = Some((chunk_n, chunk_n, chunk_retries, stall, ota_fail::VERIFY));
        log::error!("smol OTA: verify FAILED (size/SHA-256 or ed25519 signature) — discarded (good slot intact)");
        false
    }
}
