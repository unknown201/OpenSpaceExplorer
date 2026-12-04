//! Powered flight in the reference body's inertial frame: translation, attitude and ground response.
//!
//! Part-backed craft receive fuel-resolved engine forces, aerodynamic forces and moments, and current
//! inertia from `structure`. Vessels without parts retain the simplified [`FlightSpec`] propulsion and
//! attitude path. Part-backed surface forces and corner sweeps live in `surface`; the clearance proxy
//! remains for parked/rolling craft and vessels without parts.
//!
//! Frame: body-centred, inertial, Z-up, the body spinning about +Z at `2 pi / rotation_period`. Surface
//! velocity is `v - omega x r`. Atmosphere density follows the body's pressure and temperature curves
//! (`docs/reference-notes/physics-joints-drag.md`). Drag uses resolved per-part forces, or the spec's fallback area.

use crate::bodies::Body;
use bevy_ecs::prelude::*;
use ose_data::{Curve, G0};
use ose_math::DVec3;
use serde::{Deserialize, Serialize};

pub const IDEAL_GAS_CONSTANT: f64 = 8.31447;
/// Below this height above the body's highest terrain KSP2 flies physics in the body's rotating frame
/// (`PhysicsSpaceProvider`: `20000 + mainBody.MaxTerrainHeight`, the body frame instead of the celestial one).
pub const ROTATING_FRAME_ABOVE_TERRAIN_M: f64 = 20_000.0;

/// What KSP2's rotating physics frame adds to a craft's acceleration near the ground, m/s². Below
/// `ROTATING_FRAME_ABOVE_TERRAIN_M` over the highest terrain, PhysX integrates in the body's rotating frame
/// and `InertialFrame.LocalInertialAcceleration` adds nothing for it, so the Coriolis and centrifugal
/// accelerations a rotating frame needs are missing: relative to true motion the craft gains
/// `2 ω × v_surface + ω × (ω × r)`. Traced on a heat-shielded Mk1 pod coming down through 21.5 km at
/// 1,100 m/s eastward: from there KSP2's pod sinks about 0.25 m/s² faster than gravity and drag alone
/// make it, and with this OSE's speed against height matches KSP2's to 0.05% down to the ground.
pub fn rotating_frame_error(
    body: &crate::bodies::Body,
    omega: DVec3,
    r: DVec3,
    v_surface: DVec3,
) -> DVec3 {
    if omega.length_squared() == 0.0
        || r.length() - body.radius_m >= ROTATING_FRAME_ABOVE_TERRAIN_M + body.max_terrain_height_m
    {
        return DVec3::ZERO;
    }
    omega.cross(v_surface) * 2.0 + omega.cross(omega.cross(r))
}
/// The fastest a craft spins, rad/s: KSP2 gives every part's rigidbody `maxAngularVelocity =
/// PhysicsSettings.MaxAngularVelocity` (`RigidbodyBehavior`; 50, read live), and PhysX clamps the solved spin
/// to it each tick. Without it an attitude hold chasing a target that jumps every tick could spin the wheels'
/// craft up without end.
pub const MAX_ANGULAR_VELOCITY: f64 = 50.0;

/// A spin no faster than `MAX_ANGULAR_VELOCITY` (a NaN spin is stopped).
pub fn cap_spin(w: DVec3) -> DVec3 {
    let s = w.length();
    if !s.is_finite() {
        DVec3::ZERO
    } else if s > MAX_ANGULAR_VELOCITY {
        w * (MAX_ANGULAR_VELOCITY / s)
    } else {
        w
    }
}
/// Relative impact speed above this counts as a crash (wheel touchdown uses sink speed).
pub const CRASH_SPEED_MPS: f64 = 12.0;
/// How far over its crash tolerance a part must be struck for the craft behind it to carry on at full speed
/// once it breaks, m/s. KSP2's crash drops (tall stack and pod on tank, 10 to 45 m/s): parts struck 0.6 and
/// 0.9 m/s over their tolerance broke and the craft stopped on them; 5.4 m/s and more over, the craft fell on
/// at full speed and its next layer struck in turn.
pub const CRASH_PASS_THROUGH_MPS: f64 = 3.0;
/// Highest warp allowed while any vessel is under powered flight (the original's physics warp).
pub const MAX_PHYSICS_WARP: u32 = 4;
/// Time warp a craft burning its engines in orbit allows (KSP2 keeps warping under thrust above the atmosphere
/// and the terrain, `VesselComponent.HandleOrbitalPhysicsUnderThrustStart`; our cap: its 10x, 50x and 100x
/// rates, the burn integrated in 0.1 s steps).
pub const MAX_THRUST_WARP: u32 = 100;
/// The longest integration step of a craft burning under time warp, s.
pub const THRUST_WARP_STEP_S: f64 = 0.1;
/// Drag coefficient for the single reference area of a craft (tuned later against drag cubes).
pub const DEFAULT_CD: f64 = 0.35;

/// Fastest turn rate the attitude controller commands, rad/s.
pub const MAX_TURN_RATE: f64 = 1.0;

/// One stage of a craft as the flight model sees it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StageSpec {
    pub stage_id: u32,
    /// Vacuum thrust of the engines running in this stage, kN.
    pub thrust_vac_kn: f64,
    /// Thrust at one atmosphere, kN (Isp scales thrust at constant mass flow).
    pub thrust_asl_kn: f64,
    pub isp_vac_s: f64,
    pub isp_asl_s: f64,
    /// Propellant this stage can burn, t.
    pub propellant_t: f64,
    /// Total mass at the start of the stage with full propellant, t.
    pub start_mass_t: f64,
    /// Transverse moment of inertia about the centre of mass at the start of the stage, t*m^2.
    /// 0 means "no rotation model": the vessel snaps to its commanded attitude.
    #[serde(default)]
    pub moi_tm2: f64,
    /// Control torque from reaction wheels, kN*m (available whenever the vessel is controlled).
    #[serde(default)]
    pub wheel_torque_knm: f64,
    /// Control torque from engine gimbals at full thrust, kN*m (scales with throttle).
    #[serde(default)]
    pub gimbal_torque_knm: f64,
}

/// Rotation properties of one stage, computed from the craft geometry (see the server's flight spec builder).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StageInertia {
    pub moi_tm2: f64,
    pub wheel_torque_knm: f64,
    pub gimbal_torque_knm: f64,
}

/// The craft reduced to what the point-mass model needs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FlightSpec {
    /// Stages in firing order (first to fire first).
    pub stages: Vec<StageSpec>,
    /// Reference area for drag, m^2.
    pub drag_area_m2: f64,
    pub drag_cd: f64,
}

impl FlightSpec {
    /// Build from the staging report; `drag_area_m2` is the largest part cross-section (rough).
    pub fn from_report(
        report: &ose_data::staging::DeltaVReport,
        isp_asl_by_stage: &[f64],
        inertia_by_stage: &[StageInertia],
        drag_area_m2: f64,
    ) -> FlightSpec {
        let mut stages = Vec::new();
        for (i, s) in report.stages.iter().enumerate() {
            if s.thrust_kn <= 0.0 && s.start_mass_t <= 0.0 {
                continue;
            }
            let prop = (s.start_mass_t - s.end_mass_t).max(0.0);
            let isp_vac = if s.delta_v_vacuum_mps > 0.0
                && s.end_mass_t > 0.0
                && s.start_mass_t > s.end_mass_t
            {
                s.delta_v_vacuum_mps / (G0 * (s.start_mass_t / s.end_mass_t).ln())
            } else {
                0.0
            };
            let isp_asl = isp_asl_by_stage.get(i).copied().unwrap_or(isp_vac);
            let thrust_asl = if isp_vac > 0.0 {
                s.thrust_kn * isp_asl / isp_vac
            } else {
                0.0
            };
            stages.push(StageSpec {
                stage_id: s.stage_id as u32,
                thrust_vac_kn: s.thrust_kn,
                thrust_asl_kn: thrust_asl,
                isp_vac_s: isp_vac,
                isp_asl_s: isp_asl,
                propellant_t: prop,
                start_mass_t: s.start_mass_t,
                moi_tm2: inertia_by_stage.get(i).map(|x| x.moi_tm2).unwrap_or(0.0),
                wheel_torque_knm: inertia_by_stage
                    .get(i)
                    .map(|x| x.wheel_torque_knm)
                    .unwrap_or(0.0),
                gimbal_torque_knm: inertia_by_stage
                    .get(i)
                    .map(|x| x.gimbal_torque_knm)
                    .unwrap_or(0.0),
            });
        }
        FlightSpec {
            stages,
            drag_area_m2: drag_area_m2.max(0.1),
            drag_cd: DEFAULT_CD,
        }
    }
}

/// How the vessel points. Surface directions use the local up / east / north frame.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Attitude {
    /// Radially outward.
    Up,
    SurfacePrograde,
    SurfaceRetrograde,
    OrbitPrograde,
    OrbitRetrograde,
    Normal,
    AntiNormal,
    RadialOut,
    RadialIn,
    /// KSP2's SAS buttons with the navball on surface speed (`VesselAutopilot.SetAutopilotSurface`): normal and
    /// anti-normal hold the horizon's north and south, radial out and in hold straight up and down.
    SurfaceNormal,
    SurfaceAntiNormal,
    SurfaceRadialOut,
    SurfaceRadialIn,
    /// Pitch above the horizon (degrees) and compass heading (degrees, 90 = east), surface frame.
    PitchHeading {
        pitch_deg: f64,
        heading_deg: f64,
    },
    /// A fixed direction in the body's inertial frame (normalised on use).
    Fixed(DVec3),
    /// Toward the scheduled burn (the universe keeps the direction current; normalised on use).
    Maneuver(DVec3),
    /// SAS off: nothing holds the attitude; the rotation input turns the vessel and it keeps spinning.
    Free,
    /// Toward the vessel's target, or away from it (the universe keeps the direction current).
    Target(DVec3),
    AntiTarget(DVec3),
}

impl Attitude {
    /// Holds whose direction turns with the orbit: the craft turns once an orbit to keep them.
    pub fn follows_the_orbit(&self) -> bool {
        matches!(
            self,
            Attitude::Up
                | Attitude::SurfacePrograde
                | Attitude::SurfaceRetrograde
                | Attitude::OrbitPrograde
                | Attitude::OrbitRetrograde
                | Attitude::RadialOut
                | Attitude::RadialIn
                | Attitude::SurfaceNormal
                | Attitude::SurfaceAntiNormal
                | Attitude::SurfaceRadialOut
                | Attitude::SurfaceRadialIn
        )
    }
}

/// A craft's hull under a Kerbal's feet: the radius from the body centre the Kerbal's centre stands at on
/// it, m, and the hull's velocity there, inertial m/s.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Deck {
    pub radius_m: f64,
    pub v: DVec3,
    /// Mass of the part underneath, t (a craft resting on another breaks on it as part on part:
    /// `collide::crash_breaks`); 0 for a Kerbal's deck.
    pub part_mass_t: f64,
}

/// A Kerbal standing on something that drops away more than this under it in one tick walked off an edge
/// and falls, m (our own figure; slopes it walks down drop far less).
pub const WALK_OFF_M: f64 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Situation {
    Landed,
    /// Afloat or sitting in the water (`VesselSituations.Splashed`).
    Splashed,
    Flying,
    SubOrbital,
    Orbit,
    Escaping,
    Crashed,
}

/// Standard gravity, m/s² (KSP2 divides by it: its `0.10197162129779283`).
pub const G0_MPS2: f64 = ose_data::G0;

/// How many steps the g-force averages over (KSP2's `_accelSmoothingMaxNumSamples`).
pub const GEE_SAMPLES: usize = 20;

/// The g-force the crew feels, as KSP2 works it out (`VesselComponent.UpdateAcceleration`): the change of the
/// orbital (inertial) velocity over each step, averaged over the last `GEE_SAMPLES` steps, less gravity, in
/// g. At rest on the ground that is the ground holding the craft up (about 1 g); falling freely or coasting
/// in orbit it is 0.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GeeForce {
    samples: std::collections::VecDeque<DVec3>,
    /// The latest reading, g.
    pub g: f64,
}

impl GeeForce {
    /// One step: the inertial velocity before and after it, how long it was, and gravity's pull (m/s²) over
    /// it.
    pub fn note(&mut self, v_before: DVec3, v_after: DVec3, dt: f64, gravity: DVec3) {
        if dt.is_nan() || dt <= 0.0 {
            return;
        }
        if self.samples.len() == GEE_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((v_after - v_before) * (1.0 / dt));
        let n = self.samples.len() as f64;
        let mean = self.samples.iter().fold(DVec3::ZERO, |a, s| a + *s) * (1.0 / n);
        self.g = (mean - gravity).length() / G0_MPS2;
    }

    /// Start over (a new vessel, or one that jumped: docking, a sphere-of-influence change).
    pub fn reset(&mut self) {
        self.samples.clear();
        self.g = 0.0;
    }
}

/// Powered-flight state. While present the vessel is integrated here and its `OnRails` orbit is refreshed
/// from `(r, v)` each step so everything that reads orbits keeps working.
#[derive(Component, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Powered {
    pub spec: FlightSpec,
    /// Acceleration other than gravity (thrust, drag, lift) over the last integration step, m/s², in the
    /// reference body's inertial frame. Zero at rest on the ground or as a wreck. Streamed so a client can
    /// extrapolate a powered vessel between snapshots without flying it.
    #[serde(default)]
    pub accel_ng_mps2: DVec3,
    /// The g-force the crew feels (KSP2's `VesselComponent.geeForce`), worked out after each step.
    #[serde(skip)]
    pub gee: GeeForce,
    /// Index into `spec.stages` of the stage currently able to burn; `>= len` when all are spent.
    pub stage: usize,
    pub propellant_t: f64,
    pub mass_t: f64,
    pub r: DVec3,
    pub v: DVec3,
    pub throttle: f64,
    pub attitude: Attitude,
    pub landed: bool,
    /// Held by a live ground launch clamp.
    #[serde(default)]
    pub ground_anchored: bool,
    /// Standing on its landing legs or gear this step (their feet press the ground): the original reports
    /// that as Landed although the craft is held up by the suspension, not resting on the surface.
    #[serde(default)]
    pub ground_contact: bool,
    pub crashed: bool,
    /// In the water (`Splashed`): some part is under the sea surface and it is not standing on the ground.
    #[serde(default)]
    pub splashed: bool,
    /// Universal time since which the vessel has been coasting above the atmosphere (for the rails handoff).
    pub coasting_since: Option<f64>,
    /// Thrust axis, unit vector in the body-centred inertial frame.
    #[serde(default = "default_facing")]
    pub facing: DVec3,
    /// Transverse angular velocity, rad/s, inertial; axial spin is stored in `roll_rate`.
    #[serde(default)]
    pub angvel: DVec3,
    /// Fraction of the current stage's engines still attached (engines can break off).
    #[serde(default = "one")]
    pub thrust_scale: f64,
    /// Share of supplied thrust from engines that cannot be throttled (solid boosters).
    #[serde(default)]
    pub locked_thrust_fraction: f64,
    /// Drag `Cd * A` from the part drag cubes for the current airflow, m^2; `None` uses the spec's
    /// reference area and coefficient.
    #[serde(default)]
    pub drag_cda_m2: Option<f64>,
    /// Transient resolved vector drag from the parts; recomputed each physics step.
    #[serde(skip)]
    pub aero_drag_kn: Option<DVec3>,
    /// Fraction of the reaction wheel torque that has power.
    #[serde(default = "one")]
    pub wheel_scale: f64,
    /// False for an uncrewed vessel whose probe cores have no power: no steering, no throttle.
    #[serde(default = "yes")]
    pub controlled: bool,
    /// The first stage has been fired. A craft on the launch pad starts unlit, as in the original: the
    /// throttle does nothing until the first stage press lights it (and that press drops nothing).
    #[serde(default = "yes")]
    pub ignited: bool,
    /// How the craft meets the ground, from its parts (0 without a part structure: a point at the centre of
    /// mass, crashing above `CRASH_SPEED_MPS`): centre of mass height above the lowest point standing upright,
    /// the radius of what it stands on, and the crash tolerance of the parts it lands on.
    #[serde(default)]
    pub ground_clearance_m: f64,
    #[serde(default)]
    pub footprint_m: f64,
    #[serde(default)]
    pub crash_tolerance_mps: f64,
    /// Fell over on landing: lying on its side, it cannot lift off.
    #[serde(default)]
    pub tipped: bool,
    /// A Kerbal on EVA: on the ground, the throttle with a level attitude walks instead of firing the pack.
    #[serde(default)]
    pub walker: bool,
    /// What a Kerbal stands on besides the ground (a craft's hull under its feet), found before each step.
    #[serde(skip)]
    pub deck: Option<Deck>,
    /// Authored EVA settings, preserved in saves; old EVA saves are migrated on restore.
    #[serde(default)]
    pub jetpack: Option<ose_data::Jetpack>,
    /// Driving on wheels (rovers).
    #[serde(default)]
    pub drive: Drive,
    /// Roll about the vessel axis from the horizon reference, radians, and the roll input (-1..1, Q/E).
    #[serde(default)]
    pub roll_rad: f64,
    #[serde(default)]
    pub roll_input: f64,
    /// Action groups (lights, RCS, abort, custom 1..10).
    #[serde(default)]
    pub groups: ActionGroups,
    /// Rotation input with SAS off (`Attitude::Free`), each -1..1, held: pitch turns the nose toward
    /// craft +Z, yaw toward craft +X, roll is clockwise about the nose. And the roll rate it builds, rad/s.
    #[serde(default)]
    pub rotation_input: DVec3,
    #[serde(default)]
    pub raw_rotation_input: Option<DVec3>,
    /// Legacy scalar-flight steering flag; part-backed controls use the reference SAS state.
    #[serde(default)]
    pub manual_steering: bool,
    #[serde(default)]
    pub sas: crate::sas::Sas,
    /// Last normalized physics-axis command (pitch, roll, mirrored yaw).
    #[serde(default)]
    pub control_axes: DVec3,
    #[serde(default)]
    pub part_controls: Vec<(u16, ose_data::flight_geometry::PartControl)>,
    #[serde(default)]
    pub control_point: Option<u16>,
    #[serde(default = "identity_control_rotation")]
    pub control_rotation: [f64; 4],
    #[serde(default = "one")]
    pub sas_warp: f64,
    #[serde(default)]
    pub roll_rate: f64,
    /// Control trim (Alt+WASD/QE): pitch, yaw, roll, each -1..1, held; added to the rotation input and to
    /// the control surfaces' deflection.
    #[serde(default)]
    pub trim: DVec3,
    /// The craft's +Z, inertial, while the pilot turns it about its own axes (SAS off, or keys held over a
    /// hold): it turns with the craft, so a held yaw stays a yaw. Zero otherwise (`vessel_top` then works
    /// it out from the horizon and `roll_rad`).
    #[serde(default)]
    pub own_top: DVec3,
    /// Someone asked for this vessel's per-part lift and drag (the aero overlay).
    #[serde(default)]
    pub aero_overlay: bool,
    /// RCS thrusters (with the RCS group on they translate the vessel and help turn it).
    #[serde(default)]
    pub rcs: RcsState,
    /// A Kerbal on EVA: running (held) and a jump asked for (taken on the ground).
    #[serde(default)]
    pub eva_run: bool,
    #[serde(default)]
    pub eva_jump: bool,
    /// In the air from a jump (the throttle still walks, it does not fire the pack).
    #[serde(default)]
    pub eva_hop: bool,
    /// How far the pace has moved from the walk (0) to the run (1).
    #[serde(default)]
    pub eva_sprint: f64,
    /// What is left of a jump's push, s.
    #[serde(default)]
    pub eva_push_s: f64,
    /// How fast a Kerbal on the ground turns toward the way it walks, rad/s (KSP2's `RotateForwardAngularVelocity`).
    #[serde(default)]
    pub eva_turn_rad_s: f64,
    /// A Kerbal in the water (`crate::swim`): its water-drag state while it floats, `None` out of the water.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eva_water: Option<crate::swim::InWater>,
    /// The player's camera while flying a Kerbal's jetpack: its forward and up, unit vectors in the same
    /// inertial frame as `facing` (`EvaCamera`, protocol 82). The pack's push is read against it and the Kerbal
    /// turns to face along it (`JetpackKerbalCharacterStateHandler.UpdateInputCameraFeatures`).
    #[serde(skip)]
    pub eva_camera: Option<(DVec3, DVec3)>,
    /// KSP2's `_isAlignToCameraAllowed`: set by a push, cleared once the Kerbal faces the camera.
    #[serde(skip)]
    pub eva_align: bool,
    /// Body lift and wings/surfaces this step (including surface drag), kN, inertial, and the
    /// airflow's torque about the centre of mass, kN·m, inertial.
    #[serde(default)]
    pub lift_kn: DVec3,
    #[serde(default)]
    pub aero_torque_knm: DVec3,
    /// Steering torque the control surfaces can give in the airflow now, kN·m, and the steering asked for
    /// this step as a share of the full turning torque about each inertial axis (-1..1; the control surfaces
    /// deflect to it).
    #[serde(default)]
    pub surface_torque_knm: f64,
    #[serde(default)]
    pub steer_cmd: DVec3,
    /// The burning stage's engines breathe air (jets), and whether the vessel has intakes.
    #[serde(default)]
    pub jet: Option<Jet>,
    #[serde(default)]
    pub intakes: bool,
    /// Lies level on the ground (a plane): its axis along its compass heading (`drive.heading_rad`), its
    /// craft +Z down.
    #[serde(default)]
    pub level: bool,
}

