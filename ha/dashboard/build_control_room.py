#!/usr/bin/env python3
# smol · Control Room builder — MINIMAL FIX: un-nest the fleet (the black hole).
# JP screenshot: node cards were MISSING because they lived in a nested custom:grid-layout
# card that renders EMPTY. Fix = splice node cards DIRECTLY into the view grid (span 4, like
# glass/power/forge which render). Node cards stay LIVE mushroom boxes (header + OLED + entities).
# If mushroom still doesn't render un-nested → it's mushroom, swap to SVG faceplate then.
#   HA_TOKEN=$(cat ~/.cache/ha-token-tmp) python3 build_control_room.py
#   HA_TOKEN=…                            python3 build_control_room.py --check
#   (HA_WS_URI / HA_SSH override the endpoints; the defaults are this homelab's.)
#
# --check — DRIFT CHECK (#305), read-only. Builds the view exactly as a real run would, then
# compares it against the live dashboard and SAVES NOTHING: no `lovelace/config/save`, no SSH
# tee, no local file written. It answers the question `ha_deploy.sh status` could never ask,
# because that tool covers `ha/packages/*.yaml` and the Lovelace VIEW lives in HA's .storage —
# covered by nothing at all until now. That gap is why ten hand-made cards drifted out of the
# scaffold for months and were then deleted by a rebuild from a stale scaffold (2026-07-27).
# The check lives HERE, in the generator, rather than in a sibling script, so it uses the real
# `_ident()`/`GEN_OWNED` rules; a second copy of a subtle identity function drifts from the
# original the first time someone edits one of them, and then the check lies.
#
# It reports the two drift directions separately, because they call for different responses:
#   LIVE-ONLY  a card exists live that the scaffold does not define. The repo cannot reproduce
#              the dashboard; the card survives only by the merge's grace. → back-port it.
#              This is the failing condition.
#   RETIRED    a generator-owned node box whose node has left the fleet; the next real run
#              deletes it. Usually correct and NOT a failure — reported so that a box wrongly
#              keyed as retired (that has happened) is visible before it is deleted.
#   DEAD ROWS  a card wires a row to an entity HA does not have (absent) or keeps only as a
#              registry husk (orphan). DASHBOARD-WIDE since #340: it audits EVERY view on `DASH`,
#              not just the one this repo generates. It resolved ONE view by path for two
#              releases, so `smol-telemetry`'s four id7/id9 husks sat on JP's dashboard, reading
#              `unavailable`, invisible to the check built to find precisely them.
#
# Exit codes: 0 in sync · 1 live-only cards exist · 3 dead rows · 2 operational failure (nothing
# discovered, save rejected). A failed save used to exit 0, which is exactly the silence a hook
# cannot see. 1 outranks 3 when both fire, so consumers that need the dead-row status read the
# `DEAD ROWS · N` line rather than the exit code (ha_deploy.sh's post-push check does).
import asyncio, json, os, re, ssl, subprocess, sys, hashlib
# These two used to sit in the line above, outside the exit contract at the bottom: a missing module
# exits 1, which IS "live-only drift". CI without websockets read a broken run as drift (smol#591).
try:
    import yaml, websockets
except ImportError as _e:
    print(f"cannot run: {_e}", file=sys.stderr); sys.exit(2)
try:
    from defusedxml.minidom import parseString as xml_parse
except ImportError:
    from xml.dom.minidom import parseString as xml_parse
# Defaults are THIS homelab's real endpoints. The old placeholders ("homeassistant.local",
# "user@...") resolved nowhere, so a first run always died halfway — after writing the SVG but
# before saving the view. Both stay env-overridable.
# Reject anything we do not understand instead of ignoring it. A tolerated typo (`--chek`)
# would run the REAL path and save — the one mistake this flag exists to make impossible.
CHECK="--check" in sys.argv[1:]
FROM_WORKTREE="--from-worktree" in sys.argv[1:]
_FLAGS=("--check","--from-worktree")
_bad=[a for a in sys.argv[1:] if a not in _FLAGS]
if _bad:  # sys.exit(<str>) exits 1 = drift; a bad flag is a broken run (2)
    print(f"unknown argument(s): {' '.join(_bad)} — flags are {' '.join(_FLAGS)}", file=sys.stderr); sys.exit(2)
# The scaffold, the SVG and the pre-save backup are all opened by RELATIVE path, so the script
# only ever worked when run from its own directory — README documented `python3
# dashboard/build_control_room.py` from the repo root, which died on the scaffold open(). Anchor
# to __file__ so the documented invocation, ha_deploy.sh, and a hook all behave the same.
os.chdir(os.path.dirname(os.path.abspath(__file__)))
URI=os.environ.get("HA_WS_URI","wss://ha.jphe.in/api/websocket"); TOKEN=os.environ.get("HA_TOKEN","")
if not TOKEN:  # os.environ["HA_TOKEN"] raised KeyError here, outside the exit contract: 1 = drift (xreview #591 r9)
    print("cannot run: HA_TOKEN is not set", file=sys.stderr); sys.exit(2)
# The Control Room lives on the dashboard titled "smol" (url_path `smol-mesh`) — that is the one
# JP opens. It was hardcoded to "dashboard-dashboard" (the general "Dashboard"), so every run
# rebuilt a COPY nobody looks at while the real one silently went stale: a #303 control added on
# 2026-07-27 appeared to save fine and was invisible for an hour. Verify with
# `lovelace/dashboards/list` before changing this. Overridable for testing.
DASH=os.environ.get("HA_DASH","smol-mesh")
# The ONE view this repo generates. Everything else on `DASH` is somebody else's view — which is
# not the same as nobody's problem: `smol-telemetry` is built from ~/Projects/ha and wires rows to
# smol entities, so this repo's deploys can and did kill rows on it (#340). Named once because it
# was written out five times, and a path this load-bearing spelled in five places is a rename away
# from a check that silently audits nothing.
VIEW_PATH="smol-control"
SSLCTX=ssl.create_default_context()  # verifies by default
if os.environ.get("HA_WS_INSECURE"):  # explicit opt-out for a LAN self-signed HA cert (like curl -k)
    SSLCTX.check_hostname=False; SSLCTX.verify_mode=ssl.CERT_NONE
HA=os.environ.get("HA_SSH","jp@10.0.6.108"); WWW="/config/www/luna-cards"; LOCAL="/local/luna-cards"
# HARDWARE traits only — facts that are NOT derivable from anything the firmware publishes.
# Everything identifying (sigil name, running build, which nodes exist) now comes from the HA
# device registry, which the firmware itself authors; see discover_fleet(). The old KNOWN table
# hardcoded names per id and had ALREADY drifted: it called id5 "Silent Aegis", but "Silent" is
# not in the fantasy adjective corpus at all (names.rs) — id5 is Spectral Aegis. A second copy
# of a deterministic algorithm always loses to the original, so we stopped keeping one.
HW={5:{"headless":True}}   # id5 has no OLED (#headless) → telemetry-first box, no screen controls
ACCENT="var(--accent-color)"; PHOS="var(--primary-color)"; VT="'VT323','IBM Plex Mono',monospace"
NAJ="['unavailable','unknown','none','None','']"
def esc(s): return str(s).replace("&","&amp;").replace("<","&lt;").replace(">","&gt;")
def accent_top(c): return ("ha-card{position:relative;overflow:hidden}ha-card:before{content:'';position:absolute;top:0;left:0;right:0;height:2px;"
                           "background:linear-gradient(90deg,transparent,%s,transparent);opacity:.55}"%c)

# ---------- #40 leaf-mesh-OTA relay PROGRESS: phosphor fill-bar + phase chip (conditional) ----------
# ph=sensor.smol_<id>_ota_diag → [label, mushroom-color, fill-hex, mdi]. Default = relaying/pending.
PMAP=("{'confirmed':['✓ confirmed','green','#5bff9a','mdi:check-decagram'],"
      "'leaf-timeout':['⧗ leaf-timeout','amber','#ffc24b','mdi:timer-sand-complete'],"
      "'relay-failed':['✗ relay-failed','red','#ff6b6b','mdi:close-octagon'],"
      "'fetch-failed':['✗ fetch-failed','red','#ff6b6b','mdi:cloud-alert'],"
      "'mac-unknown':['? mac-unknown','red','#ff6b6b','mdi:help-rhombus'],"
      "'rolled-back':['↩ rolled-back','red','#ff6b6b','mdi:backup-restore']}")
PDEF="['↑ relaying','blue','#5bd0ff','mdi:progress-upload']"
def ota_progress_card(nid, sigil):
    # Shown ONLY while a relay matters: staged build present & this node not yet on it, OR the phase
    # is non-clean (leaf-timeout / *-failed / …). display:none when idle so the box stays calm.
    # STATE = sensor.smol_<id>_ota_relaydiag (last_wb %, drives the fill); phase chip = ota_diag.
    I=str(nid); rd=f"sensor.smol_{nid}_ota_relaydiag"; ph=f"sensor.smol_{nid}_ota_diag"; bd=f"sensor.smol_{nid}_build"
    pre=("{% set na="+NAJ+" %}{% set p=states('"+rd+"') %}{% set pf=(p|float(0)) if p not in na else 0 %}"
         "{% set ph=states('"+ph+"') %}{% set pm="+PMAP+" %}{% set pl=pm.get(ph,"+PDEF+") %}"
         "{% set staged=states('sensor.smol_ota_staged') %}{% set build=states('"+bd+"') %}"
         "{% set act=(staged not in na and staged!='none' and staged!=build) or (ph not in na and ph!='confirmed') %}")
    primary=pre+"{{ (p ~ '%') if p not in na else '•••' }}"
    secondary=(pre+"{% set wt=state_attr('"+rd+"','wb_total') %}{% set wd=state_attr('"+rd+"','wb_done') %}"
               "{{ pl[0] }} · {% if wt %}{{ wd }}/{{ wt }} blk{% elif build not in na and staged not in na and staged!='none' %}run {{ build }}→{{ staged }}{% else %}awaiting relay{% endif %}")
    style=(pre+
        "ha-card{display:{% if act %}block{% else %}none{% endif %};border-radius:0;border-top:none;border-bottom:none;"
        "margin-top:-2px;border-left:3px solid {{ pl[2] }};position:relative;overflow:hidden;"
        "background:repeating-linear-gradient(0deg,transparent 0 2px,rgba(0,0,0,.30) 2px 3px),"
        "linear-gradient(90deg,{{ pl[2] }}2e 0,{{ pl[2] }}2e {{ pf }}%,#04120a {{ pf }}%,#04120a 100%);}"
        "ha-card:before{content:'';position:absolute;top:0;bottom:0;left:{{ pf }}%;width:2px;background:{{ pl[2] }};"
        "box-shadow:0 0 9px {{ pl[2] }},0 0 3px {{ pl[2] }};opacity:{% if pf>0 and pf<100 %}.95{% else %}0{% endif %};}"
        "ha-card:after{content:'◈ MESH-OTA · "+esc(sigil)+"';position:absolute;top:6px;right:11px;font-size:8.5px;letter-spacing:1.5px;"
        "color:{{ pl[2] }};opacity:.75;font-family:"+VT+";z-index:2;}")
    info=(pre+".primary{font-family:"+VT+";font-size:30px;line-height:.85;color:{{ pl[2] }};text-shadow:0 0 8px {{ pl[2] }}66}"
          ".secondary{font-size:10.5px;opacity:.85;letter-spacing:.3px}")
    return {"type":"custom:mushroom-template-card","primary":primary,"secondary":secondary,
            "icon":pre+"{{ pl[3] }}","icon_color":pre+"{{ pl[1] }}",
            "card_mod":{"style":{".":style,"mushroom-state-info$":info,"mushroom-shape-icon$":"--icon-symbol-size:22px"}}}

# ---------- #70/#74 device alarm: self-hides when clean, shows the rollback/abnormal-reset story ----------
# Shown ONLY when ota_outcome is bad (rolled-back / *-failed) OR reset_reason is abnormal (panic/wdt/
# brownout/glitch) — the "what just happened to this board" surface #70 exists for. display:none when clean.
def device_card(nid, sigil, fw=None):
    # `fw` is the node's resolved-entity map (resolve_fw). The f-string forms are kept only as a
    # fallback for a caller that has no registry to hand; on the live fleet they are wrong for
    # every board except id8 (#322), so passing fw is the supported path.
    fw=fw or {}
    F=lambda f: fw.get(f) or f"sensor.smol_{nid}_{f}"
    I=str(nid); oo=F("ota_outcome"); rr=F("reset_reason")
    sl=F("boot_slot"); up=F("uptime"); hp=F("heap_free")
    pre=("{% set oo=states('"+oo+"') %}{% set rr=states('"+rr+"') %}"
         "{% set bad_o=oo in ['rolled-back','relay-failed','fetch-failed','mac-unknown'] %}"
         "{% set bad_r=rr in ['panic','wdt','brownout','glitch'] %}{% set act=bad_o or bad_r %}"
         "{% set col='#ff6b6b' if (oo=='rolled-back' or rr in ['panic','brownout']) else ('#ffc24b' if act else '#5bff9a') %}")
    primary=pre+"{% if oo=='rolled-back' %}↩ OTA rolled back{% elif bad_o %}✗ OTA {{ oo }}{% elif bad_r %}⚠ reset: {{ rr }}{% else %}device{% endif %}"
    secondary=pre+"slot {{ states('"+sl+"') }} · reset {{ rr }} · up {{ states('"+up+"') }}s · heap {{ states('"+hp+"') }}"
    style=(pre+"ha-card{display:{% if act %}block{% else %}none{% endif %};border-radius:0;border-top:none;border-bottom:none;"
           "margin-top:-2px;border-left:3px solid {{ col }};background:#0b0402;position:relative;overflow:hidden;}"
           "ha-card:after{content:'◈ DEVICE · "+esc(sigil)+"';position:absolute;top:6px;right:11px;font-size:8.5px;letter-spacing:1.5px;"
           "color:{{ col }};opacity:.7;font-family:"+VT+";z-index:2;}")
    info=(pre+".primary{font-family:"+VT+";font-size:17px;line-height:1;color:{{ col }}}.secondary{font-size:10px;opacity:.85}")
    return {"type":"custom:mushroom-template-card","primary":primary,"secondary":secondary,
            "icon":pre+"{% if oo=='rolled-back' or bad_r %}mdi:alert-octagram{% else %}mdi:chip{% endif %}",
            "icon_color":pre+"{{ 'red' if col=='#ff6b6b' else ('amber' if col=='#ffc24b' else 'green') }}",
            "card_mod":{"style":{".":style,"mushroom-state-info$":info,"mushroom-shape-icon$":"--icon-symbol-size:20px"}}}

# ---------- #55 plugin visibility: compact toggle chips (fill = shown in boot menu) ----------
PLUGS=[("clock","mdi:clock-outline"),("snake","mdi:snake"),("bench","mdi:test-tube"),("batt","mdi:battery"),
       ("grid","mdi:transmission-tower"),("wled","mdi:led-strip-variant"),("about","mdi:information-outline"),
       ("familiar","mdi:paw")]   # #57 bit-7 — Familiar screen toggle (all-on now composes 00FF)
def plugin_chips(nid, present):
    chips=[{"type":"template","content":"plugins","icon":"mdi:puzzle-outline","icon_color":"grey"}]  # label chip
    for name,icon in PLUGS:
        e=f"input_boolean.smol_{nid}_plugin_{name}"
        if e not in present: continue
        chips.append({"type":"template","entity":e,"icon":icon,
            "icon_color":"{{ 'green' if is_state('"+e+"','on') else 'disabled' }}",
            "tap_action":{"action":"toggle"}})
    if len(chips)<=1: return None
    return {"type":"custom:mushroom-chips-card","alignment":"start","chips":chips,
            "card_mod":{"style":"ha-card{border-radius:0;border-top:none;border-bottom:none;margin-top:-1px;padding:6px 8px 4px;"
                        "background:var(--card-background-color);}"}}

# ---------- node box = mushroom header + mushroom OLED + entities; span-4 in the VIEW grid ----------
def live_expr(meta, present):
    """Jinja boolean for 'this node is on the air', id-shape-agnostic.
    ORs the package's hand-written `binary_sensor.smol_<id>_online` (where a human wrote one)
    with the firmware-discovered entities, which carry expire_after. Either alone is wrong: the
    package sensor exists for only 5/7/8/9 (so id50/51/122 would read a permanent ⛔), and id5's
    happens to sit at 'unavailable' while the board is demonstrably alive.

    #312 — the hand-written `binary_sensor.smol_<id>_online` term is GONE, in lockstep with
    discover_fleet()'s `on`. It cannot go false for a board that has left (no expire_after), so
    it painted retained ghosts green. Every node that reaches this function has firmware
    heartbeat entities, which do expire, so nothing that is really there loses its dot."""
    parts=[]
    for f in HEARTBEAT:
        e=meta.get("fw",{}).get(f)
        if e: parts.append(f"states('{e}') not in {NAJ}")
    return "("+" or ".join(parts)+")" if parts else "false"

