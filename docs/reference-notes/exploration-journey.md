# Exploration journey: science, interruptions, persistence and progression

Audit date: 2026-11-13 (America/Los_Angeles). Pinned OSE baseline:
`fcd614ed02fe803e0b8236933be41391a04676f2`, in the isolated
`codex/exploration-journey` worktree. The original dirty checkout was preserved.
Reference: locally extracted KSP2 0.2.2.0 / Steam build 14669105 definitions,
decompiled installed code, and the previously captured native service measurements.
No new native KSP2 gameplay capture was made for this audit.

## Result and evidence boundary

The deterministic fresh-agency progression and the seeded browser science/recovery
journey pass after three fixes. This is **not acceptance of a fully flown,
ordinary-UI-only fresh-campaign-to-Mun-and-back playthrough**. Transfer, return,
altitude and orbit coordinates are explicitly controlled fixtures. No fabricated
report, science credit, researched technology or completed mission is inserted in
the main progression regression: production experiments, mission evaluation,
submission, research, recovery and serialization produce those outcomes.

The browser separately creates a genuinely fresh Exploration agency and verifies
its zero science and first mission. It then resumes the deterministic Mun report
checkpoint, sends real UI/WebSocket commands, saves/loads, reconnects, restarts
the server, recovers the sample, turns in the mission, researches, and restarts
again. The return changes only saved vessel geometry; it preserves the browser's
actual reports, ownership and progression. Chromium uses Canvas fallback with the
freshly built debug WASM client. These captures establish UI functionality, not
WebGPU appearance or flight handling.

## Data-for-data comparison

`tools/check_exploration_data.py` reads the extracted original JSON independently
of the Rust importer. All **1,436 checked authored fields match**. Floating-point
values use relative tolerance `1e-14`, absolute tolerance `1e-12`; omitted native
`TierToUnlock` means the native default zero, and native map id -1 maps to byte 255.

| Definitions | Objects | Checked fields | Result |
|---|---:|---:|---|
| Experiments: values, type, locations, transmission size, EVA requirement, name | 8 | 56 | Match |
| Body situation limits and multipliers | 17 | 153 | Match |
| Region map ids and situation multipliers | 125 | 500 | Match |
| Technology costs, part unlocks, prerequisites, hidden node, tier | 87 | 435 | Match |
| Mission starting state and stage order | 57 | 114 | Match |
| Per-stage mission science rewards | 121 stages | 121 | Match |
| Mission activation chains | 57 | 57 | Match |

The JSON report includes each expected/actual pair and SHA-256 hashes of its
reference inputs. This is a bounded authored-data comparison: it does not cover
mission condition-tree equivalence, part module tuning, full-resolution biome map
equivalence, `TierToUnlock` runtime gating, or native runtime progression.

For `Mun_Landed_MunHighlands`, body scalar 1 × Landed scalar 1 × region scalar 6:

| Report / accounting step | KSP2 authored/source expectation | OSE measured |
|---|---:|---:|
| Crew Observation data: base 4 × 6 | 24 | 24 |
| Surface Survey data: base 6 × 6 | 36 | 36 |
| Surface Survey sample: base 18 × 6 | 108 | 108 |
| Transmit both data reports | +60, sample remains aboard | +60, sample remains aboard |
| Recover returned sample | +108 | +108 |
| Earlier mission turn-ins: 25 + 50 + 75 + 150 | +300 | +300 |
| One Small Step (`Main_Mun_OSS`) turn-in | +300 | +300 |
| Total earned | 768 | 768 |
| Research: Rocketry 10 + Electronics 10 + Utility 15 | 35 allocated | 35 allocated |
| Available science | 733 | 733 |

Multipliers are 1.0. This journey uses EVA's accessible ten-second Surface Survey;
the radial sampler is late technology and is not silently granted to the agency.
The crewed pod's Crew Observation and EVA observation share the same report key
here and must not award twice. Retrying completed mission turn-ins or researching
an unlocked node is rejected without changing the ledger.

## Before / after behavior