/// `atmCurve` takes air density relative to Kerbin's sea level: PartComponentModule_Engine.ModifyFlow
/// evaluates it at `atmDensity * 0.8163265306122448` (1 / 1.225 kg/m^3).
pub const JET_DENSITY_SCALE: f64 = 0.816_326_530_612_244_8;

/// How a jet's thrust follows the flight: against Mach and against air density, softly capped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Jet {
    pub vel_curve: Option<Curve>,
    pub atm_curve: Option<Curve>,
    /// `flowMultCap` and `flowMultCapSharpness` (`ose_data::EngineMode`); `None`: uncapped.
    #[serde(default)]
    pub flow_mult_cap: Option<f64>,
    #[serde(default = "two")]
    pub flow_mult_cap_sharpness: f64,
}

fn two() -> f64 {
    2.0
}

impl Jet {
    /// The jet curves of an air-breathing engine mode.
    pub fn of(mode: &ose_data::EngineMode) -> Jet {
        Jet {
            vel_curve: mode.vel_curve.clone(),
            atm_curve: mode.atm_curve.clone(),
            flow_mult_cap: mode.flow_mult_cap,
            flow_mult_cap_sharpness: mode.flow_mult_cap_sharpness,
        }
    }

    /// Share of rated thrust at `mach` in air of `density` (kg/m^3), the original's `FlowMultiplier`
    /// (`PartComponentModule_Engine.ModifyFlow`): Mach curve times density curve, and past `flowMultCap`
    /// only `cap + excess / (sharpness + excess / cap)`, so a RAPIER near Mach 3.7 gets 4.4x its rated flow
    /// rather than the curves' 8.5x. Nothing without oxygen or intakes.
    pub fn factor(&self, mach: f64, density: f64, oxygen: bool, intakes: bool) -> f64 {
        if !oxygen || !intakes || density <= 0.0 {
            return 0.0;
        }
        let v = self
            .vel_curve
            .as_ref()
            .map(|c| c.evaluate(mach))
            .unwrap_or(1.0);
        let a = self
            .atm_curve
            .as_ref()
            .map(|c| c.evaluate(density * JET_DENSITY_SCALE))
            .unwrap_or(1.0);
        let mut flow = v * a;
        if let Some(cap) = self.flow_mult_cap.filter(|c| *c > 0.0) {
            if flow > cap {
                let excess = flow - cap;
                flow = cap + excess / (self.flow_mult_cap_sharpness + excess / cap);
            }
        }
        flow.max(0.0)
    }
}

/// A vessel's RCS: what its thrusters can do (from its parts) and how they are used.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RcsState {
    #[serde(default)]
    pub precision: bool,
    /// Thrust the thrusters give along any one direction, kN, and the torque they give about the centre
    /// of mass, kN·m.
    pub thrust_kn: f64,
    pub torque_knm: f64,
    /// Isp in vacuum and at sea level, s.
    pub isp_vac_s: f64,
    pub isp_asl_s: f64,
    /// Translation input in craft axes (x right, y fore along the nose, z top), each -1..1, held.
    pub translate: DVec3,
    /// Share of full thrust delivered this step (translation plus turning), and the share of requested
    /// propellant delivered (0..1). Part-backed craft resolve this before motion.
    pub usage: f64,
    pub powered: f64,
}

impl Default for RcsState {
    fn default() -> Self {
        RcsState {
            precision: false,
            thrust_kn: 0.0,
            torque_knm: 0.0,
            isp_vac_s: 0.0,
            isp_asl_s: 0.0,
            translate: DVec3::ZERO,
            usage: 0.0,
            powered: 1.0,
        }
    }
}

/// Local north (east when the vessel axis is north-south) made perpendicular to `facing`: the craft's top
/// with no roll.
pub fn roll_reference(facing: DVec3, up: DVec3) -> DVec3 {
    let (_, east, north) = surface_frame(up);
    for d in [north, east] {
        let across = d - facing * d.dot(facing);
        if across.length_squared() > 1e-6 {
            return across.normalized();
        }
    }
    up
}

/// The craft's +Z in flight: the roll reference turned by its roll. For a level craft (a plane, whose +Z
/// is its belly) the reference is down across the axis, so it flies wings level.
pub fn vessel_top(p: &Powered) -> DVec3 {
    let own = p.own_top - p.facing * p.own_top.dot(p.facing);
    if own.length_squared() > 0.25 {
        return own.normalized();
    }
    let (base, side) = top_reference(p);
    let (sr, cr) = p.roll_rad.sin_cos();
    base * cr + side * sr
}

/// The craft's +Z with no roll, and the way roll turns it (`facing` x that).
fn top_reference(p: &Powered) -> (DVec3, DVec3) {
    let up = p.r.normalized();
    let base = if p.level {
        let down = -up - p.facing * (-up).dot(p.facing);
        if down.length_squared() > 1e-6 {
            down.normalized()
        } else {
            roll_reference(p.facing, up)
        }
    } else {
        roll_reference(p.facing, up)
    };
    (base, p.facing.cross(base))
}

/// Right-handed craft axes in the inertial frame, including roll.
pub fn vessel_basis(p: &Powered) -> (DVec3, DVec3, DVec3) {
    let top = vessel_top(p);
    (p.facing.cross(top), p.facing, top)
}

pub fn control_basis(p: &Powered) -> (DVec3, DVec3, DVec3) {
    let (x, y, z) = vessel_basis(p);
    let world = |v: DVec3| x * v.x + y * v.y + z * v.z;
    (
        world(crate::aero::rotate(
            p.control_rotation,
            DVec3::new(1., 0., 0.),
        )),
        world(crate::aero::rotate(
            p.control_rotation,
            DVec3::new(0., 1., 0.),
        )),
        world(crate::aero::rotate(
            p.control_rotation,
            DVec3::new(0., 0., 1.),
        )),
    )
}
fn identity_control_rotation() -> [f64; 4] {
    [0., 0., 0., 1.]
}

pub fn set_vessel_top(p: &mut Powered, top: DVec3) {
    p.own_top = DVec3::ZERO;
    let (base, side) = top_reference(p);
    p.roll_rad = top.dot(side).atan2(top.dot(base));
}

/// How fast a vessel rolls at full input, rad/s (scaled by its reaction wheels' power).
pub const ROLL_RATE_RAD_S: f64 = 0.5;

/// A vessel's action groups and what they are set to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionGroups {
    pub lights: bool,
    pub rcs: bool,
    /// Abort fired: throttle cut and parachutes armed.
    pub abort: bool,
    /// Custom groups 1..10 (the 0 key is the tenth).
    pub custom: [bool; 10],
}

/// A vessel's wheels and how it is being driven. On the ground the wheels' motors, brakes and steering
/// push it through its tyres (`crate::wheels`): it moves along and across its drive direction and turns.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Drive {
    /// The wheels it stands on (from its parts; empty without any).
    pub wheels: Vec<DriveWheel>,
    /// Which way it drives, craft axes (x, z): the root part's pointing direction laid flat.
    pub forward: [f64; 2],
    /// Spread of the wheels along that direction, m.
    pub wheelbase_m: f64,
    /// Wheel throttle (-1 back .. 1 forward), steering (-1 left .. 1 right) and brakes.
    pub throttle: f64,
    pub steer: f64,
    pub brakes: bool,
    /// Speed along the drive direction, m/s, and the compass heading of the craft's +Z axis, radians
    /// clockwise from north.
    pub speed_mps: f64,
    pub heading_rad: f64,
    /// Speed to the right of the drive direction, m/s, and how fast the heading turns, rad/s (clockwise).
    #[serde(default)]
    pub lateral_mps: f64,
    #[serde(default)]
    pub yaw_rate_rad_s: f64,
    /// Moment of inertia about the vertical through the centre of mass, t·m² (0: from the wheels).
    #[serde(default)]
    pub yaw_inertia_tm2: f64,
    /// Height of the centre of mass over the wheels' contact, m (0: the weight is not shifted), and the
    /// craft's acceleration along and across its drive direction at the last wheel step, m/s²: the
    /// load on each wheel follows them, as each KSP2 wheel's suspension load does.
    #[serde(default)]
    pub cg_height_m: f64,
    #[serde(default)]
    pub acceleration_mps2: [f64; 2],
    /// A level craft's pitch on its gear (nose up from level), rad, how fast it changes, rad/s, and its
    /// pitch moment of inertia about the centre of mass, t·m².
    #[serde(default)]
    pub pitch_rad: f64,
    #[serde(default)]
    pub pitch_rate_rad_s: f64,
    #[serde(default)]
    pub pitch_inertia_tm2: f64,
    /// A level craft's centre of mass over where it rests on its springs, m, and how fast it moves, m/s.
    #[serde(default)]
    pub heave_m: f64,
    #[serde(default)]
    pub heave_rate_mps: f64,
    /// Where a level craft's pitch rests on its gear, rad (KSP2's Stock04_Jet stands 2.7° nose down on its
    /// short nose leg), and how far it can rotate its nose up on its main gear before its tail meets the
    /// runway (18.0° for the jet, its engine scraping): from its parts' shapes (`Structure::sync_drive`).
    #[serde(default)]
    pub rest_pitch_rad: f64,
    #[serde(default = "max_rotate_rad")]
    pub max_pitch_rad: f64,
    /// Share of the motors' charge that was delivered (0..1).
    pub powered: f64,
}