def node_card(nid, meta, present, span=4):
    gate=meta["gate"]; headless=meta.get("headless",False); I=str(nid); on=meta["onx"]
    # #64: the gateway's WiFi-uplink RSSI entity — RESOLVED from the registry, not guessed.
    # HA stickiness gave the fleet two forms (`sensor.smol_7_dominion_uplink` vs
    # `sensor.smol_50_ember_uplink`), so the old name-derived f-string missed most nodes.
    up=meta["fw"].get("uplink") or f"sensor.smol_{nid}_uplink"
    E_T=meta["fw"].get("temp") or f"sensor.smol_{nid}_temp"
    E_V=meta["fw"].get("voltage") or f"sensor.smol_{nid}_voltage"
    # R(field) — the registry-resolved id for a firmware-published field, or None when this
    # device does not own it. Every DIAG row below goes through here (#309/#322); an f-string
    # is wrong for most of the fleet and, worse, can name a husk that still answers get_states.
    R=lambda f: meta["fw"].get(f)
    # RSSI pip LIVE (re-evaluates on takeover): gateway → its WiFi-uplink dBm (#64, falls to
    # 'WiFi' until the first burst publishes it); leaf → mesh-bond dBm.
    # NOT resolvable: `rssi` is hand-written in smol_mesh.yaml for ids 7/8/9 only and is not in
    # DIAG_DISCOVERY, so the f-string is the only form there is — and it means a leaf outside
    # that trio (50, 51, …) shows '—' rather than its bond dBm. The number does exist, in the
    # crown's retained PEERS roster (read_roster) which --check already prints as `bond -39 dBm`;
    # wiring it through to this pip needs the roster passed into node_card. Left alone here on
    # purpose: it is the same hand-maintained-id-list bug as #316, not part of #322's fix.
    E_R=f"sensor.smol_{nid}_rssi"
    rssi_pip=(" · {% if gw %}{% set u=states('"+up+"') %}{% if u not in na %}{{ u }} dBm ↑{% else %}WiFi{% endif %}"
              "{% else %}{{ states('"+E_R+"') if states('"+E_R+"') not in na else '—' }} dBm{% endif %}")
    # LIVE gateway signal = the MESH-WIDE elected owner, not a per-id peers entity. The old
    # `sensor.smol_<id>_peers` form only exists for 7/8/9, so when the crown moved to id50 no
    # node could report itself as gateway at all. `smol/mesh/channel` is one fixed topic every
    # crown publishes to, so this works for any id — including ones HA has never seen before.
    gw="(state_attr('sensor.smol_mesh_channel','owner')|string == '"+I+"')"
    hdr=("{% set on="+on+" %}{% set gw="+gw+" %}{% set t=states('"+E_T+"') %}{% set v=states('"+E_V+"') %}"
         "{% set na="+NAJ+" %}{% if not on %}⛔ OFFLINE{% elif gw %}👑 GATEWAY{% else %}◈ leaf{% endif %}"
         " · {{ t if t not in na else '—' }}° · {{ v if v not in na else '—' }}V"+rssi_pip+" · id"+I)
    header={"type":"custom:mushroom-template-card","primary":meta["name"],"secondary":hdr,
            "icon":"{% if "+gw+" %}mdi:crown{% else %}mdi:chip{% endif %}",
            "icon_color":"{% if "+gw+" %}amber{% elif "+on+" %}green{% else %}red{% endif %}",
            "badge_icon":"{% if "+gw+" %}mdi:crown{% elif "+on+" %}mdi:leaf-circle{% else %}mdi:lan-disconnect{% endif %}",
            "badge_color":"{% if "+gw+" %}amber{% elif "+on+" %}green{% else %}red{% endif %}",
            "card_mod":{"style":{
                ".":("ha-card{border-radius:10px 10px 0 0;border-bottom:none;position:relative;overflow:hidden;"
                     "border:2px solid {% if "+gw+" %}var(--accent-color){% elif "+on+" %}var(--ha-card-border-color){% else %}#ff6b6b{% endif %};"
                     "opacity:{% if "+on+" %}1{% else %}.6{% endif %};"
                     "box-shadow:{% if "+gw+" %}0 0 18px -3px var(--accent-color){% else %}none{% endif %}}"
                     "ha-card:before{content:'';position:absolute;top:0;left:0;right:0;height:2px;background:linear-gradient(90deg,transparent,{% if "+gw+" %}var(--accent-color){% else %}var(--primary-color){% endif %},transparent);opacity:.6}"),
                "mushroom-state-info$":".primary{font-family:"+VT+";font-size:26px;line-height:.9}.secondary{font-size:11px}"}}}
    # mini-OLED shows the SCREEN's content (like the board): Grid→grid W, Batt→HV SOC, Clock→time, else temp.
    # Prefers the LIVE actual screen (sensor._screen, incl. manual nav) once #50 ships; falls to commanded while unknown.
    scr="(states('sensor.smol_"+I+"_screen') if states('sensor.smol_"+I+"_screen') not in "+NAJ+" else states('input_select.smol_"+I+"_screen'))"
    oled_p=("{% set scr="+scr+" %}{% set t=states('sensor.smol_"+I+"_temp') %}{% set g=states('sensor.smol_display_grid') %}{% set na="+NAJ+" %}"
            "{% if not "+on+" %}—{% elif scr=='Grid' %}{{ g.split('|')[1] if '|' in g else '—' }}"
            # #305's dead-row check found `sensor.ev_battery_soc` absent from HA, so the mini-OLED's
            # Batt page rendered the literal string "unknown%". Prefer the originally-intended
            # entity if it ever returns, fall back to the HV pack SOC that actually exists
            # (`sensor.battery_average_soc`, 57% — agrees with the inverter's own state_of_charge),
            # and degrade to an em dash rather than printing a non-number with a unit stuck on it.
            "{% elif scr=='Batt' %}{% set soc=states('sensor.ev_battery_soc') %}"
            "{% if soc in na %}{% set soc=states('sensor.battery_average_soc') %}{% endif %}"
            "{{ (soc ~ '%') if soc not in na else '—' }}{% elif scr=='Clock' %}{{ now().strftime('%H:%M') }}"
            "{% elif scr=='Custom' %}{{ states('sensor.smol_"+I+"_custom')[:8] if states('sensor.smol_"+I+"_custom') not in na else '—' }}"  # #45
            "{% else %}{{ t if t not in na else '—' }}{% endif %}")
    oled_s=("{% set scr="+scr+" %}{{ scr|upper }} · {% if not "+on+" %}no link{% elif scr=='Grid' %}shared glass{% elif scr=='Batt' %}HV pack{% elif scr=='Clock' %}mesh time{% elif scr=='Custom' %}user lines{% else %}live °F{% endif %}")
    oled={"type":"custom:mushroom-template-card","primary":oled_p,"secondary":oled_s,"icon":"mdi:blank",
          "card_mod":{"style":{".":("ha-card{background:#020402;border:1px solid var(--ha-card-border-color);border-radius:0;"
                "box-shadow:inset 0 0 12px rgba(0,0,0,.9);position:relative;overflow:hidden;margin-top:-2px;opacity:{% if "+on+" %}1{% else %}.6{% endif %}}mushroom-shape-icon{display:none}"),
                "mushroom-state-info$":(".primary{font-family:"+VT+";font-size:44px;line-height:.8;color:var(--primary-color);"
                "text-shadow:0 0 7px rgba(91,255,154,.55)}.secondary{color:var(--primary-color);opacity:.7;font-size:10px}")}}}
    OP="opacity:{% if "+on+" %}1{% else %}.6{% endif %}"
    def prow(lst,eid,nm,icon=None):
        # eid is None when the registry could not resolve the field (#322) — drop the row.
        if eid and eid in present:
            r={"entity":eid,"name":nm}
            if icon: r["icon"]=icon
            lst.append(r)
    # ---- ctrl_top: screen & mode + readback-always (config/screen/activity) ----
    top=[{"type":"section","label":"screen & mode"}]
    prow(top,f"input_select.smol_{nid}_screen","default screen")
    prow(top,f"input_select.smol_{nid}_page","page")
    prow(top,f"input_select.smol_{nid}_led","LED (status / on / off)","mdi:led-on")            # #48
    prow(top,f"input_text.smol_{nid}_custom","Custom lines (‹sa› text, | per line)","mdi:card-text")  # #45 · edit when screen=Custom
    prow(top,f"input_text.smol_{nid}_tale","Story opening (Bard)","mdi:feather")               # #303 · empty = this node's own protagonist
    prow(top,f"input_number.smol_{nid}_bard_speed","Typewriter (ms/char)","mdi:speedometer")    # #302 reveal clock, NOT the generation clock
    prow(top,f"input_select.smol_{nid}_bard_mode","Delivery (inf / page)","mdi:book-open-page-variant")  # #302 endless vs one screenful
    prow(top,f"input_select.smol_{nid}_bard_font","Text size","mdi:format-size")                # #302 bigger text = fewer chars on the glass
    # The two "↳ in use" readback rows that sat here — `sensor.smol_<id>_{tale,delivery}` — are GONE
    # with #320, which replaced the per-id mirrors with ONE fleet-wide readback per topic family
    # (`sensor.smol_bard_{tale,delivery}_agreement`, plus the `_nodes` accumulators holding the
    # per-node map). Two per-id entities out, a fleet agreement sensor in, exactly as #320 scoped.
    #
    # These rows only ever existed for id8 — the mirrors were hand-written for that one id — so they
    # were also a live instance of the #308/#309 hand-maintained-id-list bug: every other node's box
    # silently had no readback at all. The fleet sensor covers all six, and it reports AGREEMENT
    # rather than one node's value, which is the thing worth showing.
    #
    # Deleting the rows here is the other half of removing the entities: the merge preserves cards
    # it does not recognise, so leaving them wired left `vertical-stack|node8` pointing at two
    # `restored: true` husks and turned DEAD ROWS red the moment smol_bard.yaml deployed.
    # The fleet readback belongs at fleet level, not per node — see the Bard section of the
    # scaffold rather than adding a per-id row back here.
    prow(top,f"input_button.smol_{nid}_apply",f"Apply → id{nid}","mdi:send")
    prow(top,f"input_button.smol_{nid}_reset","Reset to board default","mdi:backup-restore")
    rb=f"input_button.smol_{nid}_reboot"                                                       # #52 tap-guarded reboot
    if rb in present:
        top.append({"entity":rb,"name":"Reboot node","icon":"mdi:restart-alert",
            "tap_action":{"action":"perform-action","perform_action":"input_button.press","target":{"entity_id":rb},
                          "confirmation":{"text":f"Reboot id{nid} ({meta['name']})? It drops off the mesh briefly."}}})
    top.append({"type":"section","label":"readback"})
    prow(top,f"sensor.smol_{nid}_config","default screen (commanded)","mdi:monitor-dashboard") # commanded (works now)
    prow(top,f"sensor.smol_{nid}_screen","current screen (live)","mdi:monitor-eye")            # actual incl. manual nav; 'unknown' until #50
    prow(top,f"sensor.smol_{nid}_status","activity","mdi:pulse")
    ctrl_top={"type":"entities","show_header_toggle":False,"entities":top,
              "card_mod":{"style":"ha-card{border-radius:0;border-top:none;border-bottom:none;margin-top:-2px;"+OP+"}"}}
    # ---- LIVE role-conditional groups: box RESTRUCTURES on #51 takeover (keyed to owner attr).
    #      Rows added unconditionally; the hidden conditional also hides its (role-absent) entities → no 'entity not found'. ----
    JOIN="ha-card{border-radius:0;border-top:none;border-bottom:none;margin-top:-1px;"+OP+"}"
    # Role conditions read the MESH-WIDE elected owner attribute rather than a per-id peers
    # entity, for the same reason `gw` above does: the per-id form doesn't exist for most of
    # the fleet. HA's conditional card supports `attribute` in the modern condition form.
    OWNER="sensor.smol_mesh_channel"
    leaf_rows=[{"type":"section","label":"mesh bond (leaf)"}]
    prow(leaf_rows,f"sensor.smol_{nid}_rssi","bond (RSSI)","mdi:signal")
    prow(leaf_rows,f"sensor.smol_{nid}_rssi_band","bond band","mdi:signal-cellular-2")
    prow(leaf_rows,f"binary_sensor.smol_{nid}_resync","re-syncing","mdi:sync")
    cond_leaf={"type":"conditional",                                                           # shown when this node is NOT the elected crown
        "conditions":[{"condition":"state","entity_id":OWNER,"attribute":"owner","state_not":I}],
        "card":{"type":"entities","show_header_toggle":False,"card_mod":{"style":JOIN},"entities":leaf_rows}}
    gw_rows=[{"type":"section","label":"gateway anchor · WiFi uplink"}]
    # #64 registry-resolved — but GATED through prow() like every other row, which it was not.
    # `up` falls back to a CONSTRUCTED `sensor.smol_<id>_uplink` when the registry has no uplink
    # entity for this node, and a constructed id that does not exist renders 'Entity not found'.
    # id122 hit exactly that the moment #312 started classifying the C6 watches as live — the
    # dead-row check caught it on its first run, which is the check paying for itself.
    prow(gw_rows,up,"WiFi uplink (RSSI)","mdi:wifi-arrow-up")
    gw_rows+=[{"type":"attribute","entity":OWNER,"attribute":"channel","name":"mesh channel (owned)","icon":"mdi:wifi"},
             {"type":"attribute","entity":OWNER,"attribute":"seq","name":"mesh seq (advancing)","icon":"mdi:counter"}]
    prow(gw_rows,f"sensor.smol_{nid}_peers","peers / roster","mdi:lan")
    cond_gw={"type":"conditional",                                                             # shown when this node IS the elected crown
        "conditions":[{"condition":"state","entity_id":OWNER,"attribute":"owner","state":I}],
        "card":{"type":"entities","show_header_toggle":False,"card_mod":{"style":JOIN},"entities":gw_rows}}
    # ---- ctrl_bottom: firmware + install (always last → rounded bottom) ----
    bot=[{"type":"section","label":"firmware"}]
    # #40 changed the Update discovery object_id noun-based → nounless (smol_<id>_update, wifi.rs 5efee40),
    # so match BOTH the legacy noun form (update.smol_<id>_<noun>_update, kept by HA registry stickiness on
    # id7/8/9) AND the new nounless form a fresh node (id10+) / a registry reset now creates.
    fw=meta["fw"].get("update")
    if fw: bot.append({"entity":fw,"name":"firmware (version + update)"})
    inst=f"input_button.smol_ota_install_{nid}"
    if inst in present: bot.append({"entity":inst,"name":"Install staged (gateway consumes)","icon":"mdi:rocket-launch"})
    if len(bot)==1:   # heading only → say so rather than showing an empty "firmware" strip
        bot.append({"type":"section","label":"— no update entity discovered yet"})
    ctrl_bottom={"type":"entities","show_header_toggle":False,"entities":bot,
                 "card_mod":{"style":"ha-card{border-radius:0 0 10px 10px;border-top:none;margin-top:-1px;"+OP+"}"}}
    # ---- #vitals ALWAYS-ON telemetry (heap / uptime / boot / slot / reset + mesh counters).
    #      These rich diag sensors existed but only surfaced in the fault-only device_card
    #      (self-hides when clean) → invisible in normal operation (JP: "not dynamic enough
    #      with data"). Now live on every box; prow() skips whatever a given node lacks. ----
    vit=[{"type":"section","label":"telemetry · live"}]
    prow(vit,R("heap_free"),"heap free","mdi:memory")
    prow(vit,R("heap_min"),"heap min (worst)","mdi:memory-arrow-down")
    prow(vit,R("uptime"),"uptime","mdi:timer-outline")
    prow(vit,R("boot_count"),"boot count","mdi:counter")
    prow(vit,R("boot_slot"),"OTA slot (running)","mdi:swap-horizontal-bold")
    prow(vit,R("reset_reason"),"last reset","mdi:restart-alert")
    for e,nm,ic in [("mesh_rx","mesh rx","mdi:arrow-down-bold-box"),("mesh_tx","mesh tx","mdi:arrow-up-bold-box"),
                    ("mesh_loss","mesh loss","mdi:alert-circle-outline")]:
        prow(vit,R(e),nm,ic)
    telemetry={"type":"entities","show_header_toggle":False,"entities":vit,"card_mod":{"style":JOIN}}
    # per-node heap history (24h) — the live trend, seamless in the stack (#dynamic-data + history).
    heap_hist=None
    if R("heap_free") and R("heap_free") in present:
        heap_hist={"type":"history-graph","hours_to_show":24,
                   "entities":[{"entity":R("heap_free"),"name":"heap free"}]
                              +([{"entity":R("heap_min"),"name":"heap min"}] if (R("heap_min") and R("heap_min") in present) else []),
                   "card_mod":{"style":"ha-card{border-radius:0;border-top:none;border-bottom:none;margin-top:-1px;"+OP+"}"}}
    # An `entities` card whose rows all got skipped still renders its section HEADINGS — an
    # empty "telemetry · live" strip. Nodes discovered purely over MQTT (id50/51/122…) have no
    # hand-written family in smol_mesh.yaml, so most of their rows are absent and their box was
    # mostly headings. Drop any card that ended up with no real entity row.
    def nonempty(card):
        if not card or card.get("type")!="entities": return card
        return card if any(isinstance(e,dict) and e.get("entity") for e in card.get("entities",[])) else None
    # …and say WHY the box is thin, rather than leaving JP to wonder if it's broken.
    #
    # This note used to read "the richer diag rows are hand-written per id in smol_mesh.yaml and
    # this board has none yet". That stopped being true when #309 moved the DIAG family into
    # firmware discovery, and the note then actively misled: ids 50/51/122 each had a full set
    # of 39 live entities in HA and still rendered thin with a message blaming a YAML file that
    # no longer held them. The box was thin because this generator addressed them by f-string
    # while HA had named them after the device (#322) — a resolution bug, not a missing stanza.
    thin=not any(R(k) and R(k) in present for k in ("heap_free","uptime","boot_slot"))
    note=({"type":"markdown","content":
           f"_{esc(meta['name'])} has published no diag rows yet — heap · uptime · slot · mesh "
           f"counters arrive over firmware MQTT discovery (`DIAG_DISCOVERY`) once the board "
           f"sends its first full record._",
           "card_mod":{"style":"ha-card{border-radius:0;border-top:none;border-bottom:none;margin-top:-1px;"
                       "font-size:11px;opacity:.62;"+OP+"}"}} if thin else None)
    ota=ota_progress_card(nid,meta['name'])   # #40 relay progress bar + phase chip — self-hides (display:none) when idle
    dev=device_card(nid,meta['name'],meta["fw"])  # #70/#74 rollback / abnormal-reset alarm — self-hides when clean
    plug=plugin_chips(nid,present)  # #55 plugin-visibility toggle chips
    if headless:
        # #headless board: no OLED / screen-mode / plugin controls to show — telemetry-first box.
        seq=[header,telemetry]+([heap_hist] if heap_hist else [])+[note,ota,dev,ctrl_bottom]
    else:
        seq=[header,oled,ctrl_top,cond_leaf,cond_gw,telemetry]+([heap_hist] if heap_hist else [])+[note,ota,dev]
        if plug: seq.append(plug)
        seq.append(ctrl_bottom)
    # nonempty() strips heading-only entities cards; the `note`/`plug`/`heap_hist` slots are None
    # when they don't apply. Whatever survives keeps its order, so the stack still joins cleanly.
    # ctrl_bottom is EXEMPT from the strip: it owns the stack's rounded bottom corner, so
    # dropping it would leave the box ending on a square edge. When it has no rows to show it
    # states that instead of displaying a bare "firmware" heading.
    seq=[c for c in (nonempty(c) if c is not ctrl_bottom else c for c in seq) if c]
    return {"type":"vertical-stack","view_layout":{"grid-column":f"span {span}"},"cards":seq}

