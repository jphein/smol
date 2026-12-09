//! smol — UNIFIED ESP32-C3 SuperMini firmware (one `no_std` esp-hal binary).
//!
//! A single binary with a **BOOT-button menu** dispatching between modes that
//! all share the OLED, the on-board sensors, and (under `espnow`) the ESP-NOW
//! radio + blue LED:
//!
//!   * **Clock** — big HH:MM (FONT_10X20) + an alternating sensor/label line;
//!     NTP-synced at boot (Phase 2/3).
//!   * **Snake** — single-player Snake on the 72×40 grid (`src/snake.rs`).
//!   * **Bench** — live ESP-NOW link stats (`src/bench.rs`); `espnow` only.
//!
//! Wiring: OLED I²C SDA=GPIO5 SCL=GPIO6 (0x3C, 72×40); blue LED GPIO8
//! (active-low); BOOT button GPIO9 (active-low, internal pull-up); battery ADC
//! on GPIO4.
//!
//! ## Modes vs. features (what each build contains)
//!
//! | Build                       | Menu items          | Radio / LED           |
//! |-----------------------------|---------------------|-----------------------|
//! | default (`cargo build`)     | Clock, Snake        | none                  |
//! | `--features wifi`           | Clock, Snake        | WiFi/NTP burst at boot|
//! | `--features espnow` (FULL)  | Clock, Snake, Bench | WiFi/NTP + ESP-NOW + LED |
//!
//! Bench and everything ESP-NOW-specific is `cfg`-gated behind `espnow`, so the
//! smaller builds still compile and run Clock + Snake. The blue-LED peer-state
//! machine and the boot WiFi/NTP fast-blink run in the BACKGROUND across *all*
//! modes in the `espnow` build (the LED reflects the ESP-NOW link no matter which
//! mode is on screen).
//!
//! ## Controls (single BOOT button — see `src/input.rs` / `src/menu.rs`)
//!
//! Short tap vs. long press (~700 ms), debounced. In the **Home** menu a short
//! tap moves the selection and a long press enters the highlighted mode; inside
//! any mode a long press returns to Home. Mode-specific short-tap actions: Snake
//! turns (clockwise) / restarts on the death screen; Clock and Bench ignore taps.

#![no_std]
#![no_main]
// #335 P1.0 (edition 2024): let-chains are stable in 2024, so `collapsible_if` can now suggest
// folding `if a { if let Some(b) = c { … } }` into a single let-chain. It is NOT a pre-existing
// baseline lint — at edition 2021 clippy could not make the suggestion and the tree was clean.
// The bump therefore opens 38 fresh sites across 10 files, 23 of them in the two largest files
// (mode.rs 7.5k lines, wifi.rs 6.2k). Collapsing them here would bury a 4-line edition change in
// a 38-site reflow of exactly the files Phase 1 P1.2–P1.5 rewrite, and would make this step
// non-revertible in practice. Allowed crate-wide so the `clippy -D warnings` gate stays green on
// every tier; the collapse is a separate mechanical cleanup with no Embassy content.
// TODO(#335 follow-up): collapse the 38 nested ifs and drop this allow.
#![allow(clippy::collapsible_if)]

// Phase 3 (espnow) stores inbound ESP-NOW messages as owned Strings for display.
#[cfg(feature = "espnow")]
extern crate alloc;

use embedded_graphics::{
    mono_font::{ascii::FONT_5X8, ascii::FONT_6X10, MonoTextStyleBuilder},
    pixelcolor::BinaryColor,
    prelude::*,
    text::{Baseline, Text},
};
use esp_backtrace as _;

// --- OTA (issue #6, `wifi` builds only) ----------------------------------
// The ESP-IDF app descriptor the OTA-aware bootloader reads to validate an image
// (spec ledger V4); also re-enables espflash v4's save-image path. Crate-root scope.
#[cfg(feature = "wifi")]
esp_bootloader_esp_idf::esp_app_desc!();

// MF-2 (OTA safety net, spec §4.3): esp-backtrace's `custom-halt` (turned on via
// the `wifi` feature) calls this at the HALT step, AFTER it prints the panic +
// backtrace. We RESET instead of the stock `loop {}` so a panicking OTA image
// re-enters the bootloader → the next boot runs app-side self-rollback (and the
// bootloader auto-reverts too, if it was built with rollback enabled). rc.0 puts
// `software_reset` in `esp_hal::system`, NOT `esp_hal::reset` (spike-verified).
#[cfg(feature = "wifi")]
// edition 2024: `no_mangle` is now an unsafe attribute (symbol-name control).
#[unsafe(no_mangle)]
extern "Rust" fn custom_halt() -> ! {
    // #70 observability: record that THIS reset was a PANIC before we reboot. A panic halts
    // here → software_reset, which the SoC logs as a plain `CoreSw` (same as an intentional
    // reboot / OTA activate) — so the DIAG record would show `rr=sw` and hide the crash. The
    // RTC-fast panic marker (read+cleared next boot) recovers `rr=panic`. Set BEFORE the reset.
    ota::mark_panic();
    esp_hal::system::software_reset()
}

use esp_hal::{clock::CpuClock, delay::Delay, time::Instant, time::Rate};
// The OLED I2C stack is the C3-family panel path; the S3 (#398) drives an SPI ILI9341V
// through `s3_oled` instead, so these imports are chip-cfg'd with their consumer.
#[cfg(not(feature = "esp32s3"))]
use esp_hal::i2c::master::{BusTimeout, Config as I2cConfig, I2c, SoftwareTimeout};
// #335 P1.2: the bare-metal `#[main]` entry survives ONLY on the no-radio tier. Under `wifi` the
// entry is `#[esp_rtos::main]`, which emits its own `#[esp_hal::main] fn main()` wrapper — naming
// `main` here as well would be an unused import there.
#[cfg(not(feature = "wifi"))]
use esp_hal::main;
// #335 P1.2: the scheduler's two peripherals. Hoisted here from net/wifi.rs and net/mode.rs, which
// each used to derive them from the `WifiPeripherals` bundle and call `esp_rtos::start` themselves.
#[cfg(feature = "wifi")]
use esp_hal::{interrupt::software::SoftwareInterruptControl, timer::timg::TimerGroup};
// #335 P1.2: `#[esp_rtos::main]` expands to `async fn __embassy_main(spawner: Spawner)`, so the
// type has to be nameable at this scope even though P1.2 itself does not spawn anything.
#[cfg(feature = "wifi")]
use embassy_executor::Spawner;
#[cfg(not(feature = "esp32s3"))]
use ssd1306::{prelude::*, size::DisplaySize72x40, I2CDisplayInterface, Ssd1306};
// `DisplayConfig::init` inits the PLAIN Ssd1306 (non-cast builds). Under `feature =
// "cast"` the display is the `CastOled` tee, whose inherent `init()` forwards to the
// inner panel (it imports `DisplayConfig` itself), so `main` no longer names the trait.
#[cfg(all(not(feature = "cast"), not(feature = "esp32s3")))]
use ssd1306::mode::DisplayConfig;

// App-plugin framework (issue #7): the `Oled` alias, `Ctx`, `Plugin` trait,
// `AppKind`/`App` enum + centralized dispatch, and the `REGISTRY` that
// auto-builds the menu. The dispatch keystone every screen plugs into.
mod app;
// #398: the S3 (ES3C28P) board truth + display backend. Chip-cfg'd MODULES, not board
// features (#352's standing rule) — `esp32s3` is a CHIP feature, which is the allowed axis.
#[cfg(feature = "esp32s3")]
mod board_s3;
#[cfg(feature = "esp32s3")]
mod s3_oled;
// #300 The Bard — on-device tiny-LLM storyteller. Radio-free (rides `hw`), so it can ship in
// every tier; the 277 KB model is `.rodata` (XIP flash) and its scratch is `.bss`.
#[cfg(feature = "bard")]
mod bard;
// Tapstone (smol issue 10) — the shrine's Game + Chain + arbiter commit path over the vendored
// rules engine. Radio-free (rides `hw`), like `bard`: the engine is local, the mesh only delivers
// records to it. At crate root, not under a `tapstone/` directory, for the reason the note below
// spells out — `tools/check_exclusions.py` reads tier ownership off the PATH, and one file needs
// no directory to own.
#[cfg(feature = "tapstone")]
mod tapstone;
// #434 the stack instrument, at crate root because that is where it BELONGS: it depends on
// nothing but two linker symbols, and living under `bard/` is what welded `stack-paint` to a
// composition that (post-#391) no longer boots. The move is not cosmetic — this repo encodes tier
// ownership in the PATH, and `tools/check_exclusions.py` enforces it: a file under `src/bard/`
// contributing code while `bard` is OFF is a gate failure, which is exactly what a `#[path]`
// shim earned on the first attempt. `paint` is dependency-free, so `stack-paint-lite` = the FLEET
// composition + this, which is the only composition whose high-water anyone actually wants.
#[cfg(feature = "paint")]
mod stack_paint;
// #348 per-chip memory budgets as data, with the heavy features predicated on them. Pure
// consts + const-eval assertions: it emits NO code and is unconditional so the predicates are
// evaluated by every build, including `default`. ⚠️ Moves to `smol-core` (#347 Phase 2).
mod budget;
// #197 transient on-glass toast overlay — a general primitive (also the mesh-RPG substrate),
// composited over the active screen from the render loop; never persisted.
mod toast;
// ABOUT screen (identity + provenance + OTA stub) and CLOCK screen — both
// plugins, compiled in EVERY build (identity/time need no radio).
mod about;
mod clock;
// #282 SIGIL screen — the node's identity nameplate (fantasy name + version sigil). Its own
// navigable plugin + menu row; compiled in EVERY build (identity needs no radio, like About).
mod sigil;
// #274 follow-up: the two display-text truncators, named for their unit (`clip_bytes` /
// `clip_chars`). PURE — host-tested verbatim by `experiments/clip_verify`. `wifi`-gated because
// the consumers span tiers: batt/grid are wifi, bench/rssi/ota_screen are espnow. The previous
// shared home (rssi.rs) is espnow-only, which is why batt/grid could not share it.
#[cfg(feature = "wifi")]
mod textclip;
// BENCH mode (ESP-NOW link stats + mesh roster). ESP-NOW-only.
#[cfg(feature = "espnow")]
mod bench;
// BOOT button (GPIO9) debounce + short/long gesture detection. Always compiled.
mod input;
// Blue status LED on GPIO8 (drives the ESP-NOW peer state). ESP-NOW-only, but
// the module only needs esp-hal GPIO so it could be reused elsewhere.
#[cfg(feature = "espnow")]
mod led;
// #45 CUSTOM screen — per-node user text/entities, driven by the relayed CFG key `Y`.
// espnow-only (the config only ever arrives over the radio path), like `led`.
#[cfg(feature = "espnow")]
mod custom;
// Home menu + AppMode dispatcher enum. Always compiled.
mod menu;
// WiFi/SNTP (Phase 2) + ESP-NOW/radio switching (Phase 3). Feature-gated inside.
mod net;
// Single-player Snake. Always compiled (needs only the display).
mod snake;
// MMO Mesh Snake over ESP-NOW (issue #5): vendored pure core + radio/render glue.
// espnow-only (needs the mesh) → zero code in default/wifi builds.
#[cfg(feature = "espnow")]
mod mesh_snake;
// #58/#60 shared RSSI smoothing + proximity mapping for the roster-consuming screens.
// espnow-only (consumes the mesh roster); no new frames / no radio traffic.
#[cfg(feature = "espnow")]
mod rssi;
// #58 Marauder's Watch — every other node by name + a signal-strength glyph (roster RSSI).
#[cfg(feature = "espnow")]
mod watch;
// #60 treasure-hunt — RSSI warmer/colder game over the roster.
#[cfg(feature = "espnow")]
mod hunt;
// #151 Finder — hands-free auto-nearest placement/range meter (roster RSSI). Pure read,
// no new frames; reuses the #58/#60 rssi.rs smoothing + proximity helpers. espnow-only.
#[cfg(feature = "espnow")]
mod finder;
// #57 The Mesh Familiar (flagship): one living creature that inhabits exactly one
// board at a time + MIGRATES across the mesh. The FAM frame codec + the always-on
// holder/arbitration/migration state machine + the procedural renderer. espnow-only
// (needs the radio) → zero code in default/wifi builds (default-build invariant).
#[cfg(feature = "espnow")]
mod familiar;
// On-board sensors: battery ADC on GPIO4, always on; chip die-temp only where the
// silicon has the sensor (`has-tsens` — measured C3 ✓ C6 ✓ C5 ✗ S3 ✗).
mod sensors;
// #72 IO/component registry (ESPHome inverted): the digital-`Flex` driver menu +
// runtime pin-map for the free GPIOs (0/1/3/7/10), configured live over the #56
// keyed-CFG `G` channel — no recompile. Default-OFF (`io` feature, implies `espnow`)
// so the default/wifi/espnow builds are BYTE-FREE of it (#44). v1 = digital in/out.
#[cfg(feature = "io")]
mod io;
// #43 display units (°F/°C · 12h/24h): the fleet-global `Units` config + wire parse.
// Always compiled — the CLOCK screen (universal) renders through it; only espnow nodes
// receive a config (the relay/apply path is radio-only, like the screen/LED channels).
mod units;
// HA battery-voltage screen (Batt): the display-only Plugin + its `BattCache`,
// filled by the WiFi burst's MQTT downlink (SUBSCRIBE `smol/display/batt`; see
// net/wifi.rs) — the fetch needs the radio (espnow ⊃ wifi); default build omits it.
#[cfg(feature = "wifi")]
mod batt;

// HA grid-power screen (Grid, issue #16): the display-only Plugin + its `GridCache`,
// twin of Batt — filled by the same WiFi burst (SUBSCRIBE `smol/display/grid`).
#[cfg(feature = "wifi")]
mod grid;

// OTA self-update engine (issue #6): announce parse/gate, streaming image writer
// (HTTP body → flash + HW-SHA), otadata slot activate, and the first-boot
// self-test/rollback (MF-1). Needs radio + flash-from-running-fw → wifi-only.
#[cfg(feature = "wifi")]
mod ota;

// #40 leaf-mesh-OTA transport (OTAM/OTAD/OTAN wire codec + leaf receive session +
// gateway relay orchestration). espnow-only (the mesh + the ed25519 verify live there);
// the default/wifi-only builds link NONE of it.
#[cfg(feature = "espnow")]
mod ota_mesh;

// #161 the dedicated on-board OTA screen (receiving / feeding / self-fetch): a full-glass
// progress display that auto-takes over while an update is in flight. Supersedes #153's 1-px
// edge. Pure presentation over the OtaProgress cell + the leaf receive session — no radio
// traffic, no wire change. espnow-only (the OTA-display path is likewise espnow-gated).
#[cfg(feature = "espnow")]
mod ota_screen;

// #548 the Tapstone USB-serial gateway: `@TS1 ` lines on the USB-Serial-JTAG <-> MATCH frames on
// the mesh, WiFi off, never the crown. Only in a `tapstone-gw` build (targets/c3-tapstone-gw).
#[cfg(feature = "tapstone-gw")]
mod ts_gw;
// tapstone#132 (c): the shrine station (its seat is tapstone_proto::shrine).
#[cfg(feature = "tapstone-station")]
pub(crate) mod tapstone_station;
// tapstone 0033: the voice clips' header and IMA-ADPCM decoder (pure; the host lib shares it).
// Its one user is the S3 station's voice; a C3 station has no codec.
// Two stacked gates (both must hold), not `all(...)`: tools/check_exclusions.py (#351) reads each
// `#[cfg(feature = …)]` line as one gate and refuses a compound cfg it cannot model.
#[cfg(feature = "tapstone-station")]
#[cfg(feature = "esp32s3")]
mod shrine_voice;
// The station's card-tap grammar (tapstone 0009/0032/0036), pure; the host lib shares it. Its
// one user is the S3 station's reader.
#[cfg(feature = "tapstone-station")]
#[cfg(feature = "esp32s3")]
mod shrine_taps;
// The S3 station draws on the raw colour panel; `cast`'s tee would wrap it and mirror only the
// 1-bit image, so the two are not combined there. (A C3 station is headless and draws nothing.)
#[cfg(all(feature = "tapstone-station", feature = "esp32s3", feature = "cast"))]
compile_error!("tapstone-station draws the colour panel itself; build it without `cast`");

// LOCAL git-ignored WiFi credentials, used by the `wifi`/`espnow` radio bring-up.
#[cfg(feature = "wifi")]
mod secrets;

// Per-board config (issue #19): git-ignored identity/config knobs (NODE_ID +
// DEFAULT_APP), moved OUT of this tracked file so a per-board build dirties NOTHING
// tracked → clean version stamp on every board. UNCONDITIONAL (NODE_ID feeds the
// node name in all builds). Fresh clone: `cp src/board.rs.example src/board.rs`.
mod board;
pub(crate) use board::{DEFAULT_APP, DEFAULT_PAGE, NODE_ID};

/// #40 IDENTITY (runtime): the node's LOGICAL id. In the DEFAULT build this is EXACTLY
/// the compile-time `NODE_ID` const — no flash, no new symbols — so the guaranteed-green
/// baseline is byte-unaffected (prove via symbol absence, not the git-stamped ELF bytes).
/// In wifi/espnow builds the id is read ONCE from the `nvs` partition (seeded from the
/// baked const on first boot after an erase-flash) and cached — so a SINGLE shared OTA
/// image can serve the whole fleet without any node stealing the baked default id.
#[cfg(not(feature = "wifi"))]
#[inline(always)]
pub(crate) fn node_id() -> u8 {
    NODE_ID
}

/// #40-style IDENTITY, hardware-variant axis: did the OLED answer on I2C at boot? The fleet
/// runs ONE C3 image on TWO boards — the OLED board and the screenless SuperMini — and the
/// only place the hardware states which one it is, is the display-init NACK (see the HEADLESS
/// tolerance block below in `main`). Recorded once so the HA discovery `model` can name the
/// actual board (`wifi::device_extras()`) instead of calling half the fleet "OLED".
///
/// #352: this bool is the RUNTIME half of [`net::profile::BoardProfile`] — the compile-time half
/// is `net::target::SELF_CHIP`, and the two meet in exactly one place, `wifi::device_extras()`.
/// If you need "which board is this?" anywhere else, build a `BoardProfile` there rather than
/// reading this flag and re-deciding: the second decision is how the label drifts.
/// Same `static mut` discipline as `NODE_ID_CACHE`: rv32imc has no atomics, but this is
/// written ONCE on the single-threaded boot path before the net loop exists, then read-only —
/// no ISR ever touches it. wifi-gated so the default build stays byte-free of it (#44).
#[cfg(feature = "wifi")]
static mut HEADLESS: bool = false;

/// True on a board whose OLED never answered (a SuperMini, or a dead panel — the firmware
/// cannot tell those apart, and does not claim to).
#[cfg(feature = "wifi")]
pub(crate) fn headless() -> bool {
    // SAFETY: written only during single-threaded boot, before any caller of this fn runs.
    unsafe { *core::ptr::addr_of!(HEADLESS) }
}

/// See the `not(wifi)` twin above. rv32imc has no atomics, so the one-time-init cache is a
/// `static mut` — alias-safe because it is read/written ONLY from the single-threaded boot
/// path + main loop (no ISR touches it), the same discipline as the OTA scratch statics.
#[cfg(feature = "wifi")]
pub(crate) fn node_id() -> u8 {
    static mut NODE_ID_CACHE: Option<u8> = None;
    // SAFETY: single-caller (boot/main loop, never an ISR) → the read-modify-write is
    // race-free; `addr_of_mut!` avoids forming a reference to the `static mut`.
    unsafe {
        let p = core::ptr::addr_of_mut!(NODE_ID_CACHE);
        if let Some(id) = *p {
            id
        } else {
            let id = ota::resolve_node_id();
            *p = Some(id);
            id
        }
    }
}