impl Default for Drive {
    fn default() -> Self {
        Drive {
            wheels: Vec::new(),
            forward: [0.0, 1.0],
            wheelbase_m: 1.0,
            throttle: 0.0,
            steer: 0.0,
            brakes: false,
            speed_mps: 0.0,
            heading_rad: 0.0,
            lateral_mps: 0.0,
            yaw_rate_rad_s: 0.0,
            yaw_inertia_tm2: 0.0,
            cg_height_m: 0.0,
            acceleration_mps2: [0.0, 0.0],
            pitch_rad: 0.0,
            pitch_rate_rad_s: 0.0,
            pitch_inertia_tm2: 0.0,
            heave_m: 0.0,
            heave_rate_mps: 0.0,
            rest_pitch_rad: 0.0,
            max_pitch_rad: MAX_ROTATE_RAD,
            powered: 1.0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DriveWheel {
    pub radius_m: f64,
    /// Drive torque against rim speed, kN·m (`None`: a free wheel), and its charge use at full drive.
    pub torque_knm: Option<ose_data::Curve>,
    pub ec_per_s: f64,
    pub brake_knm: f64,
    /// It steers (a steerable wheel with its steering on), the other way round (`SteeringInvert`), and, with
    /// `AutoSteeringAdjust` off, at a set angle (degrees) and response.
    pub steers: bool,
    #[serde(default)]
    pub steer_invert: bool,
    #[serde(default)]
    pub steer_manual: Option<(f64, f64)>,
    /// Its motor switched off (`motorEnabled`) or reversed (`motorInverted`); with traction control off
    /// (`autoTorque`) its drive limit, a fraction (`driveLimiter`; `None`: the limit follows gravity); and its
    /// brake strength as a share of the brakes' torque (`BrakeTweakable`; `None`: all of it).
    #[serde(default)]
    pub motor_off: bool,
    #[serde(default)]
    pub motor_invert: bool,
    #[serde(default)]
    pub drive_limit: Option<f64>,
    #[serde(default)]
    pub brake_share: Option<f64>,
    /// Where it stands from the centre of mass, m (forward along the drive direction, right of it).
    #[serde(default)]
    pub at_m: [f64; 2],
    /// How far its suspension is pushed in under the craft at rest, m (`static_sag`).
    #[serde(default)]
    pub sag_m: f64,
    /// Its tyre and response settings, and what it is doing.
    #[serde(default)]
    pub dynamics: ose_data::WheelDynamics,
    #[serde(default)]
    pub state: crate::wheels::WheelState,
}

/// A plane on its main gear rotates its nose up at most this far, rad (its tail meets the runway).
pub const MAX_ROTATE_RAD: f64 = 0.21;
fn max_rotate_rad() -> f64 {
    MAX_ROTATE_RAD
}
/// Below this speed a level craft's autopilot leaves its elevators alone on the ground, m/s.
pub const GROUND_ROTATE_MIN_MPS: f64 = 20.0;

/// Below this speed along the ground a level craft on its wheels may come to rest (`landed`), m/s:
/// faster, or pushed, it rolls as a rigid body on its wheel contacts.
pub const ROLLING_REST_MPS: f64 = 0.05;

/// Where a wheel's `WheelCollider` sits from its `wheelCol` transform (its `center`, in the part's axes:
/// the wheel hangs below it along the part's -Y), m. KSP2's own colliders, `colliders.csv` of the strike
/// gear capture (2026-12-02, every wheel and gear part on the truck's roof). Wheels not listed stand on their
/// part's box.
pub fn wheel_collider_centre(part_id: &str) -> Option<[f64; 3]> {
    Some(match part_id {
        "wheel_0v_rover" => [0.07, 0.195, 0.0],
        "wheel_1v_rover" => [0.24, 0.1, 0.0],
        "wheel_2v_rover_ruggedized" => [0.331, 0.14, 0.0],
        "wheel_3v_rover" => [0.0, 0.125, 0.0],
        "wheel_2v_truck" => [0.0, 0.22, 0.0],
        "landinggear_0v_steerable" => [0.0, 0.0675, 0.0],
        "landinggear_1v" => [0.0, 0.12, 0.0],
        "landinggear_1v_fixed" => [0.0, 0.04, 0.0],
        "landinggear_2v" => [0.0, 0.178, 0.0],
        "landinggear_3v" => [0.0, 0.2944, 0.0],
        "landinggear_4v" => [0.0, 0.4158, 0.0],
        _ => return None,
    })
}

/// The share of its travel a wheel's suspension is pushed in under the craft at rest. KSP2's automatic
/// spring (`Module_WheelSuspension.SuspensionSpringUpdate`) is sized for the load each wheel carries; on the
/// stock jet at rest (strike taxi -geo, `taxi-wheels.csv`) the nose wheel hangs 0.019 m of its 0.09 below its
/// collider and the Mk1 mains 0.066 of their 0.12: pushed in 0.071 and 0.054.
pub fn static_sag(part_id: &str) -> f64 {
    match part_id {
        "landinggear_0v_steerable" => 0.784,
        "wheel_0v_rover" => 0.52,
        _ => 0.45,
    }
}

/// A level craft rolling on its gear pitches and bobs on its wheels' springs as the forces on it turn and
/// lift it, as KSP2's rigid body does on its wheel colliders: the airflow's moment about the centre of mass
/// (the elevators and wings, deflected by the stick), lift against weight, the push along the runway at the
/// height of the centre of mass, and each wheel's spring, critically damped and pushed in by its share of
/// the weight where the craft rests (`static_sag`). The nose comes up once they turn it up against the
/// weight ahead of the main gear: the stock jet about a second after a full stick at 60 m/s, a craft with its
/// mains far behind its centre of mass not at all. A wheel off the ground pushes nothing; the tail stops the
/// nose at `Drive::max_pitch_rad`. An autopilot direction (pitch and heading, prograde ...) moves the
/// stick. Returns the pitch, rad, and the stick (-1 .. 1, nose up) the control surfaces follow.
fn ground_pitch(
    p: &mut Powered,
    body: &Body,
    flat: DVec3,
    up: DVec3,
    thrust_kn: f64,
    omega: f64,
    dt: f64,
) -> (f64, f64) {
    let speed = p.drive.speed_mps.abs();
    let (rest, top) = (
        p.drive.rest_pitch_rad,
        p.drive.max_pitch_rad.max(p.drive.rest_pitch_rad),
    );
    let steered = !matches!(p.attitude, Attitude::Free | Attitude::Fixed(_));
    let pilot = (p.rotation_input.x + p.trim.x).clamp(-1.0, 1.0);
    let stick = if !p.controlled {
        0.0
    } else if pilot != 0.0 || !steered || speed <= GROUND_ROTATE_MIN_MPS {
        pilot
    } else {
        // the autopilot's stick toward its pitch, critically damped
        let want = attitude_direction(p.attitude, p.r, p.v, omega)
            .dot(up)
            .clamp(-1.0, 1.0)
            .asin()
            .clamp(rest, top);
        ((want - p.drive.pitch_rad) * 4.0 - p.drive.pitch_rate_rad_s).clamp(-1.0, 1.0)
    };
    let g = body.mu / p.r.length_squared();
    let m = p.mass_t;
    if p.drive.wheels.is_empty() || m <= 0.0 {
        return (p.drive.pitch_rad, stick);
    }
    // each wheel's share of the weight where the craft rests, and its spring and damper
    let shares = {
        let (acc, pitch) = (p.drive.acceleration_mps2, p.drive.pitch_rad);
        p.drive.acceleration_mps2 = [0.0, 0.0];
        p.drive.pitch_rad = rest;
        let s = p.drive.load_shares(m, g);
        p.drive.acceleration_mps2 = acc;
        p.drive.pitch_rad = pitch;
        s
    };
    let axis = flat.cross(up).normalized();
    let aero = p.aero_torque_knm.dot(axis);
    let air = p.lift_kn + p.aero_drag_kn.unwrap_or(DVec3::ZERO);
    // along the runway: the push that does not go into speeding the craft up (thrust and air less mass
    // times acceleration) is the tyres', at the runway, the height of the centre of mass below it
    let along = thrust_kn * p.facing.dot(flat) + air.dot(flat) - m * p.drive.acceleration_mps2[0];
    let height = p.drive.cg_height_m.max(0.0);
    let inertia = p.drive.pitch_inertia_tm2.max(1e-3);
    // small steps: the springs are stiff
    let n = 10;
    let h = dt / n as f64;
    let (mut z, mut vz) = (p.drive.heave_m, p.drive.heave_rate_mps);
    let (mut th, mut w) = (p.drive.pitch_rad - rest, p.drive.pitch_rate_rad_s);
    for _ in 0..n {
        let mut lift = air.dot(up) - m * g;
        let mut moment = aero - height * along;
        for (wheel, share) in p.drive.wheels.iter().zip(&shares) {
            let x = wheel.at_m[0];
            let sag = wheel.sag_m.max(0.01);
            let load = share * g;
            let pushed = sag - (z + x * th);
            if pushed <= 0.0 || load <= 0.0 {
                continue;
            }
            let k = load / sag;
            let c = 2.0 * (k * share).sqrt();
            let push = (k * pushed - c * (vz + x * w)).max(0.0);
            lift += push;
            moment += push * x;
        }
        vz += lift / m * h;
        z += vz * h;
        w += moment / inertia * h;
        th += w * h;
        if th + rest >= top {
            th = top - rest;
            w = w.min(0.0);
        }
    }
    p.drive.heave_m = z;
    p.drive.heave_rate_mps = vz;
    p.drive.pitch_rad = rest + th;
    p.drive.pitch_rate_rad_s = w;
    (rest + th, stick)
}

/// The horizontal direction of compass heading `heading_rad` (clockwise from north) at `r`.
pub fn heading_dir(r: DVec3, heading_rad: f64) -> DVec3 {
    let (_, east, north) = surface_frame(r);
    north * heading_rad.cos() + east * heading_rad.sin()
}

/// The compass heading (clockwise from north) of a direction at `r`.
pub fn heading_of(r: DVec3, d: DVec3) -> f64 {
    let (_, east, north) = surface_frame(r);
    d.dot(east)
        .atan2(d.dot(north))
        .rem_euclid(std::f64::consts::TAU)
}

impl Drive {
    /// The craft's +Z axis on the ground at `r` (the roll reference of a standing craft).
    pub fn roll_ref(&self, r: DVec3) -> DVec3 {
        let (_, east, north) = surface_frame(r);
        north * self.heading_rad.cos() + east * self.heading_rad.sin()
    }

    /// The direction it drives in on the ground at `r`.
    pub fn direction(&self, r: DVec3) -> DVec3 {
        let (up, _, _) = surface_frame(r);
        // `forward` is in vessel axes, whose z is the craft's -Z: the roll reference (the craft's +Z) turned
        // round. The Inquisitive Rover drives toward its craft -Z, its narrow steering pair leading, as in KSP2
        let z = -self.roll_ref(r);
        let x = up.cross(z);
        (z * self.forward[1] + x * self.forward[0]).normalized()
    }
}

/// A Kerbal's walking speed at full throttle, m/s (the original's run is about this).
pub const WALK_SPEED_MPS: f64 = 0.8;
/// Running (Shift) and the jump: the original's `RunMoveSpeed`; the jump's push up is our own (the original
/// pushes for `JumpInitialForceDuration`), forward it carries the run times `JumpRunMoveForceMagnitudeMultiplier`.
pub const RUN_SPEED_MPS: f64 = 2.2;
pub const JUMP_RUN_MULTIPLIER: f64 = 1.2;
/// `NormalToSprintLerpSpeed`: the pace moves from the walk to the run (and back) at this share per second.
pub const SPRINT_LERP_PER_S: f64 = 4.0;
/// The jump is a push, not a launch speed (JumpKerbalCharacterStateHandler): `JumpForceMagnitudeCurve`
/// (1.36 kN at every gravity) straight up from the animation's jump impulse, for `JumpInitialForceDuration`
/// (0.25 s) and `JumpExtendForceDuration` (0.06 s) more while the key is held, its timers running from the
/// press. KSP2 trace run 14 pushes for 0.286 s (4.33 m/s^2 net, up to 1.239 m/s) and rises 0.277 m.
pub const JUMP_FORCE_KN: f64 = 1.36;
pub const JUMP_PUSH_S: f64 = 0.286;
/// KSP2 sets a walking Kerbal's velocity to its pace every tick and the physics step's ground friction then
/// takes some back before it moves: KSP2 trace run 14 (walk set to 0.8 m/s, run to 2.2) moves at 0.65 and
/// 2.05 m/s, the same 0.15 m/s a 0.02 s tick, which is this friction coefficient times gravity times the tick.
pub const KERBAL_GROUND_FRICTION: f64 = 0.765;
/// How a Kerbal turns to face the way it walks (`MoveGroundKerbalCharacterStateHandler.ProcessOnGroundMoveRotate`,
/// the installed eva_kerbal part's Data_Kerbal): toward `WalkRotateAngularSpeed` (800 deg/s) at
/// `WalkRotateChangeAngularSpeed` (500 deg/s^2), the run's 1000 and 600, eased between them with the pace.
pub const WALK_TURN_DEG_S: f64 = 800.0;
pub const WALK_TURN_CHANGE_DEG_S2: f64 = 500.0;
pub const RUN_TURN_DEG_S: f64 = 1000.0;
pub const RUN_TURN_CHANGE_DEG_S2: f64 = 600.0;

/// A Kerbal's forward, level about `up`, turned toward `want` as KSP2's `ProcessRotateUsingAngularVelocity`
/// does: the turn rate approaches `max` at `change` a second, never past the remaining angle. Returns the new
/// forward and turn rate.
pub fn turn_kerbal(
    forward: DVec3,
    want: DVec3,
    up: DVec3,
    rate_rad_s: f64,
    max_rad_s: f64,
    change_rad_s2: f64,
    dt: f64,
) -> (DVec3, f64) {
    let angle = forward.dot(want).clamp(-1.0, 1.0).acos();
    // KSP2's `RotateDesiredDirectionEqualAngle` threshold (0.999998 on the dot product)
    if forward.dot(want) >= 0.999998 || dt <= 0.0 {
        return (want, 0.0);
    }
    let rate = if rate_rad_s < max_rad_s {
        (rate_rad_s + change_rad_s2 * dt).min(max_rad_s)
    } else {
        (rate_rad_s - change_rad_s2 * dt).max(max_rad_s)
    };
    let rate = rate.min(angle / dt);
    // about up (the fallback axis when it faces straight away)
    let axis = forward.cross(want);
    let sign = if axis.length() > 1e-9 && axis.dot(up) < 0.0 {
        -1.0
    } else {
        1.0
    };
    let turned = rotate(forward, up * (sign * rate), dt);
    let level = (turned - up * turned.dot(up)).normalized();
    (level, rate)
}

/// The level part of `v` about `up`, or `None` when `v` points (near) along `up`.
pub(crate) fn level_of(v: DVec3, up: DVec3) -> Option<DVec3> {
    let l = v - up * v.dot(up);
    (l.length() > 1e-6).then(|| l.normalized())
}

/// How fast the attitude hold stops a rolling craft's yaw, s (a stability-assist time constant).
pub const GROUND_YAW_HOLD_S: f64 = 0.25;

fn yes() -> bool {
    true
}

fn one() -> f64 {
    1.0
}

/// The flight state of a vessel that is on rails: stage, propellant and mass are kept so the vessel can
/// be put back under power (a burn from orbit, a descent) with what it had left. `r`/`v` are stale while
/// dormant and are refreshed from the rails orbit on wake.
#[derive(Component, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Dormant(pub Powered);

#[derive(Clone, Debug, PartialEq)]
pub struct Atmo {
    pub depth_m: f64,
    /// Jets breathe it.
    pub oxygen: bool,
    pub pressure_kpa: Curve,
    pub temperature_k: Curve,
    pub molar_mass: f64,
    /// `atmosphereAdiabaticIndex`: 1.4 for Kerbin's and Laythe's air, 1.2 for Eve's and Duna's, 1.43 for Jool's.
    pub adiabatic_index: f64,
}

impl Atmo {
    pub fn pressure_kpa(&self, alt_m: f64) -> f64 {
        if alt_m >= self.depth_m {
            0.0
        } else {
            self.pressure_kpa.evaluate(alt_m).max(0.0)
        }
    }
    /// Speed of sound, m/s: `AeroUtilities.GetSoundSpeed`, sqrt(adiabatic index x pressure / density), which for
    /// the ideal gas is sqrt(index x R x T / M) with the body's own index (it was 1.4 everywhere: 8% fast on Eve,
    /// Duna and Jool, so Mach, drag and heating were read too low there).
    pub fn speed_of_sound(&self, alt_m: f64) -> f64 {
        let t = self.temperature_k.evaluate(alt_m.min(self.depth_m));
        // none in air thinner than 1e-7 kg/m^3 (Kerbin's top 400 m): no Mach there, so no re-entry heat
        if t <= 0.0
            || self.molar_mass <= 0.0
            || self.pressure_kpa(alt_m) <= 0.0
            || self.density(alt_m) <= 1e-7
        {
            return 0.0;
        }
        (self.adiabatic_index * IDEAL_GAS_CONSTANT * t / self.molar_mass).sqrt()
    }

    pub fn density(&self, alt_m: f64) -> f64 {
        let p = self.pressure_kpa(alt_m);
        let t = self.temperature_k.evaluate(alt_m);
        if p <= 0.0 || t <= 0.0 {
            0.0
        } else {
            p * 1000.0 * self.molar_mass / (IDEAL_GAS_CONSTANT * t)
        }
    }
}

/// Terrain height model attached to bodies that have a height map.
#[derive(Component, Clone, Debug)]
pub struct Terrain(pub std::sync::Arc<ose_data::terrain::TerrainMap>);

/// Rotation angle of a body at `ut`, radians (body-fixed longitude 0 is at this inertial angle).
pub fn rotation_angle(body: &Body, ut: f64) -> f64 {
    let omega = if body.rotation_period_s > 0.0 {
        std::f64::consts::TAU / body.rotation_period_s
    } else {
        0.0
    };
    body.initial_rotation_deg.to_radians() + omega * ut
}

/// Body-fixed latitude and longitude (degrees) of a body-centred inertial position at `ut`.
pub fn lat_lon(body: &Body, r: DVec3, ut: f64) -> (f64, f64) {
    let m = r.length().max(1e-9);
    let lat = (r.z / m).clamp(-1.0, 1.0).asin().to_degrees();
    let lon = (r.y.atan2(r.x) - rotation_angle(body, ut)).to_degrees();
    let lon = (lon + 180.0).rem_euclid(360.0) - 180.0;
    (lat, lon)
}

/// Radius of the ground (terrain or sea) under `r` at `ut`, m from the body centre.
pub fn ground_radius(
    body: &Body,
    terrain: Option<&ose_data::terrain::TerrainMap>,
    r: DVec3,
    ut: f64,
) -> f64 {
    let (lat, lon) = lat_lon(body, r, ut);
    body.radius_m + ground_height_at(body, terrain, lat, lon)
}

/// Normal of the terrain, ocean or site surface, evaluated in inertial coordinates.
pub fn ground_normal(
    body: &Body,
    terrain: Option<&ose_data::terrain::TerrainMap>,
    r: DVec3,
    ut: f64,
) -> DVec3 {
    let (up, east, north) = surface_frame(r);
    let slope = |axis: DVec3| {
        (ground_radius(body, terrain, r + axis, ut) - ground_radius(body, terrain, r - axis, ut))
            * 0.5
    };
    (up - east * slope(east) - north * slope(north)).normalized()
}

/// A flight state put on rails: it keeps its attitude but stops turning (the original packs a vessel without
/// rotation). A spin kept there was reported to clients that drew the craft turning and snapping back.
pub fn packed(mut p: Powered) -> Powered {
    p.angvel = DVec3::ZERO;
    p.roll_rate = 0.0;
    p
}

/// At rest on the ground or the sea: not crashed, not driving or pushed by RCS, and its engines off or dry (a
/// craft that landed with its throttle left up and its tanks empty; rotation keys left held do not move it). Such a craft does not hold time warp to physics
/// speeds; above them it turns with its body, as the original packs it.
pub fn resting(p: &Powered) -> bool {
    (p.landed || p.splashed)
        && !p.crashed
        && (p.throttle <= 0.0 || p.propellant_t <= 1e-6)
        && p.drive.throttle == 0.0
        && p.drive.speed_mps.abs() < 0.05
        && p.rcs.translate.length_squared() == 0.0
}

/// Whether a grounded craft can safely use the long-step co-rotation optimization.
pub fn resting_on_ground(
    p: &Powered,
    body: &Body,
    terrain: Option<&ose_data::terrain::TerrainMap>,
    ut: f64,
) -> bool {
    if body.ocean.is_some()
        && crate::surface::solid_radius(body, terrain, p.r, ut) < body.radius_m - 1e-5
    {
        return false;
    }
    let omega = if body.rotation_period_s > 0.0 {
        std::f64::consts::TAU / body.rotation_period_s
    } else {
        0.0
    };
    let spin = DVec3::new(0.0, 0.0, omega);
    let normal = ground_normal(body, terrain, p.r, ut);
    let gravity = p.r * (-body.mu / p.r.length().powi(3)) - spin.cross(spin.cross(p.r));
    let downhill = gravity - normal * gravity.dot(normal);
    (p.v - spin.cross(p.r)).length() < 1e-6
        && crate::contact::can_rest(gravity, normal)
        && (p.drive.wheels.is_empty() || p.drive.brakes || downhill.length() < 1e-6)
}

/// The ground under a vessel at `r`: the sea surface for a craft, which floats there or strikes it, but the
/// sea floor for a Kerbal on EVA, who goes into the water and swims (`crate::swim`) or wades.
fn support_radius(
    walker: bool,
    body: &Body,
    terrain: Option<&ose_data::terrain::TerrainMap>,
    r: DVec3,
    ut: f64,
) -> f64 {
    if walker {
        crate::surface::solid_radius(body, terrain, r, ut)
    } else {
        ground_radius(body, terrain, r, ut)
    }
}

#[allow(clippy::too_many_arguments)]
fn ground_crossing(
    walker: bool,
    body: &Body,
    terrain: Option<&ose_data::terrain::TerrainMap>,
    from: DVec3,
    to: DVec3,
    clearance: f64,
    ut: f64,
    dt: f64,
) -> Option<f64> {
    let path = to - from;
    let distance = path.length();
    let ceiling = (body.radius_m + terrain.map(|t| t.max_m.max(0.0)).unwrap_or(0.0)).max(
        body.site
            .as_ref()
            .map(|s| s.surface_radius_bound(body.radius_m))
            .unwrap_or(body.radius_m),
    );
    if from.length().min(to.length()) > ceiling + clearance + distance {
        return None;
    }
    crate::contact::sweep(distance, |t| {
        let r = from + path * t;
        r.length() - support_radius(walker, body, terrain, r, ut + dt * t) - clearance
    })
}

/// Height of the ground above the nominal radius at a body-fixed latitude/longitude: a built site's
/// surface where there is one (the KSC campus), else the terrain (or sea).
pub fn ground_height_at(
    body: &Body,
    terrain: Option<&ose_data::terrain::TerrainMap>,
    lat_deg: f64,
    lon_deg: f64,
) -> f64 {
    if let Some(r) = body
        .site
        .as_ref()
        .and_then(|s| s.ground_radius(body.radius_m, crate::campus::direction(lat_deg, lon_deg)))
    {
        return r - body.radius_m;
    }
    terrain.map(|t| t.ground_m(lat_deg, lon_deg)).unwrap_or(0.0)
}

/// Atmosphere model attached to bodies that have one.
#[derive(Component, Clone, Debug, PartialEq)]
pub struct Atmosphere(pub Atmo);

fn default_facing() -> DVec3 {
    DVec3::new(0.0, 0.0, 1.0)
}

/// What firing a stage did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StageOutcome {
    pub fired: bool,
    /// Mass that separated from the vessel (structure plus the dropped stage's unburned propellant), t.
    pub dropped_t: f64,
}

impl Powered {
    pub fn manual_axes(&self) -> DVec3 {
        let raw = self.raw_rotation_input.unwrap_or(DVec3::new(
            self.rotation_input.x,
            self.rotation_input.y,
            self.rotation_input.z + self.roll_input,
        ));
        DVec3::new(raw.x, raw.z, -raw.y)
    }
    pub fn part_control(&self, part: usize) -> ose_data::flight_geometry::PartControl {
        self.part_controls
            .iter()
            .find(|(i, _)| *i as usize == part)
            .map(|(_, c)| *c)
            .unwrap_or_default()
    }
    pub fn new(spec: FlightSpec, r: DVec3, v: DVec3, landed: bool) -> Powered {
        let (mass, prop) = match spec.stages.first() {
            Some(s) => (s.start_mass_t, s.propellant_t),
            None => (1.0, 0.0),
        };
        Powered {
            spec,
            accel_ng_mps2: DVec3::ZERO,
            gee: GeeForce::default(),
            stage: 0,
            propellant_t: prop,
            mass_t: mass,
            r,
            v,
            throttle: 0.0,
            attitude: Attitude::Up,
            landed,
            ground_anchored: false,
            ground_contact: false,
            crashed: false,
            splashed: false,
            coasting_since: None,
            facing: if r.length_squared() > 0.0 {
                r.normalized()
            } else {
                default_facing()
            },
            angvel: DVec3::ZERO,
            thrust_scale: 1.0,
            locked_thrust_fraction: 0.0,
            drag_cda_m2: None,
            aero_drag_kn: None,
            wheel_scale: 1.0,
            controlled: true,
            ignited: !landed,
            ground_clearance_m: 0.0,
            footprint_m: 0.0,
            crash_tolerance_mps: 0.0,
            tipped: false,
            walker: false,
            deck: None,
            jetpack: None,
            drive: Drive::default(),
            roll_rad: 0.0,
            roll_input: 0.0,
            groups: ActionGroups::default(),
            rotation_input: DVec3::ZERO,
            raw_rotation_input: None,
            manual_steering: false,
            sas: Default::default(),
            control_axes: DVec3::ZERO,
            part_controls: Vec::new(),
            control_point: None,
            control_rotation: [0., 0., 0., 1.],
            sas_warp: 1.0,
            roll_rate: 0.0,
            trim: DVec3::ZERO,
            own_top: DVec3::ZERO,
            aero_overlay: false,
            eva_run: false,
            eva_jump: false,
            eva_hop: false,
            eva_sprint: 0.0,
            eva_push_s: 0.0,
            eva_turn_rad_s: 0.0,
            eva_water: None,
            eva_camera: None,
            eva_align: false,
            rcs: RcsState::default(),
            lift_kn: DVec3::ZERO,
            aero_torque_knm: DVec3::ZERO,
            surface_torque_knm: 0.0,
            steer_cmd: DVec3::ZERO,
            jet: None,
            intakes: false,
            level: false,
        }
    }

    pub fn current_stage(&self) -> Option<&StageSpec> {
        self.spec.stages.get(self.stage)
    }

    /// Fire the next stage and take its engines. When the stage jettisons structure (decouplers), that
    /// structure separates together with the current stage's unburned propellant; when it jettisons nothing,
    /// the unburned propellant stays on board and is added to the next stage's.
    pub fn stage_next(&mut self) -> StageOutcome {
        if self.stage + 1 >= self.spec.stages.len() {
            if self.stage < self.spec.stages.len() {
                // last stage: nothing further to fire; its remaining propellant can no longer be used
                self.stage += 1;
                self.propellant_t = 0.0;
            }
            return StageOutcome {
                fired: false,
                dropped_t: 0.0,
            };
        }
        let cur = &self.spec.stages[self.stage];
        let cur_dry_end = cur.start_mass_t - cur.propellant_t;
        let leftover = self.propellant_t.max(0.0);
        self.stage += 1;
        let next = &self.spec.stages[self.stage];
        let jettison = (cur_dry_end - next.start_mass_t).max(0.0);
        if jettison > 0.001 {
            self.mass_t = next.start_mass_t;
            self.propellant_t = next.propellant_t;
            StageOutcome {
                fired: true,
                dropped_t: jettison + leftover,
            }
        } else {
            self.mass_t = next.start_mass_t + leftover;
            self.propellant_t = next.propellant_t + leftover;
            StageOutcome {
                fired: true,
                dropped_t: 0.0,
            }
        }
    }

    /// Stage whose rotation properties apply now (the last one once all are spent).
    fn rotation_stage(&self) -> Option<&StageSpec> {
        self.spec
            .stages
            .get(self.stage)
            .or_else(|| self.spec.stages.last())
    }

    pub fn thrust_kn(&self, pressure_atm: f64) -> f64 {
        if let Some(pack) = self.jetpack.as_ref().filter(|_| self.walker) {
            if !self.ignited
                || !self.controlled
                || !self.groups.rcs
                || self.crashed
                || self.eva_hop
                || self.propellant_t <= 0.0
            {
                return 0.0;
            }
            let vacuum = pack.isp_curve.evaluate(0.0);
            return if vacuum > 0.0 {
                pack.move_force_kn
                    * self.throttle.clamp(0.0, 1.0)
                    * pack.isp_curve.evaluate(pressure_atm.max(0.0)).max(0.0)
                    / vacuum
            } else {
                0.0
            };
        }
        match self.current_stage() {
            Some(s) if self.ignited && !self.crashed && self.propellant_t > 0.0 => {
                let p = pressure_atm.clamp(0.0, 1.0);
                (s.thrust_vac_kn + (s.thrust_asl_kn - s.thrust_vac_kn) * p)
                    * (self.locked_thrust_fraction
                        + (1.0 - self.locked_thrust_fraction) * self.throttle)
                    * self.thrust_scale
            }
            _ => 0.0,
        }
    }
}

/// Local surface frame at `r`: (up, east, north) for a body spinning about +Z.
pub fn surface_frame(r: DVec3) -> (DVec3, DVec3, DVec3) {
    let up = r.normalized();
    let z = DVec3::new(0.0, 0.0, 1.0);
    let mut east = z.cross(up);
    if east.length_squared() < 1e-12 {
        east = DVec3::new(0.0, 1.0, 0.0);
    }
    let east = east.normalized();
    let north = up.cross(east).normalized();
    (up, east, north)
}

/// Thrust direction for `attitude` given the state.
pub fn attitude_direction(att: Attitude, r: DVec3, v: DVec3, omega: f64) -> DVec3 {
    let (up, east, north) = surface_frame(r);
    let v_surf = v - DVec3::new(0.0, 0.0, omega).cross(r);
    let h = r.cross(v);
    let normal = if h.length_squared() > 0.0 {
        h.normalized()
    } else {
        up
    };
    let dir = match att {
        Attitude::Up => up,
        Attitude::SurfacePrograde => {
            if v_surf.length() > 1e-6 {
                v_surf.normalized()
            } else {
                up
            }
        }
        Attitude::SurfaceRetrograde => {
            if v_surf.length() > 1e-6 {
                -v_surf.normalized()
            } else {
                up
            }
        }
        Attitude::OrbitPrograde => {
            if v.length() > 1e-6 {
                v.normalized()
            } else {
                up
            }
        }
        Attitude::OrbitRetrograde => {
            if v.length() > 1e-6 {
                -v.normalized()
            } else {
                up
            }
        }
        Attitude::Normal => normal,
        Attitude::AntiNormal => -normal,
        // KSP2's orbit-movement frame (`TelemetryComponent.UpdateOrbitMovementTelemetry`): forward is the
        // velocity, up the orbit normal, and radial out its right: square to the velocity in the orbit plane,
        // so it leans off the local vertical by the flight-path angle on an eccentric orbit
        Attitude::RadialOut | Attitude::RadialIn => {
            let out = v.cross(normal);
            let out = if out.length_squared() > 1e-18 && h.length_squared() > 0.0 {
                out.normalized()
            } else {
                up
            };
            if att == Attitude::RadialOut {
                out
            } else {
                -out
            }
        }
        Attitude::SurfaceNormal => north,
        Attitude::SurfaceAntiNormal => -north,
        Attitude::SurfaceRadialOut => up,
        Attitude::SurfaceRadialIn => -up,
        Attitude::PitchHeading {
            pitch_deg,
            heading_deg,
        } => {
            let (sp, cp) = pitch_deg.to_radians().sin_cos();
            let (sh, ch) = heading_deg.to_radians().sin_cos();
            up * sp + (east * sh + north * ch) * cp
        }
        // a maneuver or target hold with nothing to point at yet keeps to prograde
        Attitude::Maneuver(d) | Attitude::Target(d) | Attitude::AntiTarget(d)
            if d.length_squared() < 1e-18 =>
        {
            if v.length() > 1e-6 {
                v.normalized()
            } else {
                up
            }
        }
        Attitude::Fixed(d) | Attitude::Maneuver(d) | Attitude::Target(d) => d,
        Attitude::AntiTarget(d) => -d,
        // nothing held: the vessel's own axis is not known here, so the local up stands in
        Attitude::Free => up,
    };
    dir.normalized()
}

/// Rotate `f` by the rotation vector `w * dt` (Rodrigues).
pub(crate) fn rotate(f: DVec3, w: DVec3, dt: f64) -> DVec3 {
    let angle = w.length() * dt;
    if angle < 1e-12 {
        return f;
    }
    let k = w.normalized();
    let (sa, ca) = angle.sin_cos();
    (f * ca + k.cross(f) * sa + k * (k.dot(f) * (1.0 - ca))).normalized()
}

/// Turn the thrust axis toward `target` with the torque available: reaction wheels always, gimbals in
/// proportion to `thrust_fraction`. The controller commands a turn rate that can still be stopped at the
/// available angular acceleration (`w = sqrt(2 alpha theta)`), capped at [`MAX_TURN_RATE`].
pub fn steer(p: &mut Powered, target: DVec3, thrust_fraction: f64, dt: f64) {
    let Some(s) = p.rotation_stage().cloned() else {
        p.facing = target;
        return;
    };
    if s.moi_tm2 <= 0.0 {
        p.facing = target;
        p.angvel = DVec3::ZERO;
        return;
    }
    let mass_ratio = if s.start_mass_t > 0.0 {
        (p.mass_t / s.start_mass_t).clamp(0.05, 1.5)
    } else {
        1.0
    };
    let moi = s.moi_tm2 * mass_ratio;
    let rcs_torque = if p.groups.rcs {
        p.rcs.torque_knm * p.rcs.powered.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let torque = if p.controlled {
        s.wheel_torque_knm * p.wheel_scale.clamp(0.0, 1.0)
            + s.gimbal_torque_knm * thrust_fraction.clamp(0.0, 1.0)
            + rcs_torque
            + p.surface_torque_knm
    } else {
        0.0
    };
    // drop roll: only the component of the angular velocity that moves the thrust axis matters here
    let w = p.angvel - p.facing * p.angvel.dot(p.facing);
    if torque > 0.0 {
        let alpha_max = torque / moi; // kN*m / t*m^2 = rad/s^2
        let axis = p.facing.cross(target);
        let sin = axis.length();
        let cos = p.facing.dot(target);
        let theta = sin.atan2(cos);
        let axis_u = if sin > 1e-9 {
            axis * (1.0 / sin)
        } else if cos < 0.0 {
            // pointing exactly away: any perpendicular axis
            let a = p.facing.cross(DVec3::new(1.0, 0.0, 0.0));
            if a.length() > 1e-6 {
                a.normalized()
            } else {
                p.facing.cross(DVec3::new(0.0, 1.0, 0.0)).normalized()
            }
        } else {
            DVec3::ZERO
        };
        let w_des = if p.manual_steering {
            let top = vessel_top(p);
            (p.facing.cross(top) * p.rotation_input.x - top * p.rotation_input.y) * ROLL_RATE_RAD_S
        } else {
            axis_u
                * (2.0 * alpha_max * theta * 0.9)
                    .sqrt()
                    .min(MAX_TURN_RATE)
                    .min(theta / dt)
        };
        let mut a = (w_des - w) * (1.0 / dt);
        let am = a.length();
        if am > alpha_max {
            a = a * (alpha_max / am);
        }
        let top = vessel_top(p);
        let right = p.facing.cross(top);
        let trim = right * -p.trim.x + top * p.trim.y + p.facing * p.trim.z;
        p.steer_cmd = a * (1.0 / alpha_max) + trim;
        p.angvel = w + a * dt;
    } else {
        p.steer_cmd = DVec3::ZERO;
        p.angvel = w;
    }
    let top = rotate(vessel_top(p), p.angvel, dt);
    p.facing = rotate(p.facing, p.angvel, dt).normalized();
    set_vessel_top(p, top);
}

/// The torque available to turn the vessel, kN·m, and its moment of inertia now, t·m² (reaction wheels,
/// engine gimbals at `thrust_fraction`, RCS with the group on).
fn turning_authority(p: &Powered, thrust_fraction: f64) -> Option<(f64, f64)> {
    let s = p.rotation_stage()?;
    if s.moi_tm2 <= 0.0 {
        return None;
    }
    let mass_ratio = if s.start_mass_t > 0.0 {
        (p.mass_t / s.start_mass_t).clamp(0.05, 1.5)
    } else {
        1.0
    };
    let rcs = if p.groups.rcs {
        p.rcs.torque_knm * p.rcs.powered.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let torque = if p.controlled {
        s.wheel_torque_knm * p.wheel_scale.clamp(0.0, 1.0)
            + s.gimbal_torque_knm * thrust_fraction.clamp(0.0, 1.0)
            + rcs
            + p.surface_torque_knm
    } else {
        0.0
    };
    Some((torque, s.moi_tm2 * mass_ratio))
}

/// SAS off: the rotation input accelerates the vessel's spin about its own axes at the torque it has, and
/// nothing damps it.
pub fn spin(p: &mut Powered, thrust_fraction: f64, dt: f64) {
    let (alpha, _) = match turning_authority(p, thrust_fraction) {
        Some((t, moi)) => (t / moi, moi),
        None => (0.0, 1.0),
    };
    let i = p.rotation_input + p.trim;
    let i = DVec3::new(
        i.x.clamp(-1.0, 1.0),
        i.y.clamp(-1.0, 1.0),
        i.z.clamp(-1.0, 1.0),
    );
    // the craft's own axes, turned with it from here on (not re-derived from the horizon, which would
    // twist a held yaw into a circle)
    let top = vessel_top(p);
    p.own_top = top;
    let right = p.facing.cross(top);
    // Unity's wheel torque is -(pitch, roll, yaw). Mirroring Unity Z transforms that axial vector
    // to (pitch, roll, -yaw): pitch toward +Z is about +right, yaw toward +X is about -top.
    let w_turn = p.angvel - p.facing * p.angvel.dot(p.facing);
    p.steer_cmd = right * i.x - top * i.y + p.facing * i.z;
    let w = w_turn + (right * i.x - top * i.y) * (alpha * dt);
    let w = if w.length() > MAX_TURN_RATE {
        w * (MAX_TURN_RATE / w.length())
    } else {
        w
    };
    p.angvel = w;
    // roll about the nose: its own rate, built up by the input and kept
    p.roll_rate = (p.roll_rate + i.z * alpha * dt).clamp(-MAX_TURN_RATE, MAX_TURN_RATE);
    let facing = rotate(p.facing, p.angvel, dt).normalized();
    let top = rotate(rotate(top, p.angvel, dt), facing * p.roll_rate, dt);
    p.facing = facing;
    let top = top - facing * top.dot(facing);
    p.own_top = if top.length_squared() > 1e-12 {
        top.normalized()
    } else {
        DVec3::ZERO
    };
}

/// Plan part-backed controls without advancing motion or consuming resources.
pub fn plan_actuators(
    p: &mut Powered,
    body: &Body,
    engine: &Propulsion,
    dt: f64,
) -> crate::actuators::Allocation {
    let Some(channels) = engine.actuators.as_ref() else {
        return Default::default();
    };
    if p.crashed || !p.controlled {
        p.control_axes = DVec3::ZERO;
        return crate::actuators::Allocation {
            inputs: vec![0.0; channels.len()],
            ..Default::default()
        };
    }
    let omega = if body.rotation_period_s > 0.0 {
        std::f64::consts::TAU / body.rotation_period_s
    } else {
        0.0
    };
    let target = attitude_direction(p.attitude, p.r, p.v, omega);
    let max_thrust = p
        .current_stage()
        .map(|s| s.thrust_vac_kn.max(s.thrust_asl_kn))
        .unwrap_or(0.0);
    let frac = if max_thrust > 0.0 {
        engine.thrust_kn / max_thrust
    } else {
        0.0
    };
    let (request, _) = control_request(p, engine, target, frac, dt);
    // on the ground the controls answer the pilot's stick (elevators rotate a plane on its main gear), the
    // attitude hold does not steer
    let request = if p.landed {
        manual_request(p, channels)
    } else {
        request
    };
    allocate_actuator_request(p, engine, channels, request)
}

/// The rotation the pilot asks for, as torque: each axis's input times the actuators' authority about it.
fn manual_request(p: &Powered, channels: &[crate::actuators::Actuator]) -> DVec3 {
    let authority = channels.iter().fold(DVec3::ZERO, |sum, a| {
        let v = crate::aero::rotate_inverse(p.control_rotation, a.torque_knm);
        sum + DVec3::new(v.x.abs(), v.y.abs(), v.z.abs())
    });
    let input = [
        p.rotation_input.x + p.trim.x,
        p.roll_input + p.rotation_input.z + p.trim.z,
        p.rotation_input.y + p.trim.y,
    ]
    .map(|v| v.clamp(-1.0, 1.0));
    crate::aero::rotate(
        p.control_rotation,
        DVec3::new(
            input[0] * authority.x,
            input[1] * authority.y,
            -input[2] * authority.z,
        ),
    )
}

fn allocate_actuator_request(
    p: &Powered,
    engine: &Propulsion,
    channels: &[crate::actuators::Actuator],
    request: DVec3,
) -> crate::actuators::Allocation {
    let rotation_axes: Vec<_> = channels
        .iter()
        .map(|a| {
            if a.kind.is_rcs() {
                engine
                    .rcs_controls
                    .get(a.part)
                    .copied()
                    .flatten()
                    .unwrap_or_default()
                    .rotation_axes()
            } else {
                DVec3::new(1.0, 1.0, 1.0)
            }
        })
        .collect();
    let mut allocation = crate::actuators::allocate_with_axes(channels, request, &rotation_axes);
    // Authored RCS nozzles add translation to their rotation demand and clamp to 0..1.
    // Legacy mount proxies instead project the combined vector to their shared sphere.
    for (i, a) in channels.iter().enumerate() {
        let controls = engine
            .rcs_controls
            .get(a.part)
            .copied()
            .flatten()
            .unwrap_or_default();
        let translation = controls.translation(p.rcs.translate, p.throttle);
        if a.kind == crate::actuators::Kind::RcsNozzle {
            let added = if a.force_kn.length_squared() > 0.0 {
                translation.dot(a.force_kn.normalized()).max(0.0)
            } else {
                0.0
            };
            let next = controls.nozzle_input(allocation.inputs[i] + added);
            let change = next - allocation.inputs[i];
            allocation.inputs[i] = next;
            allocation.force_kn = allocation.force_kn + a.force_kn * change;
            allocation.torque_knm = allocation.torque_knm + a.torque_knm * change;
            continue;
        }
        if a.kind != crate::actuators::Kind::RcsMount {
            continue;
        }
        // Only the first channel visits a mount's group.
        if channels[..i].iter().any(|b| b.group == a.group) {
            continue;
        }
        let indices: Vec<_> = channels
            .iter()
            .enumerate()
            .filter(|(_, b)| b.group == a.group)
            .map(|(j, _)| j)
            .collect();
        let inputs: Vec<_> = indices
            .iter()
            .map(|&j| {
                let force = channels[j].force_kn;
                allocation.inputs[j]
                    + if force.length_squared() > 0.0 {
                        translation.dot(force.normalized())
                    } else {
                        0.0
                    }
            })
            .collect();
        let length = inputs.iter().map(|x| x * x).sum::<f64>().sqrt();
        let target = controls.nozzle_input(length);
        let scale = if length > 0.0 { target / length } else { 0.0 };
        for (&j, input) in indices.iter().zip(inputs) {
            let next = input * scale;
            let change = next - allocation.inputs[j];
            allocation.inputs[j] = next;
            allocation.force_kn = allocation.force_kn + channels[j].force_kn * change;
            allocation.torque_knm = allocation.torque_knm + channels[j].torque_knm * change;
        }
    }
    allocation
}

fn control_request(
    p: &mut Powered,
    engine: &Propulsion,
    target: DVec3,
    frac: f64,
    dt: f64,
) -> (DVec3, f64) {
    let (bx, by, bz) = control_basis(p);
    let local = |v: DVec3| DVec3::new(v.dot(bx), v.dot(by), v.dot(bz));
    let inertia = engine.controller_inertia.unwrap_or(engine.mass.inertia);
    let w = local(p.angvel + p.facing * p.roll_rate);
    let fallback_torque = p
        .rotation_stage()
        .map(|s| {
            if !p.controlled {
                return 0.0;
            }
            s.wheel_torque_knm * p.wheel_scale.clamp(0.0, 1.0)
                + s.gimbal_torque_knm * frac.clamp(0.0, 1.0)
                + if p.groups.rcs {
                    p.rcs.torque_knm * p.rcs.powered.clamp(0.0, 1.0)
                } else {
                    0.0
                }
                + p.surface_torque_knm
        })
        .unwrap_or(0.0)
        .max(0.0);
    let torque = engine
        .actuators
        .as_ref()
        .map(|a| {
            if p.controlled {
                a.iter().map(|a| a.torque_knm.length()).sum()
            } else {
                0.0
            }
        })
        .unwrap_or(fallback_torque);
    if engine.control_allocation.is_some() {
        return (DVec3::ZERO, torque);
    }
    let authority = engine
        .actuators
        .as_ref()
        .map(|channels| {
            channels.iter().fold(DVec3::ZERO, |sum, a| {
                let v = crate::aero::rotate_inverse(p.control_rotation, a.torque_knm);
                sum + DVec3::new(v.x.abs(), v.y.abs(), v.z.abs())
            })
        })
        .unwrap_or(DVec3::new(torque, torque, torque));
    let input = [
        p.rotation_input.x + p.trim.x,
        p.roll_input + p.rotation_input.z + p.trim.z,
        p.rotation_input.y + p.trim.y,
    ]
    .map(|v| v.clamp(-1.0, 1.0));
    let command = if p.attitude == Attitude::Free {
        p.sas.reset();
        input
    } else {
        let cv = |v: DVec3| glam::DVec3::new(v.x, v.y, v.z);
        let current = crate::sas::orientation(cv(by), cv(bz));
        if !p.sas.initialized {
            let lock = if let Attitude::Fixed(target) = p.attitude {
                glam::DQuat::from_rotation_arc(cv(by), cv(target).normalize()) * current
            } else {
                current
            };
            p.sas.set_lock(lock);
            p.sas.acquiring_fixed_target = by.dot(target) < 0.995;
        }
        if p.sas.acquiring_fixed_target && by.dot(target) > 0.9999 {
            p.sas.set_lock(current);
            p.sas.acquiring_fixed_target = false;
        }
        let direction = if matches!(p.attitude, Attitude::Fixed(_)) && !p.sas.acquiring_fixed_target
        {
            None
        } else {
            Some(cv(target))
        };
        let moment = |v: DVec3| {
            let axis = crate::aero::rotate(p.control_rotation, v);
            axis.dot(inertia.apply(axis)).max(1e-12)
        };
        let advertised = engine.controller_authority.unwrap_or(authority);
        let acceleration = [
            advertised.x / moment(DVec3::new(1., 0., 0.)),
            advertised.y / moment(DVec3::new(0., 1., 0.)),
            advertised.z / moment(DVec3::new(0., 0., 1.)),
        ];
        // Unity angular velocity is an axial vector: reflect X/Y, retain Z.
        p.sas.update(
            current,
            direction,
            glam::DVec3::new(-w.x, -w.y, w.z),
            input,
            acceleration,
            dt,
            p.sas_warp,
        )
    };
    p.control_axes = crate::aero::rotate(
        p.control_rotation,
        DVec3::new(command[0], command[1], -command[2]),
    );
    let control = DVec3::new(
        command[0] * authority.x,
        command[1] * authority.y,
        -command[2] * authority.z,
    );
    (crate::aero::rotate(p.control_rotation, control), torque)
}

/// Integrate the part-backed craft as a rotating body. The controller requests bounded torque;
/// external forces can spin it faster than the controller's commanded rate limit.
fn turn_with_parts(
    p: &mut Powered,
    engine: &Propulsion,
    target: DVec3,
    frac: f64,
    dt: f64,
    out: &mut StepOutcome,
) {
    let (bx, by, bz) = vessel_basis(p);
    let local = |v: DVec3| DVec3::new(v.dot(bx), v.dot(by), v.dot(bz));
    let world = |v: DVec3| bx * v.x + by * v.y + bz * v.z;
    let inertia = engine.mass.inertia;
    if p.sas.kill_rotation {
        p.angvel = DVec3::ZERO;
        p.roll_rate = 0.0;
    }
    let w0 = p.angvel + by * p.roll_rate;
    let w = local(w0);
    let (request, torque) = control_request(p, engine, target, frac, dt);
    let control = if let Some(channels) = &engine.actuators {
        let allocation = engine
            .control_allocation
            .clone()
            .unwrap_or_else(|| allocate_actuator_request(p, engine, channels, request));
        out.actuator_inputs = allocation.inputs;
        out.actuator_axial_corrections = allocation.axial_corrections;
        out.control_force_kn = world(allocation.force_kn);
        allocation.torque_knm
    } else {
        request
    };
    p.steer_cmd = if torque > 0.0 {
        world(control) * (1.0 / torque)
    } else {
        DVec3::ZERO
    };
    // Advance inertial angular momentum instead of explicitly stepping the gyroscopic term.
    // This preserves momentum in a torque-free tumble, including about non-principal axes.
    let mut momentum = world(inertia.apply(w));
    let mut facing = by;
    let mut top = bz;
    let mut w1 = w0;
    let torque_body = control + engine.torque_knm;
    let external = p.aero_torque_knm + engine.environment_torque_knm;
    let acceleration = inertia.solve(torque_body + local(external)).length();
    let reference = engine.gyroscopic_compensation != crate::dynamics::Inertia::default();
    let steps = if reference {
        1 // PhysX advances its pose once per fixed tick using post-solver angular motion.
    } else {
        ((w.length() + acceleration * dt) * dt / 0.05)
            .ceil()
            .clamp(1.0, 256.0) as usize
    };
    let h = dt / steps as f64;
    for _ in 0..steps {
        if reference {
            // Summing constrained PhysX bodies leaves the parallel-axis (lever-mass)
            // gyroscopic term, while omitting each body's own tensor contribution.
            let own = engine.gyroscopic_compensation;
            let lever = crate::dynamics::Inertia {
                x: inertia.x - own.x,
                y: inertia.y - own.y,
                z: inertia.z - own.z,
            };
            let x = facing.cross(top);
            let t =
                torque_body + DVec3::new(external.dot(x), external.dot(facing), external.dot(top));
            let mut next = w1;
            for _ in 0..4 {
                let midpoint = (w1 + next) * 0.5;
                let w = DVec3::new(midpoint.dot(x), midpoint.dot(facing), midpoint.dot(top));
                let a =
                    inertia.solve(t - w.cross(lever.apply(w)) - engine.angular_damping.apply(w));
                next = w1 + (x * a.x + facing * a.y + top * a.z) * h;
            }
            // PhysX clamps the solved spin before it moves the pose
            let next = cap_spin(next);
            facing = rotate(facing, next, h);
            top = rotate(top, next, h);
            w1 = next;
            continue;
        }

        let mut midpoint_w = w1;
        let mut next_momentum = momentum;
        for _ in 0..4 {
            let y = rotate(facing, midpoint_w, h * 0.5);
            let z = rotate(top, midpoint_w, h * 0.5);
            let x = y.cross(z);
            let w_local = DVec3::new(midpoint_w.dot(x), midpoint_w.dot(y), midpoint_w.dot(z));
            let damping = engine.angular_damping.apply(w_local);
            let t = x * (torque_body.x - damping.x)
                + y * (torque_body.y - damping.y)
                + z * (torque_body.z - damping.z)
                + external;
            next_momentum = momentum + t * h;
            let mid = (momentum + next_momentum) * 0.5;
            let local_w = inertia.solve(DVec3::new(mid.dot(x), mid.dot(y), mid.dot(z)));
            midpoint_w = x * local_w.x + y * local_w.y + z * local_w.z;
        }
        facing = rotate(facing, midpoint_w, h);
        top = rotate(top, midpoint_w, h);
        momentum = next_momentum;
        let x = facing.cross(top);
        let local_w = inertia.solve(DVec3::new(
            momentum.dot(x),
            momentum.dot(facing),
            momentum.dot(top),
        ));
        w1 = x * local_w.x + facing * local_w.y + top * local_w.z;
    }
    let w1 = cap_spin(w1);
    p.facing = facing;
    set_vessel_top(p, top);
    if p.rotation_input.length_squared() > 1e-6 && matches!(p.attitude, Attitude::Fixed(_)) {
        p.attitude = Attitude::Fixed(p.facing);
    }
    p.roll_rate = w1.dot(p.facing);
    p.angvel = w1 - p.facing * p.roll_rate;
    out.angular_accel = (w1 - w0) * (1.0 / dt);
    out.external_angular_accel = out.angular_accel - world(inertia.solve(control));
    out.control_torque_knm = Some(world(control));
    out.angvel = w1;
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StepOutcome {
    pub actuator_inputs: Vec<f64>,
    pub actuator_axial_corrections: Vec<crate::rigid::PartForce>,
    /// Bounds contacts exceeding this particular part's crash tolerance.
    pub contact_damage: Vec<usize>,
    /// Resolved mounted actuator force (gimbal, RCS and control surfaces), inertial kN.
    pub control_force_kn: DVec3,
    pub crashed: bool,
    pub touched_down: bool,
    /// Sum of engine thrust magnitudes delivered this step, kN.
    pub thrust_kn: f64,
    /// Aerodynamic drag this step, kN, inertial.
    pub drag_kn: DVec3,
    /// Total angular acceleration and final angular velocity, inertial (including roll for part-backed flight).
    pub angular_accel: DVec3,
    /// External part-force contribution; do not synthesize this again as wheel/gimbal torque.
    pub external_angular_accel: DVec3,
    /// Resolved actuator torque for part-backed flight, inertial; structural loading uses it once.
    pub control_torque_knm: Option<DVec3>,
    pub angvel: DVec3,
    /// Share of that control torque from reaction wheels (the rest from engine gimbals).
    pub wheel_share: f64,
    /// Damage-check speed at touchdown: relative speed, or normal speed for an intact wheel landing.
    pub impact_mps: f64,
    /// Where the blow came from, vessel frame (+Y the axis, +Z the craft's top): `None` when it came
    /// through the parts it stands on (a plane on its wheels).
    pub impact_against: Option<DVec3>,
    /// Its velocity over the ground as it hit, m/s, inertial.
    pub impact_velocity: DVec3,
    /// Incoming normal speed, kept separate from the relative-speed damage rule.
    pub normal_impact_mps: f64,
}

/// Engine conditions at the vessel, shared by simulation and flight readouts.
#[derive(Clone, Copy, Debug, Default)]
pub struct EngineEnvironment {
    pub pressure_atm: f64,
    pub density: f64,
    pub mach: f64,
    pub oxygen: bool,
    /// Velocity through the air (relative to the rotating atmosphere), inertial m/s: intakes scoop with it.
    pub airspeed: DVec3,
}

impl EngineEnvironment {
    pub fn at(p: &Powered, body: &Body, atmo: Option<&Atmo>) -> Self {
        let Some(a) = atmo else {
            return Self::default();
        };
        let alt = p.r.length() - body.radius_m;
        let omega = if body.rotation_period_s > 0.0 {
            std::f64::consts::TAU / body.rotation_period_s
        } else {
            0.0
        };
        let airspeed = p.v - DVec3::new(0.0, 0.0, omega).cross(p.r);
        let speed = airspeed.length();
        let sound = a.speed_of_sound(alt);
        Self {
            pressure_atm: a.pressure_kpa(alt) / 101.325,
            density: a.density(alt),
            mach: if sound > 0.0 { speed / sound } else { 0.0 },
            oxygen: a.oxygen,
            airspeed,
        }
    }
}

/// Average engine thrust over a step and the mass actually delivered by the tanks.
/// The resource graph has already removed this fuel; the integrator must not request it again.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Propulsion {
    /// Per-part RCS switches resolved from the configured module, in craft control axes.
    pub rcs_controls: Vec<Option<ose_data::RcsControls>>,
    pub actuators: Option<Vec<crate::actuators::Actuator>>,
    /// Inputs already limited by this tick's delivered actuator resources.
    pub control_allocation: Option<crate::actuators::Allocation>,
    /// PhysX 4.1 omits each rigid body's own gyroscopic term; joint lever masses still contribute.
    pub gyroscopic_compensation: crate::dynamics::Inertia,
    /// Air damping of the craft's spin, kN*m per rad/s about each control axis: the sum over parts of their
    /// own inertia times KSP2's angular drag rate (`Structure::configure_actuators`).
    pub angular_damping: crate::dynamics::Inertia,
    /// PartOwnerComponent reports origin-translated MOI to SAS, separately from physical COM inertia.
    pub controller_inertia: Option<crate::dynamics::Inertia>,
    /// Source ITorqueProvider potential in control axes, distinct from actual actuator limits.
    pub controller_authority: Option<DVec3>,
    /// Buoyancy/suspension forces and moments are inertial, unlike mounted engine forces.
    pub environment_force_kn: DVec3,
    pub environment_torque_knm: DVec3,
    /// Orbital/body-frame convention used by native water entry and drag (not buoyancy gravity).
    pub water_reference: Option<crate::water::ReferenceFrame>,
    pub per_part_contacts: bool,
    pub thrust_kn: f64,
    pub burned_t: f64,
    /// Resultant force and its moment about the current mass centre, in the craft frame.
    pub force_kn: DVec3,
    pub torque_knm: DVec3,
    /// Pre-burn mass distribution; also present when the engines are off.
    pub mass: crate::dynamics::MassProperties,
}

/// Integrate one `dt` of powered flight around `body`.
pub fn integrate(
    p: &mut Powered,
    body: &Body,
    atmo: Option<&Atmo>,
    terrain: Option<&ose_data::terrain::TerrainMap>,
    ut: f64,
    dt: f64,
) -> StepOutcome {
    integrate_with_propulsion(p, body, atmo, terrain, ut, dt, None)
}

/// Integrate with resolved per-engine propulsion, or the legacy stage estimate for vessels without parts.
pub fn integrate_with_propulsion(
    p: &mut Powered,
    body: &Body,
    atmo: Option<&Atmo>,
    terrain: Option<&ose_data::terrain::TerrainMap>,
    ut: f64,
    dt: f64,
    propulsion: Option<Propulsion>,
) -> StepOutcome {
    let mut out = StepOutcome::default();
    // Until the free-flight integration below runs, this step applies no non-gravitational acceleration.
    p.accel_ng_mps2 = DVec3::ZERO;
    let omega = if body.rotation_period_s > 0.0 {
        std::f64::consts::TAU / body.rotation_period_s
    } else {
        0.0
    };
    let omega_v = DVec3::new(0.0, 0.0, omega);
    if p.crashed {
        // The wreck stays at its impact site on the rotating surface, alongside its world-space FX.
        let (s, c) = (omega * dt).sin_cos();
        let turn = |v: DVec3| DVec3::new(v.x * c - v.y * s, v.x * s + v.y * c, v.z);
        p.r = turn(p.r);
        p.facing = turn(p.facing);
        p.v = omega_v.cross(p.r);
        return out;
    }
    let r_mag = p.r.length();
    let alt = r_mag - body.radius_m;
    let (pressure_kpa, rho) = match atmo {
        Some(a) => (a.pressure_kpa(alt), a.density(alt)),
        None => (0.0, 0.0),
    };
    let pressure_atm = pressure_kpa / 101.325;

    // a Kerbal standing on the ground with a level attitude walks that way rather than firing the jetpack
    let walk_dir = if p.walker && p.landed && !p.crashed && p.throttle > 0.0 {
        let (up, _, _) = surface_frame(p.r);
        let d = attitude_direction(p.attitude, p.r, p.v, omega);
        let level = d - up * d.dot(up);
        (d.dot(up) < 0.7 && level.length() > 1e-6).then(|| level.normalized())
    } else {
        None
    };
    // a Kerbal in the water floats and swims (`crate::swim`); the sea surface is no ground to stand on
    if p.walker {
        p.splashed = false;
        if let Some(sea) = crate::swim::sea(body, terrain, p.r, ut)
            .filter(|sea| propulsion.is_none() && crate::swim::takes(p, sea))
        {
            let dir = (p.throttle > 0.0)
                .then(|| {
                    let (up, _, _) = surface_frame(p.r);
                    let d = attitude_direction(p.attitude, p.r, p.v, omega);
                    let level = d - up * d.dot(up);
                    (d.dot(up) < 0.7 && level.length() > 1e-6).then(|| level.normalized())
                })
                .flatten();
            crate::swim::step(p, body, &sea, dir, omega, dt, &mut out);
            return out;
        }
        p.eva_water = None;
    }
    let jetpack = if p.walker && p.jetpack.is_some() && propulsion.is_none() {
        // `IsAboveHighAltitude`: over `GroundAndSeaHighAltitude` from both the sea and the ground below
        let high = p.jetpack.as_ref().is_some_and(|j| {
            alt > j.align.high_altitude_m
                && r_mag - crate::surface::solid_radius(body, terrain, p.r, ut)
                    > j.align.high_altitude_m
        });
        Some(crate::jetpack::resolve(
            p,
            pressure_atm,
            walk_dir.is_none() && !p.eva_hop,
            high,
            omega,
            dt,
        ))
    } else {
        None
    };
    // attitude: landed vessels stand upright; otherwise turn toward the commanded attitude with torque
    let thrust_kn = if walk_dir.is_some() || p.eva_hop {
        0.0
    } else if let Some(pack) = &jetpack {
        pack.force_kn.length()
    } else if let Some(engine) = propulsion.as_ref() {
        engine.thrust_kn
    } else {
        // jets: their thrust follows the speed and the air
        let air = match (&p.jet, atmo) {
            (Some(j), Some(a)) => {
                let sound = a.speed_of_sound(alt);
                let v_air = (p.v - DVec3::new(0.0, 0.0, omega).cross(p.r)).length();
                let mach = if sound > 0.0 { v_air / sound } else { 0.0 };
                j.factor(mach, rho, a.oxygen, p.intakes)
            }
            (Some(_), None) => 0.0,
            (None, _) => 1.0,
        };
        p.thrust_kn(pressure_atm) * air
    };
    let (bx, by, bz) = vessel_basis(p);
    let resolved_force = propulsion
        .as_ref()
        .map(|e| bx * e.force_kn.x + by * e.force_kn.y + bz * e.force_kn.z);
    if p.landed {
        if let Some(allocation) = propulsion
            .as_ref()
            .and_then(|e| e.control_allocation.as_ref())
        {
            out.actuator_inputs = allocation.inputs.clone();
            out.actuator_axial_corrections = allocation.axial_corrections.clone();
            out.control_force_kn = bx * allocation.force_kn.x
                + by * allocation.force_kn.y
                + bz * allocation.force_kn.z;
        }
        // a Kerbal stands upright and keeps facing the way it last faced (KSP2 turns its rigidbody only
        // toward where it walks); a craft's heading lives in its drive instead
        let kerbal_forward = p
            .walker
            .then(|| level_of(vessel_top(p), p.r.normalized()))
            .flatten();
        p.own_top = DVec3::ZERO;
        let mut ground_stick = None;
        if !p.tipped {
            p.facing = if p.level {
                // a plane rolls along its heading and, fast enough for the elevators to bite, rotates its
                // nose up toward the commanded pitch (as far as its tail clears the runway)
                let up = p.r.normalized();
                let flat = heading_dir(p.r, p.drive.heading_rad);
                let (pitch, stick) = ground_pitch(p, body, flat, up, thrust_kn, omega, dt);
                ground_stick = Some(stick);
                (flat * pitch.cos() + up * pitch.sin()).normalized()
            } else if p.walker {
                p.r.normalized()
            } else {
                // standing on its base, flush with the ground under it (KSP2's colliders on a slope)
                settle_toward(p.facing, ground_normal(body, terrain, p.r, ut), dt)
            };
        }
        if let Some(forward) = kerbal_forward {
            let up = p.r.normalized();
            p.own_top = match walk_dir {
                Some(want) => {
                    let s = p.eva_sprint.clamp(0.0, 1.0);
                    let max = WALK_TURN_DEG_S + (RUN_TURN_DEG_S - WALK_TURN_DEG_S) * s;
                    let change = WALK_TURN_CHANGE_DEG_S2
                        + (RUN_TURN_CHANGE_DEG_S2 - WALK_TURN_CHANGE_DEG_S2) * s;
                    let (f, rate) = turn_kerbal(
                        forward,
                        want,
                        up,
                        p.eva_turn_rad_s,
                        max.to_radians(),
                        change.to_radians(),
                        dt,
                    );
                    p.eva_turn_rad_s = rate;
                    f
                }
                None => {
                    p.eva_turn_rad_s = 0.0;
                    forward
                }
            };
        }
        p.angvel = DVec3::ZERO;
        // on the ground the control surfaces still follow the pilot's keys (they can be checked before
        // take-off)
        let i = p.rotation_input + p.trim;
        let top = vessel_top(p);
        let right = p.facing.cross(top);
        p.steer_cmd = right * ground_stick.unwrap_or(i.x).clamp(-1.0, 1.0)
            - top * i.y.clamp(-1.0, 1.0)
            + p.facing * i.z.clamp(-1.0, 1.0);
    } else {
        // Up is the stability hold a flight starts in (SAS on, as the original's Stability Assist): the
        // pilot's keys override it, and it holds wherever they let go instead of swinging back upright.
        if p.rotation_input.length_squared() > 1e-6 && p.attitude == Attitude::Up {
            p.attitude = Attitude::Fixed(p.facing);
        }
        let target = attitude_direction(p.attitude, p.r, p.v, omega);
        let max_thrust = p
            .current_stage()
            .map(|s| s.thrust_vac_kn.max(s.thrust_asl_kn))
            .unwrap_or(0.0);
        let frac = if max_thrust > 0.0 {
            thrust_kn / max_thrust
        } else {
            0.0
        };
        if let Some(pack) = &jetpack {
            pack.turn(p, dt, &mut out);
        } else if let Some(engine) = propulsion.as_ref().filter(|e| e.mass.mass_t > 0.0) {
            turn_with_parts(p, engine, target, frac, dt, &mut out);
        } else {
            let moi = turning_authority(p, frac).map(|(_, m)| m).unwrap_or(0.0);
            if moi > 0.0 {
                let engine = Propulsion {
                    mass: crate::dynamics::MassProperties {
                        mass_t: p.mass_t,
                        inertia: crate::dynamics::Inertia {
                            x: DVec3::new(moi, 0.0, 0.0),
                            y: DVec3::new(0.0, moi, 0.0),
                            z: DVec3::new(0.0, 0.0, moi),
                        },
                        ..Default::default()
                    },
                    ..Default::default()
                };
                turn_with_parts(p, &engine, target, frac, dt, &mut out);
            } else {
                p.facing = target;
            }
        }
        out.wheel_share = p
            .rotation_stage()
            .map(|s| {
                let wheel = s.wheel_torque_knm * p.wheel_scale.clamp(0.0, 1.0);
                let gimbal = s.gimbal_torque_knm * frac.clamp(0.0, 1.0);
                if wheel + gimbal > 0.0 {
                    wheel / (wheel + gimbal)
                } else {
                    1.0
                }
            })
            .unwrap_or(1.0);
    }

    // thrust and propellant
    let force_mass_t = p.mass_t;
    let mut thrust_acc = DVec3::ZERO;
    if let Some(pack) = &jetpack {
        thrust_acc = pack.force_kn * (1.0 / p.mass_t);
        out.thrust_kn = pack.force_kn.length();
    } else if let Some(engine) = propulsion.as_ref() {
        if p.mass_t > 0.0 && thrust_kn > 0.0 {
            thrust_acc = resolved_force.unwrap_or(DVec3::ZERO) * (1.0 / p.mass_t);
        }
        out.thrust_kn = thrust_kn;
        p.propellant_t = (p.propellant_t - engine.burned_t).max(0.0);
        p.mass_t = (p.mass_t - engine.burned_t).max(0.001);
    } else if thrust_kn > 0.0 {
        let s = p.current_stage().expect("stage");
        let isp = s.isp_vac_s + (s.isp_asl_s - s.isp_vac_s) * pressure_atm.clamp(0.0, 1.0);
        let flow = if isp > 0.0 {
            thrust_kn / (isp * G0)
        } else {
            0.0
        }; // t/s
        let burn = (flow * dt).min(p.propellant_t);
        let frac = if flow * dt > 0.0 {
            burn / (flow * dt)
        } else {
            0.0
        };
        let dir = if p.landed && !p.level {
            attitude_direction(p.attitude, p.r, p.v, omega)
        } else {
            p.facing
        };
        thrust_acc = dir * (thrust_kn * frac / p.mass_t); // kN / t = m/s^2
        out.thrust_kn = thrust_kn * frac;
        p.propellant_t -= burn;
        p.mass_t -= burn;
    }

    thrust_acc = thrust_acc
        + out.control_force_kn * (1.0 / force_mass_t)
        + propulsion
            .as_ref()
            .map(|e| e.environment_force_kn * (1.0 / p.mass_t))
            .unwrap_or(DVec3::ZERO);

    // Part-backed RCS is already in the resource-resolved control allocation.
    if propulsion.is_none() && jetpack.is_none() {
        p.rcs.usage = 0.0;
    }
    if propulsion.is_none()
        && jetpack.is_none()
        && p.groups.rcs
        && p.controlled
        && p.rcs.thrust_kn > 0.0
        && p.mass_t > 0.0
    {
        // Turning spends RCS propellant too, including SAS correction. The same normalized
        // request drives the directional nozzle visuals in the authoritative readout.
        if !p.landed && p.rcs.torque_knm > 0.0 {
            p.rcs.usage += p.steer_cmd.length().min(1.0);
        }
        let t = p.rcs.translate;
        let t = DVec3::new(
            t.x.clamp(-1.0, 1.0),
            t.y.clamp(-1.0, 1.0),
            t.z.clamp(-1.0, 1.0),
        );
        let amount = t.length().min(1.0);
        if amount > 0.0 {
            let top = vessel_top(p);
            let right = p.facing.cross(top);
            let dir = (right * t.x + p.facing * t.y + top * t.z).normalized();
            let isp = p.rcs.isp_vac_s
                + (p.rcs.isp_asl_s - p.rcs.isp_vac_s) * pressure_atm.clamp(0.0, 1.0);
            let scale = if p.rcs.isp_vac_s > 0.0 {
                (isp / p.rcs.isp_vac_s).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let thrust = p.rcs.thrust_kn * amount * scale * p.rcs.powered.clamp(0.0, 1.0);
            thrust_acc = thrust_acc + dir * (thrust / p.mass_t);
            p.rcs.usage += amount;
        }
    }

    if p.landed && p.ground_anchored {
        p.ground_contact = true;
        let (s, c) = (omega * dt).sin_cos();
        p.r = DVec3::new(p.r.x * c - p.r.y * s, p.r.x * s + p.r.y * c, p.r.z);
        p.facing = DVec3::new(
            p.facing.x * c - p.facing.y * s,
            p.facing.x * s + p.facing.y * c,
            p.facing.z,
        );
        p.v = omega_v.cross(p.r);
        return out;
    }

    if p.landed {
        // sitting on the surface: co-rotate; lift off only when thrust beats gravity
        let g = body.mu / (r_mag * r_mag);
        let (up, _, _) = surface_frame(p.r);
        let normal = ground_normal(body, terrain, p.r, ut);
        let lift_acc = if p.mass_t > 0.0 {
            (p.lift_kn + p.aero_drag_kn.unwrap_or(DVec3::ZERO)) * (1.0 / p.mass_t)
        } else {
            DVec3::ZERO
        };
        let support_acc = thrust_acc + lift_acc - up * g - omega_v.cross(omega_v.cross(p.r));
        // a plane on its wheels that is pushed along or rolling is a rigid body on its wheel contacts, as in
        // KSP2 (audit SC-2 step 3): `landed` is only its rest, where nothing moves it
        let along = thrust_acc + lift_acc;
        let rolling = !p.tipped
            && !p.walker
            && !p.drive.wheels.is_empty()
            && (p.drive.speed_mps.abs() > ROLLING_REST_MPS
                || p.drive.throttle != 0.0
                || (along - normal * along.dot(normal)).length() > 1e-3);
        if support_acc.dot(normal) > 0.0 || rolling {
            p.landed = false;
        } else {
            // the pace eases between the walk and the run, a share of the way each second
            let sprint_to = if p.eva_run { 1.0 } else { 0.0 };
            let step = SPRINT_LERP_PER_S * dt;
            p.eva_sprint = if (sprint_to - p.eva_sprint).abs() <= step {
                sprint_to
            } else {
                p.eva_sprint + step.copysign(sprint_to - p.eva_sprint)
            };
            let pace = WALK_SPEED_MPS + (RUN_SPEED_MPS - WALK_SPEED_MPS) * p.eva_sprint;
            // walking: moved along the ground, and that is its velocity too (the client carries it between
            // snapshots); the ground's friction takes its share of every tick's pace
            let walked = walk_dir.map(|dir| {
                dir * (pace * p.throttle.min(1.0) - KERBAL_GROUND_FRICTION * g * dt).max(0.0)
            });
            if let Some(w) = walked {
                p.r = p.r + w * dt;
            }
            // a Kerbal jumps off the ground, carrying the walk forward
            if p.walker && p.eva_jump && !p.crashed {
                p.eva_jump = false;
                p.eva_hop = true;
                let ahead =
                    walk_dir.map(|d| d * (pace * p.throttle.min(1.0) * JUMP_RUN_MULTIPLIER));
                p.landed = false;
                p.eva_push_s = JUMP_PUSH_S;
                // it leaves from where the turning ground carries it this tick, as every other path here does
                // (left behind, on Kerbin it would take off 3.5 m from where it stood, under the ground's slope)
                let (s, c) = (omega * dt).sin_cos();
                let turn = |v: DVec3| DVec3::new(v.x * c - v.y * s, v.x * s + v.y * c, v.z);
                p.r = turn(p.r + up * 0.01);
                p.own_top = turn(p.own_top);
                p.v = omega_v.cross(p.r) + turn(ahead.unwrap_or(DVec3::ZERO));
                return out;
            }
            // on wheels: drive along the ground (a level craft along its nose, pushed by its engines too)
            let mut rolling = walked.unwrap_or(DVec3::ZERO);
            if !p.tipped && !p.drive.wheels.is_empty() {
                let dir = if p.level {
                    heading_dir(p.r, p.drive.heading_rad)
                } else {
                    p.drive.direction(p.r)
                };
                let right = dir.cross(up).normalized();
                // a level craft is pushed by its engines too; air pushes any craft
                let push = if p.level {
                    thrust_acc + lift_acc
                } else {
                    lift_acc
                };
                // downhill along the way it drives: gravity times the slope's sine
                let ahead = ground_radius(body, terrain, p.r + dir * 2.0, ut + dt);
                let behind = ground_radius(body, terrain, p.r - dir * 2.0, ut + dt);
                let rise = (ahead - behind) / 4.0;
                let slope_acc = -g * rise / (1.0 + rise * rise).sqrt();
                // the airflow's turn about the vertical (fins weathervaning a rolling plane straight, as on
                // KSP2's rigidbody); the drive's yaw is positive to the right, clockwise seen from above
                let mut yaw_torque = -p.aero_torque_knm.dot(up);
                // KSP2's SAS keeps acting on the runway: holding an attitude, it damps the yaw with its
                // reaction wheels and, at speed, the rudders (`surface_torque_knm`), as far as they reach
                if p.controlled && p.level && p.attitude != Attitude::Free {
                    let wheels = p
                        .current_stage()
                        .map_or(0.0, |s| s.wheel_torque_knm * p.wheel_scale.clamp(0.0, 1.0));
                    let reach = wheels + p.surface_torque_knm.max(0.0);
                    let damp =
                        -p.drive.yaw_rate_rad_s * p.drive.yaw_inertia(p.mass_t) / GROUND_YAW_HOLD_S;
                    yaw_torque += damp.clamp(-reach, reach);
                }
                let moved = p.drive.step_turning(
                    p.mass_t,
                    g,
                    body.mu / (body.radius_m * body.radius_m) / G0,
                    [slope_acc, 0.0],
                    [push.dot(dir), push.dot(right)],
                    yaw_torque,
                    dt,
                );
                p.r = p.r + dir * moved[0] + right * moved[1];
                let dir = if p.level {
                    heading_dir(p.r, p.drive.heading_rad)
                } else {
                    p.drive.direction(p.r)
                };
                let right = dir.cross(up).normalized();
                rolling = dir * p.drive.speed_mps + right * p.drive.lateral_mps;
            } else if !p.walker {
                let relative = p.v - omega_v.cross(p.r);
                // Ground reaction removes penetration; friction opposes sliding and can hold a slope.
                rolling = crate::contact::resolve_velocity(relative + support_acc * dt, normal).0;
                p.r = p.r + rolling * dt;
            }
            let ang = omega * dt;
            let (s, c) = ang.sin_cos();
            p.r = DVec3::new(p.r.x * c - p.r.y * s, p.r.x * s + p.r.y * c, p.r.z);
            // a Kerbal's heading turns with the ground under it
            p.own_top = DVec3::new(
                p.own_top.x * c - p.own_top.y * s,
                p.own_top.x * s + p.own_top.y * c,
                p.own_top.z,
            );
            rolling = DVec3::new(
                rolling.x * c - rolling.y * s,
                rolling.x * s + rolling.y * c,
                rolling.z,
            );
            // standing on its lowest point (or its side once tipped over)
            let mut ground =
                support_radius(p.walker, body, terrain, p.r, ut + dt) + stand_height(p);
            // a craft resting on another craft's hull stands on that; it falls once the hull is gone
            if !p.walker {
                if let Some(deck) = p.deck {
                    ground = ground.max(deck.radius_m + stand_height(p));
                }
                if p.r.length() - ground > WALK_OFF_M {
                    p.landed = false;
                    p.v = omega_v.cross(p.r) + rolling;
                    return out;
                }
            }
            if p.walker {
                if let Some(deck) = p.deck {
                    // standing on a craft: carried along with it, as KSP2 gives a Kerbal its contact's
                    // velocity (`KerbalBehavior.SetContactObjectRelativeVelocity`)
                    let carry = deck.v - omega_v.cross(p.r);
                    p.r = p.r + carry * dt;
                    rolling = rolling + carry;
                    ground = ground.max(deck.radius_m);
                }
                // walked off an edge: it falls from there
                if p.r.length() - ground > WALK_OFF_M {
                    p.landed = false;
                    p.v = omega_v.cross(p.r) + rolling;
                    return out;
                }
            }
            p.r = p.r.normalized() * ground;
            p.v = omega_v.cross(p.r) + rolling;
            return out;
        }
    }

    // gravity + drag
    let g_acc = p.r * (-body.mu / (r_mag * r_mag * r_mag));
    let v_surf = p.v - omega_v.cross(p.r);
    let drag_acc = if let Some(drag) = p.aero_drag_kn.filter(|_| p.mass_t > 0.0) {
        drag * (1.0 / p.mass_t)
    } else if rho > 0.0 && v_surf.length_squared() > 0.0 {
        let q = 0.5 * rho * v_surf.length_squared();
        let cda = p
            .drag_cda_m2
            .unwrap_or(p.spec.drag_cd * p.spec.drag_area_m2);
        let f_n = q * cda; // newtons
        -v_surf.normalized() * (f_n / (p.mass_t * 1000.0))
    } else {
        DVec3::ZERO
    };
    let lift_acc = if p.mass_t > 0.0 {
        p.lift_kn * (1.0 / p.mass_t)
    } else {
        DVec3::ZERO
    };
    out.drag_kn = drag_acc * p.mass_t + p.lift_kn;
    // a jump pushes straight up for its first moments in the air
    let push_acc = if p.eva_push_s > 0.0 && p.mass_t > 0.0 {
        let share = (p.eva_push_s / dt).min(1.0);
        p.eva_push_s = (p.eva_push_s - dt).max(0.0);
        p.r.normalized() * (JUMP_FORCE_KN / p.mass_t * share)
    } else {
        DVec3::ZERO
    };
    let frame_acc = rotating_frame_error(body, omega_v, p.r, v_surf);
    let acc = g_acc + thrust_acc + drag_acc + lift_acc + push_acc + frame_acc;
    p.accel_ng_mps2 = thrust_acc + drag_acc + lift_acc + push_acc;
    p.v = p.v + acc * dt;
    let top = vessel_top(p);
    let previous_r = p.r;
    p.r = p.r + p.v * dt;
    if propulsion.is_some() || jetpack.is_some() {
        // Position changes the roll reference, not the craft's inertial orientation.
        set_vessel_top(p, top);
    }

    // surface contact against the terrain (or sea) under the vessel
    if let Some(hit) = (!propulsion.as_ref().is_some_and(|e| e.per_part_contacts))
        .then(|| {
            ground_crossing(
                p.walker,
                body,
                terrain,
                previous_r,
                p.r,
                stand_height(p),
                ut,
                dt,
            )
        })
        .flatten()
    {
        p.r = previous_r + (p.r - previous_r) * hit;
        // a Kerbal lands facing the way it faced in the air, upright
        let kerbal_forward = p
            .walker
            .then(|| level_of(vessel_top(p), p.r.normalized()))
            .flatten();
        let hit_ut = ut + dt * hit;
        let ground = support_radius(p.walker, body, terrain, p.r, hit_ut);
        let v_surf = p.v - omega_v.cross(p.r);
        let (up, _, _) = surface_frame(p.r);
        let speed = v_surf.length();
        let nose_down = p.facing.dot(up) < -0.26;
        // the way it was moving, in its own frame before it is set down
        let against = {
            let top = vessel_top(p);
            let hit = if speed > 1e-6 {
                v_surf * (-1.0 / speed)
            } else {
                up
            };
            DVec3::new(
                hit.dot(p.facing.cross(top)),
                hit.dot(p.facing),
                hit.dot(top),
            )
        };
        let normal = ground_normal(body, terrain, p.r, hit_ut);
        // It falls over when its lean relative to the actual support plane exceeds its footprint.
        // a level craft leans by how far its nose is off the horizon
        let lean = if p.level {
            p.facing.dot(normal).clamp(-1.0, 1.0).asin().abs()
        } else {
            p.facing.dot(normal).clamp(-1.0, 1.0).acos()
        };
        if p.ground_clearance_m > 0.0 && lean.tan() > p.footprint_m / p.ground_clearance_m {
            p.tipped = true;
            let side = p.facing - up * p.facing.dot(up);
            p.facing = if side.length() > 1e-6 {
                side.normalized()
            } else {
                surface_frame(p.r).1
            };
        } else if p.level {
            // a plane touches down rolling along its nose
            let flat = p.facing - up * p.facing.dot(up);
            if flat.length() > 1e-6 {
                p.facing = flat.normalized();
                p.drive.heading_rad = heading_of(p.r, p.facing);
            }
        } else {
            p.facing = up;
        }
        let (sliding, normal_impact) = crate::contact::resolve_velocity(v_surf, normal);
        // Body strikes use full relative speed; intact wheel landings use the normal speed.
        let on_wheels = p.level && !p.tipped && !p.drive.wheels.is_empty() && !nose_down;
        out.impact_against = (!on_wheels).then_some(against);
        out.impact_velocity = v_surf;
        let impact = if on_wheels {
            normal_impact
        } else {
            v_surf.length()
        };
        let rolling = if on_wheels {
            p.drive.speed_mps = v_surf.dot(p.facing);
            p.facing * p.drive.speed_mps
        } else {
            sliding
        };
        p.r = up * (ground + stand_height(p));
        // Carry the contact site through the remainder of this tick on a rotating body.
        let (s, c) = (omega * dt * (1.0 - hit)).sin_cos();
        let turn = |v: DVec3| DVec3::new(v.x * c - v.y * s, v.x * s + v.y * c, v.z);
        p.r = turn(p.r);
        let rolling = turn(rolling);
        p.v = omega_v.cross(p.r) + rolling;
        p.landed = true;
        p.own_top = kerbal_forward
            .and_then(|f| level_of(turn(f), p.r.normalized()))
            .unwrap_or(DVec3::ZERO);
        p.eva_hop = false;
        p.eva_push_s = 0.0;
        p.angvel = DVec3::ZERO;
        p.roll_rate = 0.0;
        out.touched_down = true;
        let speed = impact;
        out.impact_mps = speed;
        out.normal_impact_mps = normal_impact;
        let tolerance = if p.crash_tolerance_mps > 0.0 {
            p.crash_tolerance_mps
        } else {
            CRASH_SPEED_MPS
        };
        if speed > tolerance {
            p.crashed = true;
            p.throttle = 0.0;
            out.crashed = true;
        }
    }

    // a Kerbal coming down onto a craft's hull lands on it
    if let Some(deck) = p.deck.filter(|_| p.walker && !p.landed) {
        if p.r.length() <= deck.radius_m {
            let up = p.r.normalized();
            let forward = level_of(vessel_top(p), up);
            let v_rel = p.v - deck.v;
            p.r = up * deck.radius_m;
            p.v = deck.v;
            p.facing = up;
            p.landed = true;
            p.own_top = forward.unwrap_or(DVec3::ZERO);
            p.eva_hop = false;
            p.eva_push_s = 0.0;
            p.angvel = DVec3::ZERO;
            p.roll_rate = 0.0;
            out.touched_down = true;
            out.impact_velocity = v_rel;
            out.impact_mps = v_rel.length();
            out.normal_impact_mps = (-v_rel.dot(up)).max(0.0);
            let tolerance = if p.crash_tolerance_mps > 0.0 {
                p.crash_tolerance_mps
            } else {
                CRASH_SPEED_MPS
            };
            if out.impact_mps > tolerance {
                p.crashed = true;
                p.throttle = 0.0;
                out.crashed = true;
            }
        }
    }

    // coasting bookkeeping for the rails handoff
    let above_atmo = atmo.map(|a| alt > a.depth_m).unwrap_or(true);
    if out.thrust_kn <= 0.0 && !p.landed && above_atmo {
        if p.coasting_since.is_none() {
            p.coasting_since = Some(ut);
        }
    } else {
        p.coasting_since = None;
    }
    out
}

/// How fast a craft standing on the ground settles flush with it, rad/s (our own figure: a 15 degree slope in
/// about a quarter of a second, about as quick as KSP2's rigid bodies drop onto their downhill rim).
pub const SLOPE_SETTLE_RAD_S: f64 = 1.0;

/// `facing` turned toward `normal` by at most `SLOPE_SETTLE_RAD_S * dt`.
fn settle_toward(facing: DVec3, normal: DVec3, dt: f64) -> DVec3 {
    let lean = facing.dot(normal).clamp(-1.0, 1.0).acos();
    let axis = facing.cross(normal);
    if lean <= SLOPE_SETTLE_RAD_S * dt || axis.length() < 1e-9 {
        return normal;
    }
    rotate(facing, axis.normalized() * SLOPE_SETTLE_RAD_S, dt)
}

/// How high a landed craft's centre of mass stands: on its lowest point, or on its side (its footprint)
/// once tipped over.
fn stand_height(p: &Powered) -> f64 {
    if p.tipped {
        p.footprint_m
    } else {
        p.ground_clearance_m
    }
}

/// Steepness of the terrain under `r`, radians, from the height map's gradient over about 100 m.
pub fn slope_rad(body: &Body, t: &ose_data::terrain::TerrainMap, r: DVec3, ut: f64) -> f64 {
    let (lat, lon) = lat_lon(body, r, ut);
    let step_m = 100.0;
    let dlat = (step_m / body.radius_m).to_degrees();
    let dlon = dlat / lat.to_radians().cos().max(0.05);
    let dn = t.height_m(lat + dlat, lon) - t.height_m(lat - dlat, lon);
    let de = t.height_m(lat, lon + dlon) - t.height_m(lat, lon - dlon);
    ((dn * dn + de * de).sqrt() / (2.0 * step_m)).atan()
}

/// Classify the flight state.
pub fn situation(p: &Powered, body: &Body, atmo: Option<&Atmo>) -> Situation {
    if p.crashed {
        return Situation::Crashed;
    }
    if p.landed || p.ground_contact {
        return Situation::Landed;
    }
    if p.splashed {
        return Situation::Splashed;
    }
    let alt = p.r.length() - body.radius_m;
    if let Some(a) = atmo {
        if alt < a.depth_m {
            return Situation::Flying;
        }
    }
    let orbit = ose_math::Orbit::from_state_vectors(body.mu, p.r, p.v, 0.0);
    if orbit.eccentricity() >= 1.0 {
        return Situation::Escaping;
    }
    let atmo_top = body.radius_m + atmo.map(|a| a.depth_m).unwrap_or(0.0);
    if orbit.periapsis() < atmo_top {
        Situation::SubOrbital
    } else {
        Situation::Orbit
    }
}

/// Position on the surface at geographic latitude/longitude (degrees) at time `ut`, and its co-rotating
/// velocity. Longitude 0 is the body's +X axis at `initial_rotation_deg = 0`, `ut = 0`.
pub fn surface_state(body: &Body, lat_deg: f64, lon_deg: f64, ut: f64) -> (DVec3, DVec3) {
    surface_state_at(body, lat_deg, lon_deg, 0.0, ut)
}

/// Like [`surface_state`] but `altitude_m` above the nominal radius.
pub fn surface_state_at(
    body: &Body,
    lat_deg: f64,
    lon_deg: f64,
    altitude_m: f64,
    ut: f64,
) -> (DVec3, DVec3) {
    let omega = if body.rotation_period_s > 0.0 {
        std::f64::consts::TAU / body.rotation_period_s
    } else {
        0.0
    };
    let theta = rotation_angle(body, ut) + lon_deg.to_radians();
    let (sl, cl) = lat_deg.to_radians().sin_cos();
    let r = DVec3::new(cl * theta.cos(), cl * theta.sin(), sl) * (body.radius_m + altitude_m);
    let v = DVec3::new(0.0, 0.0, omega).cross(r);
    (r, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact_site(body: &mut Body, width: f64, height: f64) {
        body.rotation_period_s = 0.0;
        body.site = Some(std::sync::Arc::new(crate::campus::Site {
            lat_deg: 0.0,
            lon_deg: 0.0,
            alt_m: 0.0,
            yaw_rad: 0.0,
            anchor: DVec3::ZERO,
            areas: vec![crate::campus::Area::flat(
                -width, width, -width, width, height,
            )],
        }));
    }

    #[test]
    fn mounted_control_force_can_lift_a_landed_craft_before_attitude_integration() {
        let body = kerbin();
        let mut p = Powered::new(
            FlightSpec {
                stages: vec![StageSpec {
                    start_mass_t: 2.0,
                    ..Default::default()
                }],
                drag_area_m2: 0.0,
                drag_cd: 0.0,
            },
            DVec3::new(body.radius_m, 0.0, 0.0),
            DVec3::ZERO,
            true,
        );
        let (x, y, z) = vessel_basis(&p);
        let force = DVec3::new(100.0, 0.0, 0.0);
        let propulsion = Propulsion {
            mass: crate::dynamics::MassProperties {
                mass_t: 2.0,
                ..Default::default()
            },
            control_allocation: Some(crate::actuators::Allocation {
                force_kn: DVec3::new(force.dot(x), force.dot(y), force.dot(z)),
                inputs: vec![0.5],
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = integrate_with_propulsion(&mut p, &body, None, None, 0.0, 0.02, Some(propulsion));
        assert!(!p.landed && p.v.x > 0.5);
        assert_eq!(out.actuator_inputs, vec![0.5]);
        assert_eq!(out.control_force_kn, force);
    }

    #[test]
    fn ground_normal_follows_a_flat_site_instead_of_planet_radial_up() {
        let mut body = kerbin();
        contact_site(&mut body, 1000.0, 0.0);
        let r = DVec3::new(body.radius_m, 900.0, 0.0);
        let n = ground_normal(&body, None, r, 0.0);
        assert!((n - DVec3::new(1.0, 0.0, 0.0)).length() < 1e-7, "{n:?}");
        assert!((n - r.normalized()).length() > 0.001);
        assert!(
            body.site
                .as_ref()
                .unwrap()
                .surface_radius_bound(body.radius_m)
                >= r.length()
        );
    }

    #[test]
    fn a_fast_path_hits_a_raised_site_between_clear_endpoints() {
        let mut body = kerbin();
        body.mu = 0.0;
        contact_site(&mut body, 2.0, 10.0);
        let from = DVec3::new(body.radius_m + 5.0, -10.0, 0.0);
        let to = DVec3::new(body.radius_m + 5.0, 10.0, 0.0);
        for r in [from, to] {
            assert!(r.length() > ground_radius(&body, None, r, 0.0));
        }
        let hit = ground_crossing(false, &body, None, from, to, 0.0, 0.0, 0.02).unwrap();
        assert!((hit - 0.4).abs() < 1e-5, "first contact {hit}");
        let mut p = Powered::new(rocket(), from, (to - from) * 50.0, false);
        let out = integrate(&mut p, &body, None, None, 0.0, 0.02);
        assert!(out.touched_down);
        assert!(
            p.r.y < -1.9,
            "stops at the leading edge, not the endpoint: {:?}",
            p.r
        );
    }

    #[test]
    fn a_grazing_landing_slides_and_loses_speed_over_multiple_ticks() {
        let mut body = kerbin();
        body.rotation_period_s = 0.0;
        body.mu = 10.0 * body.radius_m * body.radius_m;
        let mut p = Powered::new(
            rocket(),
            DVec3::new(body.radius_m + 0.01, 0.0, 0.0),
            DVec3::new(-2.0, 10.0, 0.0),
            false,
        );
        let out = integrate(&mut p, &body, None, None, 0.0, 0.02);
        assert!(out.touched_down && !out.crashed);
        assert!((out.normal_impact_mps - 2.2).abs() < 0.001);
        assert!(out.impact_mps > 10.0 && out.impact_mps < 11.0);
        assert!(
            (p.v.y - 8.68).abs() < 0.001,
            "tangential motion survives touchdown: {:?}",
            p.v
        );
        assert!(!resting_on_ground(&p, &body, None, 0.02));
        let start_y = p.r.y;
        let mut speed = p.v.length();
        for i in 1..=100 {
            integrate(&mut p, &body, None, None, i as f64 * 0.02, 0.02);
            assert!(p.v.length() <= speed + 1e-6, "friction cannot add energy");
            speed = p.v.length();
        }
        assert!(p.r.y - start_y > 5.0 && p.r.y - start_y < 8.0);
        assert!(
            speed < 1e-6,
            "friction eventually stops the slide, speed {speed}"
        );
        assert!((p.r.length() - body.radius_m).abs() < 1e-6);
    }

    #[test]
    fn high_speed_grazing_body_contact_uses_relative_speed_for_damage() {
        let mut body = kerbin();
        body.rotation_period_s = 0.0;
        let mut p = Powered::new(
            rocket(),
            DVec3::new(body.radius_m + 0.01, 0.0, 0.0),
            DVec3::new(-2.0, 100.0, 0.0),
            false,
        );
        let out = integrate(&mut p, &body, None, None, 0.0, 0.02);
        assert!(out.touched_down && out.crashed);
        assert!(out.normal_impact_mps < 3.0 && out.impact_mps > 100.0);
    }

    #[test]
    fn grounded_motion_holds_a_shallow_slope_and_slides_down_a_steep_one() {
        let mut body = kerbin();
        body.radius_m = 1000.0;
        body.mu = 10.0 * body.radius_m * body.radius_m;
        contact_site(&mut body, 2000.0, 0.0);
        // A flat plane far from its planetary tangent point is inclined relative to local gravity.
        for (y, stays) in [(200.0, true), (1200.0, false)] {
            let r = DVec3::new(1000.0, y, 0.0);
            let mut p = Powered::new(rocket(), r, DVec3::ZERO, true);
            assert_eq!(resting_on_ground(&p, &body, None, 0.0), stays);
            for i in 0..100 {
                integrate(&mut p, &body, None, None, i as f64 * 0.02, 0.02);
            }
            if stays {
                assert!((p.r - r).length() < 1e-7);
            } else {
                assert!(
                    p.r.y < y - 1.0 && p.v.y < 0.0,
                    "slides downhill: {:?} {:?}",
                    p.r,
                    p.v
                );
            }
            assert!((p.r.x - 1000.0).abs() < 1e-6, "remains on the plane");
        }
    }

    #[test]
    fn parked_optimization_excludes_sliding_and_unbraked_wheels_on_slopes() {
        let mut body = kerbin();
        body.rotation_period_s = 0.0;
        let mut p = Powered::new(
            rocket(),
            DVec3::new(body.radius_m, 0.0, 0.0),
            DVec3::ZERO,
            true,
        );
        p.drive.wheels.push(DriveWheel {
            radius_m: 0.3,
            torque_knm: None,
            ec_per_s: 0.0,
            brake_knm: 2.0,
            steers: false,
            ..Default::default()
        });
        assert!(
            resting_on_ground(&p, &body, None, 0.0),
            "unbraked wheels can rest on a level surface"
        );
        p.v = DVec3::new(0.0, 1.0, 0.0);
        assert!(!resting_on_ground(&p, &body, None, 0.0));
        body.radius_m = 1000.0;
        body.mu = 10.0 * body.radius_m * body.radius_m;
        contact_site(&mut body, 2000.0, 0.0);
        p.r = DVec3::new(1000.0, 200.0, 0.0);
        p.v = DVec3::ZERO;
        assert!(
            !resting_on_ground(&p, &body, None, 0.0),
            "unbraked wheels roll on an incline"
        );
        p.drive.brakes = true;
        assert!(resting_on_ground(&p, &body, None, 0.0));
    }

    fn body_dynamics_fixture() -> (Powered, Propulsion) {
        let mut p = Powered::new(
            rocket(),
            DVec3::new(700_000.0, 0.0, 0.0),
            DVec3::ZERO,
            false,
        );
        p.facing = DVec3::new(0.0, 1.0, 0.0);
        p.mass_t = 10.0;
        p.attitude = Attitude::Free;
        p.controlled = false;
        let engine = Propulsion {
            mass: crate::dynamics::MassProperties {
                mass_t: 10.0,
                inertia: crate::dynamics::Inertia {
                    x: DVec3::new(10.0, 0.0, 0.0),
                    y: DVec3::new(0.0, 20.0, 0.0),
                    z: DVec3::new(0.0, 0.0, 30.0),
                },
                ..Default::default()
            },
            ..Default::default()
        };
        (p, engine)
    }

    #[test]
    fn manual_rotation_matches_mirrored_ksp_torque_for_both_flight_models() {
        // KSP Module_ReactionWheel applies -(pitch, roll, yaw) in Unity. Under the Z reflection,
        // an axial vector becomes (pitch, roll, -yaw). Exercise all keys, bank angles and flight axes.
        for facing in [DVec3::new(1.0, 0.0, 0.0), DVec3::new(0.0, 1.0, 0.0)] {
            for roll in [0.0, std::f64::consts::FRAC_PI_2, std::f64::consts::PI] {
                for input in [
                    DVec3::new(-1.0, 0.0, 0.0),
                    DVec3::new(1.0, 0.0, 0.0),
                    DVec3::new(0.0, -1.0, 0.0),
                    DVec3::new(0.0, 1.0, 0.0),
                    DVec3::new(0.0, 0.0, -1.0),
                    DVec3::new(0.0, 0.0, 1.0),
                ] {
                    let (mut p, engine) = body_dynamics_fixture();
                    p.facing = facing;
                    p.roll_rad = roll;
                    p.controlled = true;
                    p.spec.stages[0].moi_tm2 = 10.0;
                    p.spec.stages[0].wheel_torque_knm = 1.0;
                    p.spec.stages[0].gimbal_torque_knm = 0.0;
                    p.rotation_input = input;
                    let (x, y, z) = vessel_basis(&p);
                    let expected = x * input.x + y * input.z - z * input.y;
                    for attitude in [Attitude::Free, Attitude::Fixed(facing)] {
                        let mut parts = p.clone();
                        parts.attitude = attitude;
                        let (torque, _) = control_request(&mut parts, &engine, facing, 0.0, 0.02);
                        assert!((torque - DVec3::new(input.x, input.z, -input.y)).length() < 1e-10);
                        turn_with_parts(
                            &mut parts,
                            &engine,
                            facing,
                            0.0,
                            0.02,
                            &mut StepOutcome::default(),
                        );
                        assert!(
                            (parts.angvel + parts.facing * parts.roll_rate).dot(expected) > 0.0
                        );
                    }
                    spin(&mut p, 0.0, 0.02);
                    assert!((p.angvel + p.facing * p.roll_rate).dot(expected) > 0.0);
                }
            }
        }
    }

    #[test]
    fn off_axis_force_follows_roll_and_torque_has_the_expected_impulse() {
        let (mut p, mut engine) = body_dynamics_fixture();
        let mut body = kerbin();
        body.mu = 0.0;
        engine.thrust_kn = 10.0;
        engine.force_kn = DVec3::new(10.0, 0.0, 0.0);
        engine.torque_knm = DVec3::new(0.0, 0.0, 30.0);
        p.roll_rad = std::f64::consts::FRAC_PI_2;
        let out = integrate_with_propulsion(&mut p, &body, None, None, 0.0, 0.1, Some(engine));
        // 90-degree roll maps craft +X to inertial -Z, and craft +Z torque to inertial +X.
        assert!((p.v - DVec3::new(0.0, 0.0, -0.1)).length() < 1e-10);
        assert!((out.angvel - DVec3::new(0.1, 0.0, 0.0)).length() < 1e-10);
        assert!((p.facing.z - 0.005_f64.sin()).abs() < 1e-10);
        assert_eq!(out.control_torque_knm, Some(DVec3::ZERO));
    }

    #[test]
    fn sas_small_error_uses_reference_gains_and_autotune() {
        for (dt, expected) in [
            (0.01, 8.74381111111111),
            (0.02, 4.67692222222222),
            (0.08, 1.62675555555555),
        ] {
            let (mut p, mut engine) = body_dynamics_fixture();
            p.controlled = true;
            p.spec.stages[0].wheel_torque_knm = 1000.0;
            let target = rotate(p.facing, DVec3::new(0.0, 0.0, 1.0), 1e-4);
            p.attitude = Attitude::Fixed(target);
            engine.actuators = None;
            let (torque, _) = control_request(&mut p, &engine, target, 0.0, dt);
            assert!((torque.z - expected).abs() < 1e-8, "{dt}: {torque:?}");
        }
    }

    #[test]
    fn sas_autotunes_from_advertised_torque_while_physical_limits_bound_the_request() {
        let sample = |physical: f64| {
            let (mut p, mut engine) = body_dynamics_fixture();
            p.controlled = true;
            p.spec.stages[0].wheel_torque_knm = physical;
            engine.actuators = None;
            engine.controller_authority = Some(DVec3::new(1000.0, 1000.0, 1000.0));
            let target = rotate(p.facing, DVec3::new(0.0, 0.0, 1.0), 1e-4);
            p.attitude = Attitude::Fixed(target);
            let (torque, _) = control_request(&mut p, &engine, target, 0.0, 0.02);
            (p.sas, p.control_axes, torque)
        };
        let (low_sas, low_command, low) = sample(100.0);
        let (high_sas, high_command, high) = sample(1000.0);
        assert_eq!(low_sas, high_sas);
        assert_eq!(low_command, high_command);
        assert!((low * 10.0 - high).length() < 1e-10);
    }

    #[test]
    fn sas_cannot_cancel_external_roll_without_sufficient_torque() {
        let (mut p, mut engine) = body_dynamics_fixture();
        p.attitude = Attitude::Fixed(p.facing);
        engine.torque_knm = DVec3::new(0.0, 20.0, 0.0);
        let mut out = StepOutcome::default();
        let target = p.facing;
        turn_with_parts(&mut p, &engine, target, 0.0, 0.1, &mut out);
        assert!((p.roll_rate - 0.1).abs() < 1e-10);
        p.controlled = true;
        p.spec.stages[0].wheel_torque_knm = 2.0;
        turn_with_parts(&mut p, &engine, target, 0.0, 0.1, &mut out);
        assert!(p.roll_rate > 0.18 && p.roll_rate <= 0.2);
        assert!(out.control_torque_knm.unwrap().length() <= 2.0 + 1e-10);
    }

    #[test]
    fn part_backed_controls_keep_manual_override_trim_and_restored_orientation() {
        let (mut p, engine) = body_dynamics_fixture();
        p.controlled = true;
        p.spec.stages[0].wheel_torque_knm = 2.0;
        p.attitude = Attitude::Fixed(p.facing);
        p.own_top = DVec3::new(1.0, 0.0, 0.0);
        p.rotation_input.y = 1.0;
        let top = vessel_top(&p);
        let target = p.facing;
        let mut out = StepOutcome::default();
        turn_with_parts(&mut p, &engine, target, 0.0, 0.1, &mut out);
        assert!((out.control_torque_knm.unwrap() + top * 2.0).length() < 1e-10);
        assert!((vessel_top(&p) - top).length() < 1e-10);
        assert_eq!(p.attitude, Attitude::Fixed(p.facing));
        assert!(p.facing.z < 0.0);
        p.rotation_input = DVec3::ZERO;
        p.attitude = Attitude::Free;
        p.trim.z = 0.25;
        let frame = vessel_basis(&p);
        turn_with_parts(&mut p, &engine, target, 0.0, 0.1, &mut out);
        assert!((out.control_torque_knm.unwrap() - frame.1 * 0.5).length() < 1e-10);
    }

    #[test]
    fn physx_pose_advances_with_post_impulse_spin_in_the_current_inertia_frame() {
        let (mut p, mut engine) = body_dynamics_fixture();
        p.attitude = Attitude::Free;
        p.rotation_input = DVec3::ZERO;
        p.angvel = DVec3::ZERO;
        p.roll_rate = 0.0;
        engine.gyroscopic_compensation = engine.mass.inertia;
        engine.torque_knm = DVec3::new(2.0, 0.0, 0.0);
        let (x, y, z) = vessel_basis(&p);
        let a = engine.mass.inertia.solve(engine.torque_knm);
        let next = (x * a.x + y * a.y + z * a.z) * 0.02;
        let expected = rotate(y, next, 0.02);
        let f = p.facing;
        turn_with_parts(&mut p, &engine, f, 0.0, 0.02, &mut Default::default());
        assert!((p.facing - expected).length() < 1e-12);
        assert!((p.angvel + p.facing * p.roll_rate - next).length() < 1e-12);
    }

    #[test]
    fn physx_single_body_keeps_world_spin_without_own_gyroscopic_precession() {
        let (mut p, mut engine) = body_dynamics_fixture();
        p.attitude = Attitude::Free;
        p.rotation_input = DVec3::ZERO;
        p.angvel = DVec3::new(0.5, 0., 0.9);
        p.roll_rate = 0.7;
        engine.gyroscopic_compensation = engine.mass.inertia;
        let initial = p.angvel + p.facing * p.roll_rate;
        for _ in 0..50 {
            let f = p.facing;
            turn_with_parts(&mut p, &engine, f, 0., 0.02, &mut Default::default());
        }
        assert!((p.angvel + p.facing * p.roll_rate - initial).length() < 1e-8);
    }

    #[test]
    fn torque_free_asymmetric_tumble_preserves_momentum_and_energy() {
        let (mut p, engine) = body_dynamics_fixture();
        p.angvel = DVec3::new(2.0, 0.0, 3.0);
        p.roll_rate = 1.0;
        let properties = |p: &Powered| {
            let (x, y, z) = vessel_basis(p);
            let w = p.angvel + p.facing * p.roll_rate;
            let local_w = DVec3::new(w.dot(x), w.dot(y), w.dot(z));
            let l = engine.mass.inertia.apply(local_w);
            (x * l.x + y * l.y + z * l.z, 0.5 * l.dot(local_w))
        };
        let (l0, e0) = properties(&p);
        for _ in 0..1000 {
            turn_with_parts(
                &mut p,
                &engine,
                DVec3::ZERO,
                0.0,
                0.002,
                &mut StepOutcome::default(),
            );
        }
        let (l1, e1) = properties(&p);
        assert!((l1 - l0).length() < 1e-8);
        assert!((e1 / e0 - 1.0).abs() < 1e-4, "energy {e0} -> {e1}");
        assert!((p.angvel + p.facing * p.roll_rate).length() > MAX_TURN_RATE);
    }

    #[test]
    fn a_rover_rolls_down_a_slope_unless_its_brakes_hold_it() {
        let wheel = DriveWheel {
            radius_m: 0.3,
            torque_knm: None,
            ec_per_s: 0.0,
            brake_knm: 2.0,
            steers: false,
            ..Default::default()
        };
        let mut d = Drive {
            wheels: vec![wheel; 4],
            ..Default::default()
        };
        // a 10 degree hill (downhill is backwards), 1 t, Kerbin gravity
        let slope = -9.81 * 10f64.to_radians().sin();
        for _ in 0..50 {
            d.step(1.0, 9.81, 1.0, [slope, 0.0], [0.0, 0.0], 0.02);
        }
        assert!(d.speed_mps < -1.0, "rolls back: {}", d.speed_mps);
        d.speed_mps = 0.0;
        d.brakes = true;
        for _ in 0..50 {
            d.step(1.0, 9.81, 1.0, [slope, 0.0], [0.0, 0.0], 0.02);
        }
        assert_eq!(d.speed_mps, 0.0, "the brakes hold it");
        // on the flat it stays put
        d.brakes = false;
        d.step(1.0, 9.81, 1.0, [0.0, 0.0], [0.0, 0.0], 0.02);
        assert_eq!(d.speed_mps, 0.0);
    }

    #[test]
    fn below_twenty_km_over_the_terrain_ksp2s_rotating_frame_drops_coriolis_and_centrifugal() {
        let body = Body {
            max_terrain_height_m: 1498.875,
            ..kerbin()
        };
        let omega = DVec3::new(0.0, 0.0, std::f64::consts::TAU / body.rotation_period_s);
        let east = DVec3::new(0.0, 1.0, 0.0);
        let at = |alt: f64| DVec3::new(600_000.0 + alt, 0.0, 0.0);
        // above 21.5 km KSP2 flies in the non-rotating frame: true motion
        assert_eq!(
            rotating_frame_error(&body, omega, at(21_600.0), east * 1000.0),
            DVec3::ZERO
        );
        // below it, moving east at 1,000 m/s, the craft sinks by 2 ω v + ω² r
        let w = omega.z;
        let a = rotating_frame_error(&body, omega, at(21_400.0), east * 1000.0);
        let expected = -(2.0 * w * 1000.0 + w * w * 621_400.0);
        assert!((a.x - expected).abs() < 1e-9, "{a:?} vs {expected}");
        assert!(a.y.abs() < 1e-12 && a.z.abs() < 1e-12);
        // a body that does not turn has no rotating frame to lose
        let still = Body {
            rotation_period_s: 0.0,
            ..body.clone()
        };
        assert_eq!(
            rotating_frame_error(&still, DVec3::ZERO, at(1_000.0), east * 1000.0),
            DVec3::ZERO
        );
    }

    /// `PartComponentModule_Engine.ModifyFlow` soft-caps the jet curves' flow multiplier at the mode's
    /// `flowMultCap`: the stock RAPIER's curves give 8.5x near Mach 3.7 at sea-level density, KSP2 4.43x.
    #[test]
    fn jet_flow_is_soft_capped_at_the_modes_flow_mult_cap() {
        let parts: Vec<ose_data::PartDef> =
            serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
        let mode = |part: &str, id: &str| {
            parts
                .iter()
                .find(|p| p.id == part)
                .and_then(|p| p.engines.iter().find(|e| e.id == id))
                .cloned()
                .unwrap()
        };
        let rapier = mode("engine_1v_methane-methalox_rapier", "Air Breathing");
        assert_eq!(rapier.flow_mult_cap, Some(3.0));
        let jet = Jet::of(&rapier);
        let sea = 1.0 / JET_DENSITY_SCALE;
        let raw = Jet {
            flow_mult_cap: None,
            ..jet.clone()
        }
        .factor(3.7, sea, true, true);
        assert!(raw > 8.0, "{raw}");
        let excess = raw - 3.0;
        let want = 3.0 + excess / (2.0 + excess / 3.0);
        assert!((jet.factor(3.7, sea, true, true) - want).abs() < 1e-12);
        // below the cap nothing changes; uncapped modes (the Panther's Dry) keep the curves' value
        assert_eq!(jet.factor(0.0, sea, true, true), raw_at(&jet, 0.0, sea));
        let dry = mode("engine_1v_turbofan_methane_panther", "Dry");
        assert_eq!(dry.flow_mult_cap, None);
        let wheesley = Jet::of(&mode("engine_1v_turbofan_methane_wheesley", "Cruise"));
        for m in [0.0, 0.3, 0.6, 0.9] {
            assert!(wheesley.factor(m, sea, true, true) <= 1.0 + 1e-12);
        }
    }

    fn raw_at(jet: &Jet, mach: f64, density: f64) -> f64 {
        Jet {
            flow_mult_cap: None,
            ..jet.clone()
        }
        .factor(mach, density, true, true)
    }

    fn kerbin() -> Body {
        let mu = 1.00034160493135 * G0 * 600_000.0 * 600_000.0;
        Body {
            id: "Kerbin".into(),
            mu,
            mass_kg: mu / ose_data::BIG_G,
            radius_m: 600_000.0,
            soi_radius_m: Some(84_159_286.0),
            rotation_period_s: 21_549.425,
            initial_rotation_deg: 0.0,
            max_terrain_height_m: 0.0,
            is_star: false,
            ocean: None,
            site: None,
        }
    }

    fn kerbin_atmo() -> Atmo {
        // exponential-ish pressure with 5.6 km scale height, 70 km depth; temperature 290 K to 180 K
        let mut keys = Vec::new();
        let mut tkeys = Vec::new();
        let n = 30;
        for i in 0..=n {
            let h = 70_000.0 * i as f64 / n as f64;
            keys.push(ose_data::CurveKey {
                t: h,
                v: 101.325 * (-h / 5600.0).exp(),
                in_tangent: 0.0,
                out_tangent: 0.0,
            });
            tkeys.push(ose_data::CurveKey {
                t: h,
                v: 290.0 - 110.0 * h / 70_000.0,
                in_tangent: 0.0,
                out_tangent: 0.0,
            });
        }
        Atmo {
            depth_m: 70_000.0,
            oxygen: true,
            pressure_kpa: Curve { keys },
            temperature_k: Curve { keys: tkeys },
            molar_mass: 0.0289644,
            adiabatic_index: 1.4,
        }
    }

    fn rocket() -> FlightSpec {
        // two stages: booster 2000 kN, Isp 290/320, 60 t prop, 70 t total at liftoff (dry below ~7 t)
        // upper: 250 kN, Isp 280/345, 12 t prop, 16 t total
        FlightSpec {
            stages: vec![
                StageSpec {
                    stage_id: 1,
                    thrust_vac_kn: 2000.0,
                    thrust_asl_kn: 1812.0,
                    isp_vac_s: 320.0,
                    isp_asl_s: 290.0,
                    propellant_t: 50.0,
                    start_mass_t: 72.0,
                    ..Default::default()
                },
                StageSpec {
                    stage_id: 0,
                    thrust_vac_kn: 250.0,
                    thrust_asl_kn: 203.0,
                    isp_vac_s: 345.0,
                    isp_asl_s: 280.0,
                    propellant_t: 12.0,
                    start_mass_t: 16.0,
                    ..Default::default()
                },
            ],
            drag_area_m2: 5.0,
            drag_cd: DEFAULT_CD,
        }
    }

    #[test]
    fn sits_on_the_pad_until_thrust_beats_gravity_then_climbs() {
        let body = kerbin();
        let atmo = kerbin_atmo();
        let (r, v) = surface_state(&body, -0.1, -74.5, 0.0);
        let mut p = Powered::new(rocket(), r, v, true);
        p.ignited = true;
        for i in 0..50 {
            integrate(&mut p, &body, Some(&atmo), None, i as f64 * 0.02, 0.02);
        }
        assert!(p.landed, "no thrust: stays landed");
        assert!((p.r.length() - body.radius_m).abs() < 1e-6);
        p.throttle = 1.0;
        p.attitude = Attitude::Up;
        let mut ut = 1.0;
        for _ in 0..(10 * 50) {
            integrate(&mut p, &body, Some(&atmo), None, ut, 0.02);
            ut += 0.02;
        }
        let alt = p.r.length() - body.radius_m;
        assert!(
            !p.landed && alt > 200.0 && alt < 2000.0,
            "alt after 10 s {alt}"
        );
        assert!(p.mass_t < 72.0 && p.propellant_t < 50.0);
        assert_eq!(situation(&p, &body, Some(&atmo)), Situation::Flying);
    }

    #[test]
    fn gravity_turn_reaches_a_stable_orbit() {
        let body = kerbin();
        let atmo = kerbin_atmo();
        let (r, v) = surface_state(&body, -0.1, -74.5, 0.0);
        let mut p = Powered::new(rocket(), r, v, true);
        p.ignited = true;
        p.throttle = 1.0;
        let dt = 0.02;
        let mut ut = 0.0;
        let target_ap = 80_000.0;
        // ascent: pitch over from 90 deg at 1 km to 0 deg at 45 km, heading east; coast after Ap reached
        let mut coasting = false;
        for _ in 0..(1500 * 50) {
            let alt = p.r.length() - body.radius_m;
            let orbit = ose_math::Orbit::from_state_vectors(body.mu, p.r, p.v, ut);
            let ap_alt = orbit.apoapsis() - body.radius_m;
            if !coasting {
                let pitch = if alt < 1_000.0 {
                    90.0
                } else {
                    (90.0 * (1.0 - (alt - 1_000.0) / 44_000.0)).clamp(0.0, 90.0)
                };
                p.attitude = Attitude::PitchHeading {
                    pitch_deg: pitch,
                    heading_deg: 90.0,
                };
                p.throttle = 1.0;
                if p.propellant_t <= 0.0 && p.stage == 0 {
                    p.stage_next();
                }
                if ap_alt >= target_ap && orbit.eccentricity() < 1.0 {
                    coasting = true;
                    p.throttle = 0.0;
                }
            } else {
                // circularise near apoapsis
                let t_ap = orbit.time_to_true_anomaly(std::f64::consts::PI, ut);
                let pe_alt = orbit.periapsis() - body.radius_m;
                if pe_alt > 72_000.0 {
                    p.throttle = 0.0;
                    break;
                }
                if t_ap < 20.0 || t_ap > orbit.period - 20.0 {
                    if p.propellant_t <= 0.0 && p.stage == 0 {
                        p.stage_next();
                    }
                    p.attitude = Attitude::OrbitPrograde;
                    p.throttle = 1.0;
                } else {
                    p.throttle = 0.0;
                }
            }
            let out = integrate(&mut p, &body, Some(&atmo), None, ut, dt);
            assert!(!out.crashed, "crashed at ut {ut}");
            ut += dt;
        }
        let orbit = ose_math::Orbit::from_state_vectors(body.mu, p.r, p.v, ut);
        let pe = orbit.periapsis() - body.radius_m;
        let ap = orbit.apoapsis() - body.radius_m;
        assert!(
            pe > 70_000.0 && ap < 250_000.0,
            "orbit {pe:.0} x {ap:.0} m after {ut:.0} s, prop left {:.2} t, stage {}",
            p.propellant_t,
            p.stage
        );
        assert_eq!(situation(&p, &body, Some(&atmo)), Situation::Orbit);
        assert!(p.propellant_t > 0.0, "some margin left");
    }

    #[test]
    fn touches_down_on_terrain_not_the_nominal_radius() {
        use ose_data::terrain::{BodyTerrain, MapRef, TerrainMap};
        let body = kerbin();
        // flat map 2 km above the nominal radius
        let w = 32;
        let h = 16;
        let mut blob = Vec::new();
        for _ in 0..w * h {
            blob.extend_from_slice(&(65535u16 / 2).to_le_bytes());
        }
        let entry = BodyTerrain {
            id: "Kerbin".into(),
            has_ocean: false,
            sites: vec![],
            map: Some(MapRef {
                offset: 0,
                width: w,
                height: h,
                scale_m: 4000.0,
                offset_m: 0.0,
                source: String::new(),
            }),
        };
        let t = TerrainMap::from_entry(&entry, &blob, body.radius_m).unwrap();
        let ground = t.ground_m(0.0, 0.0);
        assert!((ground - 2000.0).abs() < 1.0, "ground {ground}");
        let (r, v) = surface_state_at(&body, 0.0, 0.0, 2050.0, 0.0);
        let up = r.normalized();
        let mut p = Powered::new(rocket(), r, v - up * 3.0, false);
        let mut landed_at = None;
        for i in 0..2000 {
            let ut = i as f64 * 0.02;
            if integrate(&mut p, &body, None, Some(&t), ut, 0.02).touched_down {
                landed_at = Some(p.r.length() - body.radius_m);
                break;
            }
        }
        let alt = landed_at.expect("touched down");
        assert!(
            (alt - 2000.0).abs() < 1.0,
            "landed at {alt} m, terrain at 2000 m"
        );
        let (lat, lon) = lat_lon(&body, p.r, 0.0);
        assert!(lat.abs() < 0.1 && lon.abs() < 1.0, "lat {lat} lon {lon}");
    }

    #[test]
    fn turning_takes_time_set_by_torque_and_inertia() {
        let body = kerbin();
        let r = DVec3::new(body.radius_m + 200_000.0, 0.0, 0.0);
        let v = DVec3::new(0.0, 2_200.0, 0.0);
        let spec = FlightSpec {
            stages: vec![StageSpec {
                thrust_vac_kn: 10.0,
                thrust_asl_kn: 10.0,
                isp_vac_s: 300.0,
                isp_asl_s: 300.0,
                propellant_t: 1.0,
                start_mass_t: 5.0,
                moi_tm2: 100.0,
                wheel_torque_knm: 10.0,
                ..Default::default()
            }],
            drag_area_m2: 1.0,
            drag_cd: DEFAULT_CD,
        };
        let mut p = Powered::new(spec, r, v, false);
        assert!(
            (p.facing - r.normalized()).length() < 1e-9,
            "starts facing radially out"
        );
        let target = DVec3::new(0.0, 1.0, 0.0);
        p.attitude = Attitude::Fixed(target);
        let angle = |p: &Powered| p.facing.dot(target).clamp(-1.0, 1.0).acos().to_degrees();
        for i in 0..50 {
            integrate(&mut p, &body, None, None, i as f64 * 0.02, 0.02);
        }
        // alpha = 0.1 rad/s^2: after 1 s at most 0.05 rad (~3 deg) of turn
        assert!(angle(&p) > 80.0, "after 1 s still {} deg off", angle(&p));
        for i in 50..1500 {
            integrate(&mut p, &body, None, None, i as f64 * 0.02, 0.02);
        }
        assert!(angle(&p) < 2.0, "after 30 s {} deg off", angle(&p));
        assert!(
            p.angvel.length() < 0.02,
            "settled, w = {}",
            p.angvel.length()
        );
    }

    fn fly_gravity_turn(spec: FlightSpec) -> (f64, f64, f64) {
        let body = kerbin();
        let atmo = kerbin_atmo();
        let (r, v) = surface_state(&body, -0.1, -74.5, 0.0);
        let mut p = Powered::new(spec, r, v, true);
        p.ignited = true;
        p.throttle = 1.0;
        let dt = 0.02;
        let mut ut = 0.0;
        let mut coasting = false;
        for _ in 0..(1500 * 50) {
            let alt = p.r.length() - body.radius_m;
            let orbit = ose_math::Orbit::from_state_vectors(body.mu, p.r, p.v, ut);
            let ap_alt = orbit.apoapsis() - body.radius_m;
            if !coasting {
                let pitch = if alt < 1_000.0 {
                    90.0
                } else {
                    (90.0 * (1.0 - (alt - 1_000.0) / 44_000.0)).clamp(0.0, 90.0)
                };
                p.attitude = Attitude::PitchHeading {
                    pitch_deg: pitch,
                    heading_deg: 90.0,
                };
                p.throttle = 1.0;
                if p.propellant_t <= 0.0 && p.stage == 0 {
                    p.stage_next();
                }
                if ap_alt >= 80_000.0 && orbit.eccentricity() < 1.0 {
                    coasting = true;
                    p.throttle = 0.0;
                }
            } else {
                let t_ap = orbit.time_to_true_anomaly(std::f64::consts::PI, ut);
                if orbit.periapsis() - body.radius_m > 72_000.0 {
                    break;
                }
                p.attitude = Attitude::OrbitPrograde;
                if t_ap < 20.0 || t_ap > orbit.period - 20.0 {
                    if p.propellant_t <= 0.0 && p.stage == 0 {
                        p.stage_next();
                    }
                    p.throttle = 1.0;
                } else {
                    p.throttle = 0.0;
                }
            }
            let out = integrate(&mut p, &body, Some(&atmo), None, ut, dt);
            assert!(!out.crashed, "crashed at ut {ut}");
            ut += dt;
        }
        let orbit = ose_math::Orbit::from_state_vectors(body.mu, p.r, p.v, ut);
        (
            orbit.periapsis() - body.radius_m,
            orbit.apoapsis() - body.radius_m,
            p.propellant_t,
        )
    }

    #[test]
    fn gravity_turn_with_rotation_dynamics_still_reaches_orbit() {
        let mut spec = rocket();
        // booster: 72 t over ~15 m, wheels 15 kN*m, gimbal 2000 kN * sin(3 deg) * 7 m
        spec.stages[0].moi_tm2 = 72.0 * 15.0 * 15.0 / 12.0;
        spec.stages[0].wheel_torque_knm = 15.0;
        spec.stages[0].gimbal_torque_knm = 2000.0 * 3f64.to_radians().sin() * 7.0;
        // upper: 16 t over ~5 m
        spec.stages[1].moi_tm2 = 16.0 * 5.0 * 5.0 / 12.0;
        spec.stages[1].wheel_torque_knm = 15.0;
        spec.stages[1].gimbal_torque_knm = 250.0 * 3f64.to_radians().sin() * 2.0;
        let (pe, ap, prop) = fly_gravity_turn(spec);
        assert!(
            pe > 70_000.0 && ap < 250_000.0,
            "orbit {pe:.0} x {ap:.0} m, prop {prop:.2} t"
        );
    }

    #[test]
    fn staging_drops_structure_with_leftover_fuel_or_keeps_the_fuel() {
        let mut p = Powered::new(
            rocket(),
            DVec3::new(700_000.0, 0.0, 0.0),
            DVec3::ZERO,
            false,
        );
        // burn 10 of the booster's 50 t, then stage: 22 t dry end, next stage starts at 16 t
        p.propellant_t -= 10.0;
        p.mass_t -= 10.0;
        let before = p.mass_t;
        let out = p.stage_next();
        assert!(out.fired);
        assert!(
            (out.dropped_t - (6.0 + 40.0)).abs() < 1e-9,
            "dropped {}",
            out.dropped_t
        );
        assert!(
            (p.mass_t + out.dropped_t - before).abs() < 1e-9,
            "mass is conserved"
        );
        // no jettison: an extra stage that only lights another engine keeps the leftover propellant
        let mut spec = rocket();
        spec.stages[1].start_mass_t = 22.0; // = booster dry end: nothing separates
        spec.stages[1].propellant_t = 12.0;
        let mut q = Powered::new(spec, DVec3::new(700_000.0, 0.0, 0.0), DVec3::ZERO, false);
        q.propellant_t -= 30.0;
        q.mass_t -= 30.0;
        let before = q.mass_t;
        let out = q.stage_next();
        assert!(out.fired && out.dropped_t == 0.0);
        assert!((q.mass_t - before).abs() < 1e-9);
        assert!((q.propellant_t - (12.0 + 20.0)).abs() < 1e-9);
        assert!(!q.stage_next().fired, "nothing after the last stage");
    }

    #[test]
    fn hard_landing_crashes_soft_landing_does_not() {
        let body = kerbin();
        let (r0, _) = surface_state(&body, 0.0, 0.0, 0.0);
        let up = r0.normalized();
        // drop from 50 m with no thrust: ~31 m/s at impact -> crash
        let mut p = Powered::new(
            rocket(),
            up * (body.radius_m + 50.0),
            DVec3::new(0.0, 0.0, 1.0).cross(up * (body.radius_m + 50.0))
                * (std::f64::consts::TAU / body.rotation_period_s),
            false,
        );
        let mut crashed = false;
        for i in 0..1000 {
            if integrate(&mut p, &body, None, None, i as f64 * 0.02, 0.02).crashed {
                crashed = true;
                break;
            }
        }
        assert!(crashed);
        let site = lat_lon(&body, p.r, 0.0);
        let distance = p.r.length();
        let before = p.r;
        integrate(&mut p, &body, None, None, 0.0, 2.0);
        let after = lat_lon(&body, p.r, 2.0);
        assert!((after.0 - site.0).abs() < 1e-9 && (after.1 - site.1).abs() < 1e-9);
        assert!((p.r.length() - distance).abs() < 1e-8);
        assert!(
            (p.r - before).length() > 100.0,
            "the wreck co-rotates instead of sliding away from its explosion"
        );
        // descend at 2 m/s from 20 m: lands
        let mut q = Powered::new(
            rocket(),
            up * (body.radius_m + 20.0),
            DVec3::new(0.0, 0.0, 1.0).cross(up * (body.radius_m + 20.0))
                * (std::f64::consts::TAU / body.rotation_period_s)
                - up * 2.0,
            false,
        );
        q.attitude = Attitude::Up;
        // hover-ish throttle: thrust = weight -> throttle = m g / T_vac
        let g = body.mu / (body.radius_m * body.radius_m);
        q.stage_next();
        // a little under hover so it keeps descending as propellant burns off
        q.throttle = (0.9 * q.mass_t * g / q.spec.stages[1].thrust_vac_kn).min(1.0);
        let mut landed = false;
        for i in 0..5000 {
            let out = integrate(&mut q, &body, None, None, i as f64 * 0.02, 0.02);
            assert!(!out.crashed, "soft descent crashed at step {i}");
            if out.touched_down {
                landed = true;
                break;
            }
        }
        assert!(landed);
        assert_eq!(situation(&q, &body, None), Situation::Landed);
    }
}
