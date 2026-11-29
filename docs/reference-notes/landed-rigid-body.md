# One body on the ground and in the air (shortcuts audit SC-2)

KSP2 keeps a vessel the same set of PhysX rigid bodies whether it flies, rolls or stands: wheel colliders
(`KSPWheelController`, `Module_WheelSuspension`) push it up and along, part colliders hold it where no wheel
touches, and the airflow acts the same in both. OSE does that only in the air. `surface::resolve_surface`
already resolves contacts as impulses on the craft's ground points, but once a craft is at rest
(`p.landed`) it changes model:

- a level craft (a plane) becomes a `flight::Drive`: speed along a heading, yaw rate, and (since #224/#225)
  pitch and heave on its wheel springs; lift-off is `thrust + lift + drag` beating gravity
  (`flight.rs`, landed branch);
- an upright craft stands kinematically, turned flush with the slope at `SLOPE_SETTLE_RAD_S` or toppled at
  `SLOPE_TOPPLE_RAD_S`;
- on the runway SAS damps yaw with `GROUND_YAW_HOLD_S`, and legs take a hard landing as a fixed
  `SUSPENSION_DECEL`.

## Steps

Each step keeps the current KSP2 tests green and adds the trace it is held to.

1. **Wheels as contacts.** Give `resolve_surface` the wheel springs of #225 (sag-sized, critically damped
   per wheel, along the wheel's suspension axis) in place of a wheel's box corners and `rest_sag_m`.
   Check: the stock jet and the editor planes rest at KSP2's pitch and wheel loads (taxi `-geo`,
   `editor_planes_stand_level_on_three_wheels`); the T15 legs landings (`ksp2_legs_parity`).
2. **Tyre forces in the rigid-body step.** Move `wheels.rs`'s tyre model (slip, friction curves, brakes,
   motors, steering) from the `Drive` frame onto each wheel contact as a force at the contact patch.
   Check: `ksp2_taxi_parity` (roll, coast, brake, steer), the rover tests.
3. **Stay a rigid body while moving.** Latch `landed` only as a sleep state (all contacts at rest, speed and
   spin below PhysX's sleep thresholds), not as a model switch: a rolling plane, a rover and a sliding
   wreck keep the flight step with their contacts. Lift-off becomes the wheels leaving the ground. Removes
   `ground_pitch`, `Drive::step_turning`'s kinematics and `GROUND_YAW_HOLD_S` (SAS steers through the
   surfaces and wheel steering as in flight). Check: every `editor_planes`/`ksp2_taxi_parity` row, the
   booster plane, and `a_jet_rotates_on_the_stick_and_lifts_off_as_ksp2s`.
4. **Standing on slopes.** With step 3 an upright craft on a slope settles or topples from gravity and its
   contacts; remove `SLOPE_SETTLE_RAD_S` and `SLOPE_TOPPLE_RAD_S`. Check: the T15 slope runs
   (`reference\ksp2-slope`, `landing_on_slopes.rs`).
5. **Hard landings.** Touchdown loads from the wheel and leg springs; remove `SUSPENSION_DECEL`. Check: the
   `drops` and legs runs.
6. **Contact materials.** Replace `collide::RESTITUTION`/`FRICTION` with the stock colliders' physic
   materials (read from the decompile or the pilot). Check: the crash-stack and crush runs.

The cost of step 3 is performance: a parked craft must sleep, or every craft on the ground pays for a
contact solve each tick. PhysX's sleep thresholds (`PhysicsSettings`, read live by the pilot's `settings`
scenario) are the rule to copy.

## Step 1 so far (2026-11-28)

- Done (branch `fix/wheel-springs-in-flight`): the flight contact solver's gear springs carry each wheel's
  resting share at KSP2's sag (`flight::static_sag`) instead of 2 g at full travel under an even share.
- Tried and backed out: standing the wheels on a sphere at `wheel-colliders.json`'s position (the
  `WheelCollider` transform), hung a full `suspension_m` along the part's -Y. The stock jet then rests at
  -1.80 deg in both the drive and the flight step (KSP2 -2.7), its tail strikes at 13.2 deg (KSP2 18.0) and its
  brakes stop holding (the drive's wheels no longer count as on the runway). The geometry the drive uses
  today (the gear's extended box) happens to give KSP2's rest and tail-strike angles; the wheel collider
  needs KSP2's own numbers before it can replace it.
- Next capture: a pilot dump of each gear's `WheelCollider` on the stock jet at rest (world centre, radius,
  `suspensionDistance`, `suspensionSpring.targetPosition`, `springRate`, `damperRate`, the collider's up
  axis, and `wheelState[0].contactDepth`). With it the wheel contact can be placed as KSP2 places it.

### Part 2 attempt (branch `fix/wheel-collider-contacts`, WIP)

- KSP2's wheel geometry is already captured (strike taxi -geo): `colliders.csv` gives each `WheelCollider`'s
  `center` above its `wheelCol` transform (nose 0.0675 m, Mk1 main 0.12) and its radius and suspension;
  `taxi-wheels.csv` `travel_m` is how far the wheel hangs below that centre (nose 0.019 of 0.09, mains 0.066
  of 0.12), so the springs are pushed in 0.78 and 0.45 of their travel (#230 corrects `static_sag`).
- With the wheels as spheres about that hub, the jet set down in flight settles where the drive rests it
  (-2.09 deg; KSP2 -2.7). KSP2's own contacts lie on a line 2.25 deg nose down in its frame, as OSE's do,
  so the last 0.5 deg is not in the wheel geometry: suspects are the frame KSP2's pitch is read in and the
  brakes' load on the springs.
- Open: the tail strike comes at 11.3 deg (KSP2 18.0) once the mains pivot on their wheels instead of their
  boxes, and the editor planes rest 0.5 deg nose down (KSP2 1.4). The gear box gave both by accident.
- Tail strike: with the mains pivoting on their wheel rims, OSE gets 12.4 deg. The Wheesley has no collision
  hull in `assets/own/collision-hulls.json` (the export left it out against its bounds), so it meets the
  runway as its 1.23 m box along its whole length. KSP2 scraped it on its collider at local
  (0, -0.416, 0.255) (strike tail run 6 `strike-contacts.csv`), 0.25 m off its axis, which with the mains'
  wheel contacts gives 18 deg. Fix that hull first (export it, or build it from KSP2's collider), then
  part 2 can land without leaning on the gear box.

## Step 1 done (PR #232); step 2 design

Step 1 landed: wheels with a captured KSP2 collider meet the ground on it, the Wheesley has its hull, and the
stock jet's rest, tail strike and set-down agree with KSP2 (KSP2's runway falls ~0.45 deg along heading 90).

Step 2 splits `Drive::frame` (`wheels.rs`) in two:
- `Wheel::tyre(state, contact_velocity: [fwd, side], load_kn, inputs, h) -> ([fwd, side] kN, spin)`: the
  VehiclePhysics part as it is today (motor, brake, steering slew, slip, Linear friction curve, adherent
  hold, `TireForceSharpness` smoothing), per wheel, from that wheel's own contact velocity and spring load;
- the integration (speed, lateral speed, yaw rate) moves to the caller.
The drive keeps calling it with the velocities it integrates (no behaviour change; `ksp2_taxi_parity`,
the rover runs and `editor_planes` hold it), and `surface::configure_surface` calls it for each wheel in
contact with the contact patch's velocity and the spring force from step 1, pushing the result into
`environment_force_kn`/`environment_torque_knm` at the patch. With step 3 the drive's integration goes.