use app::{App, Ctx, Transition};
use input::Button;

/// Compile-time clock start, encoded as seconds-since-midnight. With no NTP
/// source (default build) the clock free-runs from here. (12:34:56.)
const START_SECONDS_OF_DAY: u32 = 12 * 3600 + 34 * 60 + 56;
/// Local timezone offset from UTC, in seconds. Pacific is -7h (PDT, summer);
/// switch to `-8 * 3600` for PST in winter. `pub(crate)` so the CLOCK plugin
/// (`clock.rs`) can render seconds-of-day from `ctx.unix_now`.
pub(crate) const TZ_OFFSET_SECONDS: i64 = -7 * 3600;

// NODE_ID and DEFAULT_APP moved to the git-ignored `board.rs` (issue #19) — see the
// `mod board;` + `pub(crate) use` above. Referenced crate-wide as `crate::NODE_ID` /
// `crate::DEFAULT_APP` exactly as before (the re-export preserves every call site).

/// Render/poll sub-tick period (ms). Fast enough for a smooth ~10 Hz LED blink,
/// responsive button polling, and a snappy Snake; the clock and OLED still only
/// advance/redraw on their own schedules so the I²C bus isn't hammered.
pub(crate) const SUBTICK_MS: u32 = 20;

/// #434: how often the `paint` instrument reports its high-water. 10 s matches the coexist-soak
/// report cadence, which is the other "read this off the bench serial" line in this loop — one
/// cadence to learn rather than two. Only compiled with the instrument.
#[cfg(feature = "paint")]
pub(crate) const PAINT_REPORT_MS: u64 = 10_000;

/// #70/#49 observability: LEAF DIAG-record broadcast cadence (ms). Deliberately slow — the diag
/// signals are slow-moving, so a 60 s beat keeps mesh airtime negligible.
#[cfg(feature = "espnow")]
const DIAG_CADENCE_MS: u64 = 60_000;
/// #70/#49 + #114 U2: minimum spacing between EXPEDITED diag broadcasts (ms) — the per-node rate
/// cap on off-cadence diags. Bounds BOTH a BOOT-button press-mash (#70) and a #114 config-apply
/// flap (a misbehaving HA automation toggling LED/units/plugins) so neither can flood the mesh.
/// COALESCED: `diag_dirty` is a single latch, so any number of changes between broadcasts collapse
/// into ONE expedited diag carrying the latest state. 5 s (team-lead #114 cap "≤1 per ~5 s"); the
/// steady-state cadence (`DIAG_CADENCE_MS`) is unchanged.
#[cfg(feature = "espnow")]
const DIAG_EXPEDITE_MIN_MS: u64 = 5_000;

/// Minimum time the boot splash (node name + firmware version) stays on screen,
/// even when radio bring-up was instant (default build). The espnow/wifi NTP burst
/// usually already exceeds this, so the splash naturally rides the burst window.
const SPLASH_MIN_MS: u64 = 2_000;

/// #20 (UI-during-WiFi-sync) tunables — all `cfg(espnow)` so the default/wifi
/// builds stay byte-identical. Redraw cadence for the in-burst "Syncing…" spinner
/// (~2 Hz) and its frame period. Kept deliberately SLOW (JP's conservative call
/// on #20 Q3): each redraw is an I2C flush (~10 ms) driven from INSIDE the smoltcp
/// poll loop, so this is a ⚠️ HARDWARE-WATCH item — 500 ms should be negligible vs
/// the second-scale DHCP/CONNACK/MQTT timeouts, but it is UNVERIFIED on glass. If a
/// 2 Hz OLED flush ever correlates with a flush/DHCP/MQTT miss on the bench, raise
/// this value (throttle further); do not lower it without a hardware re-check.
#[cfg(feature = "espnow")]
const SYNC_REDRAW_MS: u64 = 500;

/// Which WiFi burst a [`BurstProbe`] measured. Carries both spellings so a call site names the kind
/// once: the human word for the serial line, and one byte for the DIAG field (where the ~490 B publish
/// cap makes a word an extravagance).
#[cfg(feature = "espnow")]
#[derive(Clone, Copy)]
enum BurstKind {
    /// The ~30 s telemetry flush — the burst JP feels.
    TelemetryFlush,
    /// An opportunistic SNTP re-sync riding a flush.
    NtpResync,
    /// A leaf's recovery re-election.
    Reelection,
    /// The self-OTA association + fetch. Added because the ONE large gap ever observed
    /// (3,009 ms on id8) landed in this path, which none of the other three cover — the
    /// instrumentation had a coverage hole exactly where JP's "freezes for wifi and stuff" lives.
    ///
    /// What this measures is the ASSOCIATION/pre-screen window, not the whole download: the OTA
    /// progress screen is counted as an app service (`probe.painted` at its draw), because it IS
    /// servicing the glass — deliberately, by design. So the gap here is bounded by SYNC_REDRAW_MS
    /// once the screen starts drawing, and anything larger is the blocking associate/DHCP leg
    /// before it — which is the freeze worth finding.
    SelfOta,
}

#[cfg(feature = "espnow")]
impl BurstKind {
    fn name(self) -> &'static str {
        match self {
            Self::TelemetryFlush => "telemetry-flush",
            Self::NtpResync => "ntp-resync",
            Self::Reelection => "re-election",
            Self::SelfOta => "self-ota",
        }
    }

    /// DIAG tag. Never 0 — that value means "no burst measured yet" in the record.
    fn tag(self) -> u8 {
        match self {
            Self::TelemetryFlush => b'f',
            Self::NtpResync => b'n',
            Self::Reelection => b'r',
            Self::SelfOta => b'o',
        }
    }
}

/// Per-burst instrumentation (#153 / #198): how long a WiFi burst blocked the superloop, and — the
/// number that IS the felt freeze — the longest stretch inside it during which the active screen got
/// no service at all.
///
/// The Embassy research doc's honest gap was that `SUBTICK_MS` starvation on `main` had never been
/// MEASURED, only inferred from the mesh deaf-window's mechanism. So the burst-paint fix above was a
/// code-reading, not a number. This makes it a number.
///
/// **One line contains both the after and the before.** `longest app gap` is what the screen suffers
/// now; `burst` is what it suffered before, because pre-fix the yields painted nothing at all — zero
/// app services in a burst means the gap WAS the whole burst. That is not an assumption about the old
/// build, it is what the old code did (the yields matched `Press::Long` and nothing else), so the
/// comparison needs no second flash — though flashing 906 beside it costs nothing if you want the
/// belt-and-braces version.
///
/// `longest yield gap` is the floor: the app cannot be serviced more often than the radio yields, so
/// if that number is large, no repaint cadence can help and only the Embassy re-platform (#198/#233)
/// can. Cost per yield is two subtractions and two maxes; the only formatting happens once, in
/// [`Self::finish`], after the burst is over.
#[cfg(feature = "espnow")]
struct BurstProbe {
    start_ms: u64,
    last_app_ms: u64,
    last_yield_ms: u64,
    worst_app_gap: u32,
    worst_yield_gap: u32,
    paints: u16,
    yields: u16,
}

#[cfg(feature = "espnow")]
impl BurstProbe {
    /// Start timing. `last_app_ms` is when the screen was last serviced BEFORE the burst, so the
    /// first gap includes the run-up rather than pretending the burst began with a fresh frame.
    fn begin(now_ms: u64, last_app_ms: u64) -> Self {
        Self {
            start_ms: now_ms,
            last_app_ms,
            last_yield_ms: now_ms,
            worst_app_gap: 0,
            worst_yield_gap: 0,
            paints: 0,
            yields: 0,
        }
    }

    /// The radio handed control back for a moment.
    #[inline]
    fn yielded(&mut self, t: u64) {
        self.yields = self.yields.saturating_add(1);
        self.worst_yield_gap = self
            .worst_yield_gap
            .max(t.saturating_sub(self.last_yield_ms).min(u32::MAX as u64) as u32);
        self.last_yield_ms = t;
    }

    /// Whether a burst ACTUALLY ran. The three instrumented arms are POLLED every tick and
    /// early-return internally (`maybe_leaf_reelect` returns immediately on a gateway and unless the
    /// owner has been silent past its threshold; the flush and re-sync are cadence-gated), so a probe
    /// that reports unconditionally reports mostly nothing — see the call sites for what that cost.
    ///
    /// A burst that never yielded never blocked, so `yields > 0` is exactly the question.
    #[inline]
    fn ran(&self) -> bool {
        self.yields > 0
    }

    /// The active screen was repainted (`Plugin::paint_burst`).
    #[inline]
    fn painted(&mut self, t: u64) {
        self.paints = self.paints.saturating_add(1);
        self.note_app(t);
    }

    #[inline]
    fn note_app(&mut self, t: u64) {
        self.worst_app_gap = self
            .worst_app_gap
            .max(t.saturating_sub(self.last_app_ms).min(u32::MAX as u64) as u32);
        self.last_app_ms = t;
    }

    /// Close the burst: log the full picture to serial, and return `(longest app gap, burst duration)`
    /// for the caller to hand to `note_burst`. The DIAG field carries only those two — with every board
    /// wall-powered and no USB, serial is the bench-only channel and DIAG is the one that exists in the
    /// field, so the richer line stays where it is free and the decision-carrying pair travels.
    ///
    /// `kind` names which burst, because JP feels the ~30 s telemetry flush specifically and an NTP
    /// re-sync riding the same tick would otherwise be indistinguishable.
    ///
    /// Counts the tail (last service → burst end) as a gap candidate, so the figure covers the whole
    /// window. It excludes only the few ms from the burst's end to the dispatch that follows it in the
    /// same tick — constant across builds, so it cannot flatter a comparison.
    fn finish(mut self, kind: BurstKind, now_ms: u64) -> (u32, u32) {
        self.note_app(now_ms);
        let burst_ms = now_ms.saturating_sub(self.start_ms).min(u32::MAX as u64) as u32;
        // STRUCTURAL INVARIANT: the gap happens INSIDE the burst, so it cannot exceed it. A violation
        // means misattribution — which is exactly how `brst=3009:0:r` was caught, where `dur=0` beside
        // a 3 s gap was the tell that the gap came from somewhere else entirely. Asserted in debug and
        // WARNED in release, and deliberately NOT clamped: clamping would repair the arithmetic while
        // destroying the evidence, and the impossible pair is the diagnostic.
        debug_assert!(
            self.worst_app_gap <= burst_ms,
            "app gap {} ms exceeds its {} ms burst — misattributed",
            self.worst_app_gap,
            burst_ms
        );
        if self.worst_app_gap > burst_ms {
            log::warn!(
                "smol #153: burst {} reports a {} ms gap inside a {} ms burst — MISATTRIBUTED, do not plot",
                kind.name(),
                self.worst_app_gap,
                burst_ms
            );
        }
        log::info!(
            "smol #153: burst {} {} ms — longest app gap {} ms ({} paints, {} yields, longest yield gap {} ms)",
            kind.name(),
            burst_ms,
            self.worst_app_gap,
            self.paints,
            self.yields,
            self.worst_yield_gap
        );
        (self.worst_app_gap, burst_ms)
    }
}

/// Service the BOOT button from inside a WiFi-burst yield: returns `true` when a LONG press asks
/// the burst to abort (unchanged), and LATCHES a short press into `pending` for the main dispatch to
/// deliver once the burst ends.
///
/// Before this, every burst yield matched only `Press::Long` and **discarded a short press** — so a
/// tap during a flush did nothing at all, which is the other half of JP's "UI freezes" (the screen
/// stopped AND the button stopped). A latch is the honest fix: the press acts late rather than never,
/// and there is nothing else it could do, because the app it belongs to cannot run until the radio
/// gives the CPU back.
///
/// First press wins (mashing during a long burst must not queue five pauses), and a LONG press CLEARS
/// the latch — a user who holds to leave the screen does not also want the tap they gave up on.
#[cfg(feature = "espnow")]
fn burst_button(button: &mut input::Button, pending: &mut Option<input::Press>, t: u64) -> bool {
    match button.poll(t) {
        Some(input::Press::Long) => {
            *pending = None;
            true
        }
        Some(input::Press::Short) => {
            pending.get_or_insert(input::Press::Short);
            false
        }
        None => false,
    }
}
/// (1a defer) A recurring flush is postponed while the user pressed a button within
/// this window — so the ~15 s mesh-deaf burst never freezes an active session.
#[cfg(feature = "espnow")]
const FLUSH_IDLE_MS: u64 = 3_000;
/// (1a cap) …but never defer longer than this: past the cap the flush runs anyway,
/// so telemetry can't starve under continuous interaction.
#[cfg(feature = "espnow")]
const FLUSH_DEFER_CAP_MS: u64 = 120_000;

/// #52 remote-reboot boot-debounce: IGNORE (but consume) a reboot command (`take_cfg_offer(R)`)
/// received within this window of boot. `millis()` is monotonic-since-boot, so the loop's `now`
/// IS the uptime. Belt-and-suspenders against a reboot-loop soft-brick — the transient +
/// cache-bypass design already prevents a cached reboot, but a one-shot R landing right as a leaf
/// boots (e.g. a re-press racing the boot) would otherwise reset it before it stabilises. A
/// genuinely-wanted reboot in the first ~10 s is just re-pressed once the node is up.
#[cfg(feature = "espnow")]
const REBOOT_DEBOUNCE_MS: u64 = 10_000;

#[cfg(not(feature = "esp32s3"))] // C3 OLED only; the S3's orientation lives in s3_oled
/// OLED panel rotation. The pocket-watch case hangs from the USB-C end, so the
/// display is physically upside-down and must be rotated 180° to read upright.
///
/// CAVEAT (hardware-verify): with `DisplaySize72x40` the visible 72×40 window
/// sits at a fixed offset inside the controller's 128×64 RAM. Some `ssd1306`
/// crate versions do NOT re-mirror that column/row offset when the display is
/// rotated 180°, so the image can come out shifted or clipped. If that happens
/// on the bench, the fix is to nudge the offset (the crate's `DisplaySize72x40`
/// bakes in OFFSETX=28/OFFSETY=0 for Rotate0); this is compile-verified only —
/// the actual rotation is confirmed when flashing.
const DISPLAY_ROTATION: DisplayRotation = DisplayRotation::Rotate180;

/// #40 self-test §5: max unconfirmed (New) boots before the app forces a rollback to the
/// good slot. Bounds a boots-but-crashes image to K reboots then auto-recovery (bootloader
/// auto-revert is OFF). RTC-fast counter; cleared on a confirm / power-loss.
#[cfg(feature = "espnow")]
const OTA_MAX_UNCONFIRMED_BOOTS: u32 = 3;

/// #40 HOLE-1 §2: the leaf post-OTA self-test window (ms). A freshly-activated LEAF image
/// must hear ≥1 valid inbound SMOLv1 frame within this window (its mesh-terms health proof,
/// the analog of `reached_dhcp` a credential-less leaf never hits) or it rolls back.
/// ⚠️ 180 s (was 60): a just-mesh-OTA'd leaf boots WHILE its gateway is still mesh-deaf —
/// relaying, then in its ~120 s Tier-2 confirm loop (not HELLOing). A 60 s window expired
/// before the gateway resumed HELLOs → the leaf heard nothing → FALSE rollback of a GOOD
/// image. 180 s outlasts the gateway's confirm loop so the leaf catches a post-confirm HELLO.
/// (Even so, a false-fail is now BRICK-SAFE — `boot_confirm` refuses to roll back to a slot
/// with no valid image; see `ota::slot_has_valid_image`.) A gateway post-OTA HELLO burst is
/// the cleaner follow-up.
#[cfg(feature = "espnow")]
const LEAF_SELFTEST_WINDOW_MS: u64 = 180_000;

/// Monotonic milliseconds since boot — the single time base for the clock, the
/// button debounce, Snake movement, the LED blink phase, and BENCH rates.
/// (`net::mode::now_ms` is the same value; this is the always-available copy.)
#[inline]
fn millis() -> u64 {
    Instant::now().duration_since_epoch().as_millis()
}

// -----------------------------------------------------------------------------
// #335 P1.2 — the entry point, split by tier.
//
// The superloop body below is ONE `async fn run()`, unchanged and un-reindented; only how it gets
// polled differs. Under `wifi`, `#[esp_rtos::main]` builds the esp-rtos thread-mode embassy
// executor on the main thread and spawns `run()` as its first task — that is what makes a `spawner`
// available (P1.4) and lets P1.3's `Timer::after` yield to sibling tasks instead of spinning.
// Without `wifi` there is no esp-rtos (it is `wifi`-gated on this tree, unlike the reference's D1
// "executor-first" call — see Cargo.toml), so the no-radio build keeps the bare-metal `#[main]` and
// drives the same future with `block_on`. That future contains no `.await` on this tier, so the
// poll loop runs it straight through; the two entries are 3 lines each and the body has no fork.
//
// ⚠️ `#[esp_rtos::main]` does NOT start the scheduler — it only creates the executor. The single
// `esp_rtos::start` still has to be called by hand, and lives in `run()` at the radio bring-up
// (see there for why it is placed exactly where the old two calls used to fire).
// #335 STEP T: the boot `Spawner`, threaded to the radio bring-up so `net_task` lands on
// the executor that is actually running this future.
//
// It is threaded rather than fetched at the use site because both of embassy's
// `for_current_executor()` accessors are wrong here: the safe one is on `SendSpawner` and
// can only spawn `Send` tasks (`net_task`'s `Runner` is not), and `Spawner`'s is `unsafe`
// AND documented to PANIC if the current executor is not an Embassy executor — and a panic
// on the boot path is MF-2 `software_reset`, i.e. a boot loop.
//
// The alias is what keeps `run()` a SINGLE body. `embassy-executor` is `wifi`-gated on this
// tree, so the `Spawner` type does not exist on the no-radio tier; a cfg-split `run()`
// signature would fork ~300 lines that have no business differing. `run` only ever reads
// this inside `#[cfg(feature = "wifi")]` regions.
#[cfg(feature = "wifi")]
type BootSpawner = Spawner;
#[cfg(not(feature = "wifi"))]
type BootSpawner = ();

#[cfg(feature = "wifi")]
#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    run(spawner).await
}

// #514 CONDITION: `block_on` polls with a foreign waker, so this is safe ONLY while
// `dep:embassy-time` stays `wifi`-gated in Cargo.toml (no timer queue on this tier). Pinned by
// tools/check_embassy_time_gate.py; convert this off `block_on` before un-gating embassy-time.
#[cfg(not(feature = "wifi"))]
#[main]
fn main() -> ! {
    embassy_futures::block_on(run(()))
}

