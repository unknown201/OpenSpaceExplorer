# KSP2 side-by-side gap report

Date: 2026-11-07. OSE build: ose.jfly.dev at `6820f49`. KSP2 reference: installed v0.2.2.0 (Steam, AI-House).

This report compares what a player sees and feels in the two games, scene by scene. It complements the
source-level [feature gap analysis](ksp2-feature-gap-analysis.md), the [physics checklist](PHYSICS-GAPS.md) and the
[UI parity audit](ui-parity-ksp2.md); it does not repeat their rows.

## How the comparison was made

- **OSE:** a headless Chromium (WebGPU) script plays a fresh Sandbox campaign on ose.jfly.dev at 1920x1080:
  main menu, KSC, KSC with the camera moving, VAB, a Tin Can + FL-T200 + LV-T45 stack, pad, a vertical full-throttle
  ascent with the camera orbiting at each altitude mark, in-flight map at 30 km, and the end of the flight. The
  altitude is sampled from `data-ose-altitude` every 0.4 s.
- **KSP2:** Josh's 16 Steam screenshots of the same journey (Oct 25: KSC, VAB, pad, ascent, orbit, map).
  Launching and controlling KSP2 from this session was refused by the computer-use permission prompt (the same as
  on 2026-10-25), and the passive trace recorder in `tools/ksp2-control-capture` needs the BepInEx loader in the
  KSP2 install, which Josh has to approve. **Until then every physics and controls row below is a measured OSE
  number checked against the KSP2 data and first principles, not yet against a KSP2 trace.**
- Images live in `reference/` (git-ignored): `reference/ose-shots/` (OSE captures with `log.txt`),
  `reference/ksp2-shots/` (KSP2), and `reference/side-by-side/*.jpg` (KSP2 left, OSE right; `ksc`, `vab`, `pad`,
  `pad-wide`, `ascent`, `orbit`, `map`).

## Summary

