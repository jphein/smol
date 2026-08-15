# smol-core extraction — scoping study

**Issue:** smol #347 Phase 2 · **Date:** 2026-08-14 · **Author:** Nebula (dreamteam)
**Branch:** `feat/smol-core` · **Status:** ⛔ **SCOPED, NOT SCAFFOLDED — see §1**
**Driver:** emberburrito (ES3C28P / ESP32-S3) wants to share smol's app platform.

---

## 1. Verdict up front

**Do not extract `Ctx` + `Plugin` into `smol-core` as they stand.** This study stopped at
the plan rather than scaffolding the crate, because the extraction is not mechanical: it
requires a breaking genericization across **16 `Plugin` impls, 4 `Ctx` construction sites,
and 8 files that name the concrete `Oled` type** — and even after paying that cost, smol's
screens still cannot render on emberburrito (§3.3).

**The single most important correction:** the premise that "burrito-core will implement
smol's `Ctx` traits" **cannot be satisfied, because there are no `Ctx` traits.** `Ctx` is a
*concrete struct* with cfg-swapped concrete field types. `web-emu` does not implement
anything — it builds a struct literal (`Ctx { display: …, sensors: …, … }`,
`rust/web-emu/src/lib.rs:55`). There is no trait surface to implement today, and creating
one is the whole of the work.

What **is** immediately shareable is smaller and duller than the framework, and part of it
is already shared by a mechanism that predates this issue (§4).

---

## 2. What was measured

All figures re-derived in this worktree at `34b12f9`, not carried over from prior notes.

| Module | esp-hal-bound | `crate::` reach | Verdict |
|---|---|---|---|
| `budget.rs` | no | none | ⚠️ semantics (§4.2) |
| `net/names.rs` | no | none | ✅ but already shared (§4.1) |
| `bard/persona.rs` | no | none | ✅ movable |
| `bard/textflow.rs` | no | none | ✅ movable |
| `bard/delivery.rs` | no | none | ✅ movable |
| `bard/tokenizer.rs` | no | none (`super::`) | ✅ movable |
| `bard/nano_llm.rs` | no | `crate::bard` | ✅ movable (one path fix) |
| `bard/stack_paint.rs` | no | none | ⚠️ split file (§4.3) |
| `units.rs` | no | `crate::net::CFG_TARGET_ALL` | ✅ movable (one const) |
| `input.rs` | **yes** (`esp_hal::gpio`) | none | ◐ split: `Press` pure, `Button` is GPIO |
| `snake.rs` | no | `crate::app::{Ctx,Plugin}` | ❌ framework-bound |
| `clock.rs` | no | `crate::app`, `crate::sensors`, `crate::node_id`, `crate::TZ_OFFSET_SECONDS`, … | ❌ framework-bound |
| `app.rs` | **yes** (via `Oled`) | 16 plugin modules | ❌ the framework itself |

Blast radius if `Plugin` is genericized: **16** impls (`About`, `BardApp`, `BattState`,
`BenchState`, `ClockState`, `CustomState`, `FamiliarState`, `FinderState`, `GridState`,
`HuntState`, `Menu`, `MeshSnake`, `SigilState`, `Snake`, `WatchState`, `WledRemoteState`),
**4** `Ctx` literals, **8** files naming `Oled` (`app.rs`, `bard/mod.rs`, `lib.rs`,
`main.rs`, `menu.rs`, `net/cast_oled.rs`, `net/cast.rs`, `ota_screen.rs`).

---

## 3. Why the framework does not lift out

### 3.1 `Oled` is a cfg-selected concrete alias, and it reaches into the trait

`app.rs` defines exactly one `Oled` per build, chosen by cfg:

```rust
#[cfg(all(feature = "hw", not(feature = "cast")))]
pub type Oled = Ssd1306<I2CInterface<esp_hal::i2c::master::I2c<'static, esp_hal::Blocking>>, …>;
#[cfg(feature = "hostsim")] pub type Oled = crate::hostsim::CanvasOled;
#[cfg(feature = "cast")]    pub type Oled = crate::net::cast_oled::CastOled;
```

The three display types are **mutually exclusive at compile time**, not polymorphic. The
brief's framing — "the three concrete display types stay behind `Ctx`" — describes a
polymorphism that does not exist. Only one `Oled` is ever compiled. `Ctx` holds it
*concretely*, and `app.rs` says why: `flush()` lives on `Ssd1306`, not on `DrawTarget`.