// `boot_spawner` is read only inside `#[cfg(feature = "wifi")]` regions; on the no-radio
// tier it is the `()` alias and genuinely unused.
#[allow(unused_variables)]
async fn run(boot_spawner: BootSpawner) -> ! {
    // #300 bench builds only: paint the free stack BEFORE anything grows a deep call chain, so
    // the high-water report after a story covers the whole run. First statement in `main` on
    // purpose — even HAL init would otherwise go unmeasured. See src/stack_paint.rs for why
    // writing below the live frame is sound.
    #[cfg(feature = "paint")]
    stack_paint::paint();

    // Flash-budget instrument (tools/check_tapstone_flash.py): keeps the vendored tapstone crates
    // reachable so LTO cannot strip what the budget measures. Never in a flashed build.
    #[cfg(feature = "tapstone-probe")]
    core::hint::black_box(tapstone::flash_probe(core::hint::black_box(0)));

    // --- Clocks & peripherals ------------------------------------------------
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));

    esp_println::logger::init_logger_from_env();
    log::info!("smol booting: unified firmware (menu: Clock / Snake / Bench)");
    // #398 instrument sanity probe (stack-paint builds): expect ≈0 at boot on a chip
    // where the instrument is valid. On the S3 it reads ~59.5 KB HERE — the proof the
    // instrument is invalid there (boot-era machinery writes inside .stack; see the
    // block note in src/stack_paint.rs for the three measurements, including the
    // disproven CPU-slice hypothesis). Kept as the cheapest validity check for any
    // future chip: a big number on THIS line means don't trust any later one.
    #[cfg(feature = "paint")]
    log::info!(
        "smol #398 probe: high-water at boot (expect ~0) = {} of {} B",
        stack_paint::high_water(),
        stack_paint::region_bytes(),
    );

    // Identity + provenance, both DERIVED (never on the wire): the node's FLEET
    // name from NODE_ID, and the firmware's FORGE version name seeded from the git
    // short hash baked in by build.rs. The full "Adjective Noun" of each appears
    // ONLY in this log; the OLED (splash + menu) shows the noun handles. `env!`
    // reads the build.rs-emitted vars (archive builds pass SMOL_GIT_HASH/_NUMBER).
    let (my_adj, my_noun) = net::names::name_for_id(node_id());
    let (v_adj, v_noun) = net::names::version_name();
    log::info!(
        "smol id{} \"{} {}\" · build {} \"{} {}\" ({})",
        node_id(),
        my_adj,
        my_noun,
        env!("BUILD_NUMBER"),
        v_adj,
        v_noun,
        env!("BUILD_HASH"),
    );

    // --- #226 FIRST-BOOT OTADATA INIT (before diag + #40 bookkeeping) ---------
    // A freshly USB-flashed board has BLANK otadata; the ROM boots ota_0 (no factory
    // partition) but leaves the ota-select record absent → boot_slot() reports 255 and a
    // later OTA would show luna a spurious 255→N "rollback". Write a valid record for the
    // running slot (Slot0) ONCE so otadata is always well-formed. Runs BEFORE capture_boot_diag
    // so the diag reads the initialized slot; the inactive_slot() None=>Slot1 net still
    // protects OTA targeting if this write ever fails. (#226; boot-critical → HW-canary.)
    #[cfg(feature = "espnow")]
    ota::init_otadata_if_blank();

    // --- #40 leaf-mesh-OTA: EARLIEST-boot self-test bookkeeping ---------------
    // Runs BEFORE any subsystem that can panic (I2C/display/radio) so an early-init
    // crash still trips the crash-loop bound. Only fires when otadata is New/Pending
    // (a freshly-activated image on its first boot):
    //   • §3C freshness FLOOR — raise fresh_floor to this build (idempotent, power-loss
    //     safe; closes the signed-intermediate / rolled-back-build mesh replay).
    //   • §C#5 K-counter — bump the unconfirmed-boot counter; at K, force the app-side
    //     rollback NOW (a New image that panics before the deferred self-test would
    //     otherwise boot-loop the bad slot forever, bootloader auto-revert being OFF).
    // A confirmed (Valid) boot resets the counter. `boot_confirm(false)` reboots.
    // The K-counter only counts GENUINE OTA boots (`ota_was_activated`) — a USB flash boots
    // as New too but isn't a crash-looping OTA image, so it must not trip the flip.
    #[cfg(feature = "espnow")]
    if ota::otadata_unconfirmed() {
        ota::fresh_floor_bump(ota::BUILD_NUMBER); // floor tracks any booted build (USB or OTA)
        if ota::ota_was_activated_for(ota::BUILD_NUMBER)
            && ota::unconfirmed_boot_bump() >= OTA_MAX_UNCONFIRMED_BOOTS
        {
            log::warn!("smol #40: {} unconfirmed OTA boots — forcing app-side rollback", OTA_MAX_UNCONFIRMED_BOOTS);
            ota::boot_confirm(false); // brick-safe flip to the good slot + reset — never returns
        }
    } else {
        ota::unconfirmed_boot_reset();
    }

    // #70 observability: capture the per-boot diagnostics ONCE (persisted boot-count bump +
    // reset reason + boot slot + otadata state) for the retained DIAG record. Placed AFTER the
    // OTA bookkeeping block so a K-counter forced rollback reboots BEFORE this runs — the
    // rolled-back (good-slot) boot is the one that counts, not the aborted crash-loop boot.
    #[cfg(feature = "espnow")]
    ota::capture_boot_diag();

    // --- Panel bring-up (chip-cfg'd: I2C SSD1306 on the C3s; SPI ILI9341V on the S3) ---
    #[cfg(not(feature = "esp32s3"))]
    let i2c = I2c::new(
        peripherals.I2C0,
        // esp-hal rc.0→1.1 semantic drift (#387): the I2C `Config` default lost its per-byte
        // software SCL timeout (now `SoftwareTimeout::None`), and the blocking wait loop only
        // exits via a deadline — a stuck or clock-stretched OLED SCL would wedge the per-tick
        // flush forever → WDT → boot-loop. Restore a bounded timeout: a HW bus-cycle cap + a
        // ~1 ms/byte software cap so the already-`.ok()`-tolerated flush drops a frame instead
        // of hanging. (Headless boards NACK the OLED — an error path, not a hang — unchanged.)
        I2cConfig::default()
            .with_frequency(Rate::from_khz(400))
            .with_timeout(BusTimeout::BusCycles(24))
            .with_software_timeout(SoftwareTimeout::PerByte(
                esp_hal::time::Duration::from_millis(1),
            )),
    )
    .expect("I2C init")
    .with_sda(peripherals.GPIO5)
    .with_scl(peripherals.GPIO6);

    // --- SSD1306 display -----------------------------------------------------
    #[cfg(not(feature = "esp32s3"))]
    let raw_display = {
        let interface = I2CDisplayInterface::new(i2c);
        // Rotated 180° (case hangs from the USB-C end) — see DISPLAY_ROTATION.
        Ssd1306::new(interface, DisplaySize72x40, DISPLAY_ROTATION).into_buffered_graphics_mode()
    };
    // #398 S3: ILI9341V over SPI2, every value from `board_s3` (lineage: burrito-fw on
    // this glass → backend-staging's type proof → here). No reset pin — LCD_RST is bonded
    // to CHIP_PU/EN on this board. The backlight goes ON only after the first paint, below.
    #[cfg(feature = "esp32s3")]
    let raw_display = {
        let panel = s3_oled::build_panel(
            peripherals.SPI2,
            peripherals.GPIO12,
            peripherals.GPIO11,
            peripherals.GPIO10,
            peripherals.GPIO46,
            Delay::new(),
        );
        let mut d = s3_oled::S3Oled::new(panel);
        // The 62% of the panel outside the 288×160 image: a deliberate black frame
        // instead of power-on GRAM garbage. Once, at boot — never per frame.
        d.paint_letterbox(embedded_graphics::pixelcolor::Rgb565::new(0, 0, 0)).ok();
        d
    };
    // #26 cast: wrap the panel in the DrawTarget tee so every draw is mirrored into a
    // shadow framebuffer for the WLED pixel-stream. Byte-identical `Oled` (plain
    // Ssd1306) in every non-cast build — see `app::Oled`.
    #[cfg(not(feature = "cast"))]
    let mut display = raw_display;
    #[cfg(feature = "cast")]
    let mut display = crate::net::cast_oled::CastOled::new(raw_display);
    // Headless boards (screenless C3 superminis — the fleet's 2026-07-14 growth): a
    // missing OLED NACKs this init. TOLERATE it and run headless: draws land in the
    // in-RAM buffer (buffered-graphics mode) and every flush in the codebase is already
    // `.ok()`-tolerated, so the whole render path degrades to a silent no-op while the
    // radio/mesh/MQTT stack runs unaffected. The only per-cycle cost is one fast I2C
    // NACK per flush attempt. (Cast still works headless — the tee mirrors the RAM
    // buffer, which draws fill regardless of the panel.)
    // (#398 S3 note: S3Oled::init() cannot fail — SPI is write-only, absence is
    // undetectable, and the board class is single-variant WITH a panel — so this branch
    // is compile-time dead there and HEADLESS stays false, which is the truth.)
    if display.init().is_err() {
        // The NACK is also the board's identity statement (OLED board vs screenless
        // SuperMini) — record it for the HA discovery `model` (see `headless()`).
        #[cfg(feature = "wifi")]
        // SAFETY: single-threaded boot path; every reader runs strictly later.
        unsafe {
            *core::ptr::addr_of_mut!(HEADLESS) = true;
        }
        log::warn!("smol: no OLED responded on I2C — running HEADLESS (renders buffered, flushes no-op)");
    }

    // (Text styles now live inside each plugin's render — CLOCK's big-digit
    // FONT_10X20 moved to clock.rs; Snake/Menu/Bench/About build their own.)

    // --- Boot splash (all builds) --------------------------------------------
    // Fill the otherwise-blank display during the (blocking) radio bring-up — and
    // for >= SPLASH_MIN_MS even in the default build — with WHO this is (node noun,
    // FONT_6X10) over WHICH build ("v<N> <forge-noun>", FONT_5X8). Nothing repaints
    // the panel until the first menu draw, so it rides the whole NTP burst window.
    let splash_start = millis();
    draw_splash(&mut display, my_noun, env!("BUILD_NUMBER"), v_noun);
    display.flush().ok();

    // #398 S3: backlight ON only now — after the first full paint — so the panel appears
    // already-lit instead of fading up from GRAM garbage (burrito-fw's proven ordering).
    // GPIO45 is also the VDD_SPI strap: safe, R32 hard-wires the strap low at reset (see
    // board_s3::PIN_LCD_BACKLIGHT). Held for 'main — dropping the Output releases the pin.
    #[cfg(feature = "esp32s3")]
    let _backlight = esp_hal::gpio::Output::new(
        peripherals.GPIO45,
        esp_hal::gpio::Level::High,
        esp_hal::gpio::OutputConfig::default(),
    );

    // #335 P1.3: still constructed on every tier, but only the no-radio tier still *uses* it —
    // `subtick` (below `run`) is what the two pacing sites call now. `Delay` is a unit struct, so
    // holding one the wifi build never reads costs nothing and keeps the two call sites identical.
    let delay = Delay::new();

    // --- BOOT button (debounced short/long); the pin is a chip fact ------------
    #[cfg(not(feature = "esp32s3"))]
    let mut button = Button::new(peripherals.GPIO9);
    // #398 S3: BOOT is GPIO0 on the ES3C28P — the board's ENTIRE hardware input budget
    // (board_s3::PIN_BOOT_BUTTON). GPIO9 there is the battery ADC.
    #[cfg(feature = "esp32s3")]
    let mut button = Button::new(peripherals.GPIO0);

    // --- On-board sensors (battery ADC on GPIO4; die temp where the silicon has one) ---
    // `peripherals.TSENS` does not EXIST on a no-tsens chip (C5/S3), so the call site is
    // cfg'd on the capability, matching the two constructors in sensors.rs.
    #[cfg(feature = "has-tsens")]
    let mut sensors = sensors::Sensors::new(peripherals.TSENS, peripherals.ADC1, peripherals.GPIO4);
    #[cfg(all(not(feature = "has-tsens"), not(feature = "esp32s3")))]
    let mut sensors = sensors::Sensors::new(peripherals.ADC1, peripherals.GPIO4);
    // #398 S3: the ES3C28P's battery ADC is GPIO9 (onboard 2:1 divider — matching
    // sensors::BATT_DIVIDER exactly); GPIO4 on this chip is the codec's I2S MCLK.
    // Floats and reads noise with no cell fitted — a board fact, not a bug.
    #[cfg(all(not(feature = "has-tsens"), feature = "esp32s3"))]
    let mut sensors = sensors::Sensors::new(peripherals.ADC1, peripherals.GPIO9);
    log::info!(
        "smol: sensors up — battery ADC on GPIO{} ({}:1 divider); die-temp: {}",
        sensors::BATT_ADC_GPIO,
        sensors::BATT_DIVIDER as u32,
        cfg!(feature = "has-tsens"),
    );

    // --- #72 IO registry: claim the free GPIOs as runtime-bindable Flex pins --
    // Hold GPIO0/1/3/7/10 as type-erased `Flex` so a runtime pin-map (relayed over
    // the #56 keyed-CFG `G` channel) can bind each as a digital input/output at
    // boot — no recompile. The boot self-test proves the runtime out<->in re-type
    // (issue #72 §2.4, the one real unknown) on real silicon, then leaves every pin
    // Hi-Z. Held for the whole run; the CFG `G` apply (below) re-binds slots live.
    // Default-OFF (`io` feature) → the default/wifi/espnow builds never link this.
    #[cfg(feature = "io")]
    let mut io_pins = {
        use esp_hal::gpio::Flex;
        #[cfg(not(feature = "esp32s3"))]
        let mut m = io::PinMap::new([
            Flex::new(peripherals.GPIO0),
            Flex::new(peripherals.GPIO1),
            Flex::new(peripherals.GPIO3),
            Flex::new(peripherals.GPIO7),
            Flex::new(peripherals.GPIO10),
        ]);
        // #398 S3: the C3's pool pins are all CLAIMED on the ES3C28P (0=BOOT, 1=amp
        // enable ACTIVE-LOW, 7=I2S WS, 10=LCD chip-select — binding that one fights the
        // display for its own bus). smol#547: the pool is the P3 jack (io::FREE_PINS order);
        // it held GPIO38–41 until the schematic showed them to be the MicroSD slot.
        #[cfg(feature = "esp32s3")]
        let mut m = io::PinMap::new([
            Flex::new(peripherals.GPIO2),
            Flex::new(peripherals.GPIO3),
            Flex::new(peripherals.GPIO14),
            Flex::new(peripherals.GPIO21),
        ]);
        io::boot_selftest(&mut m);
        m
    };
    // #72: last-applied `G` pin-map wire — edge-triggers the re-bind. The retained config
    // re-delivers every ~10 s; re-binding every burst would stomp output (relay/LED) state,
    // so `apply_wire` runs only when the wire CHANGES.
    #[cfg(feature = "io")]
    let mut io_wire = [0u8; crate::net::CFG_VALUE_MAX];
    #[cfg(feature = "io")]
    let mut io_wire_len: usize = 0;
    // #72: last-applied `g` output-states wire — held so it can be RE-ASSERTED after a `G`
    // re-bind (apply_wire binds every output OFF), restoring the commanded lamp/relay levels.
    #[cfg(feature = "io")]
    let mut io_set_wire = [0u8; crate::net::CFG_VALUE_MAX];
    #[cfg(feature = "io")]
    let mut io_set_len: usize = 0;

    // --- HA battery-voltage cache (Batt screen) ------------------------------
    // Owned by `main`, borrowed read-only to the Batt plugin via `Ctx::batt`. Filled
    // with the HA `BATT|…` payload from MQTT — the boot burst's downlink in every
    // wifi/espnow build that reaches DHCP, plus each gateway flush under espnow (see
    // net/wifi.rs `mqtt_session`) — and, on a leaf, from the gateway's SMOLv1 BATT
    // frame (see the background block's `take_batt_offer`). Seeded empty; the title
    // shows a `--` age until the first payload lands. cfg(wifi): feature is wifi-only.
    #[cfg(feature = "wifi")]
    let mut batt_cache = batt::BattCache::new();

    // --- HA grid-power cache (Grid screen, issue #16) ------------------------
    // Twin of `batt_cache`: owned by `main`, borrowed read-only via `Ctx::grid`,
    // filled from the SAME MQTT burst (`smol/display/grid` downlink) and, on a leaf,
    // from the gateway's SMOLv1 GRID frame (`take_grid_offer`). cfg(wifi).
    #[cfg(feature = "wifi")]
    let mut grid_cache = grid::GridCache::new();

    // --- Radio bring-up (feature-dependent) ----------------------------------
    // #335 P1.2: the ONE `esp_rtos::start`. It used to be called from two places —
    // `net/wifi.rs::try_time_sync` and `net/mode.rs::RadioManager::new` — which are the
    // mutually-exclusive first statements of the two branches immediately below, each deriving
    // TIMG0 + SW_INTERRUPT from the `WifiPeripherals` bundle it was handed. Both are gone, and
    // the bundle no longer carries those two peripherals, so the hoist cannot be half-done: a
    // leftover call site would fail to compile for want of a peripheral to start with.
    //
    // Placed HERE, immediately before the branch, rather than at the top of boot next to
    // `esp_hal::init`, deliberately. This is where the calls fired before, so the hoist changes
    // WHERE the call is written and not WHEN it runs — the #226 otadata init and the #40
    // unconfirmed-boot bookkeeping above still complete on a bare-metal context with no scheduler
    // and no timer driver, exactly as they do on v917. RISKS §R7 is about Phase 1 disturbing the
    // rollback path by reordering boot; keeping the instant unchanged is how we decline that risk
    // instead of arguing about it. (RISKS §R11's TIMG0 double-ownership question is unchanged
    // too: the same timer, claimed at the same moment, by the same call.)
    //
    // NON-embassy semantics still hold for the caller: `start` converts THIS context into the
    // pinned main task and returns, so everything below keeps running as written. What is new is
    // that "this context" is now an executor task rather than the bare `#[main]` stack.
    #[cfg(feature = "wifi")]
    {
        let timg0 = TimerGroup::new(peripherals.TIMG0);
        let sw = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
        esp_rtos::start(timg0.timer0, sw.software_interrupt0);
    }

    // Each branch yields `synced` (Option<u32> Unix time at boot). Phase 3 also
    // brings up the blue LED + the live ESP-NOW `radio`.
    #[cfg(not(feature = "wifi"))]
    let synced = net::try_time_sync();

    #[cfg(all(feature = "wifi", not(feature = "espnow")))]
    let synced = {
        // #89 Stage 1: paint a LIVE clock through the sync window (wifi-only bench). The
        // clock free-runs from the compile-time START_SECONDS_OF_DAY (no NTP yet) and
        // redraws once per second, so the boot screen ticks instead of holding the splash.
        // No abort button is wired on the bench (try_time_sync passes a no-op tick).
        let mut boot_clock_sod: Option<u32> = None;
        let mut boot_render = || {
            let sod = ((START_SECONDS_OF_DAY as u64 + millis() / 1000) % 86_400) as u32;
            if boot_clock_sod != Some(sod) {
                boot_clock_sod = Some(sod);
                display.clear(BinaryColor::Off).ok();
                clock::draw_clock(&mut display, sod, &mut sensors, units::Units::default());
                display.flush().ok();
            }
        };
        net::try_time_sync(
            // #335 P1.2: TIMG0 + SW_INTERRUPT no longer travel in this bundle — the
            // scheduler they fed is started once, above.
            net::WifiPeripherals { wifi: peripherals.WIFI },
            boot_spawner,
            &mut batt_cache,
            &mut grid_cache,
            &mut boot_render,
        )
        .await
    };

    // Phase 3: blue status LED on GPIO8, created at logical-OFF (GPIO8 is a
    // strapping pin) then fast-blinked during the WiFi/NTP burst inside start().
    #[cfg(all(feature = "espnow", not(feature = "esp32s3")))]
    let mut led = led::Led::new(esp_hal::gpio::Output::new(
        peripherals.GPIO8,
        led::Led::off_level(),
        esp_hal::gpio::OutputConfig::default(),
    ));
    // #398 S3: the ES3C28P's status light is the WS2812 pixel on GPIO42, which
    // ignores plain GPIO levels — it wants the RMT wire protocol, so the Led
    // wrapper drives it through an RMT TX channel (80 MHz tick clock, frames
    // only on state CHANGE — the pixel latches). RMT setup failure degrades to
    // a dark LED (`None` channel), never a boot failure: a status light must
    // not be able to brick the node. GPIO8 on this chip is I2S data — untouched.
    #[cfg(all(feature = "espnow", feature = "esp32s3"))]
    let mut led = {
        use esp_hal::rmt::{Rmt, TxChannelConfig, TxChannelCreator};
        let channel = Rmt::new(peripherals.RMT, esp_hal::time::Rate::from_mhz(80))
            .ok()
            .and_then(|rmt| {
                rmt.channel0
                    .configure_tx(&TxChannelConfig::default().with_clk_divider(1))
                    .ok()
            })
            .map(|ch| ch.with_pin(peripherals.GPIO42));
        if channel.is_none() {
            esp_println::println!("[LED] WS2812 RMT setup failed - status light dark");
        }
        led::Led::new_ws2812(channel)
    };

    #[cfg(feature = "espnow")]
    let (mut radio, synced) = {
        // #20 (1b) / #153: responsive BOOT tick — runs inside every busy-wait loop of the
        // NTP/MQTT burst. LED fast-blink (as before) + a LONG-PRESS abort that LATCHES (once
        // `boot_abort` is set the closure returns true forever, so the burst unwinds fast and
        // boot proceeds straight to the Menu). #153 retired the "Syncing…" spinner: at boot
        // there is no app frame yet, so the identity SPLASH simply persists on the glass for
        // the burst (nothing overdraws it). Built here so the radio module stays UI-agnostic.
        let mut boot_abort = false;
        let mut boot_tick = || {
            let now = millis();
            led.apply(led::LedState::WifiSync, now);
            if matches!(button.poll(now), Some(input::Press::Long)) {
                boot_abort = true;
            }
            boot_abort
        };
        // #89 Stage 1: paint a LIVE clock frame on each prologue yield (assoc/DHCP/SNTP)
        // so the boot screen ticks through the sync window instead of holding the frozen
        // #153 splash. Free-runs from the compile-time START_SECONDS_OF_DAY (no NTP yet),
        // 1 redraw/sec. The still-blocking MQTT tail (Stage 2) is NOT painted → it freezes
        // exactly as before. Disjoint captures from `boot_tick` (display+sensors vs
        // led+button), so both close over `main`'s locals cleanly.
        let mut boot_clock_sod: Option<u32> = None;
        let mut boot_render = || {
            let sod = ((START_SECONDS_OF_DAY as u64 + millis() / 1000) % 86_400) as u32;
            if boot_clock_sod != Some(sod) {
                boot_clock_sod = Some(sod);
                display.clear(BinaryColor::Off).ok();
                clock::draw_clock(&mut display, sod, &mut sensors, units::Units::default(), my_noun);
                display.flush().ok();
            }
        };
        net::mode::start(
            // #335 P1.2: TIMG0 + SW_INTERRUPT no longer travel in this bundle — the
            // scheduler they fed is started once, above.
            net::WifiPeripherals { wifi: peripherals.WIFI },
            // This unit's short id (see NODE_ID) — embedded in HELLO/ACK/BEACON/TIME
            // frames + the single source of truth shared with the node's name. Runtime
            // `node_id()` (NVS, seeded from the baked const) so a shared OTA image never
            // steals the default id (#40 identity fix).
            node_id(),
            boot_spawner,
            &mut boot_tick,
            &mut boot_render,
            &mut batt_cache,
            &mut grid_cache,
        )
        .await
    };

    // #548: the gateway takes the USB-Serial-JTAG's RX half now that the radio is up, and says
    // HELLO once; the arena's discovery PINGs for another if it missed this one.
    #[cfg(feature = "tapstone-gw")]
    let mut gw = {
        let gw = ts_gw::Gateway::new(peripherals.USB_DEVICE);
        gw.hello(radio.as_deref());
        gw
    };
    // SPI3, shared: the SD slot (`board_s3::SD_PINS`) and the P3 jack's reader (`P3_JACK_PINS`),
    // re-pinned per transaction (tapstone_station::spi3).
    #[cfg(all(feature = "tapstone-station", feature = "esp32s3"))]
    let s3_spi3 = tapstone_station::Spi3::new(
        peripherals.SPI3,
        peripherals.GPIO38,
        peripherals.GPIO40,
        peripherals.GPIO39,
        peripherals.GPIO47,
        tapstone_station::ReaderPins {
            sck: peripherals.GPIO14,
            mosi: peripherals.GPIO21,
            miso: peripherals.GPIO2,
            cs: peripherals.GPIO3,
        },
    )
    .share();
    // A `&'static mut`: the station is built in its own static (Station::new says why).
    #[cfg(feature = "tapstone-station")]
    let station = tapstone_station::Station::new(
        tapstone_station::station_node(radio.as_deref().map_or(0, |r| r.ts_node_id())),
        // tapstone 0033: the band's voice. Every pin is `board_s3`'s: SPI3 on the SD slot
        // (SD_PINS), the codec on I2C0 16/15, I2S0 on BCLK 5 / WS 7 / DOUT 8, the amp on GPIO1.
        // None of them is claimed elsewhere in a station build (no `io`, no touch).
        #[cfg(feature = "esp32s3")]
        tapstone_station::voice::Voice::new(tapstone_station::voice::VoiceHw {
            spi3: s3_spi3,
            i2c0: peripherals.I2C0,
            sda: peripherals.GPIO16,
            scl: peripherals.GPIO15,
            i2s0: peripherals.I2S0,
            dma: peripherals.DMA_CH0,
            bclk: peripherals.GPIO5,
            ws: peripherals.GPIO7,
            dout: peripherals.GPIO8,
            amp: peripherals.GPIO1,
        }),
        // Card taps: an RC522 on the P3 jack, if one answers (else the seat keeps Autoplay).
        #[cfg(feature = "esp32s3")]
        tapstone_station::taps::Reader::detect(s3_spi3, tapstone_station::deck_len()),
    );

    // --- Clock time base -----------------------------------------------------
    // Anchor the clock to the monotonic ms clock instead of accumulating ticks
    // in the loop (which would drift while another mode is on screen): the time
    // is `base_unix` + elapsed-since-`anchor_ms`, so CLOCK shows the right time
    // whenever we return to it no matter how long Snake/Bench ran.
    //
    // The base is kept in ABSOLUTE Unix seconds (not seconds-of-day) so the very
    // same value can be broadcast to — and adopted from — the ESP-NOW mesh (see
    // the espnow background block). For the default/wifi builds this is a PURE
    // representation change: the rendered seconds-of-day stays identical mod
    // 86_400 to the old `(base_sod + elapsed) % 86_400` (proof in the Clock
    // arm's comment). `base_unix`/`anchor_ms` are `mut` only so the espnow build
    // can re-anchor them on adoption; nothing mutates them in the smaller builds
    // (hence the cfg'd `allow(unused_mut)`).
    let boot_ms = millis();

    // #40 HOLE-1: deferred LEAF self-test. `otadata` is still unconfirmed here iff the
    // boot burst did NOT confirm it (a leaf that never reached DHCP — `mode::start` only
    // confirms a DHCP-reaching node). For such a leaf the main loop runs the mesh-terms
    // self-test (below): confirm on the first heard SMOLv1 frame, else roll back after N s.
    // A gateway / DHCP-reached board already confirmed at boot → this is false → no-op.
    // Only a GENUINE mesh-OTA boot (activated) runs the deferred self-test; a USB-flashed
    // `New` image is accepted as-is by `boot_confirm` and never reaches here as pending.
    // #2 (oscillation fix): gate on `ota_activated_is_leaf()` — ONLY a LEAF mesh-OTA confirms
    // via hear-a-frame here. A SELF-OTA image confirms via reached-DHCP in `mode::start`; if it
    // transiently misses DHCP at one boot it stays `New` + running (self-heals next boot), and
    // is NEVER rolled back by the hear-a-frame path on a quiet mesh (which was the 113↔114
    // gateway loop). The OTA type — not the ambiguous runtime role at a flaky-DHCP boot — is
    // the correct discriminator.
    #[cfg(feature = "espnow")]
    let mut leaf_selftest_pending = ota::otadata_unconfirmed()
        && ota::ota_was_activated_for(ota::BUILD_NUMBER)
        && ota::ota_activated_is_leaf();

    #[cfg_attr(not(feature = "espnow"), allow(unused_mut))]
    let mut base_unix: u32 = match synced {
        Some(unix) => {
            log::info!(
                "smol: NTP synced -> Unix {} (local s-of-day {})",
                unix,
                ((unix as i64 + TZ_OFFSET_SECONDS).rem_euclid(86_400)) as u32,
            );
            unix
        }
        None => {
            // Pick the Unix base whose LOCAL seconds-of-day equals the
            // compile-time START_SECONDS_OF_DAY. Render does
            // `sod = (base_unix + TZ) mod 86_400`, so invert: base_unix =
            // (START - TZ) mod 86_400.
            log::info!("smol: no NTP; clock free-runs from compile-time start");
            ((START_SECONDS_OF_DAY as i64 - TZ_OFFSET_SECONDS).rem_euclid(86_400)) as u32
        }
    };
    #[cfg_attr(not(feature = "espnow"), allow(unused_mut))]
    let mut anchor_ms: u64 = boot_ms;

    // Our authoritative sync stamp: the Unix instant our clock was last set for
    // real. NTP at boot -> the synced time itself; never-synced -> 0. Mesh
    // adoption is the only thing that changes it at runtime (espnow only).
    #[cfg(feature = "espnow")]
    let mut my_synced_at: u32 = synced.unwrap_or(0);

    // --- App dispatcher state (enum-delegation framework, issue #7) ----------
    // The active screen AND its state live in the `App` enum (a stack tagged-
    // union sized to the largest variant). `main` no longer holds per-mode
    // `Option`s or a `menu`/`game`/`game_mesh`/`snk_phase`/`last_clock_sec` — each
    // moved into its plugin (the SNK phase offset now lives in `MeshSnake::new`,
    // the clock second-dedup in `ClockState`). Start on the Home menu.
    let mut app = App::Menu(menu::Menu::new());
    // Issue #18: a board may boot straight into a configured screen (DEFAULT_APP)
    // instead of the Home menu. `App::enter` needs the borrowed `Ctx` that some
    // screens seed from (`now_ms`/`node_id`), and that only exists inside the loop
    // — so seed Menu here and perform the ONE-SHOT switch to DEFAULT_APP on the
    // first tick below, where the real `Ctx` is in hand. `DEFAULT_APP == Menu`
    // (the default) makes that switch a no-op.
    let mut boot_default_pending = !matches!(DEFAULT_APP, app::AppKind::Menu);
    // #21 node-manager: the last default-screen config this board APPLIED (None = using
    // the board.rs default / nothing commanded). Consumed edge-triggered — re-reading
    // the SAME retained config each burst is a no-op, so it never yanks the user off
    // their current screen; only a CHANGE (or the boot seed) switches. espnow-only.
    #[cfg(feature = "espnow")]
    let mut applied_default: Option<(app::AppKind, u8)> = None;

    // Phase 3: last ESP-NOW peer message, shown as the CLOCK bottom-line label
    // (handed to plugins via `Ctx::label`). Idle default = our OWN noun ("I am …"
    // at rest); a heard peer replaces it with THAT peer's noun (net::mode::service).
    #[cfg(feature = "espnow")]
    let mut bottom_line = alloc::string::String::from(my_noun);

    // Where our clock's time came from — Bench own-status provenance via
    // `Ctx::mesh`. `NtpRoot` if the boot NTP burst set it, else `None`; flips to
    // `Adopted(peer_id)` on the first mesh adoption in the background block below.
    #[cfg(feature = "espnow")]
    let mut time_source = if synced.is_some() {
        app::TimeSource::NtpRoot
    } else {
        app::TimeSource::None
    };
    // Our relay ROLE is no longer fixed after boot (roaming R-DEMOTE + the broker
    // election can flip it at runtime), so it is read LIVE at each use — the boot
    // snapshot binding was removed (audit-#2). See the BATT/GRID re-broadcast gate and
    // `Ctx::mesh.is_gateway`, both of which now call `r.is_gateway()` per iteration.

    // Phase 3: LED-state trace bookkeeping (LED stays a `main` concern).
    #[cfg(feature = "espnow")]
    let mut last_led_state: Option<led::LedState> = None;
    // #48: dashboard LED mode (status/on/off). Held across the loop; updated from the relayed
    // `smol/<id>/config/led` (key `L`). Default `Status` = the pre-#48 peer-state indicator.
    #[cfg(feature = "espnow")]
    let mut led_mode = led::LedMode::default();

    // #45 CUSTOM screen layout — the resolved wire from `smol/<id>/config/custom` (key `Y`),
    // held across the loop and updated via take_cfg_offer(Y). `custom_len` = 0 → no custom set
    // (the Custom plugin then shows a placeholder). Sized to the max keyed value.
    #[cfg(feature = "espnow")]
    let mut custom_buf = [0u8; crate::net::CFG_VALUE_MAX];
    #[cfg(feature = "espnow")]
    let mut custom_len: usize = 0;

    // #43 display units (°F/°C · 12h/24h), fleet-global. Held across the loop; on espnow the
    // relayed / gateway-own `smol/config/units` (key `U`, broadcast target 255) updates it.
    // On a non-espnow build there's no relay path, so it stays the default — the render (CLOCK
    // screen, universal) just reads it. `mut` is used only under espnow (the apply block below).
    #[allow(unused_mut)]
    let mut units = units::Units::default();

    // #55 plugin-visibility mask (bit = shown; see `app::plugin_bit`). `0` = keep all — the
    // default AND the non-espnow value (the relay/apply path is radio-only). Held across the
    // loop; on espnow the relayed / gateway-own `smol/<id>/config/plugins` updates it. Read by
    // the Home menu to filter rows; `mut` is used only under espnow (the apply block below).
    #[allow(unused_mut)]
    let mut plugin_mask: u16 = 0;

    // #20 (1a): last BOOT-button activity + the current flush-deferral start, to
    // postpone a recurring flush while the user is interacting (capped).
    #[cfg(feature = "espnow")]
    let mut last_input_ms: u64 = 0;
    #[cfg(feature = "espnow")]
    let mut flush_defer_since_ms: u64 = 0;
    // #70/#49 observability: last time this LEAF broadcast its DIAG record, and a "expedite"
    // flag set by a BOOT-button press (so a press shows up in HA within a few seconds instead
    // of waiting the full slow diag cadence). Gateway publishes its own diag via the MQTT flush.
    #[cfg(feature = "espnow")]
    let mut last_diag_ms: u64 = 0;
    #[cfg(feature = "espnow")]
    let mut diag_dirty: bool = false;

    // FPS measurement for BENCH: count frames, recompute once per second.
    #[cfg(feature = "espnow")]
    let mut fps: u32 = 0;
    #[cfg(feature = "espnow")]
    let mut frame_count: u32 = 0;
    #[cfg(feature = "espnow")]
    let mut fps_window_ms: u64 = boot_ms;

    // Single-tick redraw latch: seeds `ctx.redraw` each tick (forces a repaint
    // after a switch / gesture / mesh adoption); the per-screen dedup lives in
    // the plugins. Cleared at the end of every tick.
    let mut redraw = true;

    // A short press seen INSIDE a WiFi burst, held until the dispatch below can deliver it
    // (`burst_button`). The burst owns the CPU, so the app it belongs to cannot run yet; latching is
    // the difference between a tap that acts late and a tap that never happened at all.
    #[cfg(feature = "espnow")]
    let mut pending_press: Option<input::Press> = None;
    // Last render-only repaint inside a burst. Loop-scoped, so ALL the burst yields share one
    // ≤2 Hz budget: three of them firing back-to-back (flush → NTP re-sync → re-election) must not
    // add up to three times the panel traffic the HARDWARE-WATCH note bounds.
    #[cfg(feature = "espnow")]
    let mut burst_draw_ms: u64 = 0;
    // When the active screen was last serviced — by the dispatch below, or by a burst repaint. The
    // input to every app-gap measurement (see `BurstProbe`).
    #[cfg(feature = "espnow")]
    let mut last_app_ms: u64 = boot_ms;

    // #161: state for the RECEIVING-leaf OTA takeover — an inbound mesh-OTA paints the
    // dedicated OTA screen OVER the app frame each tick while the leaf session is live.
    // `ota_rx_eta` estimates the ETA from block-rate; `was_ota_rx` is the edge latch that
    // forces the app to repaint once the transfer ends (it resumes over our screen).
    #[cfg(feature = "espnow")]
    let mut ota_rx_eta = ota_screen::OtaEta::new();
    #[cfg(feature = "espnow")]
    let mut was_ota_rx = false;
    // #197: tracks a shown toast so its falling edge forces one repaint to clear the box.
    let mut was_toast = false;

    // Hold the boot splash for at least SPLASH_MIN_MS total. The espnow/wifi NTP
    // burst above usually already blew past this (the splash was up throughout);
    // this only adds real wait in the default build, where bring-up is instant.
    while millis().saturating_sub(splash_start) < SPLASH_MIN_MS {
        subtick(&delay).await;
    }

    log::info!("smol: entering menu");

    // --- Unified render/dispatch loop ---------------------------------------
    loop {
        let now = millis();

        // === Background (all modes, espnow build): service ESP-NOW + drive LED.
        // This runs REGARDLESS of the active mode so the LED always reflects the
        // ESP-NOW link and peers stay tracked even while Snake/Clock is on screen.
        // #548: answer the arena's lines (TX / PING) and emit ROSTER. MATCH frames go up from
        // inside `service` below, and again from `ts_gw::subtick`'s slices at the bottom.
        #[cfg(feature = "tapstone-gw")]
        gw.pump(radio.as_deref_mut(), now);

        #[cfg(feature = "espnow")]
        if let Some(r) = radio.as_deref_mut() {
            if let Some(text) = r.service() {
                bottom_line = text;
            }

            // #40 HOLE-1: LEAF post-OTA self-test (mesh-terms, NOT DHCP). A freshly
            // mesh-OTA'd leaf must prove radio+parse+RX work on the NEW image by hearing
            // ≥1 valid inbound SMOLv1 frame within LEAF_SELFTEST_WINDOW_MS → confirm
            // (otadata Valid, the update sticks). No frame in the window → app-side
            // rollback to the good slot (`boot_confirm(false)` flips + resets). Runs at
            // most once; a gateway/DHCP board already confirmed at boot (pending=false).
            if leaf_selftest_pending {
                if r.heard_valid_frame() {
                    ota::unconfirmed_boot_reset();
                    leaf_selftest_pending = false;
                    log::info!("smol #40: leaf self-test PASS (heard a mesh peer) — image CONFIRMED");
                    ota::boot_confirm(true);
                } else if now.saturating_sub(boot_ms) >= LEAF_SELFTEST_WINDOW_MS {
                    leaf_selftest_pending = false;
                    log::warn!("smol #40: leaf self-test FAIL (no mesh peer in {} ms) — ROLLING BACK", LEAF_SELFTEST_WINDOW_MS);
                    ota::boot_confirm(false); // flips to the good slot + resets — never returns
                }
            }
            // #23 stage 2: a LEAF scans the ranked recovery ladder for the elected gateway's
            // HELLO and locks onto its channel (a no-op on the gateway, which rides its AP ch).
            // #278: the ladder is `[1, 6, 11]` verbatim until `mesh_elect::FOLLOW_ENABLED` flips.
            r.leaf_scan_tick(now);
            // #278/#269: the CROWN announces the mesh rendezvous channel — one repeat per beacon
            // interval in the steady state, bursts around an actual migration (fired inline by the
            // reassoc path, which is the only place that knows a move is imminent). Mirror image of
            // `leaf_scan_tick`: this early-returns on a leaf, that one on a gateway.
            r.elect_tick(now);
            // #23 fix (oracle #1): a LEAF whose owner has gone silent for a PROLONGED
            // period re-opens the broker election — the ONLY runtime path that takes
            // over a DEAD lowest-id owner (leaves never flush). Cheap: early-returns
            // unless owner-silent past its threshold + throttled. When it does fire it
            // blocks for the association, so it drives the SAME responsive tick as a
            // flush (LED + throttled spinner + latching long-press abort).
            {
                let mut reelect_abort = false;
                // #153 said: routine burst → draw NOTHING, the last app frame stays frozen (a still
                // clock beats a spinner). True for a clock; a LIE for the Bard, whose frozen
                // typewriter reads as a crash — so the active screen now gets a render-only tick
                // (`paint_burst`) at the same SYNC_REDRAW_MS cadence the OTA screens are already
                // hardware-watched at. Generation stays out of here; see Plugin::paint_burst.
                let mut probe = BurstProbe::begin(now, last_app_ms);
                let reelected = r.maybe_leaf_reelect(&mut batt_cache, &mut grid_cache, now, &mut || {
                    let t = millis();
                    probe.yielded(t);
                    led.apply(led::LedState::WifiSync, t);
                    if burst_button(&mut button, &mut pending_press, t) {
                        reelect_abort = true;
                    }
                    if t.saturating_sub(burst_draw_ms) >= SYNC_REDRAW_MS {
                        burst_draw_ms = t;
                        app.paint_burst(&mut display, t);
                        probe.painted(t);
                        last_app_ms = t;
                    }
                    reelect_abort
                }).await;
                // Report ONLY if the burst ran. Reporting unconditionally was a real bug, and the
                // bench caught it: `brst=3009:0:r` on id8 — a 3,009 ms app gap attributed to a
                // re-election of ZERO duration. Both halves were wrong in different ways. The gap was
                // real but came from the OTA/association path in the PREVIOUS tick (`last_app_ms` is a
                // tick behind at this point), and the duration was 0 because `maybe_leaf_reelect` had
                // returned immediately without doing anything at all. So the field named the wrong
                // cause, claimed an impossible duration, and polluted the max-since-publish with gaps
                // from paths that are not instrumented — while also printing a serial line EVERY TICK
                // in an ESP_LOG build.
                if probe.ran() {
                    let kind = BurstKind::Reelection;
                    let (gap, dur) = probe.finish(kind, millis());
                    r.note_burst(gap, dur, kind.tag());
                }
                if reelected {
                    redraw = true; // a recovery burst ran → role may have changed; repaint
                }
            }
            // === #237 peer-relay HOLDER serve-driver =========================================
            // A crown `ODEL` (validated + recorded as `pending_serve` in the RX drain,
            // `handle_arb_frame`) delegates THIS node to serve leaf `ps.target` the byte-identical
            // signed image FROM ITS OWN ACTIVE SLOT over ESP-NOW — no WiFi fetch (coexist-safe).
            // The serve BLOCKS for minutes, so it runs HERE from the main loop (NEVER the RX drain,
            // which would stall HELLO/MC/time). Placed BEFORE the self-OTA `do_install` below so a
            // holder finishes serving the fleet before it updates ITSELF (the #40 leaves-first,
            // gateway/self-last ordering). SAFETY FLOOR: every branch reports an `ODON` result (or
            // the crown times out) → on any non-OK the crown falls back to the #40 gateway fetch, so
            // worst-case == today's behavior.
            if let Some(ps) = r.take_pending_serve() {
                let result = match r.mac_for_id_sticky(ps.target) {
                    // Never learned the target's MAC (no HELLO heard) → report unreachable; the
                    // crown re-seeds this leaf via the trusted #40 gateway fetch (the safety floor).
                    None => crate::ota_mesh::ServeResult::TargetUnreachable,
                    Some(mac) => {
                        // §5.2 pre-flight: readback-sha-verify OUR OWN active slot against the
                        // ODEL's manifest sha BEFORE serving. A source must never offer a copy it
                        // cannot itself reproduce → mismatch = self-slot-verify-failed → the crown
                        // falls back to the trusted gateway fetch.
                        if !crate::ota::verify_active_slot(ps.ann.size, &ps.ann.sha256) {
                            log::warn!(
                                "smol #237: holder active-slot verify FAILED for build {} — declining serve (crown falls back)",
                                ps.ann.build
                            );
                            crate::ota_mesh::ServeResult::SelfSlotVerifyFailed
                        } else {
                            // Drive the existing #40 relay from the ACTIVE slot (byte-identical
                            // OTAM from the crown-supplied M+sig). UI-alive tick + long-press abort,
                            // same "feeding <leaf>" screen as the gateway relay.
                            let mut relay_draw_ms = 0u64;
                            let mut relay_abort = false;
                            let relay_prog = core::cell::Cell::new(ota::OtaProgress::default());
                            let relay_build = ps.ann.build;
                            let serve_target = ps.target;
                            let mut relay_eta = ota_screen::OtaEta::new();
                            let outcome = r.run_leaf_ota_relay(
                                crate::ota_mesh::ServeSource::HolderActiveSlot,
                                ps.target,
                                mac,
                                &ps.ann,
                                &mut || {
                                    let t = millis();
                                    led.apply(led::LedState::WifiSync, t);
                                    if matches!(button.poll(t), Some(input::Press::Long)) {
                                        relay_abort = true;
                                    }
                                    if t.saturating_sub(relay_draw_ms) >= SYNC_REDRAW_MS {
                                        relay_draw_ms = t;
                                        let p = relay_prog.get();
                                        ota_screen::draw(&mut display, &ota_screen::OtaView {
                                            kind: ota_screen::OtaKind::Feeding { leaf_id: serve_target },
                                            build: relay_build,
                                            done: p.done,
                                            total: p.total,
                                            eta_s: relay_eta.sample(p.done, p.total, t),
                                            unit: if p.total > 10_000 {
                                                ota_screen::OtaUnit::Bytes
                                            } else {
                                                ota_screen::OtaUnit::Blocks
                                            },
                                        });
                                    }
                                    relay_abort
                                },
                                &relay_prog,
                            ).await;
                            redraw = true;
                            crate::ota_mesh::ServeResult::from_leaf_outcome(outcome)
                        }
                    }
                };
                // ODON → crown: RAW esp_now unicast (NOT send_to — 190L item 1: the OTA family is
                // parsed before the #248 group-MAC verify-then-strip, so a trailer would corrupt it).
                let mut odon = [0u8; crate::ota_mesh::ODON_FRAME_MAX];
                if let Some(n) =
                    crate::ota_mesh::encode_odon(ps.target, ps.ann.build, ps.session, result, &mut odon)
                {
                    r.send_arb_raw(ps.crown_mac, &odon[..n]);
                }
                log::info!(
                    "smol #237: holder served id{} build {} → ODON {:?}",
                    ps.target, ps.ann.build, result
                );
            }
            // #6/#33 OTA: a burst (boot or gateway flush) surfaces a gated announce as the
            // "latest available" TARGET (its state is published to the HA Update entity by
            // the burst). Fetch it ONLY when an install was COMMANDED — the native HA
            // Update Install button publishes `smol/<id>/ota/cmd = install`, consumed +
            // cleared by the burst → `take_install_request()`. `ota::OTA_AUTO_INSTALL`
            // (default false) is the single legacy-auto-install toggle. Heavy + mesh-deaf
            // + abortable → same responsive tick as a flush; success reboots inside the
            // burst, failure/abort leaves the good image running (HA re-offers = retry).
            // #1 DECOUPLE: suppress the gateway's OWN self-OTA while a leaf-OTA relay is
            // pending — else the self-OTA reboots the gateway mid-session and the two OTAs
            // collide/thrash the fleet. Short-circuit BEFORE `take_install_request()` so the
            // gateway's install is PRESERVED (not consumed) and fires once the relay resolves.
            // #3: ALSO suppress while ANY leaf still holds a retained install (the flush's
            // authority), not just while THIS session's `leaf_ota_pending` is set — otherwise the
            // gap between one leaf's terminal `record_leaf_ota` and the next flush surfacing the
            // next leaf lets the gateway self-OTA first, starving the second leaf + inverting the
            // order. Both gates short-circuit BEFORE `take_install_request()` so the gateway's own
            // install command is PRESERVED (fires last, once every leaf's install has cleared).
            // #381: both gates above are pinned ON forever by a permanently-deaf leaf — the RAM
            // latch because `MacUnknown` never produces a terminal outcome, the retained one
            // because a leaf that never installs never clears its install. The crown then SKIPS
            // its own update, which is the same quiet non-event as being up to date, so a roll
            // reports success with the crown on the old build (observed: id5 at `retry=35+` for
            // deaf id50). The decision moved into `net::otagate` — an armed install that has
            // repeatedly failed BEFORE ever reaching a leaf loses its veto, while the retained
            // install and the uncapped pre-relay retry are untouched (#134 / #111 preserved).
            let do_install = r.crown_may_self_install()
                && (crate::ota::OTA_AUTO_INSTALL || r.take_install_request());
            if do_install {
                if let Some(announce) = r.take_ota_offer() {
                    // #195: bound the mesh-deaf hammer — if THIS build's self-fetch has already
                    // failed SELF_OTA_MAX_RETRIES times in a row (e.g. a #204 broken-downstream
                    // crown), STOP re-triggering. The retained arm is deliberately kept (#134: a
                    // gateway-local fetch failure says nothing about the image — a #204 self-heal,
                    // a post-shed relay via a healthy successor crown, a new staged build, or a
                    // reboot all resume it). This is the #195 self-fetch cap (mirrors the relay's
                    // leaf_ota_retries; the arm-clear path was proven unreachable on a deaf crown).
                    if r.self_ota_fetch_capped(announce.build) {
                        log::info!(
                            "smol #195: self-fetch capped for build {} — suppressing re-trigger (arm kept)",
                            announce.build
                        );
                    } else {
                        let mut ota_draw_ms = 0u64;
                        let mut ota_abort = false;
                        // #161: OTA self-install is minutes-scale → paint the dedicated full-glass OTA
                        // screen (source host + big block bar + %/ETA + the incoming build's codename)
                        // from the live byte counts the fetch writes into `ota_prog`, throttled to
                        // SYNC_REDRAW_MS. Supersedes #153's 1-px edge for the self-fetch path.
                        let ota_prog = core::cell::Cell::new(ota::OtaProgress::default());
                        let ota_host = ota::split_url(announce.url()).map(|(h, _, _)| h).unwrap_or("net");
                        let ota_build = announce.build;
                        let mut ota_eta = ota_screen::OtaEta::new();
                        // #195: a SUCCESS reboots inside the fetch (never returns); a `false` return is
                        // a genuine self-fetch failure → count it toward the cap above.
                        let mut probe = BurstProbe::begin(millis(), last_app_ms);
                        let ok = r.run_ota_update(&announce, &mut || {
                            let t = millis();
                            probe.yielded(t);
                            led.apply(led::LedState::WifiSync, t);
                            if matches!(button.poll(t), Some(input::Press::Long)) {
                                ota_abort = true;
                            }
                            if t.saturating_sub(ota_draw_ms) >= SYNC_REDRAW_MS {
                                ota_draw_ms = t;
                                // The OTA progress screen IS the glass being serviced here — counting
                                // it keeps the gap honest. Without this the whole multi-minute download
                                // would read as one freeze, which is both true and useless: the app is
                                // deliberately not painted during a transfer. What is left after
                                // counting it is the blocking associate/DHCP leg before the screen
                                // starts drawing, which is the part nobody chose.
                                probe.painted(t);
                                last_app_ms = t;
                                let p = ota_prog.get();
                                ota_screen::draw(&mut display, &ota_screen::OtaView {
                                    kind: ota_screen::OtaKind::SelfFetch { host: ota_host },
                                    build: ota_build,
                                    done: p.done,
                                    total: p.total,
                                    eta_s: ota_eta.sample(p.done, p.total, t),
                                    unit: ota_screen::OtaUnit::Bytes,
                                });
                            }
                            ota_abort
                        }, &ota_prog).await;
                        // RAN-PREDICATE FOR THIS ARM, STATED RATHER THAN INHERITED. The other three
                        // use `yields > 0` because they are polled every tick and early-return; the
                        // worry here is the opposite failure — association can block, so a predicate
                        // that needs a yield could DISCARD a real freeze and fail closed and
                        // invisibly, leaving the panel calm while JP keeps feeling freezes.
                        //
                        // Checked, and `yields > 0` is correct for this path: the self-fetch's
                        // association wait (`wifi.rs:4761`) and its DHCP wait are POLLING loops whose
                        // first statement is `if tick() { return false }`, so the closure is invoked on
                        // every iteration from the first. An association that takes any measurable time
                        // therefore yields many times; a `run_ota_update` that yields ZERO times
                        // returned before reaching either loop (no partition, bad announce), where
                        // nothing blocked and discarding it is right.
                        //
                        // The residual is measured, not lost: if a single HAL call (`connect()`) blocks
                        // internally between two yields, that time lands in `worst_yield_gap` and — if
                        // no progress repaint intervened — in `worst_app_gap` too, because `finish`
                        // accounts the tail up to `now`. So a non-yielding block inside the burst is
                        // still reported; only a burst that never started is dropped.
                        if probe.ran() {
                            let kind = BurstKind::SelfOta;
                            let (gap, dur) = probe.finish(kind, millis());
                            r.note_burst(gap, dur, kind.tag());
                        }
                        if !ok {
                            r.note_self_ota_failed(announce.build);
                        }
                        redraw = true;
                    }
                }
            }
            // A gateway's SMOLv1 BATT downlink (buffered in `service`) → store it in
            // our cache so LEAVES render HA battery voltages too. `store` validates
            // the `BATT|` marker; a repaint shows fresh data at once. (A gateway
            // never hears its own broadcast — ESP-NOW has no loopback — and a second
            // gateway just re-stores identical bytes.)
            if let Some(o) = r.take_batt_offer() {
                batt_cache.store(&o.buf[..o.len], now);
                redraw = true;
            }
            // Twin of the BATT offer (issue #16): a gateway's SMOLv1 GRID downlink,
            // buffered in `service`, stored into our cache so leaves render grid
            // power too. `store` validates the `GRID|` marker (mirror of BATT).
            if let Some(o) = r.take_grid_offer() {
                grid_cache.store(&o.buf[..o.len], now);
                redraw = true;
            }
            // Mesh time adoption: if a peer's clock descends from a STRICTLY
            // newer authoritative sync than ours, re-anchor onto its estimate
            // NOW and INHERIT its `synced_at` (not `now`). Because freshness
            // travels with the time, no adoption chain can inflate `synced_at`
            // past the origin NTP node's, so the mesh converges and stops
            // swapping (loop-free — see net::mode's TimeTracker + should_adopt).
            // Checked every subtick so a never-synced board picks up time fast.
            if let Some((punix, psynced, pid)) = r.take_time_offer() {
                if should_adopt(my_synced_at, psynced) {
                    let old = my_synced_at;
                    base_unix = punix;
                    anchor_ms = now;
                    my_synced_at = psynced;
                    // Record the adoption SOURCE id (Bench own-status shows `<Noun`).
                    time_source = app::TimeSource::Adopted(pid);
                    // Force an immediate repaint so the adopted time + "mesh" label
                    // show at once. Was `last_clock_sec = None` (poking the Clock's
                    // internal dedup); now the shared `redraw` latch, which every
                    // plugin honours via `ctx.redraw` — same visible effect.
                    redraw = true;
                    bottom_line = alloc::string::String::from("mesh");
                    log::info!("smol: adopted mesh time (synced_at {} -> {})", old, psynced);
                }
            }
            // ~every 2 s advertise ourselves (HELLO drives the LED handshake).
            // 2000 ms / SUBTICK_MS aligned via the monotonic clock.
            if (now / 2000) != ((now.saturating_sub(SUBTICK_MS as u64)) / 2000) {
                r.broadcast_hello();
                // #164: advance every peer's link-quality (ETX) register one HELLO interval.
                // UNCONDITIONAL (not inside broadcast_hello) so a HELLO-silent/abdicated board
                // still scores the peers it hears. Reads+clears each peer's per-interval
                // "heard a HELLO" latch; math lives in net/etx.rs (host-tested).
                r.sample_link_quality();
                // Advertise our current Unix time + the sync it descends from on
                // the SAME tick, so a peer with an older sync can adopt ours.
                // (A separate frame from HELLO — the LED handshake wire format is
                // hardware-verified and must not change.)
                let unix_now = base_unix + (now.saturating_sub(anchor_ms) / 1000) as u32;
                r.broadcast_time(unix_now, my_synced_at);
                // In BENCH mode also emit the stats BEACON (seq + echo) so the
                // peer can measure RTT/loss. Only bother when Bench is on screen
                // to keep other modes' airtime minimal. BEACON STAYS here on the
                // HELLO tick (infrastructure) — only the SNK frames moved into a
                // plugin — so its ~2 s cadence is unchanged.
                if matches!(app, App::Bench(_)) {
                    r.broadcast_beacon();
                }
            }

            // #40 #3: leaf OTA RX-diag beacon (LDBG) on its OWN ~2 s tick, phase-OFFSET 1 s from
            // the HELLO burst above. Root cause of the f6f7a28 canary's `leaf=none`: the leaf sent
            // HELLO→LDBG→TIME back-to-back and the gateway systematically caught the HELLO (rx>0)
            // but DROPPED the 2nd-of-burst LDBG (TX radio still busy on the rapid 2nd send / RX
            // overrun). A standalone, temporally-separated tick lets the radio settle so a relaying
            // gateway reliably captures one → `smol/<leaf>/ota/relaydiag leaf=HxVxNx`. Leaf-only,
            // unconditional (reports the lifetime dbg counters), mesh build.
            #[cfg(feature = "espnow")]
            if !r.is_gateway()
                && ((now + 1000) / 2000) != ((now.saturating_sub(SUBTICK_MS as u64) + 1000) / 2000)
            {
                let (dh, dv, dn) = r.ota_leaf_dbg();
                r.broadcast_ldbg(dh, dv, dn);
            }

            // #434: THE LINE THE BENCH READS. A periodic high-water report, so a stack peak can
            // be taken from a live duty cycle instead of from a story the Bard narrates — which is
            // what tied the measurement to a composition that no longer boots.
            //
            // Tier-independent on purpose (no `espnow` guard): the instrument's whole point after
            // #434 is that it can be pointed at ANY composition, and `stack-paint-lite` aims it at
            // the fleet one.
            //
            // Two properties worth knowing before trusting a number off this line:
            //   * it is CONSERVATIVE — `log::info!`'s own frame is live while `high_water()` runs,
            //     so the report includes the cost of reporting. Over-reporting is the safe
            //     direction for a floor derivation.
            //   * `high_water()` stops at the first touched word (`position()`), so it costs
            //     O(untouched), not O(region); at this cadence it is free.
            //
            // ⚠️ Release images are serial-SILENT — `ESP_LOG` is baked at build time. Build the
            // bench image with `ESP_LOG=info` or this line exists and says nothing.
            #[cfg(feature = "paint")]
            if (now / PAINT_REPORT_MS) != ((now.saturating_sub(SUBTICK_MS as u64)) / PAINT_REPORT_MS)
            {
                let region = stack_paint::region_bytes();
                let used = stack_paint::high_water();
                log::info!(
                    "smol #434 paint: high-water {} of {} B ({} B free, {}% used)",
                    used,
                    region,
                    region.saturating_sub(used),
                    // `checked_div` rather than a `region > 0` guard: clippy's manual_checked_ops
                    // is right that the guard-then-divide form is the one that rots.
                    used.saturating_mul(100).checked_div(region).unwrap_or(0),
                );
            }

            // COEXIST SOAK (#23 PART 1): beacon 1/s (independent of the 2 s HELLO) so
            // the seq-gap loss instrument has fine resolution across flush windows;
            // log a cumulative loss report every 10 s (read off the measurer's serial).
            #[cfg(feature = "coexist-soak")]
            if (now / 1000) != ((now.saturating_sub(SUBTICK_MS as u64)) / 1000) {
                r.broadcast_beacon();
                if (now / 10_000) != ((now.saturating_sub(SUBTICK_MS as u64)) / 10_000) {
                    r.soak_report();
                }
            }

            // ~every 10 s a GATEWAY re-broadcasts its cached HA battery payload as a
            // SMOLv1 BATT frame so neighbour LEAVES keep a fresh copy. The gateway is
            // the single source (fresh from HA over MQTT); leaves never re-broadcast
            // (BATT carries no freshness field — see BATT_PREFIX). Slower than the
            // 2 s HELLO/TIME tick since battery voltages move slowly.
            // Display-gate (oracle audit-#2): gate on the LIVE role, not the boot
            // snapshot — a board DEMOTED at runtime (R-DEMOTE / election) must stop
            // spraying stale BATT/GRID, and a newly-PROMOTED one must start.
            if r.is_gateway()
                && !batt_cache.is_empty()
                && (now / 10_000) != ((now.saturating_sub(SUBTICK_MS as u64)) / 10_000)
            {
                // #13 Stage B: pass the gateway's current unix so BATT2 stamps a freshness dl_seq
                // (bumped only on a value change) — relays re-flood strictly-newer to stranded leaves.
                let unix_now = base_unix + (now.saturating_sub(anchor_ms) / 1000) as u32;
                r.broadcast_batt(batt_cache.bytes(), unix_now);
            }
            // Twin GRID re-broadcast (issue #16): same ~10 s gateway-only cadence
            // and single-hop rationale as BATT (grid power also moves slowly).
            if r.is_gateway()
                && !grid_cache.is_empty()
                && (now / 10_000) != ((now.saturating_sub(SUBTICK_MS as u64)) / 10_000)
            {
                let unix_now = base_unix + (now.saturating_sub(anchor_ms) / 1000) as u32;
                r.broadcast_grid(grid_cache.bytes(), unix_now);
            }
            // #21 leaf-relay: a GATEWAY re-broadcasts each cached leaf's dashboard-set
            // default screen as a SMOLv1 CFG frame on the SAME ~10 s cadence as
            // BATT/GRID. Single-hop (leaves never re-broadcast → no flood/loop);
            // edge-trigger on the leaf makes the periodic resend idempotent (never
            // yanks a user off their current screen). No-op on a leaf / empty cache
            // (broadcast_cached_configs self-gates on is_gateway).
            if r.is_gateway()
                && (now / 10_000) != ((now.saturating_sub(SUBTICK_MS as u64)) / 10_000)
            {
                r.broadcast_cached_configs();
            }
            // #50b: a LEAF broadcasts its LIVE screen:page as a SMOLv1 STAT frame on the
            // SAME ~10 s cadence — the gateway caches it (stat_cache) and republishes it as
            // retained smol/<leaf>/status (leaves have no MQTT of their own). LEAF-ONLY: a
            // gateway self-publishes via #50a's MQTT path, so this is the exact inverse of
            // the gateway BATT/GRID/CFG re-broadcasts above. Value is the render-state read
            // (App::live_screen — captures manual BOOT-nav); the gateway prepends "STAT|" at
            // publish so every smol/<id>/status is uniform. Single-hop (no re-broadcast).
            if !r.is_gateway()
                && (now / 10_000) != ((now.saturating_sub(SUBTICK_MS as u64)) / 10_000)
            {
                let (live_kind, live_page) = app.live_screen();
                // #40 §C#3: append the running build# as a 2nd '|'-field → the gateway's
                // Tier-2 confirm ("STAT.build == pushed build") + HA installed_version read
                // from ONE frame. Additive: `<screen>:<page>` stays split('|')[0], so the
                // #50 screen template is unaffected.
                let val = alloc::format!("{}:{}|{}", live_kind.as_wire(), live_page, ota::BUILD_NUMBER);
                r.broadcast_stat(val.as_bytes());
            }
            // #70/#49 observability: sample the free-heap watermark on the ~10 s tick (all roles,
            // cheap) so `hmin` tracks leak/pressure at finer resolution than the diag publish.
            if (now / 10_000) != ((now.saturating_sub(SUBTICK_MS as u64)) / 10_000) {
                r.diag_sample_heap();
                // #74 wave-2: mirror main-owned node state into the DIAG builder — the LED mode +
                // its actual lit state (mode `Status` resolves via the live peer-link state), and
                // the time-sync age + source. Read back by `diag_record` as led/tage/tsrc.
                let ls = r.peer_led_state(now);
                let led_on = match led_mode {
                    led::LedMode::Status => ls.is_lit(now),
                    led::LedMode::On => true,
                    led::LedMode::Off => false,
                };
                let tage_s = (now.saturating_sub(anchor_ms) / 1000) as u32;
                let tsrc = match time_source {
                    app::TimeSource::NtpRoot => "ntp",
                    app::TimeSource::Adopted(_) => "mesh",
                    app::TimeSource::None => "none",
                };
                // #74 item 3 (stage-2): build this node's APPLIED-config string for HA config-drift.
                // Canonical wire form `<screen>:<page>,<led>,<mask4hexU>,<units>` (e.g.
                // `Grid:1,status,0000,F24`) — sub-seps `,`/`:`, NEVER `|` (the DIAG separator). screen
                // = the LIVE rendered screen (captures manual BOOT-nav, same source as #50 STAT, the
                // "what's actually running" truth JP wants — not the commanded default). mask = #55's
                // hex form (`parse_plugin_mask` reads hex). units = temp+clock, no sep. HA rebuilds the
                // same string from its command topics + plain-string-compares → the drift sensor.
                let (cfg_kind, cfg_page) = app.live_screen();
                let cfg = alloc::format!(
                    "{}:{},{},{:04X},{}{}",
                    cfg_kind.as_wire(),
                    cfg_page,
                    led_mode.to_wire(),
                    plugin_mask,
                    if units.temp_f { "F" } else { "C" },
                    if units.clk_24h { "24" } else { "12" },
                );
                r.set_diag_extra(led_mode.to_wire(), led_on, tage_s, tsrc, cfg.as_bytes());
                // #72: fold the bound-input press counters into the DIAG record (io=<pin>:<count>,…).
                #[cfg(feature = "io")]
                {
                    use core::fmt::Write as _;
                    let mut io_field = alloc::string::String::new();
                    for slot in 0..io::NPIN {
                        if let Some(c) = io_pins.input_count(slot) {
                            if !io_field.is_empty() {
                                io_field.push(',');
                            }
                            let _ = write!(io_field, "{}:{}", io::FREE_PINS[slot], c);
                        }
                    }
                    r.set_diag_io(io_field.as_bytes());
                }
            }
            // #70/#49: a LEAF broadcasts its compact DIAG record on a SLOW ~60 s cadence (diag is
            // slow-moving — keep mesh airtime low), expedited by a BOOT-button press (rate-limited
            // to ≥ DIAG_EXPEDITE_MIN_MS so a mash can't spam the mesh). The gateway caches it and
            // republishes retained smol/<leaf>/diag. Gateway publishes ITS OWN diag via the flush,
            // so this is leaf-only — the exact inverse of the gateway BATT/GRID/CFG re-broadcasts.
            if !r.is_gateway() {
                let due = (now / DIAG_CADENCE_MS) != ((now.saturating_sub(SUBTICK_MS as u64)) / DIAG_CADENCE_MS);
                let expedite = diag_dirty && now.saturating_sub(last_diag_ms) >= DIAG_EXPEDITE_MIN_MS;
                if due || expedite {
                    // #114 U2 canary observability: distinguish an EXPEDITED broadcast (config-apply
                    // triggered) from the steady 60 s cadence — the serial proof the leaf-side
                    // mechanism fired, independent of the crown's republish quantization.
                    if expedite && !due {
                        log::info!("smol #114: diag expedited (config change, {} ms since last)", now.saturating_sub(last_diag_ms));
                    }
                    let rec = r.diag_record();
                    r.broadcast_diag(rec.as_bytes());
                    last_diag_ms = now;
                    diag_dirty = false;
                }
            }

            // NOTE: the MMO-snake SNK drain+broadcast used to live here. It MOVED
            // into `MeshSnake::update` (it needs the game state, now owned by the
            // `App` enum) via `ctx.radio` (take_snk / broadcast_snk). The radio's
            // `SnkInbox` is bounded (8-deep, drop-oldest), so while MeshSnake is
            // off-screen nobody drains it and it simply self-limits — no background
            // drain needed (design §SNK-drain; ≤8 stale frames ingested + culled
            // on entry). Everything else in this block is unchanged infrastructure.

            // #57 Mesh Familiar (INFRA — wisp §7): drain inbound FAM frames + run the
            // holder / heartbeat / seq-arbitration / handoff / RSSI-weighted
            // orphan-takeover step + broadcast any resulting frame — EVERY loop,
            // regardless of the active screen, so the creature is always alive and
            // migrates on unplug. Uses the freshest clock (post-adoption above). The
            // Familiar SCREEN only renders a snapshot of what this tick produced.
            let fam_unix = base_unix + (now.saturating_sub(anchor_ms) / 1000) as u32;
            r.fam_tick(now, fam_unix);

            // --- Relay bridge (see net::mode's "Relay bridge" section) --------
            // LEAF: emit short telemetry (sensor line + current label) as RELAY
            // fragments on a cadence, then retransmit the gaps a gateway's
            // RELAYACK reports. GATEWAY: on a cadence, WiFi-burst the buffered
            // leaf messages to the collector (this BLOCKS ~seconds — the mesh is
            // deaf on ch6 for the burst; the LED fast-blinks meanwhile). The role
            // checks inside each call make it a no-op for the wrong role, so only
            // one path is ever live on a given board.
            if r.relay_emit_due(now) {
                let reading = sensors.read();
                // #479: hand the cell voltage to the radio manager for the DIAG `bv=` field —
                // same cadence as the telemetry line that already carries it as text. mV as u16;
                // divider-is-a-board-fact chips only (see mode.rs's batt_mv doc).
                #[cfg(feature = "esp32s3")]
                r.set_batt_mv((reading.batt_v * 1000.0) as u16);
                let tele = alloc::format!(
                    "{} {}",
                    // #43: telemetry/uplink keeps the CANONICAL °F wire format regardless of the
                    // display units — HA parses this data channel; the units config is a
                    // display-only (#43 scope) concern for the physical OLED.
                    sensors::format_sensor_line(&reading, true).as_str(),
                    bottom_line.as_str()
                );
                r.relay_emit(tele.as_bytes(), now);
            }
            r.relay_retransmit(now);
            // #20 (1a DEFER): don't START a flush while the user is actively
            // interacting — postpone the ~15 s mesh-deaf burst to an idle gap so it
            // never freezes an active session. CAP the defer at FLUSH_DEFER_CAP_MS
            // so telemetry can't starve under continuous interaction.
            if r.relay_ready_to_flush(now) {
                let idle = now.saturating_sub(last_input_ms) >= FLUSH_IDLE_MS;
                if flush_defer_since_ms == 0 {
                    flush_defer_since_ms = now;
                }
                let capped = now.saturating_sub(flush_defer_since_ms) >= FLUSH_DEFER_CAP_MS;
                if idle || capped {
                    // The flush is an MQTT burst: publishes the gateway's OWN
                    // telemetry + each queued leaf message + retained discovery, and
                    // receives the retained batt/grid downlinks into the caches.
                    // Compute our own telemetry here (sensor line + current label).
                    let reading = sensors.read();
                    // #479: same hand-off as the leaf site above — the gateway's own DIAG
                    // publishes through the flush, so refresh bv= right before it.
                    #[cfg(feature = "esp32s3")]
                    r.set_batt_mv((reading.batt_v * 1000.0) as u16);
                    let own = alloc::format!(
                        "{} {}",
                        // #43: uplink keeps the canonical °F wire format (see the relay_emit
                        // site above) — display units never reshape a data channel.
                        sensors::format_sensor_line(&reading, true).as_str(),
                        bottom_line.as_str()
                    );
                    // #50: the LIVE screen:page the render loop draws NOW — read from the
                    // running `app` (captures manual BOOT-button nav; NOT the commanded
                    // config, the stopgap JP rejected). Published retained as
                    // `smol/<id>/status` for the HA live-screen readback.
                    let (live_kind, live_page) = app.live_screen();
                    // #40 §C#3: append the running build# (2nd '|'-field) so a GATEWAY's own
                    // `smol/<id>/status` also carries build → uniform installed_version across
                    // self + relayed leaves. Additive (screen stays split('|')[0]).
                    let stat = alloc::format!("STAT|{}:{}|{}", live_kind.as_wire(), live_page, ota::BUILD_NUMBER);
                    // #20 (1b RESPONSIVE): the tick keeps the UI alive during the
                    // burst — LED blink + throttled "Syncing…" spinner + a LATCHING
                    // long-press ABORT. Abort returns the burst's fail value (queue
                    // kept, mode switched back to ESP-NOW — existing paths), only
                    // ever SHORTENING the deaf window.
                    // Coexist soak (#23 PART 1): snapshot RX/loss BEFORE the flush so
                    // the during-flush-window RX loss (the crux) can be bucketed below.
                    #[cfg(feature = "coexist-soak")]
                    let (_, soak_rx0, soak_lost0, _) = r.soak_counts();
                    let mut flush_abort = false;
                    // #153: telemetry flush is a routine sub-second burst → draw NOTHING; the
                    // last app frame (any screen) simply holds for its duration and the render
                    // loop repaints after. Retires the #20/#30 residual overlay entirely (the
                    // old Clock-only `show_sync` heuristic is gone). LED WifiSync cue + latching
                    // long-press abort below are unchanged. The HW-proven flush poll is untouched
                    // (the cooperative/non-blocking-poll rewrite stays filed separately, #89).
                    // #40: a flush that hears a leaf's retained OTA install surfaces
                    // `(leaf_id, staged announce)` here → relayed below.
                    let mut leaf_ota: Option<(u8, ota::Announce)> = None;
                    let mut probe = BurstProbe::begin(now, last_app_ms);
                    r.flush_telemetry(own.as_bytes(), stat.as_bytes(), &mut batt_cache, &mut grid_cache, &mut leaf_ota, &mut || {
                        let t = millis();
                        probe.yielded(t);
                        led.apply(led::LedState::WifiSync, t);
                        if burst_button(&mut button, &mut pending_press, t) {
                            flush_abort = true;
                        }
                        // The freeze JP reported: this is the burst a board runs every ~30 s, and it
                        // painted nothing at all. Render-only tick, ≤2 Hz.
                        if t.saturating_sub(burst_draw_ms) >= SYNC_REDRAW_MS {
                            burst_draw_ms = t;
                            app.paint_burst(&mut display, t);
                            probe.painted(t);
                            last_app_ms = t;
                        }
                        flush_abort
                    }).await;
                    // Same `ran()` guard as the re-election arm — a flush that found nothing to do
                    // must not report a burst that did not happen.
                    if probe.ran() {
                        let kind = BurstKind::TelemetryFlush;
                        let (gap, dur) = probe.finish(kind, millis());
                        r.note_burst(gap, dur, kind.tag());
                    }
                    flush_defer_since_ms = 0;
                    // #192: opportunistic NTP RE-SYNC riding the flush cadence. `try_time_sync`
                    // runs ONLY at boot, so without this the wall-clock free-runs on the C3
                    // oscillator forever (tage climbs unbounded → fleet drift). The gateway is
                    // WiFi-active here (just flushed); if our last true sync is stale
                    // (> NTP_RESYNC_AGE_S ≈ 1 h), run a lightweight SNTP-only burst (reuses the
                    // #89 NtpMachine; NO MQTT tail; does NOT tear coexist — step_assoc skips the
                    // reconnect when already associated) and re-anchor the clock. Leaves refresh
                    // via mesh time adoption once the crown re-broadcasts the fresh time.
                    {
                        let unix_now = base_unix + (now.saturating_sub(anchor_ms) / 1000) as u32;
                        let stale_s = unix_now.saturating_sub(my_synced_at);
                        // #192 N1 (155 review): ALSO fire when NEVER-synced (my_synced_at == 0).
                        // 3/4 boards failed boot SNTP (tsrc=mesh) tonight, so post-#204-heal a
                        // gateway with my_synced_at==0 would otherwise free-run a full
                        // NTP_RESYNC_AGE_S (~1h) before its FIRST correction. Fires each flush
                        // until the first successful sync sets my_synced_at nonzero → then the
                        // normal ~1h staleness cadence resumes (airtime-conscious once synced).
                        if (my_synced_at == 0 || stale_s > net::NTP_RESYNC_AGE_S) && r.is_gateway() {
                            let mut resync_abort = false;
                            let mut probe = BurstProbe::begin(millis(), last_app_ms);
                            let fresh = r.resync_ntp(&mut || {
                                let t = millis();
                                probe.yielded(t);
                                led.apply(led::LedState::WifiSync, t);
                                if burst_button(&mut button, &mut pending_press, t) {
                                    resync_abort = true;
                                }
                                if t.saturating_sub(burst_draw_ms) >= SYNC_REDRAW_MS {
                                    burst_draw_ms = t;
                                    app.paint_burst(&mut display, t);
                                    probe.painted(t);
                                    last_app_ms = t;
                                }
                                resync_abort
                            }).await;
                            if probe.ran() {
                                let kind = BurstKind::NtpResync;
                                let (gap, dur) = probe.finish(kind, millis());
                                r.note_burst(gap, dur, kind.tag());
                            }
                            if let Some(unix) = fresh {
                                // Re-anchor the free-running clock to the fresh SNTP time. The next
                                // broadcast_time carries the new my_synced_at → leaves adopt it.
                                base_unix = unix;
                                anchor_ms = millis();
                                my_synced_at = unix;
                                time_source = app::TimeSource::NtpRoot;
                                log::info!(
                                    "smol #192: NTP re-synced -> Unix {} (was {}s stale)",
                                    unix, stale_s
                                );
                            }
                        }
                    }
                    // #40 leaf-mesh-OTA orchestration: the flush surfaced a leaf install →
                    // relay the staged image to that leaf over ESP-NOW (canary-one-leaf; the
                    // relay does its own WiFi fetch then an ESP-NOW relay, minutes-scale +
                    // mesh-degrading, UI-alive + long-press abortable). Skipped if the leaf's
                    // MAC has NEVER been learned (retry on the next install once it HELLOs).
                    if let Some((leaf_id, ann)) = leaf_ota.take() {
                        // #1 DECOUPLE: latch "a leaf relay is owed" the moment this flush
                        // surfaces the leaf install. It persists across loop iterations (cleared
                        // only by a TERMINAL `record_leaf_ota`), so the gateway's own self-OTA
                        // gate (`do_install`) stays suppressed until the relay resolves — even
                        // across the mac-unknown retry path below, which also keeps it latched.
                        r.note_leaf_ota_armed();
                        // #3 STICKY MAC: the roster is a bounded 16-slot LRU with NO staleness
                        // reaping — but during the minutes-long mesh-deaf relay the gateway stops
                        // hearing this leaf, so it becomes the LRU victim and is EVICTED when any
                        // new MAC arrives → a plain `mac_for_id` reverts to None → `mac-unknown`
                        // churn (the canary's dominant diag). `mac_for_id_sticky` caches the MAC
                        // the moment it's ever addressable and holds it for the install session
                        // (cleared on a terminal `record_leaf_ota`), so eviction can't strand the
                        // relay. Root-caused from the a5d9b33 canary: mac-unknown ↔ brief relay.
                        if let Some(mac) = r.mac_for_id_sticky(leaf_id) {
                            let mut relay_draw_ms = 0u64;
                            let mut relay_abort = false;
                            // #161: leaf-feed relay is minutes-scale → paint the dedicated OTA
                            // screen ("feeding <leaf>" + big block bar + %/ETA + the incoming
                            // build's codename) from the counts run_leaf_ota_relay writes into
                            // `relay_prog`. That counter is BYTES during the gateway's own fetch
                            // then BLOCKS during the ESP-NOW relay, so the unit is auto-picked per
                            // paint (>10k ⇒ bytes) and the ETA re-anchors itself at the phase flip
                            // (done drops → OtaEta re-seeds), keeping the readout clean throughout.
                            // #237: the SAME tick drives the crown-delegate wait (LED + abort stay
                            // alive while a peer holder serves; the progress bar holds at the last
                            // frame since the holder — not the crown — pushes the bytes).
                            let relay_prog = core::cell::Cell::new(ota::OtaProgress::default());
                            let relay_build = ann.build;
                            let mut relay_eta = ota_screen::OtaEta::new();
                            let mut relay_tick = || {
                                let t = millis();
                                led.apply(led::LedState::WifiSync, t);
                                if matches!(button.poll(t), Some(input::Press::Long)) {
                                    relay_abort = true;
                                }
                                if t.saturating_sub(relay_draw_ms) >= SYNC_REDRAW_MS {
                                    relay_draw_ms = t;
                                    let p = relay_prog.get();
                                    ota_screen::draw(&mut display, &ota_screen::OtaView {
                                        kind: ota_screen::OtaKind::Feeding { leaf_id },
                                        build: relay_build,
                                        done: p.done,
                                        total: p.total,
                                        eta_s: relay_eta.sample(p.done, p.total, t),
                                        unit: if p.total > 10_000 {
                                            ota_screen::OtaUnit::Bytes
                                        } else {
                                            ota_screen::OtaUnit::Blocks
                                        },
                                    });
                                }
                                relay_abort
                            };
                            // === #237 CROWN BATON ==============================================
                            // If a confirmed holder is running THIS exact build, DELEGATE the serve
                            // to it (peer-source over ESP-NOW, zero gateway bulk-fetch); otherwise
                            // SEED via the #40 gateway fetch. The delegate stamps term (= the crown's
                            // election seq, §5.3 replay guard) and awaits the holder's ODON.
                            let term = r.crown_term();
                            let holder = r.baton_holder_for(ann.build, leaf_id);
                            // #237 INC5 observability: the serve SOURCE for ota/diag — 0 = the
                            // gateway/crown (a #40 seed fetch or a fallback), else the peer holder id.
                            let mut serve_src = 0u8;
                            let delegated = if let Some((hid, hmac)) = holder {
                                serve_src = hid;
                                log::info!(
                                    "smol #237: crown DELEGATE serve of id{} build {} → holder id{}",
                                    leaf_id, ann.build, hid
                                );
                                r.run_crown_delegate(hid, hmac, leaf_id, &ann, term, &mut relay_tick)
                            } else {
                                None
                            };
                            // UNCONDITIONAL FALLBACK FLOOR: ONLY a holder ODON=OK skips the fetch;
                            // NO holder, a non-OK ODON, or a serve-deadline timeout ALL fall through
                            // to the trusted #40 gateway fetch → worst-case == today's behavior.
                            let outcome = match delegated {
                                Some(crate::ota_mesh::ServeResult::Ok) => {
                                    crate::ota_mesh::LeafOtaOutcome::Confirmed
                                }
                                other => {
                                    if let Some(res) = other {
                                        log::warn!(
                                            "smol #237: delegate of id{} → {:?} — FALLING BACK to #40 gateway fetch",
                                            leaf_id, res
                                        );
                                    }
                                    // The gateway sourced this serve (seed or fallback), not a peer.
                                    serve_src = 0;
                                    r.run_leaf_ota_relay(
                                        crate::ota_mesh::ServeSource::GatewayFetch,
                                        leaf_id,
                                        mac,
                                        &ann,
                                        &mut relay_tick,
                                        &relay_prog,
                                    ).await
                                }
                            };
                            // #40: record the phase → published to smol/<leaf>/ota/diag on the
                            // next burst + drives the install clear/retry policy. #237: + serve src.
                            r.record_leaf_ota(leaf_id, outcome, serve_src);
                            // #237 baton advance: a CONFIRMED serve (delegated OR seeded) makes this
                            // just-served leaf the SOURCE for the next target of this build.
                            if matches!(outcome, crate::ota_mesh::LeafOtaOutcome::Confirmed) {
                                r.note_confirmed_holder(leaf_id, ann.build);
                            }
                            redraw = true;
                        } else {
                            // MAC not learned yet (no HELLO heard) → record MacUnknown; the
                            // install is LEFT retained (not cleared) → retried on a later flush
                            // once the leaf HELLOs. Diag published so it's visible headless.
                            r.record_leaf_ota(leaf_id, crate::ota_mesh::LeafOtaOutcome::MacUnknown, 0);
                        }
                    }
                    // Coexist soak (#23 PART 1): the during-window RX loss — how many
                    // leaf BEACONs the gateway's 10-deep ESP-NOW RX queue dropped while
                    // the CPU-blocking flush starved `service()`. THIS is the number.
                    #[cfg(feature = "coexist-soak")]
                    {
                        let (_, soak_rx1, soak_lost1, soak_loss) = r.soak_counts();
                        log::info!(
                            "smol: SOAK flush done — during-window rx+{} lost+{} (cumulative loss {}%)",
                            soak_rx1.wrapping_sub(soak_rx0),
                            soak_lost1.wrapping_sub(soak_lost0),
                            soak_loss
                        );
                    }
                    if flush_abort {
                        // Long-press during the burst == the global "back to Menu"
                        // gesture; land there and count it as fresh activity so the
                        // next flush defers too.
                        app = App::Menu(menu::Menu::new());
                        redraw = true;
                        last_input_ms = millis();
                    }
                }
            } else {
                flush_defer_since_ms = 0;
            }

            // #48: pull the relayed LED-mode config (leaf) and update the held mode. Edge-safe:
            // a garbage/unknown value parses to None → keep the current mode (never a bad LED).
            // On the gateway, its OWN led config is applied via the gateway-own path
            // (`net/wifi.rs`: the own-id branch sets `gw_own.led`, and `service()` self-applies it).
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_LED) {
                if let Some(m) = led::LedMode::from_wire(core::str::from_utf8(&o.buf[..o.len]).unwrap_or("")) {
                    if m != led_mode {
                        log::info!("smol #48: LED mode -> {:?}", m);
                        // #114 U2: an APPLIED config change rides the DIAG record's cfg= field —
                        // expedite the next DIAG so HA's config-applied/drift updates in ~3 s
                        // (DIAG_EXPEDITE_MIN_MS) instead of waiting up to the 60 s steady cadence.
                        diag_dirty = true;
                    }
                    led_mode = m;
                }
            }

            // #43: pull the relayed/gateway-own display-units config (key `U`, fleet-global via
            // broadcast target 255) and update the held `Units`. Edge-safe: a garbage/partial
            // value parses to None → keep the current units (never a half-applied unit). Same
            // unified path as LED: a leaf gets it relayed, the gateway injects its own (GwOwnCfg).
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_UNITS) {
                if let Some(u) = units::Units::from_wire(core::str::from_utf8(&o.buf[..o.len]).unwrap_or("")) {
                    if u != units {
                        log::info!("smol #43: display units -> {:?}", u);
                        diag_dirty = true; // #114 U2: expedite DIAG (units ride cfg=) — see LED above
                    }
                    units = u;
                }
            }

            // #gateway-election: pull the relayed/gateway-own all-nodes-WiFi DEBUG flag (key `A`,
            // fleet-global via broadcast target 255). `1`/`on`/`true` enables; anything else — incl.
            // empty (retain-clear) or garbage — DISABLES, so clearing the retained topic turns debug
            // off fleet-wide. Same unified relay/own path as UNITS (a leaf gets it relayed, the crown
            // injects its own via GwOwnCfg).
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_WIFI_ALL) {
                let v = core::str::from_utf8(&o.buf[..o.len]).unwrap_or("").trim();
                let on = v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true");
                r.set_debug_wifi_all(on);
            }

            // #55: pull the relayed/gateway-own plugin-visibility mask (key `P`) and update it.
            // Edge-safe: garbage/partial hex parses to None → keep the current mask (never blanks
            // the menu). The mask filters Home-menu rows; a masked-off LIVE screen is caught after
            // `ctx` is built (below) and falls back to the board default.
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_PLUGINS) {
                if let Some(m) = menu::parse_plugin_mask(core::str::from_utf8(&o.buf[..o.len]).unwrap_or("")) {
                    if m != plugin_mask {
                        log::info!("smol #55: plugin mask -> {:#06x}", m);
                        diag_dirty = true; // #114 U2: expedite DIAG (mask rides cfg=) — see LED above
                    }
                    plugin_mask = m;
                }
            }

            // #45: pull the relayed / gateway-own Custom-screen layout (key `Y`) and store the raw
            // RESOLVED wire (entities already substituted HA-side) for the Custom plugin to render.
            // Edge-triggered; an empty value clears it (→ placeholder). No parse here — the Custom
            // plugin parses the layout panic-free at render time.
            // #303 Bard story prompt (key `T`): hand the operator's opening to the Bard, which
            // VALIDATES it against the model's own 512-token vocabulary before storing it — a
            // refusal keeps the previous prompt rather than derailing generation. Empty value =
            // retain-clear ⇒ back to this node's built-in persona. Applied live: the next story
            // uses it, no reboot. Logged with both token and byte counts because the interesting
            // failure mode is silent (see persona::validate_prompt hazard 2 — fragmentation).
            #[cfg(feature = "bard")]
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_TALE) {
                let v = &o.buf[..o.len];
                match unsafe { crate::bard::set_prompt(v) } {
                    Ok(Some(0)) => log::info!("smol #303: story prompt CLEARED -> per-node default"),
                    // The model is not built until the Bard screen is first opened, so a prompt that
                    // arrives at boot is STAGED and vocabulary-checked at first use (logged there).
                    Ok(None) => log::info!(
                        "smol #303: story prompt staged ({} B) — vocabulary check at first story",
                        v.len()
                    ),
                    // The remainder is what is left of the CONTEXT WINDOW, not of the story: since
                    // #302 a story continues for as many chapters as the reader presses for, and
                    // the prompt only competes for room inside the first one.
                    Ok(Some(n)) => log::info!(
                        "smol #303: story prompt accepted ({} B -> {} tokens, {} of the window left)",
                        v.len(),
                        n,
                        crate::bard::nano_llm::SEQ_CAP.saturating_sub(n)
                    ),
                    Err(e) => log::warn!(
                        "smol #303: story prompt REFUSED ({:?}) — keeping the previous prompt",
                        e
                    ),
                }
                diag_dirty = true;
            }

            // #302 Bard DELIVERY (key `V`): `<ms_per_char>:<mode>` — how fast the typewriter runs
            // and whether the bard writes forever (`inf`) or a screenful at a time (`page`). Applied
            // live, mid-tale. The node clamps the speed into 20..=500 ms/char rather than refusing a
            // well-meant extreme, and REFUSES a malformed value outright (keeping the previous
            // setting), because the two failure modes differ in kind: a clamp still narrates, a
            // half-parsed value could stop the narration or peg the reveal loop.
            #[cfg(feature = "bard")]
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_DELIVERY) {
                let v = &o.buf[..o.len];
                match unsafe { crate::bard::set_delivery(v) } {
                    // The retained value is re-offered on EVERY gateway burst, so an unchanged one
                    // must be silent — and must not expedite DIAG either. Same edge discipline as
                    // the LED/units arms above; the bench found eight identical lines without it.
                    Ok(None) => {}
                    Ok(Some(a)) => {
                        log::info!(
                            "smol #302: bard delivery = {} ms/char, {}, font {}{}",
                            a.delivery.ms_per_char,
                            match a.delivery.mode {
                                crate::bard::delivery::Mode::Inf => "inf (endless scroll)",
                                crate::bard::delivery::Mode::Page => "page (press to turn)",
                            },
                            match a.delivery.font {
                                crate::bard::delivery::Font::F5x8 => "5x8 (14x5)",
                                crate::bard::delivery::Font::F6x10 => "6x10 (12x4)",
                                crate::bard::delivery::Font::F9x15 => "9x15 (8x2)",
                                crate::bard::delivery::Font::F10x20 => "10x20 (7x2)",
                            },
                            if a.clamped { " [speed CLAMPED into 20..=500]" } else { "" }
                        );
                        diag_dirty = true;
                    }
                    Err(e) => {
                        log::warn!(
                            "smol #302: bard delivery REFUSED ({:?}) — keeping the previous setting",
                            e
                        );
                        diag_dirty = true;
                    }
                }
            }

            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_CUSTOM) {
                let n = o.len.min(custom_buf.len());
                custom_buf[..n].copy_from_slice(&o.buf[..n]);
                custom_len = n;
                log::info!("smol #45: custom screen layout updated ({} B)", n);
            }

            // #142: the CFG-`N` network-slot command is RETIRED (single-network operation — no slot
            // to select). Drain any stale/retained `N` offer so it can't linger in the tracker, but
            // take NO action — a board never switches networks (a primary-assoc failure is a
            // mesh-only leaf that keeps retrying the primary, not a reason to switch). The broker
            // (`B`) and OTA-host (`O`) overrides below are independent and remain. See docs/protocol.md.
            let _ = r.take_cfg_offer(crate::net::CFG_KEY_NET);

            // #100 Stage 2: a broker-override config (key `B`) = the MQTT broker leg (`ip` or
            // `ip:port`). CONFIG/CACHED (retained) — EDGE-TRIGGERED on a change of the COMMANDED
            // broker (`c.broker`), NOT the runtime one: a re-read is a no-op, and a CONNACK-fallback
            // that DISABLED the override (broker_fallback=true, broker kept) does NOT re-fire the
            // retained value → never the reboot-loop the #100 canary forbids. Escape a fallen-back
            // override by commanding a NEW value (or empty = clear). Empty = CLEAR (baked broker). A
            // non-empty value that isn't an RFC1918 ip[:port] is IGNORED (keep current). A genuine
            // change → persist {broker=new, broker_fallback=false, ..cur} + VERIFY-AFTER-WRITE +
            // reboot onto it (a wrong broker then self-heals via the CONNACK fallback). Never returns.
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_BROKER) {
                let raw = core::str::from_utf8(&o.buf[..o.len]).unwrap_or("").trim();
                let new_broker = if raw.is_empty() {
                    None
                } else {
                    crate::ota::parse_broker_override(raw)
                };
                // Apply only a VALID command: an explicit clear (empty) OR a parsed override. A
                // non-empty unparseable value is dropped (keep current) — never write garbage.
                if raw.is_empty() || new_broker.is_some() {
                    let cur = crate::ota::read_net_cfg();
                    if new_broker != cur.and_then(|c| c.broker) {
                        log::warn!("smol #100: broker override changed (set={}) — reboot", new_broker.is_some());
                        crate::ota::write_net_cfg(crate::ota::NetCfg {
                            broker: new_broker,
                            broker_fallback: false,
                            ..cur.unwrap_or_default()
                        });
                        let persisted = crate::ota::read_net_cfg()
                            .is_some_and(|c| c.broker == new_broker && !c.broker_fallback);
                        if persisted {
                            esp_hal::system::software_reset();
                        } else {
                            log::warn!("smol #100: broker record did NOT persist — change aborted (no reset)");
                        }
                    }
                }
            }

            // #100 Stage 3: an OTA-host-override config (key `O`) = one extra RFC1918 image host
            // appended to the fetch allowlist. CONFIG/CACHED (retained) — EDGE-TRIGGERED on a change.
            // Empty = CLEAR; a non-empty non-RFC1918 value is IGNORED. Applied WITHOUT a reboot: the
            // allowlist is read at fetch/gate time, so the next OTA simply sees the new host. A bad
            // value can only REFUSE a fetch (the image is still monotonicity-gated) — never a brick,
            // so no fallback machinery is needed. VERIFY-AFTER-WRITE keeps a persist failure visible.
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_OTA) {
                let raw = core::str::from_utf8(&o.buf[..o.len]).unwrap_or("").trim();
                let new_host = if raw.is_empty() {
                    None
                } else {
                    crate::ota::parse_ota_host_override(raw)
                };
                if raw.is_empty() || new_host.is_some() {
                    let cur = crate::ota::read_net_cfg();
                    if new_host != cur.and_then(|c| c.ota_host) {
                        crate::ota::write_net_cfg(crate::ota::NetCfg {
                            ota_host: new_host,
                            ..cur.unwrap_or_default()
                        });
                        if crate::ota::read_net_cfg().is_some_and(|c| c.ota_host == new_host) {
                            log::warn!("smol #100: OTA-host override changed (set={}) — no reboot", new_host.is_some());
                        } else {
                            log::warn!("smol #100: OTA-host record did NOT persist");
                        }
                    }
                }
            }
            // #72: the relayed / gateway-own IO pin-map (key `G`). EDGE-triggered on a CHANGE of
            // the wire (the retained value re-delivers every ~10 s; re-binding every burst would
            // reset outputs). On change: re-bind the free GPIOs via io::apply_wire (validates +
            // rejects reserved/unknown pins). No NVS — survives reboot via the gateway's re-relay.
            #[cfg(feature = "io")]
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_IO) {
                if o.len != io_wire_len || io_wire[..o.len] != o.buf[..o.len] {
                    io_wire[..o.len].copy_from_slice(&o.buf[..o.len]);
                    io_wire_len = o.len;
                    let n = io::apply_wire(&mut io_pins, &o.buf[..o.len]);
                    // apply_wire bound every output OFF — re-assert the last commanded output
                    // states so a lamp/relay stays at its level across a config edit.
                    if io_set_len > 0 {
                        io::apply_set(&mut io_pins, &io_set_wire[..io_set_len]);
                    }
                    log::info!("smol #72 io: pin-map applied ({} B, {} pins bound)", o.len, n);
                }
            }
            // #72: the relayed / gateway-own output states (key `g`). EDGE-triggered on a CHANGE;
            // drives each bound OUTPUT to its commanded level (io::apply_set no-ops on unbound /
            // input slots). Held in io_set_wire so a later `G` re-bind re-asserts it.
            #[cfg(feature = "io")]
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_IO_SET) {
                if o.len != io_set_len || io_set_wire[..o.len] != o.buf[..o.len] {
                    io_set_wire[..o.len].copy_from_slice(&o.buf[..o.len]);
                    io_set_len = o.len;
                    let n = io::apply_set(&mut io_pins, &o.buf[..o.len]);
                    log::info!("smol #72 io: output states set ({} B, {} driven)", o.len, n);
                }
            }

            // #197: a transient on-glass toast (key `M`) — a COMMAND (cache-bypass, one-shot, NEVER
            // cached → never re-toasts on reboot). Value = `[~<dur>]<msg>`; `toast::parse_wire` splits
            // the optional `~<sec>` TTL from the message, then we show it over the active screen.
            if let Some(o) = r.take_cfg_offer(crate::net::CFG_KEY_NOTIFY) {
                let (dur_s, msg) = crate::toast::parse_wire(&o.buf[..o.len]);
                crate::toast::set(msg, now, dur_s as u64 * 1000);
                log::info!("smol #197: toast shown ({} B, {}s)", msg.len(), dur_s);
            }

            // #52: a remote reboot command (key `R`) — a COMMAND (cache-bypass, one-shot). Applied
            // once (edge — `take` clears it); the value is empty (the key IS the command). Feeds
            // BOTH a leaf (relayed `<id>R`) and the gateway's OWN reset (injected into `self.cfg`),
            // so both self-reboot on this one debounced path. BOOT-DEBOUNCE: within
            // REBOOT_DEBOUNCE_MS of boot, CONSUME but IGNORE it (never a reboot-loop soft-brick);
            // `now` is millis()-since-boot = uptime. `software_reset()` never returns.
            if r.take_cfg_offer(crate::net::CFG_KEY_REBOOT).is_some() {
                if now >= REBOOT_DEBOUNCE_MS {
                    log::warn!("smol #52: remote reboot commanded — software_reset()");
                    esp_hal::system::software_reset();
                } else {
                    log::info!(
                        "smol #52: reboot ignored — within {} ms of boot (debounce)",
                        REBOOT_DEBOUNCE_MS
                    );
                }
            }
            // #71: an on-demand WiFi-scan command (key `W`) — a COMMAND (cache-bypass, one-shot),
            // same apply path as `R`. Feeds BOTH a leaf (relayed `<id>W`) and the gateway's OWN
            // scan (injected into `self.cfg`). `run_scan` self-gates on coexist (skips if a mesh-OTA
            // is live), does ONE scan, re-pins the mesh channel, then relays/publishes the record.
            if r.take_cfg_offer(crate::net::CFG_KEY_SCAN).is_some() {
                log::info!("smol #71: on-demand WiFi scan commanded");
                r.run_scan();
            }
            let state = r.peer_led_state(now);
            if last_led_state != Some(state) {
                log::info!("smol: LED -> {:?}", state);
                last_led_state = Some(state);
            }
            led.apply_mode(led_mode, state, now);
        }

        // === FPS accounting (espnow / BENCH): count every loop iteration.
        #[cfg(feature = "espnow")]
        {
            frame_count += 1;
            if now.saturating_sub(fps_window_ms) >= 1000 {
                fps = frame_count;
                frame_count = 0;
                fps_window_ms = now;
            }
        }

        // === Build the borrowed world, then dispatch to the active plugin. =====
        // `unix_now` packages `base_unix + elapsed` (using POST-adoption anchor/
        // base, since the background block ran first) for the Clock + MeshSnake —
        // computed in ALL builds (base_unix/anchor_ms exist everywhere).
        let unix_now = base_unix + (now.saturating_sub(anchor_ms) / 1000) as u32;
        // #21: pull any pending default-screen command BEFORE `ctx` borrows `radio`
        // (ctx holds `radio.as_deref_mut()`), so the apply below can use `ctx` freely.
        // Two sources feed the ONE apply path (edge-triggered below):
        //   * GATEWAY — its own MQTT `default_screen` config (`take_config_offer`,
        //     already parsed to a `DefaultScreen` in `mqtt_session`);
        //   * LEAF (#21 leaf-relay) — the gateway-relayed `SMOLv1 CFG` value bytes
        //     (`take_cfg_offer`), run through the SAME strict/panic-free
        //     `parse_default_screen` (unknown/wrong-tier → None → keep current; empty
        //     → Clear → board default). A board is gateway XOR leaf, so at most one
        //     yields; the gateway's own config wins if both ever do.
        #[cfg(feature = "espnow")]
        let config_cmd = radio.as_deref_mut().and_then(|r| {
            if let Some(c) = r.take_config_offer() {
                Some(c)
            } else {
                // #56: pull the SCREEN config channel (`S`) of the keyed CFG relay. Future
                // channels (#48 led / #43 units / #55 plugins) each add their own
                // `take_cfg_offer(key)` + apply beside this one — the S path is unchanged.
                r.take_cfg_offer(crate::net::CFG_KEY_SCREEN)
                    .and_then(|o| app::parse_default_screen(&o.buf[..o.len]))
            }
        });
        let mut ctx = Ctx {
            display: &mut display,
            sensors: &mut sensors,
            now_ms: now,
            unix_now,
            node_id: node_id(),
            redraw,
            // #43 fleet-global display units (°F/°C · 12h/24h) — read by the CLOCK render.
            units,
            // #55 per-node plugin-visibility mask — read by the Home menu to filter rows.
            plugin_mask,
            #[cfg(feature = "wifi")]
            batt: &batt_cache,
            #[cfg(feature = "wifi")]
            grid: &grid_cache,
            #[cfg(feature = "espnow")]
            label: bottom_line.as_str(),
            #[cfg(feature = "espnow")]
            fps,
            #[cfg(feature = "espnow")]
            mesh: app::MeshStatus {
                synced_at: my_synced_at,
                source: time_source,
                // LIVE role (audit-#2): reflects a runtime demote/promote, not the boot
                // snapshot, so Bench's GW indicator tracks the actual role after a flip.
                is_gateway: radio.as_ref().is_some_and(|r| r.is_gateway()),
            },
            #[cfg(feature = "espnow")]
            radio: radio.as_deref_mut(),
            // #45 the held Custom-screen layout (empty slice = none) — read by the Custom plugin.
            #[cfg(feature = "espnow")]
            custom: &custom_buf[..custom_len],
        };

        // Issue #18: one-shot entry into the configured boot screen, now that a
        // real `Ctx` exists to construct it via `App::enter` (see DEFAULT_APP). A
        // long press still reaches the Menu from there (uniform grammar).
        if boot_default_pending {
            boot_default_pending = false;
            app = App::enter(DEFAULT_APP, &ctx);
            // Boot into a PAGE too (not just a screen): seed the entered plugin's page
            // from DEFAULT_PAGE. Page-capable screens (Batt/Grid) honour it; others
            // ignore it. Only this boot one-shot applies it — Menu entry keeps page 0.
            app.set_page(DEFAULT_PAGE);
            ctx.redraw = true;
        }

        // #21 node-manager CONSUME: apply a default-screen command surfaced by the boot
        // burst or a gateway flush. Edge-triggered vs `applied_default` — re-reading the
        // SAME retained config each burst is a no-op (never yanks the user off their
        // current screen); only a CHANGE (or the first boot seed) switches. At boot this
        // runs right after the DEFAULT_APP one-shot above, so a commanded screen takes
        // PRECEDENCE over board.rs DEFAULT_APP. Applies live on the gateway (which reads
        // its own config each flush). Malformed/unknown/wrong-tier never reaches here
        // (parsed to None upstream → keep current). `Clear` reverts to the board default.
        #[cfg(feature = "espnow")]
        match config_cmd {
            Some(app::DefaultScreen::Set(kind, page)) if applied_default != Some((kind, page)) => {
                app = App::enter(kind, &ctx);
                app.set_page(page);
                applied_default = Some((kind, page));
                ctx.redraw = true;
                log::info!("smol #21: default screen applied");
            }
            Some(app::DefaultScreen::Clear) if applied_default.is_some() => {
                app = App::enter(DEFAULT_APP, &ctx);
                app.set_page(DEFAULT_PAGE);
                applied_default = None;
                ctx.redraw = true;
                log::info!("smol #21: default screen cleared → board default");
            }
            _ => {}
        }

        // #55: if the LIVE screen is now masked-off (a plugin the user is currently viewing was
        // just hidden), fall back to the board default so the mask can never strand them on a
        // hidden screen. Loop-safe: SKIP if we're already on the default kind — so even a mask
        // that hides the default itself doesn't thrash (you land there once and stay; the menu's
        // `enabled_indices` still guarantees a non-empty list). Edge-driven by any mask change.
        #[cfg(feature = "espnow")]
        {
            let (live_kind, _) = app.live_screen();
            if live_kind != DEFAULT_APP && !menu::kind_enabled(live_kind, plugin_mask) {
                app = App::enter(DEFAULT_APP, &ctx);
                app.set_page(DEFAULT_PAGE);
                ctx.redraw = true;
                log::info!("smol #55: live screen masked off → board default");
            }
        }

        // One debounced BOOT-button gesture → the active plugin. ANY press forces
        // a repaint (Menu cursor move, Snake/MeshSnake restart, Bench page cycle);
        // the plugin performs its app-specific action and returns Stay/Switch. A
        // long press universally maps to `Switch(Menu)` (the global gesture grammar
        // is enforced centrally: `main` acts only on the returned `Transition`).
        // #72: advance the bound-input debouncers every subtick (press-edge counting for DIAG).
        #[cfg(feature = "io")]
        io_pins.poll_inputs(now);
        // A press from THIS subtick, or the one a burst swallowed.
        #[cfg(feature = "espnow")]
        let press_now = match button.poll(now) {
            // A fresh press SUPERSEDES a latched one rather than queueing behind it: delivered one
            // subtick apart they would cancel each other out (pause then resume = nothing visibly
            // happened), and the newer press is the one the user is watching for.
            Some(p) => {
                pending_press = None;
                Some(p)
            }
            None => pending_press.take(),
        };
        #[cfg(not(feature = "espnow"))]
        let press_now = button.poll(now);
        if let Some(press) = press_now {
            ctx.redraw = true;
            // #20 (1a): any press marks activity so the next recurring flush defers.
            #[cfg(feature = "espnow")]
            {
                last_input_ms = now;
                // #70: record the BOOT-button press for the DIAG record's press counters (HA
                // fires a distinct press / long-press event on each increment) and flag the next
                // diag broadcast to expedite so it reaches HA within a few seconds, not 60.
                if let Some(radio) = ctx.radio.as_deref_mut() {
                    radio.note_button(matches!(press, input::Press::Long));
                }
                diag_dirty = true;
            }
            if let Transition::Switch(kind) = app.on_button(press, &mut ctx) {
                app = App::enter(kind, &ctx); // lazy-construct the entered screen
                ctx.redraw = true; // it paints THIS tick
            }
        }

        // === Advance + render the active screen. Each plugin owns its update
        // cadence + its framebuffer clear/flush — the old per-mode match arms,
        // relocated VERBATIM into each `Plugin::update` (the equivalence proof).
        // #161: while THIS board is RECEIVING a mesh-OTA, the dedicated OTA screen takes over
        // the whole glass (auto-activated by `ota_rx_view`, not a menu item) — the app frame is
        // frozen until the transfer ends, then repainted (forced redraw on the falling edge).
        // The receive session is serviced in `service()` BEFORE dispatch, so skipping the app
        // render here only pauses PAINTING, never the mesh/flash logic.
        #[cfg(feature = "espnow")]
        {
            let ota_rx = ctx.radio.as_deref().and_then(|r| r.ota_rx_view());
            match ota_rx {
                Some(view) => {
                    let eta = ota_rx_eta.sample(view.done, view.total, now);
                    ota_screen::draw(
                        ctx.display,
                        &ota_screen::OtaView {
                            kind: ota_screen::OtaKind::Receiving {
                                source_id: view.source_id,
                                hop: view.hop,
                            },
                            build: view.build,
                            done: view.done,
                            total: view.total,
                            eta_s: eta,
                            unit: ota_screen::OtaUnit::Blocks,
                        },
                    );
                    was_ota_rx = true;
                    // The OTA view is deliberately painted OVER the app while a transfer runs, so the
                    // glass IS being serviced — count it, or the first burst after a transfer would
                    // report the whole OTA as one app gap and read as a regression.
                    last_app_ms = now;
                }
                None => {
                    if was_ota_rx {
                        was_ota_rx = false;
                        ota_rx_eta.reset();
                        ctx.redraw = true; // transfer ended → repaint the app over our screen
                    }
                    app.update(&mut ctx);
                    // The screen was serviced: the reference point every burst gap is measured from.
                    last_app_ms = now;
                }
            }
        }
        #[cfg(not(feature = "espnow"))]
        app.update(&mut ctx);

        // #197 toast overlay: composite a transient message over the just-painted screen (before
        // the cast snapshot, so the WLED mirror includes it). The SSD1306 framebuffer persists
        // between flushes, so re-compositing each tick keeps the box up even after a plugin
        // repaint. `display` is free here — the `ctx` borrow ended at `update` above. The
        // falling-edge repaint is deferred to AFTER the redraw-latch reset below (see there).
        let toast_now = crate::toast::is_active(now);
        if toast_now {
            crate::toast::draw(&mut display, now);
            display.flush().ok();
        }

        // #26 cast: snapshot the just-rendered glass image into the shared cast frame
        // (the `ctx` borrow of `display` has ended at the `update` call above), so the
        // next gateway flush can stream it to the WLED matrix. No-op unless feature=cast.
        #[cfg(feature = "cast")]
        crate::net::cast::publish_frame(display.mirror());

        // The redraw latch is single-tick: this tick's `update` consumed it.
        redraw = false;

        // #197: a just-EXPIRED toast forces ONE repaint so the plugin redraws over where the box
        // was. Set AFTER the latch reset above, so it survives to the next tick's top-of-loop seed.
        if was_toast && !toast_now {
            redraw = true;
        }
        was_toast = toast_now;

        #[cfg(not(feature = "tapstone-gw"))]
        subtick(&delay).await;
        // #548: the same 20 ms, sliced, with the radio drained between slices (see ts_gw).
        #[cfg(all(feature = "tapstone-gw", not(all(feature = "tapstone-station", feature = "esp32s3"))))]
        ts_gw::subtick(&mut radio, &mut gw).await;
        // The S3 station feeds its voice between the slices too (ts_gw::subtick_with says why).
        #[cfg(all(feature = "tapstone-station", feature = "esp32s3"))]
        ts_gw::subtick_with(&mut radio, &mut gw, &mut || station.feed_voice(millis())).await;
        #[cfg(feature = "tapstone-station")]
        if let Some(r) = radio.as_deref_mut() {
            station.service(r, millis());
            #[cfg(feature = "esp32s3")]
            station.draw(display.station_panel(), millis());
        }
    }
}