The HUD, VAB layout, launch pad and ascent-altitude visuals are close to KSP2. The largest gaps a player notices are
(1) a coasting rocket keeps almost vacuum speed through the lower atmosphere (unverified: the drag model follows
KSP2's own formula, so this needs a KSP2 trace), (2) the KSC has no trees and a different
coastline, (3) the in-flight map opens on the whole Kerbin system instead of the vessel, and (4) the flight camera
starts far from the craft. Physics and control feel cannot be closed with proof until KSP2 traces are recorded.

## Gaps

Owner column: who should close it. "Report" means the area belongs to another thread or to Josh's GPT agent and is
listed here only so it is not lost.

### Physics

| ID | Gap | KSP2 | OSE (measured) | Evidence | Owner |
|---|---|---|---|---|---|
| SBS-P1 | **Closed: matches KSP2.** Drag on a coasting/falling craft looked low | KSP2 run 3 of the identical craft: apoapsis 127,114 m, 1,323 m/s falling through 8.5 km | OSE: apoapsis 126,723 m (-0.3%), 1,350 m/s at 8.5 km (+2.0%). See T1/T2 below | `reference/ksp2-run3/`, `reference/ksp2-run1/ose-trace.csv` | none |
| SBS-P2 | No KSP2 trace exists for any flight, so ascent, SAS, wheel and gimbal feel are unproven | `tools/ksp2-control-capture` records time, inputs, attitude, rates, mass | `tools/compare_control_traces.py` is ready but has nothing to compare | `tools/ksp2-control-capture/README.md` | **done**: KSP2 traces exist for every physics row (runs 1-19, `tools/ksp2-parity-pilot`) |
| SBS-P3 | Pad 01 stands 6 m higher | Craft sits at 111.9 m above sea level | 118.1 m | ascent traces | planets thread: **done** in PR 40 (a craft on pad 1 reads 111.9 m, as in KSP2) |

### Physics shortcuts audit (2026-11-28)

Josh asked why aerodynamics keeps needing fixes. In flight, OSE computes airflow forces part by part with KSP2's
own model (drag cubes, lifting surfaces, control surfaces, occlusion, heating), and those match KSP2's traces
(T2, T10, T11). The repeated failures came from places where the sim stands in a figure or a script for that
general physics. This is the list from a sweep of `crates/ose-sim` for fitted constants, "our own figures"
and scripted rates. **Active** means real crafts in the game take that path.

| ID | Where | Shortcut | What KSP2 does | Status / plan |
|---|---|---|---|---|
| SC-1 | `flight::ground_pitch` | Planes on the runway pitched at the stock jet's fitted rate (0.51 rad/s^2 x q) | A rigid body on sprung wheel colliders | **Replaced**: PR #224 (moments about the mains), PR #225 (wheel springs). Editor planes match KSP2's take-offs; stock jet 1.12 s vs 0.96 s |
| SC-2 | `flight.rs` landed branch, `wheels.rs` | **Active.** A landed craft is not a rigid body. A plane rolls along a heading (`Drive`), a rocket stands kinematically, and lift-off is a test of "thrust + lift beats gravity" | PhysX rigid bodies, wheel colliders and part colliders throughout | The root of most runway gaps. Making landed crafts the same rigid body as in flight, standing on their wheel and part contacts, is the real fix: a large change, done in steps behind the existing KSP2 taxi, landing-leg and slope tests |
| SC-3 | `flight::GROUND_YAW_HOLD_S` (0.25 s) | **Active.** On the runway, SAS damps yaw with a fixed time constant, limited by the reaction wheels' and rudders' reach | SAS's PID drives the rudder and wheel steering | Goes with SC-2: route SAS through the surfaces and steering as in flight |
| SC-4 | `flight::SLOPE_SETTLE_RAD_S` (1 rad/s), `surface::SLOPE_TOPPLE_RAD_S` (0.3 rad/s) | **Active.** A craft standing on a slope turns flush, or topples, at fixed rates | Gravity and contact torques on the rigid body | Goes with SC-2; the T15 slope runs (`run-slope.ps1`) are the check |
| SC-5 | `structure::SUSPENSION_DECEL` (30 m/s^2) | **Active.** Legs and wheels absorb a hard landing as a fixed 3 g over their travel | The suspension springs and dampers (`Module_WheelSuspension`) | Use the wheel springs from #225 (sag-sized, damped) for touchdown loads; check against the T15 legs and `drops` runs |
| SC-6 | `collide::RESTITUTION` 0.2, `collide::FRICTION` 0.5 | **Active.** Part-to-part contacts | PhysX materials per collider (`PhysicMaterial`, combine modes) | Read the stock physic materials from the decompile or the pilot and use them |
| SC-7 | `structure::FAIRING_CD_FRONT/SIDE` (0.3 / 0.6) | **Active** for fairing shells only | Fairing drag cubes (procedural cube averaged with the default, as already ported for its heating) | Use the shell's cube as the drag model does for every other part |
| SC-8 | `flight::CRASH_SPEED_MPS` (12 m/s) | **Active** for a part with no crash tolerance | Each part's `crashTolerance` | Check that every catalog part has one; then remove the fallback |
| SC-9 | `structure::THRUST_LAG_S` (0.4 s) | Inactive in play: only legacy stage-only callers; the fuel-resolved path applies thrust the same tick | Thrust through the engine module, no lag beyond spool-up | Delete with the legacy callers |
| SC-10 | `flight::MAX_TURN_RATE`, `ROLL_RATE_RAD_S`, `DEFAULT_CD` | Inactive in play: the attitude and drag fallbacks for a vessel without a structure (tests, Kerbals) | n/a | Leave; never reached by a craft with parts |
| SC-11 | `collide::DECK_NEAR_GROUND_M`, `lib::NEAR_GROUND_M` (200 m), `flight::WALK_OFF_M`, `surface` rest heights | Gating figures for which pieces collide and when a Kerbal falls | n/a: engine scheduling, not forces | Keep; they decide what is simulated, not how |

### Visual fidelity

| ID | Gap | KSP2 | OSE | Evidence | Owner |
|---|---|---|---|---|---|
| SBS-V1 | KSC campus has no trees or shrubs | Dense tree lines along the rivers and around the pad ring | Bare, evenly lit green ground | `side-by-side/ksc.jpg` | planets/3D world threads: **done** in PRs 38 and 47 (tree lines and groves) |
| SBS-V2 | KSC geography differs: no ocean behind the campus, mountains where KSP2 has the coast | The campus sits on a peninsula with open ocean behind the VAB | Inland lakes and a mountain range on the horizon | `side-by-side/ksc.jpg` | **still open** (planets/3D world threads): the coast got KSP2's beaches (PR 46) and the trees are in (local build 2026-11-08, `side-by-side/ksc-2026-11-08.jpg` after 60 s of streaming), but behind the campus OSE still shows green land to the horizon where KSP2 shows open ocean |
| SBS-V3 | A bright yellow rectangle floats on the river while the KSC camera moves | Water shows sun glints, no hard-edged quad | Sharp-edged yellow streak on the river, visible in the moving-camera frame | `ose-shots/02b-ksc-camera-moving.png` (left of centre, on the river) | 3D world thread: **done** in PR 34 |
| SBS-V4 | KSC ground is flat-lit with no ambient occlusion or contact shadows | Buildings and trees cast soft shadows, ground has colour variation | Uniform albedo, buildings float visually | `side-by-side/ksc.jpg` | 3D world thread: **done** in PR 34 (ambient occlusion) |
| SBS-V5 | Exhaust plume and launch smoke | Volumetric smoke, bright plume | Present and comparable at liftoff; particles not audited here | `ose-shots/07-liftoff.png` | **Report for Josh** (GPT agent owns particles/effects) |

### Camera, input and controls

| ID | Gap | KSP2 | OSE | Evidence | Owner |
|---|---|---|---|---|---|
| SBS-C1 | The flight camera starts far from the craft on the pad | Camera starts a few craft-lengths behind the vessel, which fills a good part of the screen | Camera frames the whole pad structure; a 3-part rocket is about 20 px tall at 1080p | `side-by-side/pad.jpg` | **done** in PR 33 (KSP2 BasicCameraRigSolution distance) |
| SBS-C2 | The in-flight map opens at system scale | M opens on the active vessel: Kerbin fills the view with the trajectory and AP/PE markers on it | Opens on the full Kerbin system (Mun and Minmus orbits); Kerbin and the trajectory are a few pixels in the centre | `side-by-side/map.jpg` | **done** in PR 35 (opens on the vessel and its trajectory) |
| SBS-C3 | VAB camera starts far from a small craft | Craft centred and filling the hall's lower third | Craft small at the right edge of the hall | `side-by-side/vab.jpg` | UI/VAB thread: **done** in PR 32 (`8874924`) |
| SBS-C4 | Input latency and control response not measured against KSP2 | Needs a trace | Needs a trace | n/a | **done**: T36 (key to send 1-2 ms; response 0.1-0.18 s vs KSP2 0.12 s) |

### Features

| ID | Gap | KSP2 | OSE | Evidence | Owner |
|---|---|---|---|---|---|
| SBS-F1 | Losing the vessel ends the flight with no way back | The crash report offers Revert to Launch / Revert to VAB as well as returning to the KSC | "The vessel was lost" report with only Continue, which goes to the Tracking Station; the revert points still exist (Esc menu) but are not offered | `ose-shots/12-map.png` | **done** in PR 36 (Revert to Launch / VAB on the loss report) |
| SBS-F2 | Debris and the crash are not seen | The camera stays in flight on the wreck and debris | The view leaves flight as soon as the vessel is lost | `ose-shots/12-map.png` | **done** in PR 36 (camera stays on the crash site) |

### UI and flow rules (sweep 2026-11-25)

Found by diffing KSP2's English UI text (`assets/web/loc/en.json`) against OSE's code, then reading the decompiled
rule behind each unmatched string (`reference/ksp2/Assembly-CSharp`) and the serialized VAB config
(`oab_assets_all.bundle`, dumped read-only to `reference/parity-hunt/` on AI-House).

| ID | Gap | KSP2 | OSE before | Owner |
|---|---|---|---|---|
| SBS-U1 | Throttle and staging during time warp | On rails warp (`IsWarping && !IsPhysicsTimeWarp`; physics warp is 2-4x in the air or rolling on the ground) Shift/Ctrl, Z and the HUD throttle are locked with "Throttle is locked while Time Warp is over 1x." (passive, at most every 0.5 s); X stops the warp and leaves the throttle; Space is refused with "That action cannot be performed while you are time warping" (`FlightInputHandler.OnThrottleDelta/OnThrottleMax/OnThrottleCutoff/OnStage`) | Throttle and staging worked at any warp; a throttle key only cancelled an automatic warp-to | **fixed** in this sweep's PR (`interaction::rails_warp`) |
| SBS-U2 | EVA during time warp | The crew portraits' EVA button is disabled at any warp rate or while paused, tooltip "EVA is disabled because time warp is not 1x." (`IVAPortraits.UpdateEVAEnabled`) | EVA at any warp | **fixed** (client refuses with KSP2's text; the server refuses `GoEva` above 1x) |
| SBS-U3 | Warp limit notices | Raising warp past the height/physics cap: "Time warp limited due to proximity to celestial body"; a running warp pulled down: "Approaching {body}, lowering time warp to {x}x for safety!" (`TimeWarp`, `NotificationEvents`) | Only a tooltip on the warp control | **fixed** (toasts in flight when the cap, not another player, holds the rate) |
| SBS-U4 | Engineer's report checks and wording | 13 serialized checkers: no command part, VAB size, colony resources, TWR < 1 of the first engine stage, an engine without fuel (Critical); crewed pod without parachute, listed pods without heat shield, heat engine without radiator, docking port or landing gear/leg without RCS, Founder's Module without crew, no antenna on any vessel, EC users without a producer, EC users without a battery (Minimal); most severe first | Invented checks with own wording ("No engines", antenna only for probes, no heat shield, RCS or charge-producer checks) | **fixed**: the 10 checks OSE has data for, with KSP2's text and severity; size, colony resources, radiator (no engine heat curves in the catalog) and Founder's Module are open |
| SBS-U5 | Launching without a command part | Asks "Your vehicle will not be controllable without a command module. Do you want to launch anyway?" (`ObjectAssemblyBuilder.IsClearedForLaunch`) | Launched silently | **fixed** |
| SBS-U6 | Tracking Station recover | Asks "Do you really wish to recover {name}?" (`MapUISelectableEntry.PopRecoverConfirmationDialog`); Destroy has the same dialog | Recovered on the first click; no Destroy | **fixed**: Recover asks first; Destroy (your own vessel, nobody flying it, protocol 84 `DestroyVessel`) asks "Do you really wish to destroy {name}?" |
| SBS-U7 | Leaving a flight in a dangerous state | Esc menu to KSC/R&D/Mission Control/Training: "Vessel Destruction Warning ... This vessel will be destroyed if you leave this flight" when the vessel is not pre-launch or at rest and is below max(atmosphere, highest terrain) (`ViewController.CanObserverLeaveTheActiveVessel`) | The shared server keeps simulating the vessel | Deliberate OSE difference (Josh, 2026-11-25: "Keep it flying"): the shared server keeps flying a vessel you leave, so there is no warning and nothing is destroyed |
| SBS-U8 | Mission tracking | Track/Untrack per mission in Mission Control, any number, hidden for completed ones (`MissionControlMenuController.ToggleTrackMission`) | The tracker lists every accepted mission | **fixed**: Track/Untrack Mission in the briefing for an accepted, unfinished mission; a new one starts tracked; the choice is kept per campaign in the browser |
| SBS-U9 | Burn timer delete | The burn timer's "Delete All Maneuvers" button removes the active node and every node after it (all of them for the first) (`ManeuverProvider.DeleteActiveNode`) | Only the map's per-node delete | Fixed (#214, maneuver planner thread) |
| SBS-U10 | EVA blocked by an obstacle | EVA disabled with "EVA is disabled due to an obstacle." when a 0.25 m capsule below the hatch hits something that is not the part (`IVAPortraitEVAObstacleDetector`) | Not checked | **fixed** (#215, protocol 85): capsule from the top of the first ladder (else airlock) trigger, against other parts' hulls, other vessels and terrain/sea floor (not water); portrait EVA button disabled with KSP2's text, `GoEva` refused |
| SBS-U11 | Engineer's report statistics | "Assembly Statistics": total and dry mass, parts, Thrust/Weight, height, width, length | Parts, dry mass and stages in the side panel | open, minor |
| SBS-U12 | Flight report | `FlightReportUIManager` with `TravelLogManager`: a random success or failure status (`SuccessStatus1-12` green, `FailureStatus1-12` red, "Flight in progress"), the crew, a log stamped `[hh:mm:ss]` (launched, entered SOI, landed after climbing over 100 m, recovered, destroyed, part crashed, exploded, overheated, joint broken), and seven records: mission time, highest altitude above the surface, highest speed over land (below 25 m), highest speed overall, ground distance, total distance and highest g-force, refreshed every 0.9 s while open | A fixed "Flight report" with highest altitude, fastest speed and bodies visited | Fixed (round 2): statuses, crew, vessel-level log and the seven records. Open: the part-level log lines (the server does not report part losses to the client yet). The `travellog` capture (reference\\ksp2-travellog) confirmed the records use the surface speed and the height above the ground, that Vessel launched is logged at the first staging, and 0.995 g on the pad |
| SBS-U13 | G-force gauge | `VesselComponent.geeForce`: inertial velocity change over a 20-sample moving average, less gravity, in g (about 1 g resting on the ground) | Estimated by the client from snapshot velocities | Fixed (round 2): the server works it out each step as KSP2 does and sends it in `FlightReadout.g_force` (protocol 86) |

Checked and already matching: occupied-pad launch prompt, KSC recover prompt, flight notifications (out of fuel,
ablator, recoverable, inactive SOI, lost link and control). Dead keys in KSP2 0.2.2 (not used by its code):
`TimewarpThrottleReset`, `ConfirmRecoverOrLaunchMessage`, `Map/OutOfFuelManeuverNode`.

## What already matches

HUD layout and widgets (navball, altimeter, staging stack, app bar, resources, Kerbal portrait), the VAB part picker
and info card, pad 01 geometry, clouds and terrain colour from 1 km to 25 km, PAIGE hints on first visits, and the
main menu replica. These were checked frame by frame in `reference/side-by-side/`.

## KSP2 trace runs

`tools/ksp2-parity-pilot` is a BepInEx plugin that flies scripted scenarios inside the installed KSP2 through the
game's own hooks (`OAB.ShowOAB` + `OnLaunch` to roll a craft out, `FlightInputHandler` overrides for inputs,
`VesselComponent` telemetry every physics tick) and saves screenshots. It runs only when
`BepInEx/ose-parity/run.txt` exists, and it plays in a copy of a campaign (`OSE Parity`) so Josh's saves are not
touched. Outputs go to `reference/ksp2-run*/` (git-ignored).

**Run 1 and run 3 (2026-11-07), vertical ascent.** Craft: Mk16 + Tin Can + 2x FL-T200 + LV-T45 (Josh's `First.json`
workspace, 4.74 t), SAS on, full throttle, first stage only, no parachute. KSP2 results: burnout at T+30 s, 17.6 km,
1,312 m/s; apoapsis 127.1 km; falling through 8.5 km at 1,323 m/s (Mach 4.5, q = 336 kPa). So KSP2's own drag on
this craft at high Mach is also very low, which supports the sim thread's reading of SBS-P1. Run 3 repeats run 1
after the pilot learned to wait for the loading curtain, so its screenshots (`reference/ksp2-run3/`) are gameplay.

The OSE side runs headless: `cargo run -p ose-bot --example parity_ascent -- craft.json out.csv` imports the same
workspace through `ose-importer`, saves it, rolls it out to the pad and flies the same schedule against a local
server; `--example parity_rotation` does the orbital rotation schedule below.

**Ascent delta (T1/T2), KSP2 run 3 vs OSE.** OSE time zero is the first streamed state after staging, about 0.2 s
later than KSP2's, which accounts for most of the early lead.

| Channel | KSP2 | OSE | Delta |
|---|---|---|---|
| Mass on the pad | 4.742 t | 4.737 t | -0.1% |
| Mass after burnout | 2.742 t | 2.743 t | 0.0% |
| Burn time | 29.3 s | about 29.2 s | -0.3% |
| Altitude / speed at T+10 s | 1,659 m / 324.0 m/s | 1,753 m / 334.2 m/s | +5.7% / +3.1% (time offset) |
| Altitude / speed at T+20 s | 6,979 m / 763.2 m/s | 7,177 m / 775.9 m/s | +2.8% / +1.7% |
| Peak speed | 1,312.8 m/s | 1,310.6 m/s | -0.2% |
| Apoapsis | 127,114 m | 126,723 m | -0.3% |
| Speed falling through 30 km | 1,219.5 m/s | 1,219.0 m/s | 0.0% |
| Speed falling through 8.5 km | 1,323.0 m/s | 1,349.8 m/s | +2.0% |
| Pad altitude (sea level) | 111.9 m | 118.1 m | +6.2 m (SBS-P3) |

**Rotation delta (T5/T7), run 7.** Same craft in a 200 km orbit, SAS off, full input for 1 s on pitch, then yaw,
then roll (4 s apart), then SAS on in stability mode. Run 2 is void: KSP2's input handler consumes an override once
per frame while a frame holds two or three physics ticks, so the held input reached only 64% of the ticks. The pilot
now re-applies held inputs before the handler on every physics tick (`InputHolder`).

| Channel | KSP2 | OSE | Delta |
|---|---|---|---|
| Pitch rate after 1 s of full pitch | 0.469 rad/s | 0.479 rad/s | +2.1% |
| Yaw added by 1 s of full yaw | about 0.47 rad/s | about 0.49 rad/s | about +5% |
| Roll after 1 s of full roll (total rate) | 1.66 rad/s | about 1.74 rad/s | about +5% |
| SAS (stability) stopping a 1.66 rad/s tumble | 0.38 rad/s after 1 s, 0.09 after 2 s, then a 0.03-0.07 rad/s wobble for 10+ s | 0 within 0.5 s | **SAS stops instantly** |

**RCS delta (T17), run 6.** Stock KSS Hub in a 200 km orbit, SAS off, RCS on, translate forward 2 s, right 2 s,
then pitch 1 s (inputs held every tick).

| Channel | KSP2 | OSE | Delta |
|---|---|---|---|
| Craft mass | 28.545 t | 29.505 t | **+0.96 t (+3.4%)** |
| Monopropellant, 2 s forward | 13.73 kg | 13.60 kg | -0.9% |
| Monopropellant, 2 s right | 8.29 kg | 8.12 kg | -2.0% |
| Monopropellant, 1 s RCS pitch | 4.47 kg | 4.40 kg | -1.6% |
| Yaw induced by the right translation | 0.0812 rad/s | 0.0739 rad/s | -9% (heavier craft) |
| Pitch rate after 1 s (RCS + wheels) | 0.273 rad/s | 0.273 rad/s | 0.0% |

**Hop and parachute delta (T2 subsonic, T12), run 4.** Same craft as run 1: 8 s at full throttle, cut, parachute
staged below 2.5 km.

| Channel | KSP2 | OSE | Delta |
|---|---|---|---|
| Apoapsis | 4,217 m | 4,420 m | +4.8% (OSE cut about 0.2 s later, pad 6 m higher) |
| Fastest fall before the canopy | 228.2 m/s at 1,051 m | 230.0 m/s at 1,095 m | +0.8% |
| Canopy slows the craft below 100 m/s at | 680 m | 703 m | +3.4% |
| Descent under the canopy, 100 m / 5 m above ground | 10.16 / 10.10 m/s | 10.10 / 10.04 m/s | -0.6% |
| Air density at the ground | 1.2090 kg/m3 | 1.2072 kg/m3 | -0.15% |

**Staging delta (T4), run 5.** Stock Kerbal K1 straight up, SAS on, full throttle, next stage each time the mass has
stopped falling for 1 s.

| Channel | KSP2 | OSE | Delta |
|---|---|---|---|
| Mass on the pad | 27.112 t | 27.344 t | **+232 kg** |
| Mass at stage-1 burnout | 9.872 t | 10.148 t | **+276 kg** (gone after the decouplers drop: 4.108 vs 4.123 t) |
| Speed at T+5 s / T+40 s | 120.6 / 890.5 m/s | 141.8 / 858.2 m/s | **+17% / -3.7%** (solid booster thrust curve) |
| Stage-1 burnout altitude | 75.9 km | 73.7 km | -2.9% |
| Speed at T+150 s | 1,916 m/s | 1,878 m/s | -2.0% |

**Driving delta (T16), run 8.** Stock Inquisitive Rover on the pad; KSP2 trace `reference/ksp2-run8-rover/`.

| Channel | KSP2 | OSE | Delta |
|---|---|---|---|
| Speed at +1 / +2 / +4 / +7 s of full throttle | 1.8 / 3.3 / 5.9 / 7.8 m/s | 4.1 / 6.7 / 9.0 / 10.0 m/s | **about 2x** |
| Speed after 15 s | 9.8 m/s | 11.9-12.7 m/s (ripples) | **+21-29%** |
| Brakes from about 10 m/s to a stop | about 1.5 s | about 1 s | close |
| Half throttle, full steer, 10 s | 1.2 to 2.5 m/s, yaw up to 1.33 rad/s | 5.4 to 9.0 m/s, heading turns up to 3.2 rad/s | **too fast** |
| Yaw after the steering is released | decays over about 3 s | stops at once | **instant** |

**Heating delta (T11), run 11.** Run 1 craft, straight up to 127 km and back down; hottest part temperature.

| Altitude on the way down | KSP2 speed / hottest part | OSE speed / hottest part |
|---|---|---|
| 30 km | 1,220 m/s / 183 K | 1,219 m/s / 194 K |
| 10 km | 1,324 m/s / 269 K | 1,345 m/s / 273 K |
| 2 km | 1,286 m/s / 359 K | 1,354 m/s / 361 K |
| 0.5 km | 1,269 m/s / 377 K | 1,349 m/s / 379 K |
| Peak during the ascent | 392 K | 389 K |

Holding `Up` the run showed a 6% dense-air drag gap; it was the attitude, not the drag model (run 15 force dump: total
part drag 26.8 kN at Mach 4.8, with KSP2's craft 4.3 degrees off its velocity). `parity_ascent` now holds the pad
attitude fixed in inertial space like KSP2's stability SAS: falling through 10 / 5 / 2 / 0.5 km, KSP2 1,324 / 1,311 /
1,286 / 1,269 m/s, OSE 1,323 / 1,309 / 1,284 / 1,264 m/s.

**Orbital reentry delta (T11), runs reentryorbit 2026-11-14.** Three craft come down from an equatorial 80 x 30 km
Kerbin orbit, SAS retrograde (`tools/ksp2-parity-pilot/run-reentry-orbit.ps1`, `ReentryOrbit.cs`; test
`ksp2_reentry_orbit_parity.rs`). OSE starts where KSP2 passed 71 km (height, speeds, part temperatures) and replays
KSP2's attitude tick by tick, so the two games' SAS is taken out of the comparison.

| Craft | Channel | KSP2 | OSE |
|---|---|---|---|
| Bare Mk1 pod | Speed at 50 / 40 / 30 km | 2,088 / 2,074 / 1,975 m/s | 2,088 / 2,075 / 1,974 m/s |
| | Pod temperature at 50 / 40 / 30 km | 385 / 489 / 694 K | 382 / 487 / 690 K |
| | Burns up (850 K) | 25,362 m, 398.9 s | 25,385 m, 396.3 s |
| Pod over 1.25 m heat shield | Speed at 30 / 20 / 14 / 10 / 5 / 1.5 km | 1,679 / 999 / 456 / 256 / 269 / 250 m/s | 1,679 / 999 / 447 / 255 / 268 / 249 m/s |
| | Shield peak / at 7.7 km | 1,034 / 198 K | 1,034 / 196 K (was 224 K) |
| | Pod peak | 163 K | 164 K |
| Stack (pod, six 1x4 tanks, Swivel; engine first) | Swivel peak | 754 K | 751 K |
| | Shadowed tanks / pod peak | 252 / 212 K | 252 / 212 K (were 145 / 28 K) |
| | Skims back up from | 28,752 m | 28,787 m |

Fixed to match: a part whose outline is 99% or more behind an upstream part is wholly shadowed
(`ThermalOcclusionData.GetShockStats`; `OccludeConvectionAreaMultiplier` read live as 0). OSE left a craft a hair
off its flow about 1% exposed, and that trickle of re-entry heat stopped the shadowed tanks drifting toward the air
temperature as KSP2's do. And the air temperature a part's heat works against is KSP2's thermal job's: the body's temperature curve read
from a 256-point table, nearest point (`FloatCurveStruct`), not the smooth curve. Through Kerbin's cold layer that
table steps 17 K at 9.6 km, so a heat shield cooling there steps past the air temperature and then warms slowly
(198 K at 7.7 km); OSE's smooth curve let it settle onto the air temperature and ride it up (224 K). Below 21.5 km the
shielded pod fell up to 2.5% slower than KSP2's at the same height, with drag, air, Mach and mass all equal tick
by tick (a per-tick force log of the run): KSP2 flies physics in the planet's rotating frame below 20 km over
the highest terrain (`PhysicsSpaceProvider`: `20000 + MaxTerrainHeight`, 21,499 m on Kerbin) and adds no
Coriolis or centrifugal acceleration for it (`InertialFrame.LocalInertialAcceleration` is zero), so a craft
there gains `2 w x v + w x (w x r)` over true motion (about 0.25 m/s2 downward for this pod). Ported
(`flight::rotating_frame_error`, each body's `MaxTerrainHeight` now in `kerbol-system.json`): speed against
height within 0.05% from orbit to the ground.

Free tumble (run `pod free`, SAS off at 70.4 km, every airflow force logged per tick): KSP2's pod keeps tumbling,
up to 8-17 rad/s below 35 km, and burns up near 25 km. On 10,700 of its ticks OSE's drag, body lift and torque for
the same airflow in the pod's frame are KSP2's to the newton, and both apply the same angular drag (angularDrag x q
in atm x 2). The difference was timing: KSP2's spin follows torque(previous pose) / inertia exactly, because
`Module_Drag` sets each part's force in the part's own frame after `RigidbodyBehavior` has already pushed that
tick's forces into PhysX, so every tick flies on the last tick's airflow, turned with the craft. That one-tick lag
feeds a swinging capsule; without it angular drag settled OSE's pod base first by 48 km. Fixed to match
(`Structure::airflow_one_tick_late`; dropped on the ground so a canopy's last pull does not lift a landed craft),
and `Module_Drag`'s air speed is the part's own (its rigidbody's), not the speed at its pressure point. Now OSE's
free pod also keeps tumbling: speed within 0.6% of KSP2's down to 30 km, burns up at 25.8 km against 25.3 km
(test `ksp2_free_tumbling_pod_keeps_tumbling_and_burns_up`; the tumble is chaotic, so it is held to its outcome).

**K1 per-part mass and drag (run 10).** `reference/ksp2-run10-k1-parts/parts.csv` lists every part's dry, resource
and physics mass, PhysicsMode and per-face drag area and Cd. KSP2's vessel mass (27.112 t) leaves out the 12
PhysicsMode None parts (28 kg); the rest of OSE's +232 kg is in other parts. Handed to the sim thread.

Other findings from these runs: OSE ignites a craft's solid boosters by themselves when it is launched straight into
orbit (stock K2 via `LaunchSavedCraft` burns its four SRBs at stage 0 with the throttle at 0). These rows are with
the sim thread.

## Parity checklist (trace-verified)

Status: **verified** = a KSP2 trace and an OSE trace of the same scenario agree within the stated tolerance;
**failing** = they differ beyond it (row links the fix); **not traced** = no KSP2 trace yet. Nothing is verified
until a delta table is attached here. Priority: P0 changes how every flight feels; P1 blocks a whole activity;
P2 completeness.

| # | System | Pri | KSP2 scenario to trace | Compared channels and tolerance | Status |
|---|---|---|---|---|---|
| T1 | Thrust, Isp vs pressure, fuel burn | P0 | Run 1 craft, full throttle from the pad | mass(t), thrust, burn time; burnout altitude/speed within 2% | **verified** (mass flow and burn time within 0.3%, peak speed -0.2%) |
| T2 | Drag and Mach model (surface area, drag cubes) | P0 | Run 1 coast and fall; run 4 hop | speed vs altitude on descent within 5% | **verified** (apoapsis -0.3%, 8.5 km fall +2.0%, subsonic fall +0.8%, air density -0.15%); the dense-air gap in run 11 was the test: OSE held `Up` while KSP2's SAS held an inertial attitude 4.3 degrees off the flow; with the same hold OSE matches within 0.4% at 10, 5, 2 and 0.5 km |
| T3 | Mass and CoM shift as fuel drains | P0 | Run 1 with CoM logged | CoM along the stack vs fuel fraction within 2 cm | **verified against KSP2's rule and run 10's part masses** (`ose-sim` test `ksp2_com_parity`): stock K1, tanks full to empty, mass and CoM equal to the mm (KSP2 leaves physicsless parts out of vessel mass and CoM, as OSE does). The drain order itself is T4. Also matches KSP2's live CoM on the run-1 ascent (`ksp2_live_centre_of_mass_tracks_the_draining_tanks`): within 1 mm from full tanks to empty |
| T4 | Crossfeed and fuel-flow order, staging, decouplers | P0 | Stock Kerbal K1 (boosters, decouplers, 5 stages) | mass and speed vs time per stage | **verified** (KSP2 runs 5 and 20): mass on the pad 27.112 t in both, booster flow 0.5433 t/s and burnout at 23.7 s in both; speed at 25 / 40 / 60 s within 0.3% (the procedural fins' drag was 5x KSP2's until #83 shaped them); every part's drag at Mach 1.15 and 2.0 within 5% of run 20's force dump (test `ksp2_k1_part_drag_matches_run_20`) after porting `Module_Drag.SetExposedArea` (a stack node covers its face by the neighbour's cross-section, and by the part beyond a thin neighbour). OSE's trace reads up to 5% fast in the first seconds only because `parity_staged` starts its clock after ignition (about 0.2 s later); per tonne of propellant burned the speeds match. Not matched: the Terrier's side drag (KSP2 renders the engine shroud into a drag cube at runtime, `Module_Fairing` via `DragCubeGenerator`; 0.79 vs 0.63 m2; deferred until the wings thread's fairing drag-cube renderer can be shared). The trace reads 1.5% fast after 100 s only because the KSP2 pilot stages later (it screenshots after each staging); compared at equal mass the speeds match |
| T5 | SAS hold, reaction wheels, torque | P0 | Pod with wheel: step pitch input 1 s, release, SAS on | attitude and angular rate vs time within 5% | **verified**: wheel torque +2% pitch, about +5% yaw/roll; SAS damping matches after PR 41 (sim thread replay within 1% at +1, +2, +8 s; rerun here shows the 2 s stop and wobble); SAS mode directions **ported from KSP2's source** (`VesselAutopilot`, orbit-movement frame; test `ksp2_sas_modes.rs`): orbit radial out/in is square to the velocity in the orbit plane (OSE held the local vertical, off by the flight-path angle on eccentric orbits), and on surface speed normal/anti-normal hold horizon north/south and radial out/in straight up/down (OSE held the orbit normal and radial). Not traced in KSP2. Spin cap **ported from KSP2** (`RigidbodyBehavior` sets `maxAngularVelocity = PhysicsSettings.MaxAngularVelocity`, 50 rad/s read live): `flight::MAX_ANGULAR_VELOCITY`, so a hold chasing a target that jumps every tick cannot spin a craft up without end (test `ksp2_spin_limit.rs`) |
| T6 | Gimbal response | P0 | Engine gimbal step under SAS | gimbal angle and body rate vs time | **checked against KSP2's source** (`Module_Gimbal`): OSE already follows the deflection from pitch/yaw/roll, the sign flip when the centre of mass is above the engine, the per-side ranges and limiter, and the response lerp at `gimbalResponseSpeed` x dt (10/s); fixed: roll swings a gimbal by its offset from the control transform (`minRollOffset` 0.1 m), not from the centre of mass (test `a_gimbal_on_the_control_axis_does_not_roll_however_far_the_centre_of_mass_is`). Not traced in KSP2 |
| T7 | Input response and precision mode | P0 | Keyboard pitch hold, CapsLock precision, trim | rate build-up and latency per tick | full-input step **verified** with T5, latency in T36; precision and trim **checked against KSP2's source** (`FlightInputHandler`, `GameInput` bindings; `ose-client` test `ksp2_trim_and_precision_follow_flight_input_handler`): CapsLock toggles x0.1 on rotation, translation and wheels, trim added after it; fixed to match: only left Alt is the trim modifier (right Alt also trimmed), trim moves 0.1/s by the input's sign, Alt+X zeroes the trim once and also cuts the throttle (OSE skipped the cut) |
| T8 | Orbits, SOI changes, time warp (rails and physics) | P0 | 100 km orbit, warp x100, Mun encounter | apsides after warp, SOI exit time within 1 s | **verified, height cap fixed** (KSP2 `warp` run 2026-11-08 18:11Z, `ose-sim` tests `ksp2_orbit_parity.rs`): KSP2 holds a 100 km orbit to 0.1 m through 9,000 s at 100x, and so does OSE. KSP2 ran a 1,000x request at 100x at 100 km: its `TimeWarp` lets each rate above 100x go only above the air (or the highest terrain) by `TimeWarpLevels` heights (1,000x +50 km, 10,000x +150 km, 100,000x +500 km, 1,000,000x +4,000 km) for the active vessel. OSE had no height cap; it now applies one to the vessels players fly (`Universe::altitude_warp_cap`, server `apply_warp`). KSP2 drops the rate for good, OSE re-applies the request so warp comes back up on climbing. From KSP2's Mun orbit (Pe 100 km, Ap 2,800 km) OSE leaves the SOI at UT 22,207.50, inside KSP2's sampled bracket (22,205.76 to 22,225.51) and 0.01 s from KSP2's elements; the Kerbin orbit after it matches to 62 m in sma and 1 m in Pe (Mun phase and frames agree) |
| T9 | Maneuver node execution | P1 | Prograde 100 m/s node, burn by node timer | resulting apsides within 1% | **verified** (KSP2 `burn` run 2026-11-08 18:17Z, test `ksp2_orbit_parity.rs`): the Swivel adds 0.907 m/s and burns 1.370 kg per tick at once in both games (no spool-up). KSP2 is 100 m/s up after 110 thrust ticks and 0.1507 t on a 240,878 x 100,000 m orbit; OSE after 109 ticks and 0.1494 t on 240,832 x 100,000 m. A 100 m/s prograde node flown by OSE's timer ends on 240,130 x 99,999 m (0.3%). The pilot's logged 2.28 s and 246.8 km include its throttle reaching the engine 4 ticks late at ignition and at cutoff (4 extra thrust ticks after the cut: 3.75 m/s); OSE flying those 4 ticks too ends on 246,770 m |
| T10 | Control surfaces and lift | P1 | Stock jet takeoff roll and pitch-up | lift vs AoA and speed, rotation speed | **matches KSP2 in flight** (run 21 takeoff; jetfly run 2026-11-20 with every airflow force and each control surface's deflection logged, `ose-sim` test `ksp2_jet_surfaces.rs`): with the same airflow and deflections every part's lift and drag equal KSP2's (wing fixed 40.5 vs 40.6 kN, elevon 2.60 vs 2.61 kN). The 2x elevator bite was the import: a KSP2 craft file gives `AuthorityLimiter` in degrees of the part's range and only the stock-craft importer turned it into a fraction, so a craft read at runtime lost its limits (and which axes each surface answers) and flew at full range. Resolved where the structure is built: from KSP2's state at the stock jet's pitch -0.5 the elevons go to -7.19 degrees in both and the nose follows KSP2's to -9 (-5.14 / -8.89 vs -5.10 / -8.92 at 0.5 / 0.7 s; it went on to -19 before). Takeoff: full pitch-up at 60 m/s lifts off after 0.72 s at 66.7 m/s (KSP2 0.96 s, 68.2 m/s); a craft with no chosen control part flies from its root part's control frame. SAS climb hold **matches** (`ksp2_jet_climb_hold_trims_the_elevons_as_in_ksp2`): from KSP2's climb start, the jet still pitching up 0.45 rad/s from the rotation, SAS checks the swing as KSP2's does and the jet climbs the same way for 19 s: nose within 0.6 degrees (6.94 vs 6.38 at +19 s), elevons within 0.35 (2.80 vs 2.81), speed within 2 m/s. The 4 against 6 degrees noted before came from starting the replay without that spin |
| T11 | Heating and reentry | P1 | Run 1 craft falling from 127 km at Mach 4.5 (run 11) | hottest part temperature vs altitude | **verified**: peak 392 vs 389 K, 10 km 269 vs 273 K, ground 377 vs 379 K (within 2%; +11 K at 30 km). Heat shield (KSP2 reentry run: Mk1 pod over a 1.25 m shield, 70 km at 2,300 m/s; `ose-sim` test `ksp2_heat_shield_reentry_from_70_km_at_2300_mps`): the same fall second by second, shield 1,047 vs 1,046 K at its hottest and within 6% all the way down, pod under 300 K, ablator 0.0030 vs 0.0033 units. Orbital reentry (80 x 30 km, three craft, KSP2 attitude replayed; `ksp2_reentry_orbit_parity.rs`): bare pod burns up at 25.4 km in both, shielded pod within 0.05% in speed (with KSP2's rotating frame below 21.5 km) and 2 K, every part of an 8-part stack within 4 K, after two fixes (parts 99% shadowed are wholly shadowed; the thermal job's 256-point air temperature table). A free-tumbling pod now matches too (airflow forces one tick late, as KSP2 applies them): burns up at 25.8 vs 25.3 km. **Per part on complex craft (2026-11-25)**: K1, K2, the jet and a 1.25 m fairing nose from the same orbit, every part's temperature, share of the airflow it meets (`ExposedAreaProportion`) and heat flux held to KSP2's each 10 s (`ksp2_reentry_orbit_parity.rs`): the fairing nose to its burn-up, the others until they swing off retrograde (383 to 498 s; tumbling is T13). Fixes: shaped wings and stabilizers had no drag cube (no drag, heat, outline or shaped mass in flight); folded-out wheels used their folded cube; fairings heat and cool as their 0.075 t base, not their shell; parts shadow with their turned outlines, along the orbital velocity, boxed on the world's axes, as `OcclusionAlgorithmJob` does; no sound (so no Mach or heat) in air under 1e-7 kg/m^3. Air on Eve, Kerbin, Duna, Jool and Laythe at 1,000 heights within 0.001% (`ksp2_atmosphere.rs`; the speed of sound now takes each body's adiabatic index). Engine shrouds now drag and shadow as the engine and its wall together while a part hangs under it (`engine_shroud::wall_for`). Also held part by part: three clustered Swivels, an asymmetric one-booster rocket and the RC-Sparrow (two of a part side by side are held as a set: KSP2 flips which one shadows the other tick to tick), with KSP2's own part order (depth first, side-mounted children first). **Through the tumble and break-up (2026-11-26)**: the replay now also gives the control surfaces the pitch, yaw and roll KSP2's SAS commanded (it slams them to full deflection as the craft tumbles), and the speed then holds to 0.1% through the tumble; every craft loses the same parts as KSP2 (told apart from KSP2's list of what is left), mostly within 0.3 s. A shrouded engine's or fairing's cube is the mean of its built shape and its bare cube (KSP2 sets the bare cube's weight by the name "Default", which most parts' cube lacks), and a sealed shroud set to shield covers its own engine (older saves leave `AerodynamicallyShieldContents` out, read as on: the K1's Terrier; `CraftPart::shroud_shields`, protocol 87). Speed, height, losses and (but for the K1 and Sparrow) part temperatures are held through each whole fall; while tumbling, parts level with each other swap shadows tick to tick in KSP2's unstable sort, so twins are held as a set and with a looser tolerance. Open: logged from inside KSP2 (`reentryorbit-occlusion.csv`), the K1's swing past 500 s orders its boosters and fins as the mirror of the replay, while the steady phase fits the replay's handedness |
| T12 | Parachutes | P1 | Mk16 staged below 2.5 km after a hop | deploy timing, descent speed at sea level within 3% | **verified** (canopy descent -0.6%, deploy altitude +3.4%) |
| T13 | Joints, flex, wobble, struts | P1 | Pod + six 1x4 tanks + Swivel on the pad: full throttle 5 s, full roll 3 s (run 18, `craft-stack.json`) | engine position in the pod's frame per tick, breaks | **verified** (`ose-sim` test `ksp2_tall_stack_stays_rigid_under_thrust_and_roll` replays it): no breaks in either; engine flex 0.0 mm in OSE vs 0.8 mm axial / 0.25 mm lateral in KSP2; peak roll 2.115 vs 2.097 rad/s, SAS decay within 10%. Roll in air **fixed** (KSP2 `struts` run 2026-11-08 21:12Z, test `ksp2_roll_damping.rs`): KSP2 damps each part's own spin by `angularDrag x dynamic pressure (atm) x AngularDragMultiplier 2` (`RigidbodyBehavior`, PhysX angular drag); OSE had none and rolled the core-plus-two-boosters craft to 4.8 rad/s under 3 s of full roll. With the drag ported (`PartDef.angular_drag`, imported from `PartData.angularDrag`) it levels at 2.58 rad/s like KSP2 and stops in 1.5 s after release (every 0.5 s sample within 0.2 rad/s). The tumble that followed in OSE is gone. KSP2's own tumble after the roll **traced** (`strutslong` run 2026-11-25: the roll held on to 16 s with every part's forces, rotations and the centre of mass logged; `ose-sim` test `ksp2_struts_tumble.rs`): past Mach 1 (60 kPa) the craft pitches over about the axis through its boosters, SAS pitch saturating at 10.7 s, and flies engine first by 12.5 s. From KSP2's state at 9.4 s OSE's SAS gives the same commands and the craft goes over the same way (within 0.3 degrees to 22, 1 degree to 51), so the aerodynamics, gimbals and SAS match. What seeds it is KSP2's roll onset: its two booster engines' gimbals start a tick apart, and each engine's thrust point swings with the gimbal a tick before its thrust turns, a net 0.9 kN m about the pod's X for 0.2 s (0.010 rad/s). The roll grows that to 1.4 degrees off the airflow by 8 s; OSE's even gimbals leave 0.2 and SAS holds it. Given the same onset spin OSE tumbles too (6.9 vs 8.6 degrees at 10.1 s, over at 12.3 vs 12.2 s). Not ported: the update-order stagger that seeds it |
| T14 | Collisions, crash tolerance, part breakage | P1 | Upright drops onto the pad by surface teleport (run 17, `craft-drop-*.json`) | survive/destroy per part, tick | **verified** (`ose-sim` test `ksp2_drops_break_and_survive_the_same_parts_on_the_same_tick` replays all six from KSP2's first airborne tick): Mk1 pod survives 6.8 and 11.0 m/s and is lost on impact at 15.6 m/s (tick 4 vs KSP2 3); pod over a 1x2 tank survives 6.8, 11.0 and 15.8 m/s and ends Landed. Remaining difference: KSP2's first-tick rebound (+2.9 / +2.2 / +9.4 m/s) is PhysX pushing the hull out of the pad after sinking up to 30 cm in one tick; it leaves an apex of 2-6 cm, and 64 cm once (pod+tank at 15.8 m/s). OSE stops the hull at the surface (apex under 2 cm) Crush-through (KSP2 drops of the tall stack at 10 to 45 m/s and the pod on a tank at 25/35; `ose-sim` test `ksp2_crashes_crush_through_the_same_layers_at_the_same_pace`): each layer breaks as it reaches the ground, at KSP2's pace; one struck more than 3 m/s over its tolerance does not slow the rest, one barely over stops the craft (was: every broken layer slowed the craft, so 30 and 45 m/s crashes stopped 4 to 6 layers early) |
| T15 | Landing legs and ground contact (fix: PR 63) | P1 | Run 1 craft with three landingleg_1v placed by hand (`craft-legs.json`), legs deployed, 0.3 s hop (run 16) | touchdown rebound, settle, situation | **rest height and touchdown match; the tip-over is open** (KSP2 `legsrunway` runs 2026-11-20 on Runway_1, flat, with each leg's VehiclePhysics contact and auto-spring logged; `ose-sim` test `ksp2_legs_parity.rs`). KSP2's legs give 0.44 m of their 0.80 m travel under the craft, so it stands on its engine bell at the height it stood before they came out; OSE stood 0.24 m taller on rigid legs and now lets a folded-out leg give half its travel at rest (same height, +0.000 vs +0.001 m). Back down from the 3.9 m hop: fastest fall 8.56 vs 8.24 m/s (KSP2's feet reach 0.44 m below the bell, ours 0.24 m, so its legs brake a tick sooner), all 8 parts kept, Landed. KSP2's bounce to +0.44 m is PhysX pushing the bell back out of the runway, as in the T14 drops; OSE stops at the surface. Open: about 1 s after touchdown KSP2's lander starts to lean and is on its side 5 s later (all three runs, SAS saturated). KSP2's `SuspensionLoadBalancer` shares the weight over every part touching the ground, the bell included, so each leg springs a quarter of it; the hard landing leaves the three `springTweakable`s at 2.2, 2.2 and 3.0 and the craft rolls over the bell to the soft side. OSE stays upright. Whether to port that is with Josh |
| T16 | Wheels and driving (fix: PR 45) | P1 | Stock Inquisitive Rover: full wheel throttle 15 s, coast 3 s, brakes 8 s, half throttle full steer 10 s | speed vs time, stopping, yaw rate | **verified** on main after PR 107 (`parity_rover` on a local server vs KSP2 run 8): straight-line speed at +1/+2/+4/+7/+15 s 1.66/3.21/5.49/7.46/9.69 vs KSP2 1.82/3.35/5.91/7.80/9.83 m/s, brakes stop it as KSP2 does; the half-throttle full-steer turn now speeds up as KSP2's does, 2.49 vs 2.24 m/s after 10 s (+11%), yaw 1.01 vs 0.97 rad/s at 5 s and 1.49 vs 1.41 at 10 s (+6%) |
| T17 | RCS translation and rotation | P1 | Stock KSS Hub: 2 s forward, 2 s right, 1 s pitch | monoprop use, rate | **verified** (fuel within 2%, pitch rate 0%); craft mass rechecked on main: 28.545 t in both (the +3.4% is gone) |
| T18 | Docking | P1 | Clamp-O-Tron pair joined in the VAB: undock, then halves set 1.31 m and 0.91 m apart at rest (rendezvous teleport), then flight undock | latch distance, separation speed, merged mass and CoM | KSP2 run 18 (`docking` pilot scenario): stays Ready at 1.31 m, latches on the next tick at 0.91 m (5 deg off) and snaps face to face, merged mass is the sum (13.006 t), undock parts at 0.13 m/s on both paths. OSE matches (ejection 0.127 m/s); fixed: ports joined in the VAB could not be undocked. Not traced: approach faster than 0.3 m/s (KSP2 RCS translation burned propellant without moving this craft) |
| T19 | EVA exit, ladders | P1 | First Kerbal exits the run-1 pod on the pad and lets go of the ladder (run 14) | exit position, fall | **fixed** (PR 64, `ose-sim` test `letting_go_of_the_pod_ladder_lands_on_the_pod_and_walking_off_its_edge_falls_to_the_pad`): the Kerbal drops about 0.3 m onto the pod and stands on it Landed, then walks off its edge and falls to the pad, as in run 14 |
| T20 | EVA walk, run, jump | P1 | Walk 6 s, run 6 s, jump (run 14) | ground speed, jump height | **fixed** (PR 58, `ose-sim` test `a_kerbal_walks_across_the_ground`): walk 0.65 m/s and run 2.05 m/s over the ground, easing up from the walk over a quarter second, jump 0.277 m, all as run 14. Facing (2026-11-28, `ose-sim` test `eva_on_the_ground.rs` on the Mun, Minmus and Kerbin terrain maps; e2e `eva_jump.spec.ts`): run 14 keeps the Kerbal upright with the same rotation all through its jump. OSE dropped the Kerbal's heading whenever it stood, so a jump snapped it to face north (157 to 0 degrees in the browser) and landing to another heading. The server now keeps the heading it stands with and turns it toward the walk as `ProcessOnGroundMoveRotate` does (the eva_kerbal part's `WalkRotateAngularSpeed` 800 deg/s reached at 500 deg/s^2, the run's 1000 at 600), through jumps and falls too, and reports it as the Kerbal's roll reference. The take-off tick also left the Kerbal behind the turning ground, which on Kerbin (3.5 m a tick) set it down under a slope the next tick and cut most jumps short |
| T21 | EVA jetpack | P1 | 2 s up, 2 s forward in orbit | delta-v and fuel per second | **verified** (KSP2 `jetpack` free-flight rerun 2026-11-08 18:56Z, Kerbal 50 m clear of the craft; `ose-sim` test `ksp2_jetpack_parity.rs`): with gravity taken out, KSP2's Kerbal is pushed at 0.250 kN along its own axes and burns 2.124 g per tick; up 5.216 m/s and forward 5.280 m/s for 212.44 g each, mass 0.095000 -> 0.094575 t, no turn. OSE: up 5.270 m/s, forward 5.281 m/s, 212.44 g each, the same final mass, no turn. The 0.05 m/s on up is KSP2 applying the first push a tick after the first fuel. Camera-relative flying (protocol 82, `UpdateInputCameraFeatures`, `jetpack.rs` tests `the_push_follows_the_camera_and_the_kerbal_turns_to_face_it`, `high_up_the_kerbal_lines_up_in_pitch_and_roll_too`): the client sends its camera while a Kerbal flies; the keys push along the camera's axes, and after a push the Kerbal turns to face along the camera with no turn key held, a heading error of 3 to 60 degrees mapping to 0.01 to 1 turn input (`JetpackAlignToCamera*`) until within 3 degrees, in pitch and roll too above `GroundAndSeaHighAltitude` (3,500 m over both sea and ground). The camera turn works while the pack pushes, as KSP2's torques do; OSE's own turn keys still turn only while not pushing. Not traced in KSP2. Ported from code earlier: 0.125 kN*m turn at Isp 240 (100 at 1 atm), turn rate capped at 280 deg/s, spin reset at 200 deg/s^2 |
| T22 | Electric charge and solar | P2 | Probe with panels in sun, wheel on | EC rate in/out | **solar matches KSP2's code** (`ose-sim` test `ksp2_solar_parity`): panels make their rating x luminosity / (4 pi d^2) / 1,360 W/m^2 (96.8% at Kerbin, was 100%), and only the body the craft is at shades it (Kerbin no longer darkens a craft at the Mun). Tracking panels turn about their pivot at KSP2's speed and lose the cosine out of their plane, fixed panels use their real face, and parts in the way shade them (PR 97, test `ksp2_solar_tracking_parity`); not traced in KSP2 |
| T23 | Comms (CommNet) | P2 | Probe behind Kerbin from KSC | link loss timing | **ported from KSP2's source** (`commnet.rs`, tests `the_route_is_the_cheapest_chain_of_squared_lengths_not_the_fewest_hops`, `a_lost_link_shows_at_the_next_rebuild_three_seconds_on`): links need each end in the other's range, the route is Dijkstra on squared link lengths (`GetConnectedNodesJob`), the graph is rebuilt every 3 s of real time (`CommNetManager`), so a link is lost up to 3 s late; bodies do not block links in KSP2 either. Not traced in KSP2 |
| T24 | Science collection and transmit | P2 | Crew report on the pad, transmit | science value, transmit time and EC | **checked against KSP2's source** (`PartComponentModule_DataTransmitter`): OSE already sends ceil(size / packet) packets, one per `DataTransmissionInterval`, drawing the antenna's EC while it sends and waiting without a connection; fixed: a vessel with no control (no crew, no powered probe core) does not send, as KSP2 stops on `NoControl` (test `a_vessel_without_control_does_not_send_its_reports`). Not traced in KSP2 |
| T25 | Flags | P2 | Plant a flag next to the pad | placement, collision | **ported from KSP2's source** (`KerbalBehavior.TryPlantFlag`, `IsPlantFlagAllowed`, `OnFlagRemovalUsed`, `EVAUtils.ComputeFlagLocation`; `ose-sim` test `a_kerbal_plants_one_flag_where_they_stand_and_gets_it_back_by_taking_one_down`): each Kerbal steps out carrying one flag, plants it at their own feet (`FlagLocalPositionOffset` 0.45 m down; OSE used to put it 1.5 m east), cannot plant another until they take a flag down (new Take flag button, any flag within reach), and cannot plant while on the ladder, swimming, airborne or running an experiment. The reach is OSE's 6 m boarding range: KSP2's `PlayerInteractRange` lives in a prefab not in the extracted data. Not traced in KSP2 |
| T26 | Camera modes and input bindings | P2 | Cycle V modes, default binding table | mode list, key map identical | **ported from KSP2's source** (`UniverseCameraManager`, `BasicCameraRig`, the frame rotation providers, `VesselComponent.IsStableOrbit`, the `GameInput` asset; `ose-client` tests `ksp2_camera_modes_cycle_and_auto_switches_on_a_stable_orbit`, `ksp2_throttle_keys_are_the_left_shift_and_ctrl`): V now steps Body, Auto, Chase, Horizon, Celestial, Capture as KSP2 does (OSE had KSP1's Auto/Free/Orbital/Chase/Locked). Auto is Horizon until the orbit is stable (periapsis above the air, apoapsis inside the SOI), then Celestial (it switched at 30 km). Celestial and Capture keep the body's north pole up (OSE's Orbital used the orbit normal), Chase follows the craft's frame with a 3/s slerp (OSE's chased the velocity), and Body turns with the craft. On EVA at or below the body's `navballSwitchAltitudeLow` (Kerbin 33 km) only Auto, Horizon and Celestial. The flight, EVA, map and global key tables match KSP2's defaults; fixed: throttle, EVA run and EVA up/down are left Shift/Ctrl only (OSE also took the right keys). Capture uses the ground camera settings; its photo-mode behaviour is not ported |
| T27 | Flight camera orbit (mouse drag) | P0 | KSP2 `ground/orbital basic rig`: heading degrees = mouse pixels x 4.5 x frame seconds (0.075 deg/px at 60 Hz; fine x 0.3) | degrees per pixel | **verified against a KSP2 trace** (`camera` pilot run 2026-11-20: mouse movement queued on the Input System's mouse with mouse look on, every frame's `Mouse.SystemDelta`, real seconds and the rig's heading logged; `ose-client` test `ksp2_camera_trace.rs`): every frame turns by the movement KSP2 read x `orbitSensitivity` 4.5 x that frame's real seconds, x0.3 with the fine modifier, to 0.001 deg, as `interaction::flight_orbit_degrees` (PR 66) does. Fixed: the pitch limit is the context's (90 deg for a craft, 70 on EVA; OSE stopped at 83) |
| T28 | Flight camera zoom (wheel) | P1 | KSP2 distance x exp(-zoomAxis), fine x exp(-0.3 zoomAxis) | distance factor per wheel notch | **verified against a KSP2 trace** (same run): a wheel notch reads 0.07 on `CameraZoom` and scales the distance by exp(-0.07) in the next frame (exp(-0.021) fine, exp(0.07) out), as `interaction::flight_zoom`. Fixed: the zoom range is the live `CameraTweakables` of the camera context, held every frame (`ClampGimbalState`): 1.15 m to 1 km for a craft until its orbit is stable, then to 150 km; a Kerbal 1 m to 1 km, then 40 km (OSE allowed 4 m to 5,000 km everywhere) |
| T29 | Map camera orbit | P1 | KSP2 2 x max(0.001, 0.05 x (85 - abs(pitch))/85) deg/px, Alt x 0.1 | degrees per pixel vs pitch | **fixed on main** (PR 66, `interaction::map_orbit_degrees`): 2 x max(0.001, 0.05 x (85 - abs(pitch))/85) deg/px, sensitivity 0.005 with Alt |
| T30 | Map zoom | P2 | KSP2 inverse scale x exp(-0.3) in / exp(0.3) out | factor per step | **fixed on main** (PR 66, `interaction::map_zoom`): x exp(-0.3) in / exp(0.3) out by the input's sign |
| T31 | VAB camera orbit and zoom | P1 | KSP2 0.004 rad/px (precise 0.001); zoom moves the pivot by zoomAxis x 3 m (Shift x2, precise 0.3) | per pixel, per notch | **fixed on main** (PR 66, `interaction::vab_orbit_radians`, `vab_zoom`): 0.004 rad/px, 0.001 with Alt; zoom moves the pivot by zoomAxis x 3 m (0.3 m with Alt, x2 with Shift), 0.7 m a notch |
| T32 | Time warp ladder | P0 | KSP2 1, 2, 4, 10, 50, 100, 1,000, 10,000, 100,000, 1,000,000; physics warp capped at 4x in atmosphere | ladder steps | **fixed on main** (`kerbin_time.rs` WARP_LADDER matches KSP2; physics warp capped at 4x) |
| T33 | VAB held-part rotation keys | P2 | KSP2 90 deg per press with snap on or off; Shift 5 deg | degrees per press | **fixed on main** (PR 68, `interaction::rotation_step_degrees`): 90 deg a press with snap on or off, 5 with Shift |
| T34 | Maneuver handle drag | P1 | KSP2 adds (displacement / (strength x DPI))^2 m/s every frame while held | m/s per pixel per frame | **fixed on main** (PR 68, `interaction::maneuver_frame_mps`): while held, each frame adds (projected pixels / (1 x 96 DPI))^2 m/s signed by the displacement, with no Shift factor |
| T35 | Throttle keys | P0 | KSP2 Shift/Ctrl change the throttle 1.0 per real second; Z full, X cut | ramp rate, presets | **verified** (same equation and presets in `input.rs`) |
| T36 | Key press to control response | P0 | KSP2 applies keyboard input in the next frame's FixedUpdate; the craft starts turning about 0.12 s after the control state changes (run 7) | key to send, send to motion | **verified**: OSE sends 1-2 ms after keydown (local build, 10 presses, 60 fps), and the server starts the turn 0.1-0.18 s after the input (stream at 10 Hz) |
| T37 | Content counts | P0 | KSP2 data files | parts, tech nodes, missions, bodies | **verified**: 400/400 parts (none missing), 87/87 tech nodes, 57/57 missions (32 exploration + 25 mission control), 17/17 placed bodies (KSP2's five asteroid definitions are not in its galaxy) |
| T38 | Procedural wings and fairing shaping | P0 | KSP2 VAB wing and fairing editors | shape handles, persisted shape, lift/mass from shape | **partial** (proc-wings PR): KSP2's wing rig ported (`ose_data::procedural`: sliders, constraints, skinning, the 256 px drag cube for mass and lift; the stock jet's wing and stabilizer lift area within 0.1%, the Flea fin's mass exact); VAB Wing Shape sliders, shaped meshes in VAB and flight. Fairings: wall sections, panel mass, enclosure, shielding when capped, panels shed and flown off on jettison, VAB wall editor. KSP2 wing probe run (2026-11-08, stock jet reshaped six ways in KSP2's own editor): fixed and moving lift coefficients within 2% (most within 0.5%) and flight dry mass within 0.3% on every reshaped wing and stabilizer, after the control surface sliders were made to move constraint weights as in KSP2. Fairing drag cubes **match KSP2** (`fairings` pilot runs 2026-11-20: eleven walls over all five bases, each loaded fresh and every drag cube KSP2 renders read back; `ose-data` test `ksp2_fairing_cubes.rs`): areas within 0.4%, centre and size within 1 cm, drag and depth along the wall and onto a closed nose. Fixed: KSP2 renders the base with the panels and counts wall heights from the part's origin (OSE started the wall at the fairing node and left the base out, about 4.5% short side on); `IsCapped` builds no lid, and only a wall closed down to the cap radius gets a nose (`NoseTip`); a pixel on the edge two triangles share was dropped by both, so the far side of a closed shape showed through (cone underside depth 2.4 m vs 0.04). Open: the drag looking down an open wall (0.69 to 0.95 vs 1.0; the floor inside is not flat) and the underside's depth; automatic wall fitting stays approximate |
| T39 | Fuel line and strut placement | P1 | KSP2 two-anchor tool | place, save, flow, structural link | **verified** (PRs 77, 109, 110): VAB two-anchor tool, saved as KSP2's anchor pairs; struts brace the joints they span (KSP2's strut joint stiffness, in parallel along the tree path); decoupler/separator/docking-port crossfeed switch. KSP2 traces of the pilot's `fuelline` and `crossfeed` crafts: tanks empty at 29.28/58.48 s over a line (OSE 29.2/58.4) and together at 58.48 s across a switched-on decoupler; both are fixtures in `ose-sim/tests/fuel_line_trace.rs` |
| T40 | Warp under thrust, finite-burn prediction | P1 | Stack craft (pod, six 1x4 tanks, Swivel) burning prograde in a 200 km orbit: 10 s at 1x, then 10x, then 100x | allowed rate, mass and non-gravitational delta-v at 40 s | KSP2 run 19 (`thrustwarp` pilot scenario): 10x allowed under thrust (orbital physics under thrust), 100x dropped to 1x with tanks about to run dry; at 40 s 13.168 t and 589.7 m/s. **verified**: OSE (`parity_thrustwarp`) 13.152 t and 590.3 m/s, the same fuel-out drop; node burns predicted as KSP2 does (finite, from the node). SOI changes during a warped burn **ported** (`ClampRateToOrbitTransitions`, test `a_warped_burn_drops_to_1x_before_it_leaves_the_sphere_of_influence`): an escape or encounter on the burn's orbit within (1 + rate) / 2 + 50 s holds it at 1x, as running dry within (1 + rate) / 2 + 10 s does. KSP2's per-stage fuel events (`PartialOutOfFuel`, a stage running dry) are that same 10 s rule on the current stage's propellant, which OSE already applied |
| T41 | Engine modes, spool-up and jet intakes | P1 | KSP2 multi-mode engines, spool curves, intake air | thrust vs time on throttle steps, mode switch | **matches KSP2** (run 20, Stock04_Jet on Runway_1, `tools/compare_jet_traces.py`): brakes-on thrust spools to 15.3 kN after 15 s in both (63% of the 20 s value after 7.54 s in KSP2 and 7.60 s in OSE), air-limited by the single radial intake (KSP2 0.0270 IntakeAir/s at a standstill); spool-down within 0.12 kN; Reverse holds 93.8 kN (OSE 94.6) for the 3 s mode wait, then 54.6 vs 55.5 kN at +5 s. Rechecked on main 2026-11-25 (`parity_jet` on a local server): the takeoff roll now matches too, thrust within 1 kN and speed within 3 m/s at every mark (122.6 vs 119.3 m/s after 25 s); the 8.5 kN shortfall is gone with the wheel and runway fixes. Reverse decelerates as KSP2 does (55.1 vs 56.3 m/s lost from +3 to +10 s), from the 3 m/s the roll ends ahead; thrust against speed agrees. Ported: intake air, flameout/relight, mode switching with waits, auto-switch. Flight part window (protocol 76): status line (Nominal, Off, Flameout), the mode button (`activeEngineMode`, copied to the symmetry set) and the Auto Switch toggle (`EngineAutoSwitchMode`, per part; off skips `AutoSwitchModes`). Starvation (`CheckDeprived`): any engine, rocket or jet, that gets less than its `ignitionThreshold` of what it asks for, or cannot reach its propellant at all while throttled up, flames out (status Flameout); a flamed-out rocket keeps asking and lights again once fed (a transfer or docking), pushing from the next tick; at zero throttle it asks for nothing and keeps its state. An intake with a part on its `occludeNode` (the Goliath's own top node, so a Goliath hung by its top) is occluded and gathers no air, as one shielded from the airstream. Part window status (protocol 80) as `UpdateStatus`/`ThrustUpdate`: an ignited engine reads Nominal with its thrust in kN or Flameout; one not ignited reads Occluded while shielded, else Off. `disableUnderwater` is false on every stock engine, so underwater flameouts are not ported. |
| T42 | Parachute RISKY/IMMEDIATE modes, extra heat sources | P2 | KSP2 chute safety modes, engine/part heating | deploy rules, temperatures | **ported from KSP2's source**: parachute SAFE/RISKY/IMMEDIATE deploy modes (chute-modes PR, `structure.rs` `ChuteMode`); engine heat is the exhaust blast (`Module_Engine.EngineExhaustDamage`, `exhaust.rs`: on the craft's own parts and on other craft, tests `ksp2_exhaust_heat_parity`), since no stock engine heats itself (`GenerateHeat` off). Fuel-cell and reactor heat (`OtherFlux` = FluxGenerated x deltaTime, a few kW) is not modelled |
| T43 | Water: flooding, waves, impact damage | P2 | KSP2 splashdown | sink/float, damage on water impact | **verified for eight live Mk1 capsule fixtures** against KSP2 0.2.2 at 50 Hz: splashdown, equilibrium, bobbing, lateral drag, righting and destruction. Maximum equilibrium error 0.0205 m; lateral velocity RMSE 0.0840 m/s. Entry/drag uses native orbital-reference-axis projection, not a universal local-vertical threshold: at the captured location/UT 22 m/s down survives and 100 m/s lateral destroys, in both games. Authored CoB, rotated bounds, occupied mass, delayed forces and PhysX damping are retained. Broader hull/location coverage remains open; [results and reproduction](reference-notes/water-live-parity.md). |
| T44 | Kerbal character animation | P2 | KSP2 `animtree_kerbal_eva` (dumped from kerbal_shared_assets_all.bundle) | states, cross-fades, exit times | **partial**: the client runs KSP2's EVA states and timings (`kerbal_anim.rs`): IDLES/MOVEMENT 0.05 s in, 0.5 s out; walk and run blended in step by the sprint; JUMP_START to ZERO_G at 0.59 (0.21 s), ZERO_G to JUMP_END 0.05 s, JUMP_END to IDLES at 0.56 (0.25 s); LADDER 0.25 s; FLAG_PLANT 0.05 s in, out at 0.97. The take-off (JUMP_START) is triggered by the jump input, as KSP2's tJump is; it used to wait for the drawn Kerbal to climb at 0.8 m/s, which the push only reaches in the air, so a jump went straight to ZERO_G. Swim state added with T47 (its clips need an export rerun). Not yet: jetpack open/close, fidgets, emotes, low/high-gravity clip variants, expressions |
| T45 | Localization | P2 | KSP2 12 languages | locale switch, coverage | **missing** (G15): English only |
| T46 | Stock craft launch from the pad list | P0 | Stock Kerbal K1 rolled out | parts drawn and staged | **verified** on a local build of main: all 38 parts drawn, 6 stages listed (the pod-only report came from the VAB Load path, not rechecked here) |
| T47 | EVA swimming | P2 | Kerbal steps out of a splashed-down Mk1 pod and swims | float depth, swim speed, entry breakage | **ported from KSP2's source, not traced** (`WaterDetectKerbalCharacterStateHandler`, `SwimKerbalCharacterStateHandler`, the `eva_kerbal` part's `Data_Kerbal`; `ose-sim` `swim.rs`, tests `a_kerbal_in_the_sea_floats_and_swims_rather_than_standing_on_the_water`, `a_kerbal_stands_in_shallows_and_floats_where_it_is_deeper`, `a_kerbal_striking_the_water_breaks_above_one_point_two_times_its_tolerance`). A Kerbal used to stand and walk on the sea surface. Now it floats once its capsule's bottom is `SwimMinDepth` (0.25 m) under, or on falling in, held up by its drag cube's displacement (`buoyancy` 0.25): the bottom of the 1.1 m capsule rides 0.63 m under. W/S/A/D push 0.8 kN level toward the camera heading (`SwimSlowMoveForceCurve`), Shift x1.5 eased in at `NormalToSprintLerpSpeed`, against the water drag every part gets (`CalculateLiquidDrag`): 0.78 m/s slow and 0.93 m/s fast in OSE. KSP2's `SwimSlowMoveSpeed`/`SwimFastMoveSpeed` (1.0/2.0) are not read by its swim code, so a `swim` pilot trace is needed to confirm the speeds. No jump or flag while swimming; RCS on with a push flies the jetpack instead (`IsJetpackInUse`); shallower water is waded on the bed. The client plays a Swim animator state (the floating pose until `tools/export_kerbal_anim.py` is rerun to pick up the swim clips) |
| T48 | Planes built in the hangar | P0 | Cockpit, tanks, a wing pair put on with mirror symmetry, gear, tail, jet | wing and gear poses against the stock jet; standing, take-off and climb | **placement fixed and verified; take-off from forces** (2026-11-28): the editor turned a surface part's node with the wrong sign, so wings and fins spanned into what they hung on and a mirror twin came out upside down, and landing gear (node along +Y) went on lying on its side. Placement now follows `PerformSurfaceOffsetAdjustment` (`LookRotation(node orientation)` after the face frame), a procedural wing on a plane is baked mirrored on the +X side of its parent (`PerformMirrorSymmetryAdjustment`) and its twin is the other way (`ReflectRotation`, alike across +X). `ose-client` test `plane_build.rs`: wing pairs are exact mirror images outside the fuselage and sit as the stock jet's do, gear hangs as its nose gear does; `ose-sim` test `editor_planes.rs` flies four editor-built planes (small, medium heavy wing, swept, long straight): three wheels each carry weight, lift-off 0.6 to 0.8 s after the stick, climb to 100 m. The hangar's centre of lift and mass now use each wing's shaped coefficient, lift centre and mass. KSP2 runs: `run-planes.ps1` (`jetfly small|swept|straight`, crafts from `make_craft_planes.py`; reference\ksp2-plane-*). KSP2 loads the editor's planes as built: mass 7.948 vs 7.96 t (small), 8.968 vs 9.04 t (straight); each rests 1.35-1.41 degrees nose down (OSE 1.09-1.12); at 60 m/s with full stick the surfaces throw as far in both (wing 29.1, stabilizer 13.9 vs 14.5 degrees). **Ground rotation from forces** (fix/ground-rotation-moments, then fix/gear-springs): a level craft on its gear now pitches and bobs on its wheels' springs from the airflow's moment, lift against weight and the push along the runway (`flight::ground_pitch`), instead of the stock jet's fitted rate. KSP2's jetfly trace shows the whole jet turning as one body (every fuselage part at the same pitch rate), the nose kicking up first as the springs unload; each wheel's spring is sized from KSP2's measured sag (`flight::static_sag`: nose leg 0.2 of its travel, Mk1 mains 0.54) and critically damped. Against KSP2 (`editor_planes_take_off_as_in_ksp2`): the small plane never leaves the runway in either (KSP2 runs off its end with -93 kN of wing downforce); the swept one 10.06 s after the stick at 138.4 m/s (KSP2 10.14 s, 138.9); the straight one 0.34 s at 57.5 (0.5 s, 55.0). Stock jet: 1.12 s at 69.9 m/s (KSP2 0.96 s, 68.2; the fitted rate gave 0.72, the rigid pivot 1.46). Taxi, resting pitch and the climb hold are unchanged. |

Controls rows T27-T34 come from the KSP2 source and configuration (camera rigs, `TimeWarp`, OAB, maneuver gizmo);
T35-T36 add live timing. Source: an interaction-parity recording from 2026-10-29 (`docs/reference-notes/interaction-parity.md`,
not yet committed) and `reference/controls/ose-key-latency.json`.

## Next steps

1. Build the OSE side of the trace runner: an `ose-bot` example that imports the same workspace JSON, flies the same
   scenario steps and writes the same CSV columns; a comparer that prints the delta table above.
2. Add scenarios T1-T8 to the KSP2 pilot first (P0), then P1, closing failing rows with fix PRs that attach
   before/after deltas.
3. Earlier items: SBS-C1, SBS-C2, SBS-F1/F2 fix PRs are in progress; SBS-V1..V4 are with planets/campus; SBS-V5 is
   for Josh.
