# DOC-UPKEEP — keeping smol's docs and website true

smol's docs carry an explicit honesty rule: **shipped means hardware-verified on the fleet.**
Verification legend: 🟢 hardware-verified · 🟡 compile/spec-verified · ⚪ design only.

That rule only survives if someone re-derives it periodically, because **docs rot in one
direction**: a doc written while a feature was pending keeps saying "pending" forever, and a doc
written while a feature was live keeps saying "live" after it's retired. Both have happened here.
This file is the checklist for a maintenance pass, so the next one is cheap.

**Under-claiming is fine. Overclaiming is a defect.** If you cannot source a claim, badge it 🟡
and say why — do not upgrade it because it "obviously works by now."

---

## 1. Where truth actually lives

Ranked. When two sources disagree, the higher one wins.

| Rank | Source | Authoritative for |
|---|---|---|
| 1 | **The tree** — `rust/clock/src/**`, `ha/`, `tools/` | What the code actually does. A `const` beats a paragraph. |
| 2 | **the run records at the bottom of `docs/RELEASE-RUNBOOK.md`** | The released fleet build number (`choose_build`'s output at the cut). **Not** `rust/clock/version.txt`: that is the hand-build fallback stamp, kept below every release on purpose (#521). |
| 3 | **`docs/superpowers/specs/` + `plans/`** | Measured numbers — RAM geometry, timings, verification outcomes. **But see the projection trap below** — a spec contains both estimates and measurements, and they look identical. |
| 4 | **`docs/protocol.md`** | The wire. Byte layouts, CFG keys, MQTT topics. The best-maintained doc in the repo — treat a conflict with it as a bug in the *other* doc. |
| 5 | **Closed issues + merged PRs** (`gh issue view`, `gh pr view`) | Whether something shipped, and when. PR bodies carry the measured tables. |
| 6 | **`git log`** | Sequencing, and the *reasoning* — commit bodies here are long on purpose. |
| 7 | `docs/ROADMAP.md`, `README.md`, `site/` | Nothing. These are **derived** — they are the things you are checking. |

⚠️ **Six ways a source misleads you even when you read it correctly** — §2 below. Read those
before trusting anything in the table above; four of them defeat a careful reader who *did* cite a
source.

---

## 2. How sources mislead — six traps

Each of these has bitten this repo, most of them in a single 2026-07-27 audit. They are grouped here
because they share a property: **none is caught by reading more carefully.** They are caught by
asking a *different* question.

### ⚠️ The projection trap — a spec's estimates look exactly like its measurements

A design spec has two kinds of number in it and **the formatting does not distinguish them**:

- The **design body** (`§5 RAM budget`, sizing tables, "image grows X → Y") is **pre-build
  projection**. It was written before anything was compiled.
- The **`✏️ AMENDMENT` blocks** are **measurements**, added after the fact, and they routinely
  *contradict* the body. The body is deliberately left standing as a record of what was expected.

Quoting the body as though it were measured is a real and easy mistake — it happened during the
2026-07-27 pass, to the person writing this file. `ota.md`'s slot-headroom figure went from a stale
**~3.3×** to a *worse* **~2.3×**, because ~2.3× came from the spec's estimate table ("image grows
~590KB → ~880KB — 45% of a slot"). The built image is **1,432,400 B — 70.5 % of the slot, 1.42×
headroom**: ~550 KB heavier than projected. The estimate was not a lie; it was simply an estimate,
sitting in a document full of measurements.

**Rule: for any physical number — image size, RAM, timing — prefer the artifact over any prose.**
Measure the ELF/binary, or take the figure from a source that says it measured one (an amendment,
a PR's measured table, `Cargo.toml`'s partition rationale). If you cannot tell whether a number was
projected or measured, treat it as projected.

### ⚠️ An imprecise SCOPE hides a whole failure class

Not a wrong claim — a **true claim stated too broadly**. It reads as correct, survives every proofread,
and quietly excludes the case that matters.

Worked example, and the cost is out of all proportion to the words: `names.rs` said node names
**"NEVER go on the wire."** True of every ESP-NOW frame — and **names do go out as strings in HA
discovery, against a 512 B packet.** That four-word imprecision is **part of why the discovery budget
went unwatched until 29 ids were silently publishing nothing.** The corrected version is *"never on the
**mesh** wire."* One word, and it would have kept a budget visible.

**So when writing a negative claim, name the scope it holds in.** *"Never on the mesh wire"*, not
*"never on the wire"*. *"Not in `.bss`"*, not *"nowhere in DRAM"*. A negative without a scope is read as
universal, and the excluded case is exactly where nobody looks.

### 📊 Five documented-but-never-true properties in one day — all found by writing a check

Worth recording as a measurement rather than a maxim, because it settles a real question: **is careful
prose or a machine check the better guard for an invariant?**

| Property | Claimed | Reality |
|---|---|---|
| `familiar/mod.rs:280` | *"distinct from any node's name"* | drew from the **identical** corpus, since it was written |
| realm-sigil module docs | themed realms *"draw from disjoint vocabularies on purpose"* | `forge` shared `ember` with `fleet` |
| DOC-UPKEEP (mine) | *"`id 7 = Draconic Dominion` is **permanently** true"* | died to a corpus change **hours later** |
| `names.rs` corpus-drift warning | named `realms.json` as the stale side | **backwards** — that is the current source |
| `names.rs` | names *"never go on the wire"* | true of the mesh wire only; see above |

**None of the five was found by proofreading. Every one was found by building a checker, running a test,
or making a change that contradicted it.** Three were written by the people who then found them.

**The conclusion: an invariant stated in prose is a wish; an invariant asserted in code is a
constraint.**

> 🔄 **The corollary that keeps this from being self-defeating** (morpheus-sigil): **prose is still the
> only place the *why* can live.** Every const assertion written today needed a paragraph explaining
> **what breaks if it fires** — and *"the assertion without that paragraph would have been deleted by the
> next person who found it inconvenient."* So the division of labour is: **the check holds the invariant,
> the prose holds the reason.** A check with no reason gets removed; a reason with no check goes quietly
> false. Today produced five of the second kind and zero of the first, which is why this file argues for
> checks — **not for writing less.**

So: prefer a const assertion, an exhaustive enumeration or a failing build to any amount of careful
wording — and when prose is the only option, **expect it to be wrong and date it.**

**Two more of the same shape landed one layer down**, in the same day's code: splitting a binding in
`clock.rs` **orphaned a `label` outside its one-statement `#[cfg(not(feature = "espnow"))]`**, and six
imports went dead. **Both were invisible to reading — including to the author, immediately after writing
them — and both were instant under `cargo`.** Same lesson as the table: *a constraint the toolchain
checks beats one a human reads, even when the human is the author and the text is three lines long.*

⚠️ **They are deliberately not rows in the table, and the reason is itself the point.** The table counts
one specific thing — *documented properties that were never true* — and these two are code defects, not
documented properties. Widening the category to make the number bigger is exactly the provenance error
this file is about, so the tally stays at **five**, and these live in a paragraph. **When a count is the
evidence, the category has to hold still.**

### ⚠️ Ask whether a claim is about a VALUE or a KIND — kinds are cheap to refute

Before spending effort re-deriving a claim, classify it. **Value-claims** (*this is 462 B*, *this is
202 ms/token*, *this build is 905*) need measurement or arithmetic, and **nine of them needed
re-derivation on 2026-07-28**. **Kind-claims** (*this field lives in `.bss`*, *this exit code is a
verdict*, *this list is authoritative*) often die to a **single definitional check** — and when they die
they take every value-claim built on them with them.

Worked example: *"short string literals land in `.data`, so some of Embassy's 58 KB might be
reclaimable by a linker-script change."* Plausible, and it would have cost hours to bound
statistically. It died in one step: **`.bss` is `NOBITS`** — it occupies no file bytes and holds no
initialized content, **so a string literal cannot live there** — and **55,736 of the 58,144 B is
`.bss`.** (Confirming, `.data` actually *shrank* 4,420 B on the branch, so the lever's contribution is
negative.) One definition beat a measurement campaign.

**So: check the kind first.** It is cheaper, it is often decisive, and a surviving kind-claim tells you
which value-claims are even worth measuring. Sibling of *fix the summary first* — both are about
spending scarce correction effort where it pays.

### ⚠️ An illustration is a claim — derive it or drop it

The class that keeps catching me, four times in two days, is not *wrong facts* — it is **plausible
examples nobody derived.** A worked example feels like prose, so it skips the check that a number in a
table would get.

The clearest case: this repo's snake guide showed the death-screen leaderboard as
`1 Chalice22 / 2 Jewel8 / 3 Vigil51`. Every part of it was invented from a teammate's *illustration of a
different point*, and reading the render code (`mesh_snake/mod.rs:488-493`, `write_short`) made it wrong
three ways at once: the label budget is **9 chars, not 6**; id22's noun is **Pinnacle**, not Chalice, so
the label is `Pinnacl22`; and the separator is `<rank>.<label> <length>` with a `*` on your own row, not
a bare space. Two of the three would have survived any amount of proofreading, because nothing about
them looks wrong.

**The test:** every literal in an example — a rendered row, a topic name, a CLI line, an id→name pair —
is a **claim about behaviour**, and it costs one grep to derive from the code that produces it. When that
is not worth doing, **describe the shape instead of inventing an instance**: *"rank, the clipped
noun+id, then length"* cannot rot. What must never happen is the middle option — a specific-looking
literal nobody checked, which is strictly worse than a vague description because it invites belief.

Its sibling: **an illustration borrowed to make point A is not evidence for point B.** `Vigi51` vs
`Vig122` was coined to show that a 6-char clip stays unique; lifting it into a screen that clips at 9
carried the *numbers* somewhere they were never measured.

### ⚠️ A verification badge belongs to the artifact that was tested, not to the feature's name

The worst doc defect found so far — and it survived every proofread because **every sentence in it was
once true.** `protocol.md` carried a byte-accurate section for `SMOLv1 RELAY2 `, with the **🟢
hardware-verified** badge, for a frame that **does not exist in the firmware**: #124 replaced the tag
with the `UP2` envelope, and `grep -rn 'SMOLv1 RELAY2' rust/` returns nothing. The frame that *does* fly
had **no section at all** — it appeared three times, as a *future follow-up*. The listed source symbols
(`RELAY2_PREFIX`, `encode_relay2`, `parse_relay2`) were all gone.

**How the badge got orphaned.** Routed multi-hop *was* hardware-verified — the first routed frame landed
2026-07-14 11:03:19, and that is real. But the run carried `RELAY2`, and when the envelope replaced the
frame **the 🟢 stayed on the section title while the thing it certified was deleted.** Nobody added a
false claim; the claim's *subject* was swapped underneath it.

**So: a badge is evidence about a specific artifact.** When an implementation is replaced, its evidence
does not come along — the new artifact starts at whatever its own evidence supports (here 🟡: host-tested
golden bytes, no fleet observation). Write the badge as *"🟢 the capability, verified with the frame that
has since been replaced; 🟡 the frame that replaced it"* rather than letting one symbol cover both. **The
useful by-product is a real bench question** — *has a `UP2` frame ever flown?* — which the tidy version
of this doc would have hidden.

Three of this file's own rules fired here at once, which is why it is worth a section: **retirements are
the blind spot** (nobody deletes a section when its subject dies), **upgrades are as invisible as
retirements** (#124 and #126 both closed *completed* on 2026-07-15 and both surfaces still called them
pending), and **a partial contract is worse than a missing one** (an implementer following the old
section builds a frame the fleet cannot parse — and a second implementation of this protocol exists, so
that is not hypothetical).

**Cheap standing check:** for every wire tag a protocol doc names, grep the firmware for the literal
byte string. A tag with no match is either retired or never shipped, and both cases are lies in a
byte-accurate reference. That single grep is what found this.

### ⚠️ Ask what the string is FOR — overlap only matters where the reader has to tell two things apart

A vocabulary audit looks like a set-intersection problem and is not one. **Two word lists sharing a word
is only a defect if the two names can appear in one view where a reader must distinguish them.** So the
question is never *"do these lists overlap?"* but *"what is each string for, and do they ever meet?"*

**A real collision, verified:** `nouns.forge` names **builds**, `nouns.fleet` names **boards**, and both
shared `ember`. They meet on glass — `rust/clock/src/sigil.rs` draws the node's noun at y=12 and
`v{build} {forge-noun}` at y=29, with a hairline between them whose own comment says it separates
*"identity (WHO) from provenance (WHICH firmware)."* A shared word defeats that divider entirely: `Ember`
above the line, `v903 Ember` below it, on a 72 px screen with no room to explain. `forge` gave the word
up (→ `quench`, replaced in place so only that one index shifts).

**A non-collision, same day and the same word:** `ember` still sits in **both** `realms.forge.words` and
`realms.fantasy.words`, and that is fine. `sync-vocabularies.sh` emits only each realm's *adjectives and
nouns*, so `realms[].words` never reaches sigil — it flavours project and branch rolls and can never
become a build name or a node name. **The two cases are indistinguishable in the YAML**; the difference
is entirely in the consumer, which is why this one was settled by reading the sync script instead of the
vocabulary file.

**The same shape one level down** (morpheus-sigil, on the bare-noun audit): the question is not *"is this
a bare noun?"* but **"is this noun doing identification work, and is the id already nearby?"** Twelve
sites needed the id appended; **two deliberately did not** — `ota_screen` already prints `i{id}` beside
the noun (a suffix would render `from Aegis5 i5`), and `bench.rs`'s 5-char time-source shows
**provenance, not identity**, where two letters of noun say less than the bare id. **A naming rule
applied without asking what the string is for is how the original defect got written.**

### ⚠️ A number you derived is not a number you measured

Sibling of the projection trap, and distinct in a way that matters: the projection trap is
**someone else's estimate mistaken for a measurement**. This one is **your own correct measurement
applied to the wrong dimension.** Both survive the "but I cited a source" defence, which is exactly
why they need writing down.

Four cases, two authors, one day (2026-07-27):

| the error | the real number | the axis it belonged to |
|---|---|---|
| build `45 → 905` | OTA **staged/ratchet** build 905 | **release version** — 345 |
| site reveal rate | 202 ms per **token** (generation) | 160 ms per **character** (CFG-`V` reveal) |
| renderer wrap width | 15 columns (what the mock did) | **14** — `FONT_5X8` on 72 px |
| slot headroom `~2.3×` | a real figure in the #300 spec | a **projection**, not the measurement (1.42×) |
| "the fleet is one board" | `sensor.smol_8_peers`'s **state** (correctly read: the role) | the roster, which is in its **attributes** |

Every one of these was a *correct number*, read accurately, from a real source. Each was then applied
to a quantity it did not describe. Note that no amount of double-checking the number would have
caught any of them — the number was never wrong.

**The test that catches all four is one question: *what are the units, and of what?***

- `905` — 905 *what*? Staged builds and released versions are different counters.
- `202 ms` — per *what*? Generation and reveal are separate clocks on this device.
- `15` columns — of *which font*, on *which panel width*?
- `~2.3×` — headroom measured, or headroom expected?

**State the denominator and the error becomes visible.** So: when a doc quotes a number, make it
carry its unit *and* its subject — "202 ms/token (generation)", "160 ms/char (reveal)", "build 345
(released)", "1.42× (measured)". Verbose beats ambiguous, because a bare number silently accepts any
axis a reader brings to it.

**And the mirror-image case, where two sources disagree and neither is wrong.** The site says the Bard's
weights are **283 KB**; `bard/mod.rs:41` and the T3/T4 report say **277 KB**. Measured, the blob is
**283,096 B** — which is **283.1 kB decimal** *and* **276.5 KiB binary**. One measurement, two unit
conventions, a 6-unit gap, and **the most likely outcome of noticing it is someone "fixing" a correct
number.** So it is recorded here rather than harmonised away: the public page keeps decimal `KB` (the lay
convention), the firmware keeps `KiB` — **and the fix for that class is a unit suffix, not a new
measurement.** Before re-deriving a mismatch, check whether ÷1000 vs ÷1024 explains it; two numbers
about 2.4 % apart in the 100 KB–1 MB range usually means exactly this.

### ⚠️ The orchestrator's brief is a lead, not a source

Adopted as a standing rule 2026-07-27, at the team lead's own request. **Re-derive any claim handed
to you — including from whoever assigned the task — by default, not on suspicion.** Two examples
from a single session, both from the team lead, both *correct when written*:

- "the current build is 905" — the release is **345** (`version.txt`); 905 was an OTA staged/ratchet
  canary number, and 905 doesn't even satisfy the sigil formula that produced "Riveted Furnace".
- "#302's mode/speed work is not built yet" — CFG-`V` had landed and been documented between the
  brief being written and being read. (The *conclusion* survived — still not on glass — but for a
  different reason than stated.)

Neither was carelessness. On a repo moving this fast, a brief is a snapshot of a tree that has since
moved. Read the spec/tree, **then** write. This is cheap and it has caught real defects.

### ⚠️ A partial contract is worse than a missing one

An undocumented field makes a reader go and look. A **half**-documented one makes them confident and
wrong — and the wrongness is silent, because their parser runs.

Worked example, 2026-07-28: `protocol.md` documented `brst=` as a single value. It is
**`<gap>:<ms>:<kind>`** — three. **A parser built from that contract reads the gap as the burst
duration**, which is precisely the misattribution that produced a wrong freeze number, handed it to JP,
and sent two agents after the wrong subsystem. `etx=` was simply absent from the block, and nobody was
misled by it. **The partial field did the damage.**

So when documenting a wire format:
- **Write the whole shape or none of it.** `<gap>:<ms>:<kind>` or a `TODO`, never `<ms>`.
- **Say which parts are optional and which are new** — CFG-`V` gained a third `font` field
  (`9210ef4`), and a reader on the two-field shape silently ignores the panel geometry rather than
  failing.
- **Document sentinels and saturation**, because they invert meaning: `brst=` uses `0` for *nothing
  measured yet* and a **`+`** suffix for a saturated `u16` — so `65535:65535:o+` means *"at least
  65.5 s"*, and reading it as exact is a 65-second lie.
- **Then check the producer**, not the doc you are editing. All three of these were found by an agent
  reading `mode.rs` — and the same pass caught that this file's own **shed order was wrong**.

### ⚠️ Upgrades are as invisible as retirements

The mirror image of the retirement blind spot, and the more dangerous one because it makes docs
*understate* the system. **Nobody revisits a doc to make a claim stronger.** When a subsystem
hardens, whoever hardened it updates the spec and the protocol reference — and the guides keep
describing the weaker version indefinitely.

Evidence: **two independent documents** understated the *same* security model. `ONBOARDING.md` and
`home-assistant.md` both described the OTA trust gate as **"SHA-256 verify"** long after #32 made it
**ed25519 signature verification before the leaf writes a single byte** — a far stronger guarantee —
and both still documented an `announce`/`announce/all` fetch path that #32's closure had *removed*.
That is not two mistakes; it is one blind spot hit twice.

So when you check a subsystem, ask both questions:
- *Has anything here been retired?* (the usual sweep)
- *Has anything here got **stronger** since this was written?* Security gates, verification depth,
  brick-safety, error handling. An understated guarantee is still a wrong doc, and it costs you the
  credit for work that was actually done.

### ⚠️ A correction in the body under a stale headline is worse than no correction

The headline is what gets read and quoted. A refutation buried in §5 under a summary that still asserts
the refuted thing doesn't correct the document — **it makes it self-contradictory, and the reader takes
the top.**

Worked example, 2026-07-28: **both** Embassy documents carried the memory finding that inverted the
verdict (Embassy costs 58,144 B against 2,232 B of slack — a platform problem, not a tuning one) while
their summaries still said *"not what should ship next, for exactly one reason: the OTA path"* and
*"take the interim fix now, **finish the migration**."* Anyone reading only the top would have
sequenced a C3 fleet roll that cannot run.

**So when a finding changes a conclusion:**
- **Fix the summary in the same commit as the body.** If you only have time for one, fix the summary —
  a stale body under a correct headline merely wastes a reader's time; the reverse misdirects them.
- **Grep the document's own top for the claim you just refuted**, and every *other* document that
  restates it. This one needed the research doc **and** the handoff.
- **Don't over-correct either.** *"The migration is dead"* would have been a fresh overclaim: the 89×
  measured win, the #233 upgrade and the port through crown election all survive — as the **next
  platform's head start**. State what died and what didn't.

This is §2's partial-contract rule one scale up: a **partially corrected document**, like a
half-documented field, makes a reader confident and wrong.

### ⚠️ When a premise expires, check the conclusion before deleting

A doc's *reason* can go stale while its *answer* stays right. Deleting the section loses a correct
argument; leaving it stands on a false premise. Narrow the premise instead.

Worked example: `home-assistant.md`'s whole "why not ESPHome" analysis rested on *"a radio that's
off-WiFi ~28 s of every 30 s."* **#23 retired that window.** But the conclusion survives on an
independent leg — **a leaf never associates at all** (only the elected gateway does), so a per-node
persistent TCP socket is not something this topology can offer, window or no window. The section was
kept, the premise re-grounded, and the expiry flagged inline.

Ask: *if the stale premise were simply false, would the conclusion still hold for another reason?*
If yes, re-ground it. If no, the conclusion goes too — and that is a finding worth reporting, not a
quiet deletion.

### ⚠️ A bare `#N` is ambiguous — internal studies collide with GitHub issues

`#53` means two different things in this repo: **GitHub issue #53** (*battery display shows staleness*,
closed 2026-07-12 as *"i don't care"*) and **`superpowers/research/coexist-disease-esp-radio-018-study.md`**,
whose own title is *"#53 — the #198-fix question."* A brief citing *"#53's finding"* for the coexist
physics was therefore *half* right — and a first attempt to "correct" it to "wrong issue" was half
wrong. Both readings were defensible from the number alone.