def legend_card(nodes, present):
    ents=[{"type":"section","label":"the mesh"}]
    if "sensor.smol_mesh_channel" in present:
        for a,nm,ic in [("owner","the Seat (owner id)","mdi:crown"),("channel","elected channel","mdi:wifi"),("seq","mesh seq","mdi:counter")]:
            ents.append({"type":"attribute","entity":"sensor.smol_mesh_channel","attribute":a,"name":nm,"icon":ic})
    for e,nm,ic in [("binary_sensor.smol_mesh_reelecting","re-electing","mdi:crown-outline"),("binary_sensor.smol_mesh_asleep","mesh asleep","mdi:sleep")]:
        if e in present: ents.append({"entity":e,"name":nm,"icon":ic})
    ents.append({"type":"section","label":"sigils & bonds (bond=RSSI · adrift when ch≠mesh)"})
    for n in nodes:
        # Prefer the package's online sensor; fall back to a firmware-discovered entity so a
        # node with no hand-written family still gets a row instead of 'entity not found'.
        row=f"binary_sensor.smol_{n['id']}_online"
        if row not in present: row=n["fw"].get("status") or n["fw"].get("temp")
        if row: ents.append({"entity":row,"name":f"{'♛ ' if n['gate'] else ''}{n['name']} · id{n['id']}"})
        if f"sensor.smol_{n['id']}_rssi" in present: ents.append({"entity":f"sensor.smol_{n['id']}_rssi","name":"   ↳ bond (RSSI)","icon":"mdi:signal"})
        if f"sensor.smol_{n['id']}_peers" in present: ents.append({"entity":f"sensor.smol_{n['id']}_peers","name":"   ↳ peers","icon":"mdi:lan"})
    return {"type":"entities","title":"the mesh","show_header_toggle":False,"entities":ents,
            "card_mod":{"style":accent_top(PHOS)},"view_layout":{"grid-column":"span 5"}}

# ---------- #153 burst freeze + #217 coexist belief-vs-observation ----------
# Both are fed by ONE wildcard-subscribed MQTT trigger per metric in smol_mesh.yaml, so they
# follow whichever board publishes rather than a hardcoded id. The generator's only job here is
# to turn the reporting node id into its sigil (build-time map — the id→name algorithm still
# lives only on the board) and to be careful about the difference between "no measurement" and
# "a measurement of zero".
BF="sensor.smol_burst_freeze"; CBM="binary_sensor.smol_coexist_belief_mismatch"
TRUNC="sensor.smol_diag_truncated"; BLREV="sensor.smol_bootloader_revert"
def freeze_md(nodes, dormant, present):
    sig={str(n["id"]):n["name"] for n in list(nodes)+list(dormant)}
    # First line is a LITERAL: `_ident` keys a markdown card on content[:45], so leading with a
    # fixed string keeps this card's identity stable no matter how the templates below change.
    # A card whose identity moves with its content is how the forge ended up duplicated.
    out=["**freeze & coexist** · what the WiFi bursts cost the screen",
         "{% set na="+NAJ+" %}{% set sig="+json.dumps(sig)+" %}"]
    if BF in present:
        out.append(
            "{% set g=states('"+BF+"') %}{% set kl=state_attr('"+BF+"','kind_label')|string %}"
            "{% set bm=state_attr('"+BF+"','burst_ms') %}{% set nd=state_attr('"+BF+"','node')|string %}"
            # `unknown` here is meaningful: firmware appends brst= only once a burst has been
            # measured, so there is no honest number to show yet. Rendering 0 ms would claim the
            # UI never froze — the opposite of the truth we are trying to establish.
            "{% if g in na %}### — ms\n\n"
            "_no burst measured yet · the field is absent until a board measures one, so this is "
            "**not** zero. Needs a board on a build that publishes `brst=`._\n"
            # SATURATION. `note_burst` does `gap_ms.min(u16::MAX as u32) as u16`, so 65535 is not a
            # measurement — it is the ceiling, and the true gap is longer by an unreported amount.
            # Printing "65535 ms" states a precision the wire does not carry.
            "{% else %}{% set gi=g|int(0) %}{% set bi=bm|int(0) %}{% set sat=gi>=65535 %}"
            "### {% if sat %}≥ 65.5 s{% elif gi>=1000 %}{{ (gi/1000)|round(1) }} s{% else %}{{ gi }} ms{% endif %}\n\n"
            "_longest stretch the active screen got **no service at all** · {{ kl }} · "
            "reported by **{{ sig.get(nd, 'id' ~ nd) }}**_\n\n"
            "{% if sat %}_⚠ **Clamped at the u16 ceiling** (65535 ms). The real gap is longer than "
            "this and the firmware does not say by how much — read it as a floor, not a value._\n\n{% endif %}"
            # PAIRING. The firmware documents the pair as "the longest stretch INSIDE it", and
            # note_burst claims the pair "always describes ONE real burst". A gap that exceeds its
            # own burst falsifies that, and id51 is live right now with brst=65535:0:r — a 0 ms
            # burst supposedly containing a 65 s gap. Do not narrate a causal story the numbers
            # do not support; say which half is trustworthy and flag the contradiction.
            "{% if bi < gi %}_⚠ **The pair is inconsistent**: the burst is reported as "
            "**{{ bi }} ms**, shorter than the gap it is supposed to contain. The gap is the "
            "half worth reading; the burst duration and the causal link to a WiFi burst are not "
            "trustworthy in this record._\n\n"
            "{% else %}_burst {{ bi }} ms — the gap occurred inside it._\n\n{% endif %}"
            "_This is the **peak since that board's last report**, not a live sample: the firmware "
            "keeps the window's worst gap and resets after publishing._\n{% endif %}\n\n"
            # The absence caveat is the honest half of this panel. A leaf's DIAG is ONE ESP-NOW
            # frame capped at 232 B and a realistic record offers ~307 B, so the tail — brst=
            # included — is dropped with no signal (#306). Leaves genuinely DO burst: re-election
            # bursts are leaf-only (maybe_leaf_reelect returns early on a gateway). So a blank or
            # crown-only reading must never be read as "leaves don't freeze" — it is the one case
            # we currently cannot measure, and the crown has been re-electing repeatedly.
            "_Only the **crown** can currently report this. A leaf's DIAG rides one 232 B ESP-NOW "
            "frame and a realistic record offers ~307 B, so the tail — `brst=` included — is "
            "dropped (issue #306). Re-election bursts are leaf-**only**, so a leaf freezing during "
            "a takeover is real and currently invisible: absence here is not evidence of calm._"
            # `cut=` makes that claim measurable rather than asserted — name the board and the
            # byte count when firmware tells us a tail was dropped.
            +("\n\n{% set cb=states('"+TRUNC+"') %}{% set cn=state_attr('"+TRUNC+"','node')|string %}"
              "{% if cb not in na %}_Measured now: **{{ sig.get(cn, 'id' ~ cn) }}** dropped "
              "**{{ cb }} B** off the end of its DIAG — its `brst=` is among the lost fields._"
              "{% endif %}" if TRUNC in present else ""))
    else:
        out.append("### — ms\n\n_`"+BF+"` not present — deploy ha/packages/smol_mesh.yaml._\n")
    if CBM in present:
        out.append(
            "{% set v=state_attr('"+CBM+"','verdict')|string %}{% set n2=state_attr('"+CBM+"','node')|string %}"
            "{% set ob=state_attr('"+CBM+"','observed_channel')|string %}{% set be=state_attr('"+CBM+"','believed_channel')|string %}"
            # OFF is deliberately NOT reported as a pass. `absent`/`unscanned` mean the comparison
            # could not be made, which reads identically to "fine" if you only show the state.
            "**coexist · belief vs observation** — "
            "{% if v in na %}awaiting a crown DIAG{% else %}{{ v }}{% endif %}"
            "{% if n2 not in na %} · <small>reported by {{ sig.get(n2, 'id' ~ n2) }}</small>{% endif %}\n\n"
            "_`ap=` is the live association the HAL reports; `apch=` is what the coexist logic "
            "believes and decides from. Off-channel is a proven OTA blocker here — co-channel moved "
            "48 KB, off-channel moved 0 — so a disagreement is itself the bug. "
            "observed `{{ ob }}` · believed `{{ be }}`._")
    # #153 blrev — the bootloader auto-revert gate the roadmap has carried as UNPROVEN since July.
    # Three answers and absent is none of them: `unknown` means no post-OTA boot has been observed
    # since that board last lost power (the measurement lives in RTC-fast RAM a power cycle
    # clears), NOT that there is no net. Rendering absence as `off` would invent a brick risk;
    # rendering it as `on` would invent safety. So the verdict string is printed verbatim.
    if BLREV in present:
        out.append(
            "{% set b=states('"+BLREV+"') %}{% set bv=state_attr('"+BLREV+"','verdict')|string %}"
            "{% set mb=state_attr('"+BLREV+"','measured_by')|string %}"
            "**bootloader auto-revert** — "
            "{% if b=='on' %}🛡 **yes** — a bad OTA image has a net beneath the app"
            "{% elif b=='off' %}⚠ **no** — the app-side `boot_confirm` is the only net; canary one board at a time"
            "{% else %}**not measured yet**{% endif %}"
            "{% if mb not in na %} · <small>measured by {{ sig.get(mb, 'id' ~ mb) }}</small>{% endif %}\n\n"
            "_{% if bv not in na %}{{ bv }}{% else %}Only observable on a post-OTA boot, and a power "
            "cycle clears it — so a blank here is 'nobody has booted an OTA image since losing "
            "power', not 'no net'.{% endif %}_")
    return "\n\n".join(out)

# ---------- dormant sigils: registered with HA, not currently on the air ----------
# These are boards the firmware once announced whose firmware-discovered entities have all
# expired. Deliberately NOT hidden — a node that quietly disappears is how ids 7 and 9 stayed
# on the dashboard for weeks after their hardware was re-flashed as 50/51. One compact card,
# so a re-flashed ghost is visible and prunable without eating a full box.
def dormant_card(dormant):
    lines=["**dormant sigils** · registered with HA, silent on the air",
           "_a sigil that never returns is a stale identity — clear its MQTT device in HA to retire it_",""]
    for n in dormant:
        sw=n.get("sw") or "—"
        lines.append(f"· **{esc(n['name'])}** — last seen running `{esc(sw)}` · <small>id{n['id']}</small>")
    return {"type":"markdown","content":"\n".join(lines),"view_layout":{"grid-column":"span 12"},
            "card_mod":{"style":"ha-card{opacity:.72;"+accent_top("#6f8f78")+"}"}}

# ---------- #311 per-node OVERRIDES & IO — generated, was three hand-written cards ----------
# The scaffold used to carry one static card each for ids 7/8/9. That set was wrong in BOTH
# directions at once: ids 7 and 9 were retained ghosts (cleared 2026-07-28) so it invented
# controls for boards that were not there, while ids 5/50/51 — demonstrably on the mesh — had
# no controls at all. A hand-written card set is a frozen snapshot of a fleet that churns; the
# fleet moved twice in fifteen minutes while #305 was being written.
#
# Generated cards are GENERATOR-OWNED, so a node that leaves takes its card with it via
# GEN_OWNED, the same way node boxes retire. That is the property the static cards could never
# have: to the merge they were indistinguishable from a card a human added on purpose, which is
# exactly why ids 7 and 9 kept a full set of controls long after the boards stopped answering.
OVERRIDE_ROWS=[("broker","Broker (ip[:port])","mdi:server-network","input_text"),
               ("ota_host","OTA host (ip)","mdi:download-network","input_text"),
               ("io_map","IO map","mdi:pin","input_text"),
               ("io_set","IO set","mdi:pin-outline","input_text"),
               ("scan","Scan (WiFi)","mdi:wifi-refresh","input_button")]
def overrides_card(nid, meta, present, span=4):
    """One overrides/IO card for a node, or None when HA has none of its helpers.

    Every row is gated on the entity being PRESENT. A card of five `unavailable` rows is worse
    than no card: it looks like a broken board rather than a node whose helpers were never
    declared (only 7/8/9 ever had them hand-written in smol_mesh.yaml)."""
    rows=[{"entity":f"{dom}.smol_{nid}_{key}","name":name,"icon":icon}
          for key,name,icon,dom in OVERRIDE_ROWS if f"{dom}.smol_{nid}_{key}" in present]
    if not rows: return None
    return {"type":"entities","view_layout":{"grid-column":f"span {span}"},
            "title":f"{meta['name']} · overrides & IO","show_header_toggle":False,
            "entities":rows,"card_mod":{"style":accent_top(ACCENT)}}

def overrides_cards(nodes, present):
    """Live nodes only, tiled like the fleet. Ghosts get nothing — that is the whole point."""
    per_row={1:1,2:2,4:2}.get(len(nodes),3); span=12//per_row
    return [c for c in (overrides_card(n["id"],n,present,span) for n in nodes) if c]

# ---------- #311 BANNER — headline build/last-sync from the SEAT, never a hardcoded id ----------
def banner_md(nodes, fleet_total, seat):
    """The banner's Jinja, with every entity resolved from the ELECTED crown.

    It used to hardcode `update.smol_7_dominion_update` and `sensor.smol_7_status` — id7, which
    turned out to be a retained ghost whose topics have since been cleared. So the dashboard's
    headline **build** and **last sync**, presented as fleet-wide facts, were being read off a
    board that was not there, and now have no backing at all.

    `{{ }}` is preserved rather than baked: HA re-renders a markdown card continuously, so the
    channel, seq and lit-count stay live between generator runs. Only the ENTITY IDS are
    resolved here, because they cannot be derived in Jinja — HA's naming is inconsistent
    (`sensor.smol_8_status` vs `sensor.smol_5_aegis_status`), which is why the registry lookup
    has to happen on this side."""
    up=seat.get("fw",{}).get("update"); stat=seat.get("fw",{}).get("status")
    bt=(f"state_attr('{up}','title') or ('build ' ~ (state_attr('{up}','installed_version') or '—'))"
        if up else f"'{esc(str(seat.get('sw') or '—'))}'")
    # Lit count from the fleet's OWN liveness expressions. The old form counted
    # `^binary_sensor\\.smol_\\d+_online$`, which only ever existed for 5/7/8/9 — so it counted
    # ghosts and missed the C6 watches, and today would read "2/2 lit" with five boards up.
    lit="+".join(f"(1 if {n['onx']} else 0)" for n in nodes) or "0"
    sync=(f"relative_time(states.{stat}.last_changed) if states.{stat} else '—'" if stat else "'—'")
    return (
        "{% set na = ['unknown','unavailable','none','None',''] %}\n"
        f"{{% set lit = {lit} %}}\n"
        "{% set owner = state_attr('sensor.smol_mesh_channel','owner') %}\n"
        "{% set ch = states('sensor.smol_mesh_channel') %}\n"
        "{% set seq = state_attr('sensor.smol_mesh_channel','seq') %}\n"
        "{% set re = is_state('binary_sensor.smol_mesh_reelecting','on') %}\n"
        f"{{% set bt = {bt} %}}\n"
        "# control room\n"
        "**smol · esp-now mesh · home assistant**\n\n"
        "{% if re %}⚠️ **RE-ELECTING** — mesh choosing a new gateway…{% else %}"
        "🟢 **MESH LIVE** · gateway **id{{ owner if owner not in na else '?' }}** · "
        "seq **{{ seq if seq not in na else '—' }}** (advancing = alive) · "
        "ch {{ ch if ch not in na else '—' }}{% endif %} · "
        f"**{{{{ lit }}}}/{fleet_total}** sigils lit\n\n"
        f"build **{{{{ bt }}}}** · last sync **{{{{ {sync} }}}}** ago · "
        "retained MQTT, applies on next burst")