Worse for extraction, the concrete type appears in the **trait signature itself**:

```rust
fn paint_burst(&mut self, _display: &mut Oled, _now_ms: u64) {}
```

So `Plugin` is not display-agnostic even in principle. A `smol-core` containing `Plugin`
would transitively name `esp_hal::i2c::master::I2c` — i.e. it would not be chip-agnostic,
which is the entire point.

Adding emberburrito as a fourth arm would mean **`smol-core` importing emberburrito's
display type** — the dependency pointing backwards from platform to consumer.

### 3.2 `Ctx` is a bundle of smol's concrete subsystems

```rust
pub struct Ctx<'a> {
    pub display:  &'a mut Oled,
    pub sensors:  &'a mut crate::sensors::Sensors<'static>,
    pub units:    crate::units::Units,
    #[cfg(feature = "wifi")]   pub batt:  &'a crate::batt::BattCache,
    #[cfg(feature = "wifi")]   pub grid:  &'a crate::grid::GridCache,
    #[cfg(feature = "espnow")] pub radio: Option<&'a mut crate::net::mode::RadioManager>,
    …
}
```

`RadioManager` alone is `net/mode.rs` at **7,569 lines** of ESP-NOW/WiFi. `Sensors` is
ADC + tsens. These are not incidental — `Ctx`'s shape *is* smol's hardware inventory.
emberburrito has a different inventory (touch, ES8311 audio, 8 MB PSRAM, no OLED).

### 3.3 The killer: the two boards are not pixel-compatible

- smol: `DrawTarget<Color = BinaryColor>`, 72×40 (`lib.rs:111`).
- emberburrito: `Rgb565`, 320×240 (`burrito-fw/src/theme.rs:6`).

**1-bit vs 16-bit colour, and ~27× the pixels.** Even with a perfectly generic `Plugin`,
not one of smol's 16 screens renders usefully on emberburrito without being rewritten.
The render code is the bulk of every plugin.

This reframes the whole exercise: **genericizing `Plugin` does not let emberburrito reuse
smol's screens.** It only lets emberburrito write *its own* screens against the same trait
— which is pattern reuse, and patterns are cheaper to copy than to link (§6).

---

## 4. What is genuinely shareable (and the traps in it)

### 4.1 `names.rs` — already shared; do not extract

`src/net/names.rs` holds no corpus of its own. It is a thin adapter over the **`sigil-names`
crate** (`rust/sigil-names/`), the vendored realm-sigil binding:

```rust
pub use sigil_names::{name_for_seed, seed_from_id, Realm};
pub const REALM: &Realm = sigil_names::FLEET;
```

`sigil-names` is already `no_std`, zero-dep, and path-shared. **emberburrito should depend
on `sigil-names` directly**, exactly as `rust/clock` does. Extracting `names.rs` would add
a hop, not a capability. *(Note its Cargo.toml: the vendor is "a bridge, not a destination"
— when realm-sigil is pushed, both consumers switch to the git dep together.)*

### 4.2 `budget.rs` — movable *data*, non-movable *semantics*

`lib.rs:24` already carries the marker "⚠️ Moves to `smol-core` (#347 Phase 2)". But the
module is data **plus cfg-gated const-eval assertions** (`const _: () = assert!(…)` ×5 plus
a `compile_error!`), and its own header states the coupling: *"the only crate-local coupling
is the `#[cfg(feature = "…")]` on the assertions."*

Those cfgs read **the firmware crate's** features. Moved to `smol-core`, they would read
`smol-core`'s — silently changing what #348's budget guard actually guards, and decoupling
it from `tests/budget.rs`, which asserts exact byte counts. This is a judgment call about
#348's contract, not a file move. **Out of scope for a mechanical first step.**

### 4.3 `stack_paint.rs` — a split file, not a pure one

`lib.rs:82` is explicit: *"Only the pure sentinel scanner compiles here; the paint itself is
device-only (linker symbols)."* Moving it wholesale breaks the device half.

### 4.4 The honest movable set