**So: cite internal design docs and studies by PATH, never by number.** Reserve `#N` for GitHub. When
you meet a bare `#N` whose subject does not match the issue, search `docs/superpowers/` before
concluding the citation is wrong — the number may belong to a document.

### ⚠️ A per-node entity existing is not a node existing

The retained-ghost problem **one level up**: not a stale *value* but a stale **identity**.

`sensor.smol_7_*` and `update.smol_7_dominion` are alive in Home Assistant and answer queries today —
for a node id **nothing has broadcast in months**. The hardware that was id7 has run as **id50** since
2026-07-22 (#198 Phase-2 re-provisioning). An entity family outlives the node it was discovered for,
because MQTT discovery is retained and nobody publishes a tombstone.

So **"HA has entities for it" is not evidence a board exists**, and — the sharper half — **an entity
whose values are frozen is not evidence a board is dead.** On 2026-07-28 both errors were made about
the same four boards within an hour: frozen `smol_7_*`/`smol_9_*` read as *"boards absent"* when the
boards were fine under different ids.

Ask instead: **is anything broadcasting under this id right now?** (See §3, *shortest-chain signal*.)
And remember the corollary from [BUILDING.md](BUILDING.md): **a name mapping is a pure function; an
id↔board assignment is a setting.** `id 8 = Eldritch Jewel` is true **for a given corpus** and says nothing
about whether a board is on the bench.

> 📌 **This rule's own example expired, which sharpens it.** It used to read *"`id 7 = Draconic
> Dominion` is **permanently** true."* On 2026-07-28 the corpus was expanded 20×20 → 32×32 and **every id
> re-mapped**, because the indices are `% len`. So the mapping is a pure function **of the corpus**, not
> of the id — **three layers, not two: id → (corpus) → name → board.** A "pure function" is only as
> permanent as its inputs, and a document calling a derived value permanent has quietly promoted an input
> to a constant.

### ⚠️ Retirements are the blind spot

Closed issues tell you what shipped; nothing tells you
what got *un*-shipped. Grep the tree for the mechanism before describing it as live. Known
retirements that documentation has gotten wrong: **CFG-`N`** WiFi-slot switch and its
"un-brickable auto-revert" (#100 → **retired by #142**, single-network now — a received `N` is
drained and ignored); the **UDP collector** (retired for MQTT-native); the **syncing overlay**
(#153); the **~15 s mesh-deaf burst window** (#23); **native BLE** (#22, refuted on hardware).

---

## 3. Verifying a claim

```bash
# Did it ship, and when?
gh issue view <n> --json number,title,state,closedAt
gh pr view <n> --json state,mergedAt,body            # PR bodies carry the measured tables
gh pr list --state open --json number,title,headRefName   # what is genuinely in flight

# Is the mechanism still in the tree? (retirement check — do this too)
grep -rn "<CONST_OR_TOPIC>" rust/clock/src ha docs/protocol.md

# Measured numbers: cite the spec, don't re-derive from memory
grep -rn "<number>" docs/superpowers/specs/
```

"In flight" should mean **commits on `main` or an open PR** — not intent. Everything else is
spec'd/queued.

### When an entity has attributes, the state is a summary

`sensor.smol_8_peers` **state** is only the role — `gateway` / `leaf`. The roster lives in its
**`peers` attribute**. Reading the state and concluding *"no peers"* is how the fleet got reported as
one board on 2026-07-28, twice. The state was read correctly; it simply wasn't the field that holds the
answer.

**So: before concluding anything from an entity, check whether what you want is in the attributes.**

```bash
# state only — often a summary, sometimes a role label
curl -s -H "Authorization: Bearer $TOKEN" https://ha.jphe.in/api/states/sensor.smol_8_peers | jq .state
# the whole object, attributes included — read this first
curl -s -H "Authorization: Bearer $TOKEN" https://ha.jphe.in/api/states/sensor.smol_8_peers | jq .
```

This is the same shape as the traps in §2 — a correct reading of the wrong field — so it belongs to
that family, not to carelessness.

### Prefer the shortest-chain signal when asking "is it alive?"

Absent **telemetry** is weak evidence. It travels board → ESP-NOW → crown → WiFi → broker → HA, so
"no telemetry" only means *"something in a long chain is broken"* — and retained MQTT has faked
liveness here repeatedly.

Absence from the **crown's ESP-NOW peer list** is strong evidence. ESP-NOW needs **no router, no DHCP,
no broker**: a booted smol is seen within seconds. So *"not in the peer list"* really does mean *"not
running."*

Worked example (2026-07-28): four boards plugged in, two live. id7/id9 had no telemetry for 13 h —
inconclusive on its own — but were **also absent from the peer list**, which settled it as unpowered or
wedged rather than a broker problem. **When two signals disagree, trust the one with fewer hops.**

### The build number and its sigil word

The single most contradiction-prone fact in the repo. Two independent traps:

1. **The released build is `choose_build`'s output at the cut (the first versioned release is `1447 Molten Hammer`, `docs/RELEASES.md`).** It is *not*
   `rust/clock/version.txt` (#521): that file is only what a build WITHOUT `SMOL_BUILD_NUMBER`
   stamps, and it stays below every release so a hand-flashed board still accepts the release OTA
   (`rust/clock/tests/version_names.rs` pins it). Bench builds are stamped with arbitrary
   high `SMOL_BUILD_NUMBER` **canary pins** (902, 903, 905, 950 …) so they out-rank the fleet's
   monotonic OTA gate — see #128. A number in the 900s in a doc is almost certainly a canary pin,
   not a release.
2. **The sigil word is derivable, so a mismatched pair is a bug.** `version_name_for()` in
   `rust/clock/src/net/names.rs`:

   ```
   noun = FORGE.nouns[n % 20]        adj = FORGE.adjectives[(n / 20) % 20]
   ```

   `345 → ("Riveted", "Furnace")`. Check the number and the word **together** — that is how
   "build 905 Riveted Furnace" was caught (905 maps to *Flux Furnace*; only 345 is *Riveted
   Furnace*). Note #218 **changed this formula** — it now uses direct modulo, not sigil's `>>8`
   — so any sigil name written before 2026-07-20 is suspect and must be recomputed.

**Rule: never put a live build number in prose.** Point at the run records in `docs/RELEASE-RUNBOOK.md`
instead (never at `version.txt`, #521). If you must
name one, name it *with* its sigil word so the pair self-checks.

### Never enumerate the fleet

Docs used to say "the id7/8/9 fleet". **Don't.** Live HA on 2026-07-27 showed node ids 5, 7, 8, 9,
13, 42, 50, 51, 122, 236 — and most of those are *not* fleet members: **50 and 51 are id7's and
id9's hardware repurposed as bench measurement DUTs** for #198 Phase 2, **42 is JP's C6 smartwatch**
(a different project), and 122/236 are rig/test ids. Only id8 was reporting; 5/7/9 last spoke
2026-07-26.

So an enumeration is wrong in both directions at once — it lists boards that aren't fleet members
*and* rots every time hardware is repurposed. Instead:

- **In prose, say "the bench fleet."** No numbers.
- **Name a node only where a specific claim was verified on it** — "verified on id8", "202 ms/tok
  measured on id8". That's provenance, and provenance doesn't rot.
- A count of what a past test covered ("across three bench boards") is fine; a claim about the
  *current* roster is not.

---

## 4. Two habits that prevent most rot

Separate from the traps above — those are about *reading* a source; these two are about *writing*
one. Roughly a dozen findings in the last audit trace to their absence — and a third habit
earned its place the same day:

1. **Never write a live build number in prose** (above). It is stale the next release.
2. **Date every proof.** "58→59 in ~17 s" reads as present tense forever. Write "58→59 in ~17 s
   **on 2026-07-10**" and it ages into history instead of becoming false. Same for "running now",
   "the fleet is on…", "next wave".

3. **When you rewrite a section, grep for citations *to* it.** A fix is not finished until what
   points **at** it still agrees — and the inverse bites too: rewriting a passage silently breaks
   every quote of it elsewhere. This has now happened twice in one day, both times to the author of
   the rewrite. Once outward (the power measurement left three pointers stale), once inward (a
   research doc quoted *"single radio + the multi-second WiFi hold"* from ROADMAP §4b — a phrase the
   same author had deleted from §4b hours earlier). Before committing a rewrite:
   `grep -rn "<a distinctive phrase you are removing>" docs/ README.md ONBOARDING.md site/`.

4. **A phrase sweep only finds the phrasing you thought of.** Yesterday's pass corrected nine `all
   three boards` claims and missed `all 3 boards` — same defect, different string, in the same two
   files. Sweep the *numeral and the word*, singular and plural, and the abbreviation: `3`/`three`,
   `id7`/`id 7`, `$9`/`\$9`. When you fix a phrasing, grep for its siblings before you commit.

A cheap CI-able smell test for the first class of rot:

```bash
grep -rniE "not yet|hasn't shipped|pending wave|running now|next wave|coming soon" \
  docs/ README.md ONBOARDING.md --include=*.md | grep -v ROADMAP.md
```

Every hit is either a genuine ⚪/🟡 or a piece of rot. Also worth periodically re-checking:

```bash
# issue numbers cited as open that have since closed
grep -rhoE "#[0-9]{1,3}" README.md docs/*.md | sort -u | tr -d '#' | \
  while read n; do echo "$n $(gh issue view $n --json state -q .state 2>/dev/null)"; done
# dead intra-doc anchors (headings get renamed; links don't follow)
grep -rn "](.*\.md#" docs/ README.md
```

Docs should also **cite `io.rs`'s `FREE_PINS`/`RESERVED_PINS` rather than hand-rolling a pin
map** — several docs disagree with the firmware's own reject-list, including one that claims to
"dodge every reserved pin" while assigning the battery ADC.

---

## 5. The website (`site/`)

`site/` on main goes live on **GitHub Pages within about an hour**: a host timer
(`tools/host/smol-pages.timer`, hourly at :17) runs `tools/publish_pages.sh --if-changed`, which pushes
it to the `gh-pages` branch. **Your edit is the public face — verify locally first:**

```bash
python3 site/server.py 8099      # then open http://localhost:8099
```

### ⚠️ The trap: `content.json` beats `index.html`

`site/index.html` holds the chrome plus a **default** for every `data-edit="key"` element.
`site/app.js` then fetches `content.json` and **overwrites any element whose key is present
there**. So:

- **Editing prose in `index.html` for a key that exists in `content.json` changes nothing that a
  visitor sees.** For existing copy, edit **`content.json`**.
- New sections may ship their copy as an `index.html` default (no `content.json` key needed); the
  first WYSIWYG save will absorb it.
- The two therefore drift apart legitimately. Don't "fix" a divergence by syncing blindly —
  decide which one the visitor reads (`content.json`) and correct that.

Prose is meant to be edited through the WYSIWYG (toggle **Edit**, then Save → the server writes
`content.json`). Hand-editing `content.json` is fine — it is plain JSON — but keep it valid and
prefer a script over an editor for bulk changes.

**Measured numbers on the site are deliberately *not* `data-edit` fields** (e.g. the Bard's
receipts). They are evidence tied to a spec, and a stray keystroke in edit mode should not be
able to silently falsify one. Change those in `index.html`.

### Share links + Open Graph move together

`https://jphein.github.io/smol/` is hardcoded in **three** places that must never diverge:
`<link rel="canonical">` + `og:url` + `og:image` in `index.html`'s head; every pre-encoded share
`href` in the `#share` section; and `SHARE_URL` in `app.js`. If the Pages URL ever changes, grep
for `jphein.github.io/smol` and fix all of them.

### Display mockups: pixel-true is a constraint, not a design

Every display on the site is the same physical part — **72 × 40, 1-bit, FONT_5X8, 14 × 5 text
cells** — and `site/oled.js` is the one renderer for it (glyph bitmaps extracted from the exact
`embedded-graphics` font the firmware uses; public-domain misc-fixed, attributed in the file).

Three things learned the hard way, 2026-07-27:

1. **Pixel-true is a constraint, not a design — and it can look *worse* than the fake.** The first
   faithful block-digger draw used solid 4 × 4 tiles and the whole ground merged into one bright
   slab. Fixed by drawing terrain as sparse *texture* and leaving only the player solid. Fidelity
   and legibility are separate decisions; satisfying the first does not give you the second.
   **Check at zoom** — screenshot and blow it up 3×. Reasoning about pixels does not work.
2. **Take the constraint literally and it audits your copy.** Four tile labels turned out wider
   than 14 columns (worst: 23 chars), so real hardware would have clipped them — the mockups were
   promising legibility the part does not have. Four glyphs (`◆ · ✓ →`) are outside FONT_5X8's
   ASCII range and would render as the fallback glyph. Both are content bugs that only surface when
   you stop faking the panel.
3. **Distinguish a panel RENDER from a DIAGRAM, and label the diagram.** The World Snake graphic
   depicts the 256 × 256 world — two peers ~200 cells apart, which 72 × 40 px cannot hold — and it
   wore scanlines and a bezel with no caption, so it read as a screenshot. A diagram is legitimate
   and often clearer; it just has to say what it is. It is now labelled *"world map — not what the
   glass shows"* and paired with an actual 72 × 40 render, which demonstrates the point instead of
   asserting it.

Practical rule for a new mockup: if it depicts the OLED, draw it through `oled.js` and let CSS scale
it (`image-rendering: pixelated`, glow as a `filter` **outside** the glass). If it depicts something
larger than the panel, it is a diagram — label it as one. Never leave a third category.

The same discipline applies to **time**, not only space: the Bard panel loops a fixed excerpt while
the real board never stops, so the caption says so. A mockup that differs from the hardware in *any*
dimension — resolution, extent, duration — should say which.

### Idempotency is the property to test, not correctness of a single run

A generator that produces the right output *once* can still be broken. The `ha/` dashboard generator
was **accreting a card or two per run**: the topology image's cache-busting `?v=<hash>` query changed
every run, which broke card *identity*, so the merge step saw a new card instead of the existing one.
A single run looked perfect. Only *repeated* runs exposed it — and the fix that introduced it had
traded a destructive bug (eating live cards) for a slow-growth one, which is the harder failure to
notice.

**So: run any generator twice and diff.** `tools/ha_deploy.sh status|diff` exists for this. The
question is not "did it produce the right thing?" but "**is the second run a no-op?**" Anything that
merges into existing state — dashboards, config, generated docs, the site's `content.json` — needs
that check, and a volatile field (a hash, a timestamp, a `?v=`) inside an identity key is the usual
culprit.

### ⚠️ A broken diagnostic prints a confident wrong verdict

**The most dangerous class in this file, and the newest.** Broken *code* crashes. A broken **diagnostic**
does neither: it emits a **confident wrong verdict in the same authoritative format as a correct one**,
and the operator acts on it. **An unvalidated diagnostic is worse than no diagnostic** — it replaces
"I don't know" with a wrong answer that looks checked.

**Worked example, and it is worth reading all four.** `tools/ota_verify.sh` — the one-command OTA
verification harness — had **four defects** (`da1cba8`, `fa2e6aa`, 2026-07-28), every one from writing
against an **imagined** wire schema:

| # | Defect | What the operator was told |
|---|---|---|
| 1 | `grep -oE 'ap=[0-9]+'` **unanchored**, matching the tail of **`heap=42040`** | compared **free heap** to the mesh channel → FAILed every run; **first in a first-match-wins ladder, so it masked every other verdict** and advised re-channelling a live AP |
| 2 | PASS tested `slot="ota_1"`; firmware publishes a **numeric** slot, and `reset_reason_token()` has **no `ota` token** (an OTA reboot is `rst=sw`) | **PASS was unreachable — every genuine OTA reported as "USB flash, NOT an OTA."** The harness's core proof, inverted |
| 3 | `ota=rolled-back` — an **explicit** firmware token — never read | a rollback could only be *inferred* from a build number moving |
| 4 | `DEATH-POINT` fired on **retained ghosts** — progress is retained, a retained value never changes, so it satisfies *"frozen for 30 s+"* **for free** | condemned a ghost of an earlier image as a live dying transfer. **The file's own header warns that only a live `retain=0` publish is trustworthy** — the death-point arm was the one check ignoring its own documented rule |

#### Three ways a check comes back green when it shouldn't — and they need different fixes
They all *present* identically ("it passed and it shouldn't have"), which is why they get lumped
together. **The remedies differ, so lumping them leaves the fault in place.**

| Mode | What happened | Remedy |
|---|---|---|
| **Wrong verdict** | The check ran and produced a confident wrong answer in the correct format — the four `ota_verify.sh` defects | **Validate the parser against a captured live payload**, and grep the field name in the *producer* |
| **Cannot fail** | The check is structurally incapable of reporting failure. `tools/repro_build.sh` is a **helper library** — line 2 says *"SOURCE this file"* and its functions `return 1` — so running it as a script yields the last statement's status, not a verdict | **Make the contract explicit**: have the caller test a **value** (a hash, a byte count) rather than an exit status, or assert that the status means something |
| **Status swallowed** | The check **did** fail and the plumbing threw it away. The realm-sigil `pip` install **exits 2**; a pipe discarded it and it read as silent success | **`set -o pipefail`**, or test `PIPESTATUS` — the check is fine, the wiring is not |

> ⚠️ **Do not merge these into one rule.** *"pip failed silently"* was a misreading — it exits **2** —
> and treating it as a cannot-fail case would have sent someone to rewrite a working check instead of
> adding `pipefail`. Conversely `pipefail` does nothing for `repro_build.sh`, whose exit code was never
> a verdict to begin with. **Diagnose which of the three before reaching for a fix.**

**The rule: a tool that parses a wire format must be validated against a CAPTURED LIVE PAYLOAD, and its
field list dated.** Grep the field name in the **producer** (`mode.rs`, `wifi.rs`) and confirm it is
emitted at all. Two corollaries, each earned above:

- **(a) A check whose operands may be absent must print `unknown` and SKIP — never emit a verdict from a
  partial comparison.** Junk must not be allowed to be a valid side of a comparison.
- **(b) A *sometimes-absent* field is more dangerous than a missing one, because it buys broken code an
  alibi.** Defect 1 survived precisely because `ap=` is **conditional** — present on an associated crown,
  absent on a leaf — so the check was correct where anyone would test it and silently wrong everywhere
  else. *(An earlier version of this section claimed DIAG has no `ap=` field at all. It does:
  `ap=<ch>:<rssi>:<bssid>`, `mode.rs:3279`. The correction makes the lesson stronger — see (b).)*

**Belief vs observation is not redundancy.** The firmware now publishes **`apch=`** (coexist's *believed*
channel) **alongside `ap=`** (the HAL's *observed* association), deliberately: **a disagreement between
belief and observation is itself the bug**, so collapsing them to one field would delete the signal. And
the naming carries its own rationale — `mode.rs:3316`: *"Named `apch=`, **NOT** `ap=`: an unanchored grep
for `ap=` matches the tail of `heap=42040`."*

**Also treat a first-match-wins verdict ladder as a masking hazard**, and **run the tool once where you
already know the answer** — a control you *expect* to pass is where a broken oracle reveals itself; a run
you cannot predict is where it hides.

Species note: defect 1 is a **correct regex on the wrong field**; defect 4 is a **correct reading of a
stale fact**. Both are §2's family, inside a tool rather than a document. Nobody mistyped anything.

### Site checklist

- [ ] Favicon present; **dark *and* light** via `prefers-color-scheme` (JP's standing preference).
- [ ] **No external CDNs** — fonts are self-hosted in `site/fonts/` on purpose (#106: a Google
      Fonts `<link>` discloses visitor IPs). Inline or self-host everything.
- [ ] `node --check site/app.js` passes.
- [ ] OG card is a **real raster** at exactly the declared `og:image:width`/`height` (crawlers
      reject SVG and do not resolve relative paths — absolute HTTPS URLs only):
      `python3 -c "from PIL import Image; print(Image.open('site/assets/og-card.png').size)"`
      Regenerate from its checked-in source: see the comment at the top of `site/assets/og-card.html`.
- [ ] New sections carry `class="reveal"` (the `IntersectionObserver` in `app.js` picks up any
      `.reveal` globally). **A section without it will look fine; a section *with* it and no JS
      is invisible** — that's `opacity:0`, not a broken layout.
- [ ] Section kickers are numbered contiguously (`NN — Title`); non-numbered asides use `◇`.
      Inserting a section means renumbering the ones after it, and the nav.
- [ ] No new internal IPs / hostnames / MACs. Pre-existing LAN details are accepted (JP's call)
      — don't scrub them, but don't add more.

---

## 6. A maintenance pass, in order

1. `git log --oneline -30` and `gh pr list --state open` — what happened since last time.
2. **Anything shipped that no doc mentions?** Newest feature first; it is the most likely to be
   missing from `README.md` and completely absent from `site/`. (The Bard shipped and the site
   had zero mentions of it on the day it merged.)
3. **~~ROADMAP §1/§2/§3 boundaries.~~ RETIRED — the boundaries no longer exist.** This step used to
   ask whether an "in flight" or "ready to build" item had shipped. Those sections decayed silently
   and made the doc actively misleading (§3 once advertised OTA and the node manager as unbuilt while
   §1 and the README called both hardware-proven), and by 2026-08-26 they were **703 commits stale**.
   They now point at #148, whose claims `tools/status_check.sh` re-tests. **The upkeep step this
   replaces:** confirm ROADMAP still carries no status list — if someone has re-added one, that is
   the regression, not its contents being out of date. **Run `tools/status_check.sh` yourself after
   any edit to #148** (it needs `gh` and the network; exit 1 names each claim that no longer holds).
   The weekly GitHub Actions run of it (`status-check.yml`) was retired on 2026-12-20: Actions are
   off on jphein repos (JP 12-15), and its last runs were scheduled reds nobody acted on. The
   scheduled re-check on our own hosts is realmwatch's CHECK `smol-status-148` (live since
   2026-12-31): every Wednesday it clones main and runs `tools/status_check.sh --json`, the machine
   form from #581. It names each false claim, and reports one it could not read as not measured.
4. **Decision docket (§5).** Tick what resolved and record **how** — including decisions that
   went *differently* than recommended. Two had (D3 landed the stronger option; D5's physical
   long-press was never built — the accept gate is HA's Install command). A quietly-reversed
   decision is worse than an open one.
5. **The retirement sweep** (§2). The direction nothing else checks — and its mirror, the
   upgrade sweep: *has anything here got stronger since it was written?*
6. Run the greps in §4.
7. `site/`: content.json currency, then the §5 checklist.
8. Fix what you have evidence for; write the rest down with the evidence you'd need. Ask rather
   than guess when a claim's evidence is ambiguous.

**Cadence** (agreed 2026-07-27): a **10-minute check after every feature merge or release train** —
just §6.1–6.2 — plus a **full sweep monthly**, or whenever a wave of issues closes at once.

The argument for the per-merge check is a measurement, not a principle: **the Bard scored 1 of 3 on
merge day.** It shipped, hardware-verified, and that same day it was in `README.md`, absent from
`ROADMAP.md §1`, and had **zero** mentions anywhere in `site/` — the most remarkable thing the
project had ever done was invisible on its own front page. Ten minutes of "does the newest shipped
thing exist in all three surfaces?" would have caught it.

The website specifically deserves a look **every time something ships that a stranger would find
remarkable.** That is the whole point of it, and it is the surface most likely to be forgotten
because nothing breaks when it's stale.

### Partially-shipped states

Do not tick a checkbox for a feature that half-landed, and do not badge it 🟢 — record the split
with counts and a date. Worked example, D11: live discovery carried **3 `_voltage` + 3 `_rssi` and
zero `_soc`** on 2026-07-27, so two of four typed-entity kinds exist. "#12 closed" was *not*
evidence the split shipped. **A nearby issue closing is never evidence for the claim next to it.**

---

*Companion: [#148](https://github.com/jphein/smol/issues/148) for status, [ROADMAP.md](ROADMAP.md)
for the safety envelope + decision docket, [protocol.md](protocol.md) for the wire,
[README.md](README.md) for the pitch.*