# ---------- FLEET-OTA row: staged build vs each node's RUNNING build# (+ live relay % / phase) ----------
# Uses sensor.smol_<id>_build (running, #40) vs sensor.smol_ota_staged; when a node lags the staged
# build it shows run **B** → **S** with the live relay % + phase chip. Scales with the fleet.
def forge_ota_md(nodes, present):
    out=["**fleet · staged vs running**",
         "staged **{% set s=states('sensor.smol_ota_staged') %}{{ s if s not in "+NAJ+" else '— none' }}**"]
    for n in nodes:
        I=str(n["id"]); tag=" ⚑" if n["gate"] else ""
        row=("{% set na="+NAJ+" %}{% set s=states('sensor.smol_ota_staged') %}{% set b=states('sensor.smol_"+I+"_build') %}"
             "{% set ph=states('sensor.smol_"+I+"_ota_diag') %}{% set p=states('sensor.smol_"+I+"_ota_relaydiag') %}"
             "{% set on="+n["onx"]+" %}{% set pm="+PMAP+" %}{% set pl=pm.get(ph,"+PDEF+") %}"
             "**"+esc(n["name"])+"**"+tag+" <small>id"+I+"</small> — "
             "{% if not on %}·offline·"
             "{% elif s in na or s=='none' %}run **{{ b }}** · no image staged"
             "{% elif b==s %}✓ **{{ b }}** current"
             "{% else %}run **{{ b }}** → **{{ s }}** · {% if p not in na %}**{{ p }}%** {% endif %}{{ pl[0] if ph not in na and ph!='none' else '↑ pending' }}"
             "{% endif %}")
        out.append(row)
    return "\n\n".join(out)

# ---------- per-node install buttons, canary/gateway-first (replaces the FORGE_INSTALL marker) ----------
def forge_install_rows(nodes, present):
    rows=[{"type":"section","label":"install staged → node · canary-first, one at a time"}]
    for n in nodes:   # nodes are pre-sorted gateway-first
        I=str(n["id"]); inst=f"input_button.smol_ota_install_{I}"
        if inst in present:
            rows.append({"entity":inst,"name":f"Install → {n['name']} · id{I}"+(" · canary / the Seat" if n["gate"] else ""),
                         "icon":"mdi:rocket-launch" if n["gate"] else "mdi:rocket-launch-outline"})
    return rows

# ---------- mesh-overview matrix — crown/channel + per-node build / slot / reset / OTA state ----------
# The "whole fleet at one glance" table JP asked for. Every cell is templated so it re-evaluates
# live (crown moves on #51 takeover; build flips as OTA converges). Build shows run →staged when behind.
def mesh_overview_md(nodes, dormant, present):
    na=NAJ
    # The Seat is named by its SIGIL; the id is the fine print. `owner` is the live mesh-wide
    # attribute, so the crown label follows a #51 takeover without a rebuild — but the NAME has
    # to come from the build-time fleet map, so we template a tiny id→sigil lookup inline.
    sig={str(n["id"]):n["name"] for n in list(nodes)+list(dormant)}
    head=("{% set na="+na+" %}{% set sig="+json.dumps(sig)+" %}"
          "{% set owner=state_attr('sensor.smol_mesh_channel','owner')|string %}"
          "{% set ch=states('sensor.smol_mesh_channel') %}{% set seq=state_attr('sensor.smol_mesh_channel','seq') %}"
          "{% set re=is_state('binary_sensor.smol_mesh_reelecting','on') %}"
          "**the mesh** · {% if re %}⚠️ **RE-ELECTING** — choosing a gateway…{% else %}"
          "👑 the Seat **{{ sig.get(owner, 'unknown sigil') }}** <small>id{{ owner if owner not in na else '?' }}</small> · "
          "ch **{{ ch if ch not in na else '—' }}** · "
          "seq **{{ seq if seq not in na else '—' }}** _(advancing = alive)_{% endif %}")
    rows=["", "| sigil | link | build | slot | last reset | OTA |", "|:--|:--:|:--:|:--:|:--:|:--:|"]
    for n in nodes:
        I=str(n["id"]); tag="♛ " if n["gate"] else ""
        # #322: resolved, not guessed — the f-string form named a husk for id5 and nothing at
        # all for id50/51/122, so slot/reset/OTA read '—' across most of this table.
        # `build` stays an f-string: it is a hand-written package sensor, not a DIAG field.
        E_SL=n["fw"].get("boot_slot")    or f"sensor.smol_{I}_boot_slot"
        E_RR=n["fw"].get("reset_reason") or f"sensor.smol_{I}_reset_reason"
        E_OO=n["fw"].get("ota_outcome")  or f"sensor.smol_{I}_ota_outcome"
        rows.append(
            "{% set on="+n["onx"]+" %}"
            "{% set b=states('sensor.smol_"+I+"_build') %}"
            "{% set sl=states('"+E_SL+"') %}"
            "{% set rr=states('"+E_RR+"') %}"
            "{% set oo=states('"+E_OO+"') %}"
            "{% set st=states('sensor.smol_ota_staged') %}"
            "| "+tag+"**"+esc(n["name"])+"** <small>id"+I+"</small> "
            "| {{ '🟢' if on else '⛔' }} "
            "| {{ b if b not in na else '—' }}{% if b not in na and st not in na and st!='none' and b!=st %} →{{ st }}{% endif %} "
            "| {{ sl|replace('ota_','slot ') if sl not in na else '—' }} "
            "| {{ rr if rr not in na else '—' }} "
            "| {{ oo if oo not in na else '—' }} |")
    # Dormant sigils get a row too — the whole point of dynamic discovery is that the table
    # matches the registry, so a re-flashed ghost is visible rather than quietly absent.
    for n in dormant:
        rows.append(f"| _{esc(n['name'])}_ <small>id{n['id']}</small> | ⚫ | _{esc(n.get('sw') or '—')}_ | — | — | _dormant_ |")
    return head+"\n"+"\n".join(rows)

# ---------- vitals history — heap-free + uptime across the WHOLE fleet, 24h (JP: history graphs) ----------
def vitals_history_cards(nodes, present):
    def graph(field, title, accent):
        # #322: registry-resolved per node. By f-string these graphs plotted id8 and a husk for
        # id5, and silently omitted every board provisioned after device grouping — a
        # "whole-fleet" graph that showed one node.
        ents=[{"entity":n["fw"][field],"name":n["name"]}
              for n in nodes if n["fw"].get(field) and n["fw"][field] in present]
        if not ents: return None
        return {"type":"history-graph","title":title,"hours_to_show":24,"entities":ents,
                "view_layout":{"grid-column":"span 6"},"card_mod":{"style":accent_top(accent)}}
    return [c for c in (graph("heap_free","heap free · 24h · all sigils",PHOS),
                        graph("uptime","uptime · 24h · reboots = sawtooth",ACCENT)) if c]

def gen_topology(nodes, seat, rost=None):
    """Sigil-labelled star of the CURRENT mesh. Edges are drawn from the crown's real retained
    roster when we have it (`rost['peers']`), so a leaf the crown cannot actually hear renders
    as a dashed 'adrift' spur instead of a confident solid bond."""
    peers=(rost or {}).get("peers",{})
    W,H=680,300; cx,cy=W/2,H*0.40; F="ui-monospace,'DejaVu Sans Mono',monospace"
    P=[f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="{W}" height="{H}">',
       '<defs><pattern id="dg" width="16" height="16" patternUnits="userSpaceOnUse"><circle cx="1.5" cy="1.5" r=".8" fill="#0f3a24"/></pattern>'
       '<radialGradient id="sg" cx="50%" cy="50%" r="50%"><stop offset="0%" stop-color="#5bff9a" stop-opacity=".5"/><stop offset="100%" stop-color="#5bff9a" stop-opacity="0"/></radialGradient></defs>',
       f'<rect width="{W}" height="{H}" fill="#020402"/><rect width="{W}" height="{H}" fill="url(#dg)"/>',
       f'<text x="{W-14}" y="22" text-anchor="end" font-family="{F}" font-size="12" fill="#2f7a4e">SHARED MESH</text>']
    leaves=[n for n in nodes if n["id"]!=seat["id"]]; m=len(leaves); ly=H*0.80
    for i,lf in enumerate(leaves):
        lx=W*0.16+(W*0.68)*(i/(m-1) if m>1 else .5); on=lf["on"]; col="#5bff9a" if on else "#ff6b6b"
        bond=peers.get(lf["id"])                       # the crown's own view of this leaf, if any
        anim='<animate attributeName="opacity" values="0.9;0.5;0.9" dur="3s" repeatCount="indefinite"/>' if on else ''
        # solid = the crown lists this leaf in its roster; dashed = we cannot prove the bond
        bonded=bond is not None
        P.append(f'<line x1="{cx:.0f}" y1="{cy:.0f}" x2="{lx:.0f}" y2="{ly:.0f}" stroke="{col}" stroke-width="{3 if bonded else 1.5}"{"" if bonded else " stroke-dasharray=\"6 5\""} opacity="{.85 if on else .7}">{anim}</line>')
        if bond:
            P.append(f'<text x="{(cx+lx)/2:.0f}" y="{(cy+ly)/2:.0f}" text-anchor="middle" font-family="{F}" font-size="10" fill="#2f7a4e">{bond["rssi"]} dBm</text>')
        P.append(f'<circle cx="{lx:.0f}" cy="{ly:.0f}" r="11" fill="#020402" stroke="{col}" stroke-width="{2.5 if on else 2}"/>')
        P.append(f'<text x="{lx:.0f}" y="{ly+27:.0f}" text-anchor="middle" font-family="{F}" font-size="16" font-weight="600" fill="{"#c9e8d2" if on else "#6f8f78"}">{esc(lf["name"])}</text>')
        state="attuned" if bonded else ("no bond" if on else "offline")
        P.append(f'<text x="{lx:.0f}" y="{ly+43:.0f}" text-anchor="middle" font-family="{F}" font-size="11" fill="{col}">id{lf["id"]} · {state}</text>')
    P.append(f'<circle cx="{cx:.0f}" cy="{cy:.0f}" r="46" fill="url(#sg)"/>')
    P.append(f'<circle cx="{cx:.0f}" cy="{cy:.0f}" r="13" fill="#020402" stroke="#ffc24b" stroke-width="2.5"><animate attributeName="r" values="13;15.5;13" dur="2.6s" repeatCount="indefinite"/></circle>')
    P.append(f'<text x="{cx:.0f}" y="{cy+6:.0f}" text-anchor="middle" font-family="{F}" font-size="18" fill="#ffc24b">&#9819;</text>')
    # SIGIL FIRST: the name is the headline, the raw id is the fine print beneath it.
    P.append(f'<text x="{cx:.0f}" y="{cy-30:.0f}" text-anchor="middle" font-family="{F}" font-size="20" font-weight="600" fill="#c9e8d2">{esc(seat["name"])}</text>')
    ch=(rost or {}).get("ch")
    P.append(f'<text x="{cx:.0f}" y="{cy+34:.0f}" text-anchor="middle" font-family="{F}" font-size="12" fill="#ffc24b">the Seat · id{seat["id"]}{" · ch"+esc(ch) if ch else ""}</text>')
    P.append('</svg>')
    return "".join(P)

# ============================ DEPLOY GUARD ==============================================
# A deploy publishes WHATEVER IS IN THE WORKING TREE. That is the whole hazard: this script's
# input is the scaffold on disk and the code is itself on disk, so every real run publishes
# unreviewed state — including a colleague's half-finished edit, since one repo is routinely
# shared by several people at once.
#
# Not theoretical. 2026-07-28: a routine deploy executed an armed RETIRE_LIVE removal belonging
# to someone else, and with slightly different timing would have shipped an uncommitted `blrev`
# tile that rendered a literal `_None_` on the dashboard. Nothing refused; nothing even said so.
#
# So the default inverts: BUILD FROM `HEAD`, the reviewed state, and make the working tree the
# thing you opt into. That is not a new idea — it is the trick an operator already reached for
# by hand that day to avoid deploying a colleague's changes. Turning a discovered workaround
# into the mechanism is usually the sign of a correct default.
#
#   --check           read-only; always reads the WORKTREE, because its job is "what would my
#                     current edits produce". Never refuses. Prints its source so the answer is
#                     never mistaken for what a deploy would ship.
#   (deploy)          reads HEAD. REFUSES (exit 4) if this script itself is dirty, because the
#                     code about to run would not be the reviewed code.
#   --from-worktree   deliberate iteration: deploy the working tree anyway. Never silent — it
#                     names every modified file and what each one adds first.
GUARD_PATHS=("build_control_room.py","smol-control-scaffold.yaml")   # what a build actually reads

def _git(*a):
    """Run git; (stdout, None) or (None, reason). A guard that cannot check must never pass."""
    try:
        r=subprocess.run(("git",)+a,capture_output=True,text=True,timeout=15)
    except (OSError,subprocess.SubprocessError) as e:
        return None,f"{type(e).__name__}: {e}"
    if r.returncode!=0: return None,(r.stderr.strip() or f"git {' '.join(a)} exited {r.returncode}")
    return r.stdout,None

def dirty_paths():
    """({path: status}, None) or (None, reason). Staged AND unstaged both count: `git add` is
    not review, and a staged-but-uncommitted hunk ships exactly like an unstaged one."""
    out,err=_git("status","--porcelain","--",*GUARD_PATHS)
    if err: return None,err
    d={}
    for line in out.splitlines():
        if len(line)>3: d[line[3:].strip()]=line[:2]
    return d,None

def _added_defs(path):
    """Top-level names a dirty file ADDS, as identification.

    Names, not prose. Ownership heuristics that grep for words appearing in both authors' diffs
    mislabel — that happened twice in one session, in both directions. An added `def`/CONSTANT is
    unambiguous, and it is what lets an operator recognise at a glance that a change is not
    theirs."""
    # `:/` = repo-root-relative pathspec. `git status --porcelain` reports paths from the repo
    # root while this process has chdir'd to ha/dashboard, so a bare path resolved to
    # ha/dashboard/ha/dashboard/… and matched nothing — the guard printed no `adds:` line at all
    # and looked like it had simply found nothing to say. Caught only by testing the refusal and
    # noticing the silence. A guard whose evidence quietly comes out empty is worse than loud.
    out,err=_git("diff","HEAD","--unified=0","--",f":/{path}")
    if err or not out: return []
    return sorted({m.group(1) for m in
                   re.finditer(r"^\+(?:def |class )?([A-Za-z_][A-Za-z0-9_]*)\s*(?:\(|=)",out,re.M)})

def read_scaffold():
    """The scaffold text a build should use, plus a human label for where it came from."""
    name="smol-control-scaffold.yaml"
    if CHECK or FROM_WORKTREE:
        return open(name).read(), "WORKTREE"
    out,err=_git("show",f"HEAD:./{name}")
    if err:                       # cannot reach HEAD → cannot claim reviewed → do not guess
        return None,f"cannot read {name} from HEAD ({err})"
    return out,"HEAD"

def deploy_guard():
    """Called only on the deploy path. Returns None to proceed, or an exit code to stop.

    Refusal (4) is deliberately distinct from failure (2) and from clean (0): 'I stopped you' and
    'I broke' demand different responses, and collapsing them is how an operator learns to
    re-run past a real refusal."""
    dirty,err=dirty_paths()
    if err:
        print(f"!! cannot determine whether the working tree is clean — {err}")
        print("   Refusing to deploy: unverified is not the same as clean.")
        return 2
    if not dirty:
        print("guard: working tree clean for the files a build reads · scaffold from HEAD")
        return None

    print("\n  ── DEPLOY GUARD ─────────────────────────────────────────────")
    print("  These files a build READS are modified and NOT committed:")
    for p,stat in sorted(dirty.items()):
        adds=_added_defs(p)
        print(f"    {stat}  {p}")
        if adds: print(f"          adds: {', '.join(adds[:8])}{' …' if len(adds)>8 else ''}")
    print("  Uncommitted work has no author on it. If you do not recognise the names above,")
    print("  they are someone else's, and a deploy publishes them to the live dashboard.")

    self_dirty=any(p.endswith("build_control_room.py") for p in dirty)
    if not FROM_WORKTREE:
        if self_dirty:
            print("\n  REFUSED · this script itself is modified, so the code about to run is not")
            print("  the reviewed code. Commit it, or re-run with --from-worktree to accept that.")
            return 4
        print("\n  Proceeding: the scaffold is read from HEAD, so the modifications above are")
        print("  NOT shipped. Re-run with --from-worktree if you meant to deploy them.")
        return None
    print("\n  --from-worktree: deploying the modifications above ON PURPOSE.")
    return None
# ========================================================================================

def serve(name, svg):
    xml_parse(svg)                     # parse either way — a malformed SVG is a finding, not a no-op
    url=f"{LOCAL}/{name}?v={hashlib.md5(svg.encode()).hexdigest()[:8]}"
    # --check writes NOTHING: not the local file, and above all not the SSH tee to the HA VM.
    # The returned URL still carries the real `?v=` hash, and `_ident()` strips that query
    # string before hashing a card, so skipping the write cannot change a single identity.
    if CHECK: return url
    open(name,"w").write(svg)
    subprocess.run(["ssh",HA,f"sudo tee {WWW}/{name} >/dev/null"],input=svg.encode(),check=True)
    return url

async def rpc(ws,m,_i=[1]):
    m=dict(m); m["id"]=_i[0]; _i[0]+=1; await ws.send(json.dumps(m))
    while True:
        r=json.loads(await ws.recv())
        if r.get("id")==m["id"]: return r

# ============================ DYNAMIC FLEET DISCOVERY ==================================
# The fleet is whatever the FIRMWARE says it is. Each node publishes retained MQTT discovery
# configs (`homeassistant/sensor/smol<id>/{temp,voltage,status}/config`, plus uplink + the OTA
# update entity) carrying a `device` block:
#     {"identifiers":["smol<id>"], "name":"smol <id> <Noun>",
#      "model":"smol ESP32-C3",    "sw_version":"v<build> <ForgeNoun>"}
# so HA's device registry IS a firmware-authored fleet manifest — ids, sigil names and running
# builds, all self-reported. We READ the sigil from there; we never recompute it. `names.rs`'s
# formula already changed once (#218) and a duplicated algorithm drifts silently, so the only
# copy that matters is the one on the board.
#
# This replaced discovery-by-`binary_sensor.smol_<id>_online`, which only found nodes that a
# human had hand-written an entity family for in ha/packages/smol_mesh.yaml (5/7/8/9). That
# rendered ids 7 and 9 — hardware re-flashed as 50/51 in July, gone from the air — while ids
# 50, 51 and 122 sat on the mesh with no box at all.
SIGIL_MODEL="smol "          # device.model prefix; excludes the C6 watch (`smolwatch042`)
def sigil_of(dev_name, nid):
    """The sigil words the FIRMWARE published, from `device.name` = 'smol <id> <words…>'.
    Returns whatever follows the id, so when firmware starts sending the adjective too
    ('smol 50 Kindled Ember') this picks it up with no change here. Falls back to a plainly
    provisional label rather than inventing a name."""
    m=re.match(r"^smol\s+%d\s+(.+)$"%nid, (dev_name or "").strip())
    return m.group(1).strip() if m else f"unnamed id{nid}"

