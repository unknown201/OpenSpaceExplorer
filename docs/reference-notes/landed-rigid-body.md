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