/// One superloop sub-tick: the ≤20 ms pause at the bottom of the mesh-serving loop, and the same
/// pause while the boot splash is held (#335 P1.3, porting the reference's `45eea58` / DR-H2).
///
/// Under `wifi` this is `embassy_time::Timer::after(…).await`, and the await is the entire point:
/// a blocking delay never yields, so the executor P1.2 just brought up would never switch to the
/// tasks P1.4/P1.5 spawn. This is what makes the executor actually *run* something — the
/// structural half of the deaf-window kill. Without `wifi` there is no time driver (esp-rtos is
/// `wifi`-gated), so the no-radio tier keeps the blocking `Delay` and this fn simply never awaits.
///
/// Pinned to `SUBTICK_MS` = 20 ms, NOT the esp32c6-watch's ~400 ms clamp: the HELLO / TIME /
/// beacon / diag detectors all look back exactly one `SUBTICK_MS` (see the `now / N !=
/// (now - SUBTICK_MS) / N` edge tests through the loop), so a longer tick would step over their
/// boundaries and drop the great majority of mesh broadcasts.
///
/// `button.poll` still runs at the TOP of every iteration, so input latency stays ≤20 ms and the
/// 700 ms long-press gesture is unchanged (DR-M2). The reference deliberately did not add a
/// `select(Timer, button_edge)` early-wake, and neither do we: it is a latency nicety, not
/// correctness.
#[cfg(feature = "wifi")]
#[inline]
async fn subtick(_delay: &Delay) {
    embassy_time::Timer::after(embassy_time::Duration::from_millis(SUBTICK_MS as u64)).await;
}