# Firmware-discovery fields → resolved from the registry, NEVER built by convention.
# HA registry stickiness left the fleet in two irreconcilable naming forms: id7/8/9 got the
# nounless `sensor.smol_7_temp` but the noun-infixed `sensor.smol_7_dominion_uplink`, while
# id5/13/42/50/51/122/236 got `sensor.smol_50_ember_temp`. An f-string is therefore wrong for
# most of the fleet — the entity id has to be looked up.
HEARTBEAT=("status","temp","voltage","uplink")   # carry expire_after → genuine liveness
# #309/#322 — the rich DIAG family, now firmware-published (`DIAG_DISCOVERY`) rather than
# hand-written per id in smol_mesh.yaml. It has to be resolved for exactly the same reason
# HEARTBEAT does, and for a while it was not: these were still addressed by f-string, which is
# how id5's box came to be wired to six husks and id50/51/122 rendered "thin" while HA held a
# full set of 39 live entities for each of them. Measured 2026-08-01 on the live fleet: the
# `sensor.smol_<id>_<field>` convention holds for 127/312 firmware rows, and for 0/117 of the
# rows belonging to ids 50/51/122.
# Every name here is a real `DIAG_DISCOVERY` object_id (wifi.rs:1510 publishes 39 of them), so a
# None from resolve_fw means "this board has not sent that field yet", never "wrong field name".
# `build` and `rssi` are deliberately ABSENT: they are hand-written package sensors with no
# device, so they can never resolve and must keep their f-string form — see their call sites.
DIAG=("heap_free","heap_min","uptime","boot_count","boot_slot","reset_reason",
      "mesh_rx","mesh_tx","mesh_loss","ota_outcome")
# The name infix is `*`, not `?` — ANY number of slug segments, including none.
# `?` allowed at most one, which was right only while the firmware published a bare
# noun. Since 018ed6c discovery emits `smol <id> <adj> <noun>`, so a registry entry
# derived after that carries TWO segments (`sensor.smol_9_jade_herald_status`) and `?`
# missed it — every HEARTBEAT field resolved to None, `meta["on"]` went False, and the
# board read DORMANT while it was talking. A whole-fleet blackout from one quantifier.
# `*` still matches both legacy forms (`smol_9_status`, `smol_9_herald_status`), and the
# leading `_` on each segment keeps nid=9 from ever matching `smol_90_…`.
def _pick(nid, own, f):
    """Resolve ONE field to the entity_id the device really owns, or None.

    Prefer the exact conventional id when this device owns it. Two reasons, and the second is
    the one that bites: (1) it keeps the recorder history for the boards whose rows pre-date
    device grouping — id8's `sensor.smol_8_heap_free` is years of graph, and the composed form
    would start empty; (2) `sorted()` alone picks alphabetically, so which form won was an
    accident of the sigil's first letter rather than a decision.

    `own` holds only DEVICE-ATTACHED rows, so an exact hit here means firmware really published
    it — not a husk. That distinction is the whole fix: `present` (from get_states) DOES contain
    husks, so an f-string fallback would happily re-wire a card to a dead `restored: true` row
    that renders as 'unavailable'. Unresolved therefore returns None and the caller drops the
    row, rather than guessing."""
    exact=f"sensor.smol_{nid}_{f}"
    if exact in own: return exact
    pat=re.compile(rf"^sensor\.smol_{nid}(?:_[a-z0-9]+)*_{f}$")
    return next((e for e in sorted(own) if pat.match(e)), None)

# DEVICE-LESS DIAG (ha lane, row 7279be48, 2026-12-15). The firmware publishes its DIAG discovery configs WITHOUT a
# device block ON PURPOSE (rust/clock/src/net/wifi.rs, the "NO `device` BLOCK" comment: measured on the broker, a
# device block makes HA prefix the device name and the entity_id stops being `sensor.smol_<id>_<obj>`). So those
# entities have device_id None, `own` (device-attached rows only) can never hold them, and every DIAG field resolved to
# None: the VITALS history graphs had no entities and the generator dropped them while the live board still had them.
# They are recognised instead by the unique_id the FIRMWARE writes, `smol_<id>_<key>_mirror` on the mqtt platform,
# which no hand-written package and no other provisioner uses. Husks stay out: a `restored: true` state (nothing
# provides it any more) and a disabled entry are skipped, the same discriminator the DEAD ROWS audit uses.
_DIAG_UID_RE=re.compile(r"^smol_(\d+)_[a-z0-9_]+_mirror$")

def deviceless_diag(ents, st, nids):
    """nid -> sorted entity_ids of the firmware's device-less DIAG entities, for nodes in `nids` only."""
    out={}
    for e in ents:
        if not isinstance(e,dict) or e.get("device_id") or e.get("platform")!="mqtt" or e.get("disabled_by"):
            continue
        m=_DIAG_UID_RE.fullmatch(str(e.get("unique_id") or ""))
        eid=e.get("entity_id")
        if not m or not isinstance(eid,str) or int(m.group(1)) not in nids:
            continue
        if ((st.get(eid) or {}).get("attributes") or {}).get("restored") is True:
            continue
        out.setdefault(int(m.group(1)),[]).append(eid)
    return {k:sorted(v) for k,v in out.items()}

def resolve_fw(nid, own, diag=()):
    """HEARTBEAT and `update` come ONLY from device-attached rows (their liveness rule depends on it). DIAG fields
    prefer a device-attached row (recorder history, see _pick) and fall back to the firmware's device-less ones."""
    out={f:_pick(nid,own,f) for f in HEARTBEAT}
    out.update({f:_pick(nid,own,f) or _pick(nid,diag,f) for f in DIAG})
    out["update"]=next((e for e in sorted(own) if re.match(rf"^update\.smol_{nid}(?:_[a-z0-9]+)*_update$",e)), None)
    return out

# #314 — 42 is NOT a node. It is the C6 watch's factory-default `watch_cfg.node_id`, remapped to a
# MAC-derived id by esp32c6-watch #34, so any watch can publish as 42 during its pre-provisioning
# window. `tools/ota_publish.sh` already refuses it as an OTA target and `docs/protocol.md` records
# it as reserved. Enumeration used to exclude it only BY ACCIDENT — `smolwatch042` happened to fail
# both the model prefix and the id regex — which is the same true-by-luck shape as #328's byte-7
# claim. Widening the identifier match below would have quietly turned that accident into an
# inclusion, so the invariant is now STATED here instead of depending on a spelling.
SENTINEL_IDS={42:"C6 watch unset-config sentinel (#314) — never a node, never an OTA target"}

# Identifier -> node id. `[_ ]?` because the registry spells it three ways across four targets:
# `smol8` (C3), `smol_176` (C5 CYD), `smol_162` (S3 CYD). The old `smol(\d{1,3})` matched only the
# first, and `smolwatch042` matches none of them — which is why the sentinel needs its own arm.
_IDENT_RE=re.compile(r"smol[_ ]?(\d{1,3})$")

# CLASSIFICATION, not acceptance. `smolwatch042` matches no acceptance pattern, so before this it
# was rejected as "identifier does not resolve a node id" — true, unhelpful, and still leaving the
# id42 invariant resting on a spelling accident rather than a statement (#314 item 2). This pulls a
# trailing number out of ANY `smol…` identifier purely so the sentinel can be NAMED when refused.
# It never admits anything: a loose hit that is not a sentinel still has to satisfy `_IDENT_RE`.
_LOOSE_IDENT_RE=re.compile(r"smol[A-Za-z_ ]*?0*(\d{1,3})$")


async def discover_fleet(ws, st):
    r"""({id: meta}, [rejected…]) for every smol board the firmware has announced to HA.

    #425 — WHAT CHANGED AND WHY. Enumeration used to require BOTH `model.startswith("smol ")` AND
    `fullmatch(r"smol(\d{1,3})")`. id176 has TWO device-registry entries and each was rejected by
    the check the other would have passed: `smol_176` has a good model and an underscore the regex
    refused; `smol176` matches the regex with an EMPTY model. So a board on the crown's roster,
    owning 43 entities, was enumerated by nothing — it could not even appear as `dormant`.

    id162 had the identical underscore problem and survived only because it happens to own a
    SECOND, well-formed entry. Deleting that duplicate as tidy-up would have made it vanish exactly
    like 176, from a change that looks like housekeeping.

    Three fixes, and the third is the one that turns an instance into a class:
      1. the separator is tolerated (`_IDENT_RE`);
      2. the model is a SIGNAL, not a VETO — an identifier that resolves a node id is accepted even
         with an odd model, because the model string is written by whichever firmware provisioned
         the board and every new target has arrived with a different one;
      3. every rejection is REPORTED with its reason. The defect was never really the regex — it
         was that a candidate could be dropped in SILENCE. One printed line would have caught the
         C5 on provisioning day.

    MERGED BY NODE ID, not by device id. The old dict was keyed on `d["id"]` and flattened to
    `out[nid]` at the end, so two devices sharing a node id COLLIDED — last one wins, taking only
    its own entities. With duplicates live on 162 and 176 that silently decided which half of a
    board's entities the dashboard could see."""
    devs=(await rpc(ws,{"type":"config/device_registry/list"}))["result"]
    ents=(await rpc(ws,{"type":"config/entity_registry/list"}))["result"]
    fleet={}          # nid -> meta
    dev_to_nid={}     # device_id -> nid, so entities from BOTH duplicates land on one node
    rejected=[]
    for d in devs:
        model=(d.get("model") or "")
        idents=[str(i[-1]) if isinstance(i,(list,tuple)) else str(i) for i in (d.get("identifiers") or [])]
        # SENTINEL FIRST, and by the loose pattern, so id42 is refused by NAME however it is spelt
        # — `smol42`, `smol_42`, `smolwatch042`. Before #425 the watch was excluded because its
        # identifier happened to match nothing; widening the acceptance pattern would have turned
        # that accident into an inclusion, which is why this arm exists rather than being implied.
        loose=next((m for m in (_LOOSE_IDENT_RE.fullmatch(t) for t in idents) if m), None)
        if loose and int(loose.group(1)) in SENTINEL_IDS:
            rejected.append({"ident":loose.string,"model":model,"name":d.get("name"),
                             "why":SENTINEL_IDS[int(loose.group(1))]})
            continue
        hit=next((m for m in (_IDENT_RE.fullmatch(t) for t in idents) if m), None)
        if not hit:
            # Not smol-shaped at all. Only worth reporting if it LOOKS like one — a registry full
            # of unrelated integrations must not drown the report it exists to make readable.
            if any(t.startswith("smol") for t in idents):
                rejected.append({"ident":next(t for t in idents if t.startswith("smol")),
                                 "model":model,"name":d.get("name"),
                                 "why":"identifier does not resolve a node id"})
            continue
        nid=int(hit.group(1))
        dev_to_nid[d["id"]]=nid
        meta=fleet.setdefault(nid,{"id":nid,"name":None,"sw":None,"own":[],"diag":[],"models":[],"_names":[]})
        if model: meta["models"].append(model)
        # NAME IS CHOSEN AFTER the entity pass, not here — see below. Both duplicates carry a
        # plausible name and picking the first one live-tested as a regression: id162 rendered as
        # `cyd` (a hand-typed label on the `smol_162` entry) instead of `Argent Brazier` (the
        # firmware-authored sigil on `smol162`). Registry order is not an authority.
        meta["_names"].append((d["id"], sigil_of(d.get("name_by_user") or d.get("name"),nid)))
        if d.get("sw_version") and not meta["sw"]: meta["sw"]=d.get("sw_version")
        # A smol-shaped id with no smol-shaped model is ACCEPTED but SAID OUT LOUD: it is how
        # id176's second entry looks, and the operator should know the registry is untidy there.
        if model and not model.startswith(SIGIL_MODEL):
            rejected.append({"ident":hit.string,"model":model,"name":d.get("name"),
                             "why":f"ACCEPTED as id{nid}, but model is not '{SIGIL_MODEL}…' "
                                   f"— registry duplicate or foreign provisioner"})
    for nid,eids in deviceless_diag(ents, st, set(fleet)).items():
        fleet[nid]["diag"]=eids
    per_dev={}
    for e in ents:
        nid=dev_to_nid.get(e.get("device_id"))
        if nid is None: continue
        fleet[nid]["own"].append(e["entity_id"])
        per_dev[e["device_id"]]=per_dev.get(e["device_id"],0)+1
    # THE NAME COMES FROM THE DEVICE HA ACTUALLY POPULATES. With duplicate registry entries for one
    # node, the entry carrying the entities is the one the firmware is really talking through, so
    # its name is the firmware-authored sigil; the other is typically a hand-made placeholder. This
    # is a fact about the registry rather than a guess about the strings: no parsing of what a name
    # "looks like", which would be the sort of heuristic that goes wrong the first time a sigil word
    # is lowercase. Ties keep registry order, and a node whose entries own nothing falls back to the
    # first name rather than none.
    for meta in fleet.values():
        if not meta["_names"]: continue
        best=max(meta["_names"], key=lambda dn: per_dev.get(dn[0],0))
        named=[n for _,n in meta["_names"] if not n.startswith("unnamed")]
        meta["name"]=best[1] if not best[1].startswith("unnamed") or not named else named[0]
        del meta["_names"]
    out={}
    for meta in fleet.values():
        nid=meta["id"]; meta["fw"]=resolve_fw(nid,meta["own"],meta.get("diag",()))
        # LIVENESS — only the firmware-discovered entities may be trusted. They carry
        # expire_after (300 telemetry / 120 uplink) so they genuinely go unavailable when a
        # board stops talking. The hand-written package sensors mostly do NOT: ids 7/8/9 each
        # hold 40+ non-unavailable entities that are pure stale-retained ghosts, so "has a
        # live entity" would report long-dead hardware as present.
        # Kept in lockstep with live_expr()'s Jinja form — the same inputs, so a node the
        # dashboard paints green is never one this script filed as dormant.
        # HEARTBEAT fields only. `update` is excluded on purpose: it mirrors the RETAINED
        # `smol/<id>/ota/state` with no expire_after, so a long-dead board still reports a
        # cheerful 'off'/'on' there forever.
        NA=("unavailable","unknown","none","None","",None)
        # #312 — a second clause used to sit here: `or binary_sensor.smol_<id>_online == 'on'`.
        # It was a GHOST GENERATOR. That sensor is hand-written in smol_mesh.yaml, which
        # enumerates exactly 5/7/8/9, and nothing can make it false once the board is gone, so
        # the test really answered "is this id declared in that file?". It reported ids 7 and 9
        # — retained ghosts frozen at v904, since cleared — as live, while ids 122/236 (JP's C6
        # watches, which the crown was actively hearing at −53/−34 dBm) read DORMANT for want of
        # a hand-written sensor. Wrong in both directions at once. Dropping it costs nothing:
        # a board that is really there answers clause A, or the crown's roster in main().
        meta["on"]=any(st.get(meta["fw"][f],{}).get("state") not in NA
                       for f in HEARTBEAT if meta["fw"].get(f))
        meta.update(HW.get(nid,{})); out[nid]=meta
    return out,rejected

async def read_roster(ws, timeout=8.0):
    """Retained `smol/+/peers` straight off the broker — the crown's real bond list.
    Read here rather than through an entity because the topic is per-crown-id: the mirror in
    smol_mesh.yaml exists only for 7/8/9, so when the crown moved 8→50 the roster vanished from
    HA entirely even though `smol/50/peers` was sitting on the broker. Wire format (mode.rs
    serialize_peers): `PEERS|<role>|<ch>|id,rssi,age,ch,flags;…`, flags bit0=connected
    bit1=has_mesh_time. Returns {crown_id: {"ch":n,"peers":{id:{rssi,age,flags}}}} for role G."""
    sub=await rpc(ws,{"type":"mqtt/subscribe","topic":"smol/+/peers"})
    if not sub.get("success"): print("  !! mqtt/subscribe unavailable — topology falls back to registry only"); return {}
    raw={}
    try:
        while True:
            r=json.loads(await asyncio.wait_for(ws.recv(),timeout=timeout))
            if r.get("type")=="event" and r.get("id")==sub["id"]:
                ev=r["event"]
                m=re.fullmatch(r"smol/(\d{1,3})/peers",ev.get("topic",""))
                if m: raw[int(m.group(1))]=ev.get("payload","")
    except asyncio.TimeoutError: pass
    out={}
    for cid,payload in raw.items():
        p=payload.split("|")
        if len(p)<4 or p[0]!="PEERS" or p[1]!="G": continue   # leaves / malformed → not a roster
        peers={}
        for tok in p[3].split(";"):
            f=tok.split(",")
            if len(f)<5: continue
            try: pid,rssi,age,flags=int(f[0]),int(f[1]),int(f[2]),int(f[4])
            except ValueError: continue
            # rssi arrives as an UNSIGNED byte (firmware feeds rx_control.rssi through an i32
            # without the i8 cast), so -45 dBm is on the wire as 211. Decode defensively; the
            # publisher is the real fix (reported to the firmware agent).
            if rssi>127: rssi-=256
            # A roster can list the same id twice (one entry per MAC) — keep the strongest.
            if pid not in peers or rssi>peers[pid]["rssi"]:
                peers[pid]={"rssi":rssi,"age":age,"flags":flags}
        out[cid]={"ch":p[2],"peers":peers}
    return out