Pure logic with no framework and no HAL: **`bard/{persona,textflow,delivery,tokenizer,
nano_llm}.rs`**, **`units.rs`** (after inlining one `CFG_TARGET_ALL` const), and
**`input::Press`** (the enum, split from the `#[cfg(feature="hw")] Button`).

That is a real crate — but note what it is: *the Bard's tiny-LLM stack plus two small
types*. It is not "the platform". Sharing it with emberburrito is worthwhile only if
emberburrito wants the Bard.

---

## 5. If the framework IS to be shared later: the design

Recorded so #347 has a concrete target, **not recommended for now** (§6).

Introduce a `Platform` trait and make `Ctx`/`Plugin` generic over it:

```rust
// smol-core
pub trait Platform {
    type Color: embedded_graphics::pixelcolor::PixelColor;
    type Display: embedded_graphics::draw_target::DrawTarget<Color = Self::Color>
                + embedded_graphics::geometry::OriginDimensions;
    type Error;
    /// The reason Ctx holds the display concretely today: `flush` is inherent, not a trait
    /// method. Lifting it here is what makes the display abstract.
    fn flush(display: &mut Self::Display) -> Result<(), Self::Error>;
}

pub struct Ctx<'a, P: Platform> {
    pub display: &'a mut P::Display,
    pub now_ms: u64,
    pub unix_now: u32,
    pub node_id: u8,
    pub redraw: bool,
    pub units: Units,
    pub ext: &'a mut P::Ext,   // board-specific bundle: radio/sensors/caches
}

pub trait Plugin<P: Platform> {
    fn on_button(&mut self, press: Press, ctx: &mut Ctx<P>) -> Transition;
    fn update(&mut self, ctx: &mut Ctx<P>);
    fn paint_burst(&mut self, _display: &mut P::Display, _now_ms: u64) {}
}
```

The `P::Ext` associated type is what absorbs the §3.2 problem: smol's `Ext` carries
`RadioManager`/`Sensors`/`BattCache`/`GridCache`; emberburrito's carries touch/audio/PSRAM
handles. Neither crate learns about the other's hardware.

**Cost:** 16 impls gain a `<P: Platform>` parameter; the `App` union and its five dispatch
matches become generic; `main.rs` and `web-emu` name a concrete `P`. Every one is
mechanical but the diff is large and touches the espnow/wifi/bard tiers, so it must clear
the 4-tier KATANA gate (`clippy -D warnings` + release across `espnow,cast,io` / `default` /
`wifi`) and #351's `check_exclusions.py` byte-free proof.

**Do not attempt this in the same change as the pure-logic extraction.**

---

## 6. Recommendation

**Split the ask in two, and only do the first half now.**

1. **Share the pure logic** — a small `smol-core` with §4.4's contents. Low risk, honest
   value, no framework churn. *(Do this only when a consumer actually needs it; today
   emberburrito needs none of it.)*
2. **Copy the framework shape, don't link it.** emberburrito should carry its own
   `Ctx`/`Plugin`/`AppKind`/`REGISTRY` written to the same discipline — enum-delegation
   dispatch, zero alloc, no `Box<dyn>`, hardware *borrowed per call, never owned*. Given
   §3.3, this costs emberburrito nothing it wasn't going to write anyway, and it keeps
   `smol-core` from growing a generic parameter that buys no shared screens.

Revisit §5 when a **second consumer of the framework** appears whose display is
colour-compatible — that is the condition under which genericization starts paying. *(Per
CLAUDE.md: writing the condition next to the decision, so a later reader can see when this
expires rather than re-deriving it.)*

`burrito-fw` has independently converged on the compatible idiom already: its drawing
helpers are generic over the target —
`pub fn draw_static<D>(d: &mut D) -> Result<(), D::Error>` (`scene.rs:220`), matching
smol's own note that *"the generic draw helpers (`draw_clock`, …) still take
`&mut impl DrawTarget`"*. **The generic free function, not the trait, is the portable
unit.** That is the pattern to standardise on across both repos.

---

## 7. Trait surface `burrito-fw` must satisfy

**Today: none.** No `smol-core` traits exist, and this study recommends not creating them
yet (§6). `burrito-fw` should proceed with its own framework and take **`sigil-names`** as
its only smol-side dependency if it wants realm naming.

Should §5 land later, `burrito-fw` would implement exactly:

```rust
impl smol_core::Platform for Burrito {
    type Color   = embedded_graphics::pixelcolor::Rgb565;
    type Display = mipidsi::Display<SpiInterface<'static, …>, ILI9341Rgb565, NoResetPin>;
    type Error   = core::convert::Infallible;
    type Ext     = BurritoExt;   // touch, audio, psram fb
    fn flush(_d: &mut Self::Display) -> Result<(), Self::Error> { Ok(()) }  // mipidsi is immediate-mode
}
```

Two notes for whoever writes that:
- **`NoResetPin`** — the ES3C28P bonds LCD reset to `CHIP_PU/EN`, so `mipidsi`'s
  `.reset_pin()` is omitted (research §0.2).
- **`flush` is a no-op** for mipidsi (writes go straight out over SPI), exactly as
  `hostsim::CanvasOled::flush` is a no-op. Only the real `Ssd1306` has GDDRAM to push. This
  is mild evidence that `flush`-in-the-trait is the right seam.

### Cross-reference: `hearth-proto`

`crates/hearth-proto` is **not** the counterpart to `smol-core` and should not be conflated
with it. It is a **`std`, serde/JSON wire-types crate** (`Status`, `SessionInfo`,
`ServerFrame`) shared by `hearthd`, the PWA and — later, via postcard — the board. It has
no `#![no_std]` and, per the workspace root's own comment, its `serde`
`default-features = false` is *"aspirational no_std hygiene… feature unification re-enables
std today via serde_json."*

So the two crates sit on different axes: `hearth-proto` = **host↔board wire protocol**;
`smol-core` = **on-device pure logic**. A board consumer of `hearth-proto` will need a
genuine `no_std` build of it first (drop `serde_json` from the unified graph, add postcard).
That is its own task and is **not** a blocker for anything in this document.

---

## 8. Corrections to prior research

`docs/research/nebula-hal.md` §2 (my own earlier work) is **wrong** on PSRAM configuration,
and `burrito-fw/Cargo.toml` already carries the fix. Re-verified here against the crates.io
feature table for `esp-hal 1.1.1`:

- **There is no `psram` cargo feature.** esp-hal 1.1.1 exposes 19 features; none contains
  "psram". The `psram` module is gated on `unstable` (and `cfg(soc_has_psram)`).
- **Octal is a runtime field, not a build knob.** `PsramConfig` has fields
  `{ core_clock, flash_frequency, mode, ram_frequency, size }` — so it is
  `PsramConfig { mode: … }`, **not** `ESP_HAL_CONFIG_PSRAM_MODE`.

Root cause worth recording: that claim came from a *search-result summary* describing the
older `psram-quad`/`psram-octal` → `psram` migration, and — unlike every other version claim
in that document — it was never cross-checked against the crate's own feature table. The
lesson is narrow and mechanical: **feature-flag claims must be checked against the feature
table, not against prose about the feature table.**

Everything else in §2 (the `psram_allocator!` macro, `ExternalMemory`/`InternalMemory`
placement, the 32-byte PSRAM-DMA alignment rule) was verified against rendered API docs and
stands.

---

## 9. What was verified vs inferred

**Verified in this worktree / against primary sources:** every row of §2's table (grep over
`rust/clock/src`); the 16/4/8 blast-radius counts; `Ctx` being a struct with a literal
construction site in `web-emu/src/lib.rs:55`; `paint_burst`'s concrete `Oled` parameter;
the three cfg'd `Oled` aliases; `names.rs` delegating to `sigil-names`; `budget.rs`'s five
`const _: () = assert!` + `compile_error!`; `RadioManager` at 7,569 lines; the
BinaryColor/Rgb565 split; `burrito-fw`'s generic `draw_static<D>`; `hearth-proto` having no
`#![no_std]`; esp-hal 1.1.1's feature list and `PsramConfig`'s fields.

**Inferred (flagged, not asserted):** that the §5 genericization is "mechanical but large"
— the shape is clear but no branch has attempted it, so the estimate is unproven; and that
emberburrito does not want the Bard today (its `burrito-fw` carries no LLM code, but that
is absence-of-evidence at v0).

**Not done:** no code was moved, no crate created, no build run. Per the assignment's own
gate — *"if it's NOT clean (tangled deps, judgment calls), STOP at the plan"* — §3 and §4.2
are exactly those judgment calls.