/// No-radio tier: no esp-rtos, so no embassy time driver — keep the blocking delay. See the
/// `wifi` twin above for why the two exist.
#[cfg(not(feature = "wifi"))]
#[inline]
async fn subtick(delay: &Delay) {
    delay.delay_millis(SUBTICK_MS);
}

// `draw_clock` moved to `clock.rs` (CLOCK plugin's private render helper, now
// building its own text styles); `draw_snake_death` moved to `snake.rs` as
// `draw_death` (Snake plugin's death overlay). Both left `main` with the switch.

/// Mesh time-sync adopt predicate: adopt a peer's time IFF the peer's
/// authoritative sync is STRICTLY newer than ours. Strict `>` (not `>=`) is what
/// makes the scheme loop-free and ping-pong-free — equal freshness is ignored,
/// and since an adopting node INHERITS the peer's `synced_at` (see the espnow
/// background block), no adoption chain can ever manufacture a `synced_at`
/// greater than the origin NTP node's. A never-synced node (`mine == 0`) adopts
/// from any real peer. Pure + total, so it is trivially host-unit-testable.
#[cfg(feature = "espnow")]
fn should_adopt(mine: u32, peer: u32) -> bool {
    peer > mine
}

/// Boot splash: WHO (node noun, FONT_6X10) over WHICH build ("v<N> <forge-noun>",
/// FONT_5X8). FONT_6X10 is the largest font that fits EVERY fantasy noun at 72 px
/// (FONT_10X20 would clip an 8-char noun); it matches the menu title. Heap-free so
/// it runs in the alloc-free default build. The full "Adjective Noun" version name
/// is in the boot log; the screen shows the noun handle, like the rest of the UI.
fn draw_splash<D>(display: &mut D, node_noun: &str, build_num: &str, ver_noun: &str)
where
    D: DrawTarget<Color = BinaryColor>,
{
    let big = MonoTextStyleBuilder::new()
        .font(&FONT_6X10)
        .text_color(BinaryColor::On)
        .build();
    let small = MonoTextStyleBuilder::new()
        .font(&FONT_5X8)
        .text_color(BinaryColor::On)
        .build();
    display.clear(BinaryColor::Off).ok();
    // WHO — the node's noun, near the top.
    Text::with_baseline(node_noun, Point::new(2, 5), big, Baseline::Top)
        .draw(display)
        .ok();
    // WHICH — "v<N> <forge-noun>", built heap-free into a fixed buffer.
    let mut line = [0u8; 20];
    let n = fmt_version_line(&mut line, build_num, ver_noun);
    let ver = core::str::from_utf8(&line[..n]).unwrap_or("v?");
    Text::with_baseline(ver, Point::new(2, 22), small, Baseline::Top)
        .draw(display)
        .ok();
    // The caller flushes — `flush` lives on the concrete `Ssd1306`, not the
    // generic `DrawTarget` (same split as `draw_clock`/`draw_snake_death`).
}

/// Write `"v<build_num> <ver_noun>"` into `out` (heap-free — the splash runs in the
/// alloc-free default build); returns the byte length, truncated to `out.len()`.
fn fmt_version_line(out: &mut [u8], build_num: &str, ver_noun: &str) -> usize {
    let mut n = 0;
    if n < out.len() {
        out[n] = b'v';
        n += 1;
    }
    for &b in build_num.as_bytes() {
        if n < out.len() {
            out[n] = b;
            n += 1;
        }
    }
    if n < out.len() {
        out[n] = b' ';
        n += 1;
    }
    for &b in ver_noun.as_bytes() {
        if n < out.len() {
            out[n] = b;
            n += 1;
        }
    }
    n
}

// (12-hour time is formatted inline in draw_clock; no shared HH:MM:SS helper needed.)