async def main():
    # The guard runs BEFORE the network: refusing after a full discovery pass wastes a minute and,
    # worse, prints a wall of fleet output above the refusal where nobody reads it.
    if not CHECK:
        rc=deploy_guard()
        if rc is not None: return rc
    text,src=read_scaffold()
    if text is None: print(f"!! {src}"); return 2
    print(f"scaffold source: {src}")
    view=yaml.safe_load(text)
    async with websockets.connect(URI,max_size=16*1024*1024,ssl=SSLCTX) as ws:
        json.loads(await ws.recv()); await ws.send(json.dumps({"type":"auth","access_token":TOKEN})); await ws.recv()
        # SAY WHICH DASHBOARD, EVERY RUN. A previous session verified its work against
        # `dashboard-dashboard` — a real dashboard that nobody opens — and the mistake was
        # invisible for an hour because no output ever named the target. Resolving the slug
        # against the live list also refuses a typo'd HA_DASH instead of failing obscurely later.
        _dl=(await rpc(ws,{"type":"lovelace/dashboards/list"}))["result"]
        _me=next((d for d in _dl if d.get("url_path")==DASH),None)
        if not _me:
            print(f"!! HA_DASH={DASH!r} is not a dashboard on this instance. Available:")
            for d in _dl: print(f"    {str(d.get('title')):<28} url_path={d.get('url_path')!r}")
            return 2
        print(f"{'CHECK (read-only) · ' if CHECK else ''}dashboard: url_path={DASH!r} title={_me.get('title')!r}")
        st={s["entity_id"]:s for s in (await rpc(ws,{"type":"get_states"}))["result"]}; present=set(st)
        fleet,rejected=await discover_fleet(ws,st)
        roster=await read_roster(ws)
        if not fleet: print("!! no smol devices in the registry — nothing to render"); return 2
        # The Seat is the ELECTED crown, from the mesh-wide (id-agnostic) `smol/mesh/channel`.
        owner=st.get("sensor.smol_mesh_channel",{}).get("attributes",{}).get("owner")
        try: seat_id=int(owner)
        except (TypeError,ValueError): seat_id=None
        if seat_id not in fleet:                      # stale/absent MC → believe the roster's role-G publisher
            seat_id=next((c for c in roster if c in fleet), None)
        # #312 — THE MESH'S OWN ANSWER. The crown republishes its PEERS list every ~15 s, and a
        # peer in it is by definition on the air. The generator already had this and spent it on
        # an RSSI label. Consulting it fixes the direction HA gets wrong: ids 122/236 (the C6
        # watches) publish no HA telemetry the heartbeat test recognises, so they read dormant
        # while the crown was hearing them at −53/−34 dBm.
        #
        # ONLY THE SEAT'S ROSTER. `roster` holds every RETAINED `smol/<id>/peers`, including
        # topics left by crowns that lost the throne — the retained id7 roster still lists
        # `5,8,9`, so trusting all of them would resurrect the exact ghosts this fixes. The Seat
        # comes from the mesh-wide elected `smol/mesh/channel`, so this reads the current crown.
        for i in set(roster.get(seat_id,{}).get("peers",{})) | ({seat_id} if seat_id else set()):
            if i in fleet: fleet[i]["on"]=True
        live={i for i,m in fleet.items() if m["on"]}
        if seat_id in fleet: live.add(seat_id)        # the crown is on the mesh by definition
        if not live: live=set(fleet)                  # nothing live at all → show everything rather than a blank room
        if seat_id is None: seat_id=min(live)
        for i,m in fleet.items():
            m["gate"]=(i==seat_id); m["bond"]=roster.get(seat_id,{}).get("peers",{}).get(i)
            m["onx"]=live_expr(m,present)   # id-shape-agnostic Jinja liveness, reused by every card
        nodes=sorted((fleet[i] for i in live),key=lambda n:(not n["gate"],not n["on"],n["id"]))
        dormant=sorted((m for i,m in fleet.items() if i not in live),key=lambda n:n["id"])
        seat=fleet[seat_id]
        topo_url=serve("smol-topology.svg", gen_topology(nodes,seat,roster.get(seat_id,{})))
        # adaptive fleet tiling: 4 sigils → 2×2 (span 6), 3 → 3-up (span 4), 2 → span 6, 1 → full width.
        per_row={1:1,2:2,4:2}.get(len(nodes),3); NODE_SPAN=12//per_row
        node_cards=[node_card(n["id"],n,present,NODE_SPAN) for n in nodes]
        if dormant: node_cards.append(dormant_card(dormant))
        legend=legend_card(nodes,present)
        mesh_ovw=mesh_overview_md(nodes,dormant,present); vitals=vitals_history_cards(nodes,present)
        freeze=freeze_md(nodes,dormant,present)
        banner=banner_md(nodes,len(fleet),seat); ovr=overrides_cards(nodes,present)
        cards=view["cards"]; out=[]; done={"banner":0,"topo":0,"legend":0,"meshovw":0,"freeze":0,
                                           "fleet":0,"vitals":0,"overrides":0,"forge":0,"install":0}
        for c in cards:
            if c.get("type")=="markdown" and c.get("content")=="BANNER":
                bc=dict(c); bc["content"]=banner; done["banner"]+=1; out.append(bc)
            elif c.get("type")=="markdown" and c.get("content")=="OVERRIDES":
                # A fleet with no override helpers at all would silently drop the section, and a
                # silently-missing section is how #305 started. Keep the placeholder visible.
                if ovr: out.extend(ovr)
                else: out.append({**c,"content":"_no override helpers declared for any live sigil_"})
                done["overrides"]+=1
            elif c.get("type")=="picture" and c.get("image")=="TOPO": c["image"]=topo_url; done["topo"]+=1; out.append(c)
            elif c.get("type")=="markdown" and c.get("content")=="LEGEND":
                lc=dict(legend); lc["view_layout"]=c.get("view_layout") or lc.get("view_layout"); done["legend"]+=1; out.append(lc)
            elif c.get("type")=="markdown" and c.get("content")=="MESHOVW":
                mc=dict(c); mc["content"]=mesh_ovw; done["meshovw"]+=1; out.append(mc)
            elif c.get("type")=="markdown" and c.get("content")=="FREEZE":
                fc=dict(c); fc["content"]=freeze; done["freeze"]+=1; out.append(fc)
            elif c.get("type")=="markdown" and c.get("content")=="FLEET":
                out.extend(node_cards); done["fleet"]+=1
            elif c.get("type")=="markdown" and c.get("content")=="VITALS":
                out.extend(vitals); done["vitals"]+=1
            else: out.append(c)
        view["cards"]=out
        def fill_forge(cs):                                   # FORGE_OTA + FORGE_INSTALL nested in the forge vertical-stack
            for c in cs:
                if c.get("type")=="markdown" and c.get("content")=="FORGE_OTA": c["content"]=forge_ota_md(nodes,present); done["forge"]+=1
                if c.get("type")=="entities" and any(isinstance(e,dict) and e.get("entity")=="FORGE_INSTALL" for e in c.get("entities",[])):
                    c["entities"]=forge_install_rows(nodes,present); done["install"]+=1
                if isinstance(c,dict) and "cards" in c: fill_forge(c["cards"])
        fill_forge(view["cards"])
        assert all(done.values()), f"placeholders not all filled: {done}"
        cfg=(await rpc(ws,{"type":"lovelace/config","url_path":DASH}))["result"]
        if not CHECK: json.dump(cfg,open("lovelace_PRESAVE_backup.json","w"),indent=1)
        prev, extras, retired, retiring = classify(cfg, view)
        if CHECK:
            # The fleet explains the card counts: node boxes are per-node, so "built 33 / live 31"
            # is a node that joined since the last real run, not a mystery.
            report_fleet(nodes, dormant, roster, rejected, fleet)
            report_unrepresented(cfg, fleet, live, view)
            return report_check(cfg, view, prev, extras, retired, retiring, st, nodes)
        if prev:
            if retiring:
                print(f"  REMOVED {len(retiring)} card(s) listed in RETIRE_LIVE:",
                      [_ident(c) for c in retiring])
                print("    → delete their RETIRE_LIVE entries now that they are gone.")
            if retired:
                print(f"  RETIRED {len(retired)} node box(es) for nodes no longer in the fleet:",
                      [_ident(c) for c in retired])
            if extras:
                view["cards"] = view["cards"] + extras
                print(f"  PRESERVED {len(extras)} live card(s) the scaffold does not define:")
                for c in extras:
                    print(f"    · {_ident(c)}")
                print("    → back-port these into smol-control-scaffold.yaml, or they stay orphaned here.")
        idx = cfg["views"].index(prev) if prev else len(cfg["views"])
        cfg["views"] = [v for v in cfg["views"]
                        if v.get("title") != "smol Nodes" and v.get("path") != VIEW_PATH]
        cfg["views"].insert(idx, view)        # in place: never reorder the user's dashboard
        s=await rpc(ws,{"type":"lovelace/config/save","url_path":DASH,"config":cfg})
        if not s.get("success"): print("!! SAVE FAILED",s); return 2
        r2=(await rpc(ws,{"type":"lovelace/config","url_path":DASH}))["result"]
        vv=next(x for x in r2["views"] if x.get("path")==VIEW_PATH)
        # Count NODE boxes specifically, via the same identity the merge uses. Matching on
        # "vertical-stack at span N" over-counted: glass/power/forge are also span-N stacks, so
        # a 3-node fleet cheerfully reported 6 node boxes.
        nb=[c for c in vv["cards"] if GEN_OWNED.match(_ident(c))]
        print(f"SAVE ok · dashboard '{DASH}' · the Seat = {seat['name']} (id{seat_id})"
              f" · node span {NODE_SPAN}")
        report_fleet(nodes, dormant, roster, rejected, fleet)
        print("  node boxes spliced into view grid:",len(nb),"· done:",done)
        print("  each box:",[c.get("type") for c in nb[0]["cards"]] if nb else "NONE")
        return 0


# --- NON-DESTRUCTIVE SAVE (2026-07-27 incident) --------------------------------------------
# The save used to be `[...remove smol-control...] + [view]`, which did two harmful things:
# it DROPPED any card added to the live view that the scaffold does not know about, and it
# APPENDED the rebuilt view, moving the Control Room to the end of the dashboard. Both fired
# on 2026-07-27: ten cards vanished (the herald section, the per-node overrides/IO section,
# and NTP freshness — all added live, never back-ported to the scaffold) and the view demoted
# itself to second. The live dashboard drifts AHEAD of the generator; a generator that
# rebuilds from a stale scaffold must merge, not replace.
#
# `_ident`/`GEN_OWNED`/`classify` sit at MODULE scope (they were nested in main()) for one
# reason: `--check` must answer with the same rules the save will use. Nested, the only way to
# check was a second implementation, and a copy of an identity function this subtle drifts from
# the original the first time either is edited — at which point the check quietly lies.
def _ident(c):
    """Stable identity for a card, so an UPDATED generator card is recognised as the
    same card (not preserved as a duplicate) while a genuinely unknown card is kept."""
    t = c.get("type", "?")
    lbl = c.get("title") or (c.get("content", "")[:45] if t == "markdown" else "")
    if not lbl:
        # A NODE BOX has no title, so identify it by node id — that way an UPDATED box
        # (e.g. gaining the #303 story-prompt rows) is recognised as the same card.
        # Detect one the way the verifier below does: vertical-stack at the node span.
        # EVERYTHING else falls back to a hash of the whole card, NOT a JSON prefix:
        # prefixes collide (two untitled vertical-stacks share their first 45 chars, and a
        # fleet-wide card that merely mentions `smol_8_` looked like the id8 box), and a
        # collision makes a genuinely-new live card look "known" — silently dropping it,
        # which is precisely the bug this merge exists to prevent.
        # Match a node box at ANY span, not just this run's NODE_SPAN. The span is
        # derived from the fleet SIZE (per_row), so discovering one more node silently
        # re-keyed every existing box — the previous run's boxes then looked "unknown"
        # and were preserved alongside the new ones, doubling the fleet on screen.
        is_node_box = (t == "vertical-stack"
                       and re.fullmatch(r"span \d+", str((c.get("view_layout") or {}).get("grid-column") or "")))
        # A node box references EXACTLY ONE node id. Keying off the first id found
        # instead collided with the fleet-wide forge stack, whose OTA table mentions
        # `sensor.smol_5_build` and so identified as the id5 box — two different cards
        # sharing one identity, which is precisely how a live card gets silently
        # dropped. Several distinct ids ⇒ fleet-wide card ⇒ fall through to the hash.
        seen_ids = set(re.findall(r"smol_(\d+)_", json.dumps(c))) if is_node_box else set()
        if len(seen_ids) == 1:
            lbl = f"node{seen_ids.pop()}"
        elif t == "vertical-stack" and (c.get("cards") or [{}])[0].get("title"):
            # A wrapper stack inherits its FIRST CHILD's title. The forge is exactly
            # this shape: generator-filled (its OTA table lists a row per node) but
            # untitled at the top level, so it fell through to a content hash — and a
            # content hash of a card whose content tracks the fleet changes whenever the
            # fleet does. Each fleet change therefore stranded the previous forge as an
            # "unknown" card and preserved it forever: JP's dashboard already carries
            # TWO forge stacks from earlier runs, and this run would have added a third.
            # An inherited title is fleet-invariant, so all copies collapse to one
            # identity and the duplicates finally retire.
            lbl = str((c.get("cards") or [{}])[0]["title"])
        else:
            # Hash the card with CACHE-BUSTING QUERY STRINGS STRIPPED. `serve()` appends
            # `?v=<md5-of-svg>` to the topology image, so a card that is semantically the
            # same becomes byte-different whenever the SVG changes — the previous run's
            # copy then looks "unknown" and gets preserved, and the view grows by a card or
            # two on EVERY run. Caught it accreting 30 -> 32 with two sha-identified strays.
            norm = re.sub(r"\?v=[0-9a-f]+", "", json.dumps(c, sort_keys=True))
            lbl = "sha:" + hashlib.sha1(norm.encode()).hexdigest()[:12]
    return f"{t}|{lbl[:45]}"


# A node box is GENERATOR-OWNED: this script is the only thing that creates one, so when a node
# leaves the fleet its box must DIE. Without this the merge — whose whole job is to protect
# cards it does not recognise — would faithfully resurrect the box of every retired node
# forever (ids 7 and 9 being exactly that case).
GEN_OWNED = re.compile(r"^vertical-stack\|node\d+$")

# Cards we INTEND to delete from the live dashboard, by identity. Deliberately an explicit,
# dated list rather than a rule: the merge's entire job is to never delete a card it does not
# recognise, and weakening that to express "these two should go" would trade a known bug for an
# unknown one. An allowlist keeps the merge strict and makes each removal auditable.
#
# Removing a card from the scaffold is NOT enough on its own — the merge preserves live-only
# cards, so a scaffold deletion leaves the card on the dashboard forever and the drift check red
# forever. This is the other half of that action.
#
# EMPTY IS THE CORRECT STEADY STATE. An entry lives here only between the decision to delete a
# card and the run that deletes it — leaving one behind is a standing licence to delete a card
# someone re-adds on purpose, which is the exact failure this list is shaped to avoid.
#
# 2026-07-28 · held `entities|Dominion · overrides & IO` and `entities|Herald · overrides & IO`
# (#311, authorised by team-lead, coupled to 53f45bf retiring their helpers). A real run removed
# both; live went 32 cards → 31 with LIVE-ONLY 0, so the entries were cleared the same day.
#
# 2026-08-01 · holding the last two LIVE-ONLY cards (#305 residual, authorised by team-lead).
# Both are SUPERSEDED, not drift to be back-ported — which is the opposite of what the check's
# own FIX line advises, so each was verified against live HA before being listed here:
#
#   `entities|Nexus · overrides & IO` — the pre-#311 HARDCODED id8 card, still titled with id8's
#     old sigil (it is Eldritch Jewel now). Third of the same family as the two above. Verified
#     the replacement will actually render before retiring it: overrides_card() gates every row
#     on presence, and all five helpers exist live (input_text.smol_8_{broker,ota_host,io_map,
#     io_set} + input_button.smol_8_scan), so the generated `Eldritch Jewel · overrides & IO`
#     carries the full set. Nothing is lost; the stale name goes.
#
#   `vertical-stack|sha:19daffe159d0` — the pre-#305 power/solar stack, wired to the four
#     PLACEHOLDER ids that never existed in this HA. Verified against live: sensor.
#     {battery_bank_soc,ev_battery_soc,house_load,solar_charge_current} all return DOES NOT
#     EXIST, so this card renders four blank rows on glass right now. The scaffold already holds
#     its corrected replacement (POWER & SOLAR, mapped 2026-07-28 on JP's instruction to
#     sensor.epever_battery_soc 77 / battery_emulator_0fcc_soc 100 [since 2026-11-13: sensor.be_soc;
#     0fcc was a discovery twin, disabled 08-27] / yurt_consumption 1.355 +
#     the two clamps / epever_charging_current 2.0 — all live). BACK-PORTING THIS CARD WOULD
#     HAVE REVERTED THAT MAPPING, which is why "the repo cannot reproduce it" was the wrong
#     conclusion to act on unread.
#
#   Both removed by the real run of 2026-08-01 (live 31 cards → 30, LIVE-ONLY 0, DEAD ROWS 0,
#   --check exit 0), so the entries are cleared the same day, as the rule above requires.
#   Confirmed on glass afterwards: `Eldritch Jewel · overrides & IO` carries all five rows, and
#   the power/solar card now reads the real EPEver/i3/clamp entities instead of four blanks.
RETIRE_LIVE = set()