| Player action / condition | KSP2 reference | OSE baseline reproduction | OSE after fix |
|---|---|---|---|
| Fresh Exploration campaign | First mission active; 0 earned; starting tech free | Same | Same; checked in server and fresh browser agency |
| Save after ascent, reload, land | Mission watchers retain their recorded flight facts | `FlightLog` absent after restore: altitude, events and activated parts lost | Save/restore retains flight history and last-destroyed facts; first two mission returns complete across reload |
| Collect Mun sample on EVA, board | `EVAUtils.StopEVA` stores EVA reports on the boarded vessel | Boarding eventually despawns EVA with its reports; sample disappears | Successful boarding transfers and deduplicates reports; rejected boarding retains them on EVA |
| Resume / select saved vessel | Inventory displays stored research | Fresh browser inventory says no reports although save holds all three | Read-only `ScienceInventory` refresh on entering flight and after reload; stored reports display without running experiments |
| Leave experiment location, save/reload, return | `LOCATIONCHANGED` waits; resumes in original location | Already implemented separately | Same combined EVA run remains at 7 s while away, survives serialization/F9, finishes on return |
| Experiment lacks EC | Resource pause, automatic continuation with supply | Already implemented separately | Advanced radiation fixture keeps 57 s across reload and resumes with EC |
| Crew elsewhere on same vessel | Experiment requires crew in its own part | Already implemented separately | Lab with only 1 of required 2 crew pauses despite 3 total crew; reload preserves pause; restoring own-part crew resumes |
| Lose power during transmission | Failed report stops; explicit retry uses stored progress | Already implemented separately | Stopped report preserved across reload; power alone does not retry it |
| Lose radio, restore link, retry | Failed report retained; later queued reports can continue | Already implemented separately | Restored antenna alone does not restart failed report; explicit retry completes data and retains sample |
| Recover on Mun | Sample requires home recovery | Rejected | Rejected |
| Return, recover, turn in, research, restart | Separate report, reward and allocated-point accounting | Systems existed separately | UI and server ledger reach 768 / 35 / 733; three unique submitted report keys survive restart |

The transmitter stops the failed report, not every later queued report. Assertions
track that report's saved progress rather than assuming the whole inventory must
remain idle. The five existing live-services regressions separately check the
previous native single-packet measurement (about 2.02 s, 22 EC), explicit restart,
three-second graph cadence, antenna retraction and recovery/publication ordering.
See [the live service alignment](live-services-alignment.md) for capture limits.

## Changes

- `ose-server/src/save.rs`: optional saved per-vessel `FlightLog` and universe
  `LastDestroyed`; old version-2 saves deserialize with empty history. Existing
  files cannot reconstruct flight facts already lost before this fix.
- `ose-sim/src/crew.rs`: move EVA reports after boarding validation succeeds,
  before the EVA entity is removed, deduplicating by report key.
- Protocol **67** adds `ScienceInventory { vessel }`, answered with the existing
  `ScienceReports` shape without running experiments. Both server and WASM client
  must be rebuilt together. Existing vessel-control policy applies.
- Client refreshes inventory on flight selection and successful reload and ignores
  science inventory/experiment messages for a different vessel.

Native source evidence: `KSP.EVAUtils.StopEVA`,
`ScienceStorageComponent.StoreResearchReports`, `ScienceStorageComponent.SetState`,
`PartComponentModule_ScienceExperiment`, and
`ScienceManager.UpdateSciencePointCapacity` / `UpdateAllocatedSciencePoints`.
The original's `Mathf.RoundToInt` is the reference for score rounding; this
integer-valued journey does not test half-integer rounding behavior.

## Reproduction

Run from this worktree. Use an isolated Cargo target if another local server holds
the shared `target/debug/ose-server.exe` open. Build the client and server from the
same protocol revision.

```powershell
$env:CARGO_TARGET_DIR='D:/Projects/OpenSpaceExplorer/.cache/exploration-build'
cargo test --offline -p ose-server --bin ose-server
cargo test --offline -p ose-sim --lib
cargo test --offline -p ose-sim --test live_services
cargo test --offline -p ose-net
cargo test --offline -p ose-server --test ws_session exploration_science_tech_tree_and_recovery -- --nocapture
cargo test --offline -p ose-server --test ws_session quicksave_quickload_and_revert_put_the_campaign_back -- --nocapture
cargo test --offline -p ose-server --test ws_session live_services_packet_charge_and_solar_snapshots_over_websocket -- --nocapture
cargo build --offline -p ose-server
python tools/check_exploration_data.py --reference ../../assets/ksp2/data --out .cache/exploration-evidence/data-comparison.json
```