def classify(cfg, view):
    """Split the LIVE view's cards against the freshly-built one. The single source of truth
    for both the save path and --check, so the check can never disagree with the merge.

    Returns (prev, extras, retired, retiring):
      prev      the live view dict, or None if the dashboard has no Control Room yet
      extras    live cards the scaffold does not define — the repo CANNOT reproduce these
      retired   generator-owned node boxes whose node has left the fleet — the save deletes these
      retiring  cards listed in RETIRE_LIVE — deliberate one-off deletions, also dropped
    """
    prev = next((v for v in cfg["views"] if v.get("path") == VIEW_PATH), None)
    if not prev:
        return None, [], [], []
    known = {_ident(c) for c in view["cards"]}
    unknown = [c for c in prev.get("cards", []) if _ident(c) not in known]
    retired = [c for c in unknown if GEN_OWNED.match(_ident(c))]
    retiring = [c for c in unknown if _ident(c) in RETIRE_LIVE]
    # extras excludes both: a card we mean to delete is not drift to be back-ported, and
    # counting it as such would leave the check permanently red on a decision already made.
    extras = [c for c in unknown
              if not GEN_OWNED.match(_ident(c)) and _ident(c) not in RETIRE_LIVE]
    return prev, extras, retired, retiring


ENTITY_RE=re.compile(r"^[a-z_]+\.[a-z0-9_]+$")
def _refs(units):
    """{entity_id: {label, …}} over (label, object) pairs. The one structural resolver.

    Structured `entity:` fields only — deliberately not entity ids scraped out of Jinja. These
    are the references that render as a dead row ('Entity not found' / unavailable) when the
    thing is gone, which is the failure this check exists to catch. Template references degrade
    to '—' instead, and scraping them costs precision: a gate that cries wolf gets ignored, and
    an ignored gate is worth less than no gate.

    Text search fails in BOTH directions here and both directions were measured on 2026-08-01.
    A raw-JSON grep of the telemetry view returned FOUR FALSE hits out of Jinja bodies; a literal
    grep for constructed ids (`f"sensor.smol_{nid}_delivery"`) reported "nothing references these"
    and two dead rows shipped to JP's dashboard. Walking the real dicts resolves constructed ids
    by construction and ignores Jinja by not looking at it."""
    out={}
    def walk(o, ident):
        if isinstance(o,dict):
            e=o.get("entity")
            if isinstance(e,str) and ENTITY_RE.match(e): out.setdefault(e,set()).add(ident)
            for v in o.values(): walk(v, ident)
        elif isinstance(o,list):
            for v in o: walk(v, ident)
    for ident,o in units: walk(o, ident)
    return out


def referenced_entities(cards):
    """{entity_id: {card ident, …}} for every entity a card WIRES A ROW TO."""
    return _refs((_ident(c), c) for c in cards)


def _view_units(v):
    """(label, object) for every card-like container in a live view, whatever SHAPE it is.

    #340 — a view is not always `{"cards": [...]}`. HA's `sections` view type keeps cards under
    `sections[].cards`, badges are their own list, and both are shapes this dashboard can grow
    without anyone editing this file. Handled explicitly so the `on:` label names a real card."""
    units=[(_ident(c), c) for c in (v.get("cards") or [])]
    for i,sec in enumerate(v.get("sections") or []):
        units += [(f"section{i}/{_ident(c)}", c) for c in (sec.get("cards") or [])
                  if isinstance(c, dict)]
    units += [(f"badge/{_ident(b)}", b) for b in (v.get("badges") or []) if isinstance(b, dict)]
    return units


def view_entities(v):
    """{entity_id: {label, …}} for a LIVE view — fail-closed against shapes we do not know.

    The per-card units above give useful labels; the whole-view walk below is the backstop that
    makes the coverage claim true. Anything the units missed is still reported, under a coarse
    label instead of being dropped. That ordering matters: #340's failure mode is not a wrong
    answer, it is a CONFIDENT answer about a subset, so the only acceptable worst case here is a
    vague label — never a silent omission."""
    named=_refs(_view_units(v))
    for e,labels in _refs([("(view body · card shape not recognised — audited anyway)", v)]).items():
        named.setdefault(e, labels)
    return named


def _excerpt(c):
    """One human-readable line for a card, so a report says WHAT to back-port, not just how many."""
    txt = c.get("title") or (c.get("content", "").strip().splitlines() or [""])[0]
    return " ".join(str(txt).split())[:72]


def report_dead_rows(view, st, extras=()):
    """Do the cards on this dashboard wire rows to entities HA does not have? Returns them.

    #333 GAP 1 — `extras` is why this takes a second argument. This used to audit `view["cards"]`
    alone, i.e. only the cards a real run would WRITE. `classify()` returns the preserved
    live-only cards separately, and they were never passed in — so the audit's scope was "what we
    are about to deploy", and every card the merge PRESERVES was outside it.

    That is not academic. On 2026-08-01 this printed `DEAD ROWS · 0` while FOUR dead rows were
    rendering on JP's dashboard, inside a preserved live-only card wired to
    `sensor.{battery_bank_soc,ev_battery_soc,house_load,solar_charge_current}` — placeholder ids
    that have never existed in this HA. The check was not wrong about what it measured; it
    measured a narrower question than the one it appears to answer, which is this file's own
    recurring failure mode (see #312's ghost sensor, #322's convention addressing).

    And the fix pays a second dividend, which is the better half. A dead row inside a live-only
    card is DECISIVE EVIDENCE ABOUT WHAT TO DO WITH THAT CARD. LIVE-ONLY's advice is "back-port it
    into the scaffold" — correct as a default, and exactly wrong when the repo is the corrected
    side and live is the stale one. Back-porting that power/solar card would have REVERTED JP's
    2026-07-28 solar mapping. Determining that took a manual, per-entity probe against live HA;
    with `extras` audited, the tool states it outright: this card wires four absent entities,
    therefore it is superseded, therefore retire it rather than back-port it. Same evidence, no
    manual derivation, and it repairs LIVE-ONLY's advice instead of just adding a warning beside it.

    A SEPARATE QUESTION from live-only drift, and separately fatal, because the fixes differ:
    live-only means back-port a card; a dead row means the card is wired to something that no
    longer exists and must be repointed or removed. Conflating them into one number would hide
    whichever is smaller.

    This is the gap that let the banner render `build —` in the largest type on the page while
    every check was green: nothing asked whether the dashboard WORKS, only whether the repo
    could reproduce it. Checked against the BUILT view — what a real run would ship — because
    that is the thing this repo controls and can fix.

    TWO KINDS, and the second nearly escaped. "Absent" is the easy one: no such entity id.
    "Orphan" is an entity that still EXISTS in `get_states` but only as an entity-registry
    husk — HA keeps any entity carrying a `unique_id` after its integration stops providing it.
    Retiring ids 7/9 deleted 56 `input_*` helpers outright but left **116** entities behind exactly
    like this, all `unavailable`. A membership test alone calls those healthy, so the check
    would have been blind to precisely the corpses it exists to find (morpheus-yaml's catch).

    That number used to read "110 sensors" here and was wrong twice (#319, measured 2026-08-01):
    102 of them are sensors, and 110 is not the total — it is what a `smol_<digits>` selector
    finds, which misses six id7/id9 automations named `smol_nodemgr_id7_*` /
    `smol_ota_install_staged_to_id7_retained`, where the id sits later in the name. 110 + 6 = 116.
    Not two measurements of different things: one selector narrower than the set it described,
    which is the same defect as auditing a diff for `- name:` and missing a bare `- delay:`.
    112 of the 116 were removed 2026-08-01; the remaining 4 are wired by the `smol-telemetry`
    view, which NOTHING AUDITED until #340 — `audit_views()` below now covers every view, and
    those four are exactly what it found on its first run.

    `restored: True` is the discriminator, and it is exact: all 110 husks carry it, while a LIVE
    board's momentarily-`unavailable` sensor (`sensor.smol_8_nexus_uplink`) does not. So this
    distinguishes "the integration behind this is gone" from "a real board has nothing to say
    right now" — which matters, because flagging the latter would make the gate cry wolf on
    every transient and get it ignored."""
    # Both sets, each tagged with where it came from, because the REMEDIATION differs and a single
    # undifferentiated list would send someone to fix the scaffold for a card the scaffold does not
    # contain. Structured `entity:` fields are walked out of the real card dicts, so ids that the
    # generator CONSTRUCTS (`f"sensor.smol_{nid}_delivery"`) are resolved by construction — a
    # literal-string search would miss every one of them, which is how the id8 Bard rows survived a
    # pre-deploy grep that reported "nothing references these".
    return _dead((("built", referenced_entities(view["cards"])),
                  ("live-only", referenced_entities(list(extras)))), st)


def _dead(sources, st):
    """Merge (src_tag, {entity: {label,…}}) pairs and keep only the corpses. See report_dead_rows
    for WHY 'orphan' is a separate kind from 'absent' and why `restored` is the discriminator."""
    seen = {}
    for src, refs in sources:
        for e, idents in refs.items():
            r = seen.setdefault(e, {"idents": set(), "src": set()})
            r["idents"] |= idents
            r["src"].add(src)
    out = {}
    for e in sorted(seen):
        s = st.get(e)
        if s is None:
            out[e] = ("absent", seen[e]["idents"], seen[e]["src"])
        elif (s.get("attributes") or {}).get("restored") is True:
            out[e] = ("orphan", seen[e]["idents"], seen[e]["src"])
    return out


def _audit_sources(cfg, view, prev, extras):
    """#340 — the ONE walk over every view on the dashboard. Returns (sources, audited).

    THE THIRD FACE OF #333. The first two were about scope within one view (preserved cards were
    outside it; the check only ran before a change). This one is a level up: `classify()` resolves
    ONE view by path, `report_check` printed one view's numbers, and so every OTHER Lovelace view
    on `DASH` was audited by NOTHING — not for dead rows, not for drift.

    That is not a theoretical hole. `sensor.smol_{7,9}_{mac_health,ota_death}` are wired as
    structured rows in the `smol-telemetry` view and had been rendering `unavailable` there, unseen,
    for as long as ids 7 and 9 have been retired. The audit that exists to find exactly this could
    not see them, because it never looked at that view. The defect is not a wrong answer — every
    number it printed about `smol-control` was correct — it is a CONFIDENT ANSWER ABOUT A SUBSET
    while the rest of the dashboard rots. Same species as a `smol_<digits>` selector that missed six
    `smol_nodemgr_id7_*` automations, and as auditing a diff for `- name:` and missing a bare
    `- delay:`.

    So the loop below is over `cfg["views"]` itself. There is no view list to keep in step, no flag
    to remember to pass, and no default that covers one view: adding a view to this dashboard
    enrolls it in the audit, and the only way to remove a view from the audit is to remove the view.
    `view_entities()` closes the same hole one level down for view SHAPES. The count is printed as
    'N of N views' so that coverage is an asserted fact on every run rather than an assumption.

    WHICH CARDS, per view, because the question differs:
      the generated view  audited as BUILT + preserved live-only — what a real run would SHIP, which
                          is the thing this repo controls and can fix.
      every other view    audited as it is LIVE. This repo does not build them (`smol-telemetry`
                          comes from ~/Projects/ha), but it very much removes the entities they
                          wire, so a row it kills is its own doing and must be visible here.

    Sources are tagged 'built' / 'live-only' / 'view:<path>' and the tag survives into the report,
    because the remediation differs: fix the scaffold, retire a superseded card, or go unwire a card
    in another repo. An undifferentiated list would send someone to edit a file that does not
    contain the card.

    Each `audited` row is (label, how, entity count, IS ON THE DASHBOARD). That last flag exists so
    the coverage line counts real views only: with no Control Room yet the built view is audited too,
    and folding it into the total printed the memorable nonsense 'VIEWS AUDITED · 2 of 1'."""
    sources, audited = [], []
    for i, v in enumerate(cfg.get("views") or []):
        label = v.get("path") or v.get("title") or f"#{i}"
        if prev is not None and (v is prev or v.get("path") == VIEW_PATH):
            b = referenced_entities(view["cards"]); x = referenced_entities(list(extras))
            sources += [("built", b), ("live-only", x)]
            audited.append((label, "built + preserved live-only (generated here)",
                            len(set(b) | set(x)), True))
        else:
            r = view_entities(v)
            sources.append((f"view:{label}", r))
            audited.append((label, "live cards (not generated by this repo)", len(r), True))
    if prev is None:
        # No Control Room on this dashboard yet, so the built view is on no view list to enumerate.
        # It is still what a real run would ship, and it used to be audited by an early `return 0`
        # that printed nothing and exited CLEAN — a dashboard-wide audit that skips the audit.
        b = referenced_entities(view["cards"])
        sources.append(("built", b))
        audited.append((VIEW_PATH, "built — a real run would ADD this view", len(b), False))
    # Coverage is checked, not asserted in prose, and checked as EQUALITY: one audited row per view
    # on the dashboard, no more and no fewer. `>=` would have been satisfied by auditing one view
    # twice, which is the sort of accounting that let #340 read as complete for two releases.
    n = len(cfg.get("views") or [])
    assert sum(1 for a in audited if a[3]) == n, \
        f"a view escaped the audit: {sum(1 for a in audited if a[3])} audited of {n}"
    return sources, audited


def audit_views(cfg, view, prev, extras, st):
    """#340's contract, unchanged: (dead, audited). The walk itself moved to `_audit_sources`
    so #356's UNCOVERED could ask the inverse question of the SAME walk — see `wired_entities`."""
    sources, audited = _audit_sources(cfg, view, prev, extras)
    return _dead(sources, st), audited


def wired_by_source(cfg, view, prev, extras):
    """#356 — {source_tag: {entity, …}} for every card on the dashboard. Union it for 'wired'.

    Deliberately built from `_audit_sources`, the same walk `audit_views` uses, rather than by a
    second traversal. The rule this file keeps re-learning is that a second enumeration of one
    fact drifts from the first: #340 was a confident answer about a subset, and #328 was a tag
    list that quietly stopped describing the tags. UNCOVERED is the inverse of DEAD ROWS and it
    must be asked against identical evidence, or the two can disagree about what is on the glass.

    Kept PER SOURCE rather than pre-unioned because the two questions need different grain. The
    dashboard-wide union answers "is this board anywhere at all", which is the invariant worth an
    exit code. The per-view breakdown answers "which view is thin", which is what #356 was actually
    about — `smol-telemetry` wiring a hardcoded 7/8/9 while the fleet moved on. The union alone
    reports 0 for that, correctly and uselessly, because `smol-control` covers every node."""
    sources, _ = _audit_sources(cfg, view, prev, extras)
    out = {}
    for tag, d in sources:
        out.setdefault(tag, set()).update(d)
    return out


def nodes_covered_by(entities, nodes):
    """How many of `nodes` have at least one entity in `entities`. Pure; see uncovered_nodes."""
    entities = set(entities)
    return sum(1 for m in nodes or ()
               if (set(m.get("own") or []) | {e for e in (m.get("fw") or {}).values() if e})
               & entities)


def uncovered_nodes(nodes, wired):
    """#356 — LIVE fleet members that no card anywhere on the dashboard wires. Returns {id: meta}.

    THE INVERSE OF DEAD ROWS, and it needs its own question because neither existing check can
    reach it. A dead row is a CARD WIRED TO NO NODE; this is a NODE WIRED TO NO CARD. `_dead`
    starts from the cards and asks what is missing from HA, so a board with no card contributes
    nothing to walk and is invisible by construction — the audit's coverage line can honestly read
    'DEAD ROWS · 0' and '2 of 2 views' while a live board appears nowhere on the glass.

    That is the observed defect, not a hypothetical: `smol-telemetry` builds its tiles from a
    hardcoded id list (7/8/9), so when the fleet moved on, live boards simply had no row and
    nothing said so for weeks. #340 made every view visible to the audit; this makes every live
    NODE visible to it.

    DORMANT NODES ARE NOT A FINDING. A retired board with no tile is the dashboard being correct,
    and reporting it would make this check cry wolf on exactly the fleet churn it should tolerate.
    Liveness comes from `discover_fleet`'s heartbeat rule (`meta['on']`), which is deliberately the
    same rule the dashboard paints green with — so a node this reports as uncovered is never one
    the glass shows as present, and vice versa.

    TAKES THE CALLER'S LIVE LIST — it does NOT re-derive liveness, and that is the whole of the
    contract. `main()` builds `nodes` from `live`, which is `meta['on']` PLUS every peer in the
    current crown's roster PLUS the crown itself by definition, with a "nothing live → show
    everything" fallback. Re-testing `meta['on']` here would quietly disagree with that: a C6 watch
    the crown is hearing at −35 dBm has no hand-written heartbeat sensor, so raw `on` reads False
    for it — the exact wrong-in-both-directions failure #312 removed from `discover_fleet`. One
    definition of live, owned by the caller, and this asks only "is it on the glass".

    Pure, and separate from the I/O, so the offline test can prove BOTH directions without an HA
    instance — the same reason `scrub_foreign` is pure in the ha repo's deploy tool. A check whose
    finding path never runs in a test is indistinguishable from one that cannot find anything."""
    wired = set(wired)
    out = {}
    for meta in nodes or ():
        ents = set(meta.get("own") or []) | {e for e in (meta.get("fw") or {}).values() if e}
        if not (ents & wired):
            out[meta["id"]] = meta
    return dict(sorted(out.items()))


def report_check(cfg, view, prev, extras, retired, retiring, st, nodes=None):
    """--check output. Exit code: 1 live-only drift · 3 dead rows · 5 uncovered nodes · 0 clean.

    Precedence when several fire: 1, then 3, then 5. Live-only is the most structural failure — a
    card the repo cannot rebuild at all outranks a card it can rebuild but which points somewhere
    dead, and both outrank a node the dashboard simply does not mention. The first two say the
    dashboard is WRONG; the third says it is INCOMPLETE, which is real but never the thing to fix
    first. Every section always prints, so the exit code chooses your first action without hiding
    the rest.

    #356 added 5 rather than folding uncovered nodes into 1 or 3, because the remediation is
    somewhere else entirely: live-only means edit the scaffold, dead rows means repoint a card,
    uncovered means a view (often one this repo does not build) never enumerated the fleet at all.
    A shared code would send someone to the wrong file. `tools/ha_deploy.sh` learned this code in
    the same change — its `case` had a `*)` arm reading "check could not run", and its own comment
    warns that "mislabelling a real finding as 'couldn't check' is the worse direction of the two".

    SCOPE, and #340 changed exactly one thing about it. LIVE-ONLY / RETIRED / RETIRING are about
    the ONE view this repo generates — they compare a scaffold against its own output, and no other
    view has a scaffold to compare to. DEAD ROWS is DASHBOARD-WIDE: it asks whether a card is wired
    to something HA does not have, which is a question every view can fail and which this repo's
    own deploys are what make it fail. Deliberately still ONE `DEAD ROWS · N` line rather than a
    per-view section, because `ha_deploy.sh push` reads that count out of this output by regex to
    decide whether a deploy broke a card. A second section it does not grep would have re-created
    #340 inside the consumer: a confident answer about a subset."""
    dead, audited = audit_views(cfg, view, prev, extras, st)   # #340: EVERY view, not just ours
    by_src = wired_by_source(cfg, view, prev, extras)          # same walk, inverse question
    wired = {e for ents in by_src.values() for e in ents}
    uncovered = uncovered_nodes(nodes or (), wired)            # #356: EVERY live node, too
    # Coverage first, and as a list. "DEAD ROWS · 0" is only worth reading if you can see what was
    # looked at, and for two releases the honest rendering of that line was "0, in one of two views".
    on_dash = sum(1 for a in audited if a[3])
    print(f"\nVIEWS AUDITED · {on_dash} of {len(cfg.get('views') or [])} view(s) on '{DASH}'"
          f" — adding a view enrolls it here automatically (#340)")
    for label, how, n, real in audited:
        print(f"    {'-' if real else '+'} {label:<26} {n:>3} wired "
              f"entit{'y ' if n == 1 else 'ies'} · {how}")
    if not prev:
        print(f"\ndashboard '{DASH}' has no view with path '{VIEW_PATH}' yet — nothing to drift "
              f"from; a real run would create it. DEAD ROWS below still applies: the other views on "
              f"this dashboard are real, and so is the view a real run would ship.")
    else:
        print(f"\nview '{VIEW_PATH}' · index {cfg['views'].index(prev)} of {len(cfg['views'])} views"
              f" · live cards {len(prev.get('cards', []))} · built from scaffold {len(view['cards'])}")

    # RETIRED first, and never fatal: deleting the box of a node that has left the fleet is the
    # generator working correctly. It is printed because the identity rules have mis-keyed a LIVE
    # box before (span-derived keys changed when the fleet grew), and a wrongly-retired box is
    # only visible in the moment before a real run deletes it.
    if retired:
        print(f"\nRETIRED · {len(retired)} generator-owned node box(es) a real run would DELETE")
        print("  (expected when a node leaves the fleet — check none of these is a live node)")
        for c in retired:
            print(f"    - {_ident(c)}")

    # Deliberate one-off deletions. Never fatal: this is a decision already taken, listed in
    # RETIRE_LIVE with a reason. Printed so the deletion is announced before it happens and so a
    # stale entry is visible rather than silently armed.
    if retiring:
        print(f"\nRETIRING · {len(retiring)} card(s) listed in RETIRE_LIVE — a real run DELETES these")
        for c in retiring:
            print(f"    - {_ident(c)}")
        print("    → once a real run has removed them, delete their RETIRE_LIVE entries.")

    if extras:
        print(f"\nLIVE-ONLY · {len(extras)} card(s) exist live that smol-control-scaffold.yaml does "
              f"NOT define.")
        print("  They survive only because the save merges. Nothing rebuilds them if HA is rebuilt,")
        print("  and one regression in that merge deletes them (it already happened once).")
        for c in extras:
            span = (c.get("view_layout") or {}).get("grid-column") or "-"
            print(f"    - {_ident(c)}")
            print(f"        span={span} · {_excerpt(c)}")
        # #333: the advice used to stop at "copy each card into the scaffold", unconditionally.
        # That is the right DEFAULT and it was exactly wrong twice on 2026-08-01: both live-only
        # cards were SUPERSEDED, and back-porting one of them would have reverted JP's own solar
        # mapping. This check can tell you two things differ; it cannot tell you which side is
        # right — so it must not phrase a guess as an instruction. The DEAD ROWS section below now
        # supplies the missing fact, which is why these two sections are cross-referenced.
        print("\n  FIX (default): copy each card into ha/dashboard/smol-control-scaffold.yaml, then")
        print("       re-run this check until LIVE-ONLY is 0.")
        print("  BUT CHECK DEAD ROWS FIRST: a live-only card is only DRIFT if the repo is the stale")
        print("       side. If one of these appears under DEAD ROWS, its rows point at entities HA")
        print("       does not have — that is a SUPERSEDED card, not a card to back-port, and the")
        print("       action is RETIRE_LIVE. Back-porting it re-adds a card wired to nothing and can")
        print("       revert whatever replaced it.")
    else:
        print(f"\nLIVE-ONLY · 0 — the scaffold reproduces every card on '{DASH}'.")

    if dead:
        print(f"\nDEAD ROWS · {len(dead)} entit{'y' if len(dead)==1 else 'ies'} wired to a card "
              f"but ABSENT from HA — across all {on_dash} view(s) on '{DASH}'.")
        print("  These render as 'Entity not found' / unavailable — a control that looks broken")
        print("  rather than one that is simply not offered. A card can be perfectly reproducible")
        print("  and still be wired to nothing, which is why this is not the LIVE-ONLY count.")
        for e, (kind, idents, src) in dead.items():
            why = ("no such entity" if kind == "absent"
                   else "entity-registry ORPHAN — exists but nothing provides it (restored)")
            where = "+".join(sorted(src))
            print(f"    - {e}  [{kind}] {why}")
            print(f"        on: {', '.join(sorted(idents))}   ({where})")
        print("\n  FIX: repoint the row, gate it on the entity existing, or drop the card.")
        print("       An orphan usually means the card outlived its integration — drop the card,")
        print("       and clear the husk in HA so it stops looking like a real entity.")
        # #333: name the source, because it decides the action.
        if any("live-only" in src for _, _, src in dead.values()):
            print("\n  ⚠ (live-only) above means the dead row sits in a card the scaffold does NOT")
            print("    define. Those two facts together are decisive: a card the repo cannot rebuild,")
            print("    wired to entities HA does not have, is SUPERSEDED — retire it via RETIRE_LIVE")
            print("    rather than back-porting it. Do not follow LIVE-ONLY's default for these.")
        if any("built" in src for _, _, src in dead.values()):
            print("\n  (built) means the row is in a card THIS SCRIPT generates or the scaffold")
            print("    defines — fix it here in the repo; a real run will keep re-shipping it.")
        # #340 — a third source, and its fix is NOT in this repo. Say so plainly rather than let
        # someone hunt the scaffold for a card the scaffold has never contained.
        elsewhere = sorted({s for _, _, src in dead.values() for s in src if s.startswith("view:")})
        if elsewhere:
            print(f"\n  ({', '.join(elsewhere)}) means the row is on a view this repo does NOT")
            print("    generate. Nothing here can fix it: find whatever builds that view and unwire")
            print("    the card there. `smol-telemetry` is built from ~/Projects/ha (see #319/#340).")
            print("    ORDER MATTERS: unwire the CARD first, THEN purge the entity-registry husk.")
            print("    Purging first only downgrades 'unavailable' to 'Entity not found' — the row")
            print("    is still on the glass and now nothing in HA explains why.")
    else:
        print(f"\nDEAD ROWS · 0 — every wired entity on all {on_dash} view(s) of '{DASH}' "
              f"exists and is actually provided.")

    # #356 — the inverse question. Printed as one `UNCOVERED · N` line for the same reason DEAD
    # ROWS is: `tools/ha_deploy.sh` greps these headers out of the output, and a per-node section
    # it does not grep would re-create #340 inside the consumer.
    live_n = len(nodes or ())
    if nodes is None:
        print("\nUNCOVERED · not checked (no fleet passed to report_check)")
    elif uncovered:
        print(f"\nUNCOVERED · {len(uncovered)} LIVE node(s) that NO card on '{DASH}' wires "
              f"— of {live_n} live in the fleet.")
        print("  The inverse of DEAD ROWS: not a card pointing at nothing, but a board the")
        print("  dashboard never mentions. Neither of the checks above can see this — they walk")
        print("  the cards, and a node with no card contributes nothing to walk.")
        for nid, meta in uncovered.items():
            print(f"    - id{nid}  {meta.get('name') or '?'}  (fw {meta.get('sw') or '?'})")
        print("\n  FIX: whichever view is meant to carry per-node tiles must ENUMERATE the fleet")
        print("       rather than hardcode ids. `smol-telemetry` is built from ~/Projects/ha and")
        print("       builds its tiles from a fixed id list, which is how this rots (#356): the")
        print("       fleet moves, the list does not, and nothing says so.")
        print("       Deriving the tiles the way this script does — discover_fleet() + sigil_of()")
        print("       — makes both the ids and the names come from the firmware-authored registry,")
        print("       which is the one source that cannot drift from the boards.")
    elif live_n:
        print(f"\nUNCOVERED · 0 — all {live_n} live node(s) are wired by at least one card on "
              f"'{DASH}'.")
    else:
        print("\nUNCOVERED · 0 — no live nodes in the fleet to cover.")

    # PER-SOURCE COVERAGE — informational, and deliberately NOT part of the exit code.
    #
    # UNCOVERED above is the invariant: a live board must appear SOMEWHERE. This is the finer
    # question #356 actually asked — which view is thin. It cannot be a failure, because nothing
    # in this repo states which views are SUPPOSED to carry per-node tiles: `smol-control` is
    # generated per-node by design, while `smol-telemetry` is built in ~/Projects/ha and its
    # intent lives there. Failing on a low number would be this script inventing another repo's
    # requirements. Printing it makes the thinness visible, which is the whole of #356's
    # complaint — "a dead-row audit cannot see this by construction".
    if nodes:
        print(f"\n  per-source node coverage (informational — of {live_n} live node(s)):")
        for tag in sorted(by_src):
            print(f"    {tag:<26} covers {nodes_covered_by(by_src[tag], nodes):>2}")

    return 1 if extras else (3 if dead else (5 if uncovered else 0))


def roster_orphans(roster, fleet):
    """#425 — crown-roster peers that enumeration never produced. Returns {crown_id: [node_id…]}.

    THE TOOL DETECTING A DEFECT ABOUT ITSELF, which is the only kind of check that survives its
    author's assumptions. Every other audit here starts from the registry: `report_dead_rows` walks
    cards, `uncovered_nodes` walks the fleet. All of them are downstream of enumeration, so a board
    enumeration never produced is invisible to all of them at once — #421's `UNCOVERED · 0 — all 5
    live node(s)` was TRUE and MISLEADING for exactly that reason, because 5 was the whole fleet it
    could see and id176 was not in it.

    The crown's roster is INDEPENDENT evidence: it comes off the broker (`smol/<crown>/peers`),
    authored by the firmware, and it knows a board is on the mesh whatever the HA device registry
    happens to say. So a peer id with no fleet entry is not an opinion — it is a board the mesh is
    talking to and this script cannot see. That closes the first link of `enumerate → cover → wire`,
    the one nothing was watching.

    Pure, so the offline test can prove both directions without a broker."""
    out={}
    for cid,r in (roster or {}).items():
        missing=[pid for pid in sorted((r or {}).get("peers") or {}) if pid not in (fleet or {})]
        if missing: out[cid]=missing
    return out


def report_unrepresented(cfg, fleet, live, pending_view=None):
    """#356: the INVERSE of #340's dead-row check — a live fleet member with NO CARD ANYWHERE.

    #340 made `--check` catch *a card wired to no node*. Nothing asked the opposite question, and
    that asymmetry is why `smol-telemetry` drifted to covering **2 of 8** members while the fleet
    quadrupled: every new target joined a dashboard that structurally could not show it, silently,
    and it took re-reading a months-old issue to notice.

    Deliberately READ-ONLY and deliberately ACROSS EVERY VIEW. This module generates exactly one
    view (`VIEW_PATH`) and that single-view invariant exists because two writers to one dashboard
    already destroyed rows (#340). Reporting on a view is not writing to it, so this can answer the
    fleet-wide question without acquiring the ownership that caused the incident. It names the view
    that would have to change; it does not change it.

    A node counts as represented if any view mentions it in either entity shape the fleet uses:
    `smol_<id>_<metric>` (telemetry mirrors) or `smol<id>_<suffix>` (the per-node Update unique_id).
    The trailing separator is load-bearing — without it `smol_5` matches `smol_50_ota_death` and the
    check would report full coverage for a node that has none, which is the exact failure mode of
    the thing it is checking.
    """
    views = cfg.get("views", []) or []
    pending = json.dumps(pending_view) if pending_view else ""
    rows = []
    for nid in sorted(fleet):
        pat = re.compile(r"smol_%d[_\"]|smol%d[_\"]" % (nid, nid))
        where = [v.get("path") or v.get("title") or "<untitled>"
                 for v in views if pat.search(json.dumps(v))]
        # A node absent from the LIVE dashboard but present in the view this run is about to write
        # is not a gap — it is a node that joined since the last deploy, and saving fixes it. Without
        # this distinction the check fires every time the fleet grows, and a checker that cries wolf
        # on normal events is one people learn to scroll past. The gap worth naming is the node that
        # NO view carries and that THIS RUN WILL NOT ADD.
        rows.append((nid, fleet[nid], where, bool(pending and pat.search(pending))))
    missing = [(i, m) for i, m, w, fix in rows if not w and not fix]
    print("  view coverage (#356 — a live member with no card is as wrong as a card with no node):")
    for nid, m, where, fix in rows:
        state = "live" if nid in live else "dormant"
        mark = "  " if (where or fix) else "!!"
        if where:
            note = " · ".join(where)
        elif fix:
            note = f"(absent from the live dashboard; THIS RUN adds it to {VIEW_PATH})"
        else:
            note = "NO VIEW REFERENCES THIS NODE"
        print(f"    {mark} id{nid:<4} {str(m.get('sigil') or ''):<22} {state:<8} {note}")
    if missing:
        live_missing = [i for i, _ in missing if i in live]
        print(f"  !! {len(missing)} fleet member(s) appear on NO view"
              f"{f' — {len(live_missing)} of them LIVE on the mesh right now' if live_missing else ''}.")
        print("     A node the fleet can hear and the dashboard cannot show is invisible by")
        print("     construction, not by accident of state. See #356.")
    return len(missing)


def report_fleet(nodes, dormant, roster, rejected=(), fleet=None):
    print("  fleet (HA device registry, firmware-authored):")
    for n in nodes:
        b = n.get("bond"); bond = f" · bond {b['rssi']} dBm (age {b['age']}s)" if b else ""
        print(f"    {'♛' if n['gate'] else '·'} {n['name']:<22} id{n['id']:<4} {'live':<5}"
              f" sw={n.get('sw') or '—':<12}{bond}")
    for n in dormant:
        print(f"    ⚫ {n['name']:<22} id{n['id']:<4} {'dormant':<5} sw={n.get('sw') or '—'}")
    if roster:
        for cid, r in sorted(roster.items()):
            print(f"  roster · crown id{cid} ch{r['ch']} → {sorted(r['peers'])}")

    # #425 — REJECTED CANDIDATES. The defect was never really the regex; it was that a candidate
    # could be dropped in SILENCE. One line here would have caught the C5 on provisioning day.
    if rejected:
        print(f"  registry candidates NOT enumerated ({len(rejected)}):")
        for r in rejected:
            print(f"    · {str(r['ident']):<16} model={r['model']!r:<26} {r['why']}")

    # #425 — ROSTER CROSS-CHECK. Independent of the registry, so it can see what enumeration
    # cannot. This is the arm that would have caught id176.
    orphans = roster_orphans(roster, fleet if fleet is not None else {n["id"]: n for n in nodes})
    if orphans:
        total = sum(len(v) for v in orphans.values())
        print(f"  ⚠ ROSTER ORPHANS · {total} peer(s) the crown is talking to that enumeration "
              f"did NOT produce:")
        for cid, ids in sorted(orphans.items()):
            print(f"    · crown id{cid} lists {ids} — no device-registry entry resolved these")
        print("    These boards are on the mesh and invisible to every check downstream of")
        print("    enumeration (dead rows, UNCOVERED). Fix the registry entry or the identifier")
        print("    spelling; see #425.")


if __name__=="__main__":
    # The exit code is the contract a hook or CI holds: 0 in sync · 1 live-only drift · 2 broken.
    # `asyncio.run(main())` used to discard it, so even "SAVE FAILED" exited 0.
    #
    # Crashes must NOT land on 1. An unhandled exception exits 1 by default, and a WS handshake
    # timeout (seen once while building this) would then be indistinguishable from "drift found"
    # — a flaky network would read as a dashboard problem and send someone hunting a phantom.
    # 1 means live-only drift and nothing else; every other failure is 2.
    try:
        sys.exit(asyncio.run(main()) or 0)
    except KeyboardInterrupt:
        sys.exit(130)
    except Exception:
        import traceback; traceback.print_exc()
        sys.exit(2)