The combined server test generates checkpoint saves and `journey-ledger.json`
under `.cache/exploration-evidence/`. These are isolated test fixtures, not user saves.

```powershell
$env:CARGO_TARGET_DIR='D:/Projects/OpenSpaceExplorer/target'
Push-Location crates/ose-client
trunk build --offline --dist D:/Projects/OpenSpaceExplorer/.cache/exploration-web-debug
Pop-Location
$env:OSE_E2E_PACKAGE='D:/Projects/OpenSpaceExplorer/e2e/package.json'
$env:OSE_SERVER_EXE='D:/Projects/OpenSpaceExplorer/.cache/exploration-build/debug/ose-server.exe'
$env:OSE_STATIC_DIR='D:/Projects/OpenSpaceExplorer/.cache/exploration-web-debug'
$env:OSE_ASSETS_DIR='D:/Projects/OpenSpaceExplorer/assets/web'
node e2e/scripts/check-exploration-journey.mjs
```

The debug browser build avoids an unavailable Binaryen 131 download requested by
the release Trunk pipeline. Release Rust/WASM compilation succeeded before that
packaging download failed; the delivered browser evidence uses the debug build.
Browser tests own and clean up their child server, use ephemeral loopback ports
and unique account files, and do not connect to an existing game server.

Local generated evidence (ignored; absent in clean checkouts):

- [Authored data comparison](../../.cache/exploration-evidence/data-comparison.json)
- [Combined journey ledger](../../.cache/exploration-evidence/journey-ledger.json)
- [Browser results](../../.cache/exploration-evidence/browser/results.json)
- [Fresh mission ordering](../../.cache/exploration-evidence/browser/fresh-mission-order.png)
- [Mun inventory before transmission](../../.cache/exploration-evidence/browser/mun-before-transmission.png)
- [Sample retained after data transmission](../../.cache/exploration-evidence/browser/mun-sample-retained.png)
- [Sample recovery](../../.cache/exploration-evidence/browser/sample-recovery.png)
- [Mission turn-in](../../.cache/exploration-evidence/browser/mission-reward.png)
- [Final research accounting](../../.cache/exploration-evidence/browser/research-final.png)
- [Build/reference hashes](../../.cache/exploration-evidence/provenance.json)

## Verification results

| Check | Result |
|---|---|
| `cargo test --offline --workspace -- --test-threads=4` | 732 passed, 2 ignored; exit 0, including the stock Mun-flight bot |
| Server unit regressions, including the combined journey and advanced pause fixture | 29 passed |
| Simulation unit suite, including boarding and existing crew/science regressions | 328 passed |
| Native-backed service regressions | 5 passed |
| Network serialization suite | Passed |
| Live WebSocket Exploration science, save/revert and packet/solar checks | All 3 passed |
| Fresh-campaign UI and seeded browser journey, including two process restarts | Passed; final R&D 768 earned / 35 spent / 733 free |
| Authored-data comparison | 1,436 / 1,436 match |
| `cargo clippy --offline --workspace --all-targets -- -D warnings` | Passed |
| `cargo fmt --all --check`, `git diff --check` | Passed |
| WASM/browser build | Debug Trunk build passed; release compilation passed, release packaging blocked by unavailable Binaryen download |

The direct focused WebSocket checks used the current compiled `ws_session`
integration-test executable, matching protocol 93. The complete workspace run
also passed the stock Mun-flight bot (462.85 seconds for its test batch). Its log
is retained in `.cache/exploration-evidence/workspace-tests.log`. This independent
flight check is not evidence of a continuous Exploration science playthrough.
The machine-readable [verification summary](../../.cache/exploration-evidence/verification.json)
records the accepted results.

## Remaining acceptance work

A continuous ordinary-UI-only flight from a fresh campaign through research,
rocket construction, ascent, Mun transfer, landing, return and reentry remains
unverified. So do a matched native KSP2 journey, its inventory queue resumption,
new native save/reload measurements, and WebGPU presentation. The authored-data
match and controlled journeys must not be reported as full gameplay parity.
