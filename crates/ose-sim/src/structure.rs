//! A powered vessel's structure: its parts as rigid bodies (see [`crate::rigid`]) loaded every step with the
//! thrust and drag the point-mass flight model delivers, so joints carry the original's loads and can break.
//!
//! Each engine's fuel delivery and part orientation set its thrust and structural load target.
//! Resolved aerodynamic, actuator, water, suspension and impact loads retain their part/application point.
//! The frontal-area load split remains only as a fallback. Uniform gravity does not load joints in free fall.
//! The structure's own motion is not used: the trajectory and attitude stay with the flight model.

use bevy_ecs::prelude::*;
use ose_data::craft::Craft;
use ose_data::{PartDef, ResourceDef};
use ose_math::DVec3;

use crate::aero::{self, DragCurves, Faces};
use crate::flight::{Powered, StepOutcome};
use crate::resources::{FlowNet, Instruction, Request};
use crate::rigid::{PartForce, RigidVessel, Turning};
use crate::thermal;

/// Loads below this (kN) leave the structure as it is rather than stepping it.
const QUIET_KN: f64 = 0.01;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EngineDemand {
    pub part: usize,
    pub thrust_kn: f64,
    pub mass_flow_tps: f64,
    /// IntakeAir the engine asks for with that flow, units/s (0 for engines that carry their oxidiser).
    pub air_units_per_s: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AeroForces {
    pub cda_m2: f64,
    /// Drag-cube body lift and lifting-surface force (including surface drag), inertial kN.
    pub lift_kn: DVec3,
    pub torque_knm: DVec3,
    /// Body, fairing and parachute drag, summed as vectors at each part's local airspeed.
    pub drag_kn: DVec3,
}

/// Uniform atmospheric density and sound speed, with rigid-body velocity across the craft.
#[derive(Clone, Copy, Debug)]
pub struct Airflow {
    pub frame: (DVec3, DVec3, DVec3),
    pub velocity: DVec3,
    /// The craft's velocity through space, inertial (KSP2's thermal job shadows parts along it,
    /// `ThermalBehavior`: `OrbitalMovementVelocity`, not the airflow).
    pub orbital_velocity: DVec3,
    /// Craft angular velocity relative to the co-rotating atmosphere, inertial rad/s.
    pub angular_velocity: DVec3,
    pub density: f64,
    pub speed_of_sound: f64,
}

impl Airflow {
    pub fn at(p: &Powered, body: &crate::bodies::Body, atmo: Option<&crate::flight::Atmo>) -> Self {
        let omega = DVec3::new(
            0.0,
            0.0,
            if body.rotation_period_s > 0.0 {
                std::f64::consts::TAU / body.rotation_period_s
            } else {
                0.0
            },
        );
        let alt = p.r.length() - body.radius_m;
        Self {
            frame: crate::flight::vessel_basis(p),
            velocity: p.v - omega.cross(p.r),
            orbital_velocity: p.v,
            angular_velocity: if p.landed {
                DVec3::ZERO
            } else {
                p.angvel + p.facing * p.roll_rate - omega
            },
            density: atmo.map(|a| a.density(alt)).unwrap_or(0.0),
            speed_of_sound: atmo.map(|a| a.speed_of_sound(alt)).unwrap_or(f64::INFINITY),
        }
    }

    fn uniform(frame: (DVec3, DVec3, DVec3), velocity: DVec3, density: f64, mach: f64) -> Self {
        Self {
            frame,
            velocity,
            orbital_velocity: velocity,
            density,
            angular_velocity: DVec3::ZERO,
            speed_of_sound: if mach > 0.0 {
                velocity.length() / mach
            } else {
                f64::INFINITY
            },
        }
    }

    fn mach(self, speed: f64) -> f64 {
        if self.speed_of_sound > 0.0 {
            speed / self.speed_of_sound
        } else {
            0.0
        }
    }
}

/// KSP2's `PhysicsSettings.AngularDragMultiplier`.
pub const ANGULAR_DRAG_MULTIPLIER: f64 = 2.0;

#[derive(Clone, Copy)]
struct FaceCover {
    direction: DVec3,
    area: f64,
    blocker: usize,
    through: Option<usize>,
}

impl FaceCover {
    fn attached(self, present: &[bool]) -> bool {
        present[self.blocker] && self.through.is_none_or(|i| present[i])
    }
}

/// A part's drag cube with its shroud or wall on, its corners turned with it (vessel frame, from its
/// position), and the part holding the wall up.
type WallCube = (ose_data::DragCube, [DVec3; 8], Option<usize>);

/// How a part left the vessel, for the flight report's log (KSP2's `TravelLogManager` part events): craft part
/// indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartLoss {
    /// Broke on striking the ground or something else (`PartCrashedMessage`).
    Crashed(usize),
    /// Burned up (`PartDestroyedByExplosionMessage` with `ExplosionType.OnOverheat`).
    Overheated(usize),
    /// The joint between a part and its parent broke (`PartJointBroken`): (part, parent).
    JointBroken(usize, usize),
}

#[derive(Component)]
pub struct Structure {
    /// Parts lost since the universe last collected them (`Universe::take_part_losses`).
    pub part_log: Vec<PartLoss>,
    pub eva_hatches: Vec<Option<crate::crew::HatchFrame>>,
    /// Each crewed part's EVA clearance point (`crew::obstacle_frames`), craft frame.
    pub eva_obstacles: Vec<Option<crate::crew::HatchFrame>>,
    pub rigid: RigidVessel,
    occupied_mass_t: Vec<f64>,
    mirrored: Vec<bool>,
    /// The part the vessel keeps when it breaks apart (the craft root).
    pub root: usize,
    /// Per flight stage (aligned with `FlightSpec::stages`): parts attached and engines running.
    pub stage_parts: Vec<Vec<usize>>,
    pub stage_engines: Vec<Vec<usize>>,
    /// Rated vacuum thrust of each part's engine, kN (0 for parts without one).
    pub engine_thrust_kn: Vec<f64>,
    wheel_axes_knm: Vec<DVec3>,
    resolved_actuators: Option<Vec<crate::actuators::Actuator>>,
    /// Last delivered gimbal direction in each engine's exported model frame.
    pub engine_gimbals: Vec<(u16, DVec3)>,
    wheel_actuation_knm: Vec<DVec3>,
    wheel_previous_command: Vec<DVec3>,
    wheel_previous_manual: Vec<DVec3>,
    wheel_queued_torque: Vec<DVec3>,
    wheel_accepted_power: Vec<bool>,
    /// Source RCS modules: the delivery their last propellant request received (kept while idle, 0
    /// before the first request), and each nozzle's command computed last tick, applied this tick.
    rcs_retained_delivery: Vec<f64>,
    rcs_queued_inputs: Vec<Vec<f64>>,
    geometry: Vec<ose_data::flight_geometry::FlightGeometry>,
    controls: Vec<ose_data::flight_geometry::PartControl>,
    control_sources: Vec<bool>,
    gimbal_angles: Vec<Vec<[f64; 2]>>,
    surface_angles: Vec<f64>,
    surface_deploy_angles: Vec<f64>,
    resolved_nozzle_forces: Vec<PartForce>,
    pub gimbal_poses: Vec<(u16, DVec3, [f64; 4])>,
    pub rcs_nozzles: Vec<(u16, DVec3, f32)>,
    last_rcs_pressure_atm: f64,
    /// Inertial force with a craft-frame application offset; consumed once by `apply`.
    pub(crate) surface_loads: Vec<PartForce>,
    pub suspension_compression_m: Vec<f64>,
    /// What each wheel's hard stop (`resolve_surface`) took last step, kN: a bottomed-out wheel carries it on
    /// its tyre too.
    pub(crate) wheel_bottom_kn: Vec<f64>,
    /// Each wheel's automatic spring (`surface::WheelSpring`).
    pub(crate) wheel_springs: Vec<crate::surface::WheelSpring>,
    engine_isp: Vec<Option<ose_data::Curve>>,
    engine_throttle_locked: Vec<bool>,
    /// Engines that lag their throttle (Module_Engine `useEngineResponseTime`), with each engine's own
    /// throttle (`currentThrottle`, which sets its fuel flow) and spool (`EngineSpool`, which scales its thrust).
    engine_response: Vec<Option<ose_data::EngineResponse>>,
    engine_now: Vec<f64>,
    engine_spool: Vec<f64>,
    /// Every mode of each engine (`Data_Engine.engineModes`), the one it runs in, and a switch under way:
    /// the mode it is changing to and the seconds left (Module_Engine.SwitchingEngineMode's waits).
    pub(crate) engine_modes: Vec<Vec<ose_data::EngineMode>>,
    pub engine_mode: Vec<usize>,
    engine_switch: Vec<Option<(usize, f64)>>,
    /// Engines flamed out (Module_Engine `Flameout`): a jet starved of intake air or below its
    /// `flameoutBar`. A flamed-out engine has no throttle and no spool until it can breathe again.
    pub engine_flameout: Vec<bool>,
    /// `EngineAutoSwitchMode` (the part window's Auto Switch, on by default): a multi-mode engine that
    /// flames out changes to a mode it can feed.
    pub engine_auto_switch: Vec<bool>,
    /// Each engine's thrust last tick, kN: while it changes mode an engine keeps it (the original holds
    /// FinalThrustValue on the stale propellant state and freezes the spool).
    engine_thrust_last: Vec<f64>,
    /// Air intakes (`Data_ResourceIntake`), the IntakeAir each part holds room for, and what the vessel
    /// holds now, units.
    intakes: Vec<Option<ose_data::Intake>>,
    /// The parts on each intake's `occludeNode` (the Goliath's top node): while one of them is aboard, the
    /// intake is occluded and gathers nothing (Module_ResourceIntake's `attachNode.AttachedPart`).
    intake_occluders: Vec<Vec<usize>>,
    intake_air_capacity: Vec<f64>,
    intake_air: f64,
    /// IntakeAir the intakes gathered per second at the last step, and the share of the jets' need met.
    pub intake_air_rate: f64,
    pub intake_air_fraction: f64,
    /// Physicsless parts (`PhysicsMode` None, other than the root, which the original promotes): they have
    /// no rigidbody, so PartComponent.UpdateMass gives them no physics mass and the vessel's TotalMass
    /// leaves them out, resources and all.
    massless: Vec<bool>,
    /// Each part's drag faces after occlusion by stack neighbours (`None` without a drag cube), and its
    /// authored rotation (Unity quaternion x, y, z, w) to bring the airflow into part space.
    pub faces: Vec<Option<Faces>>,
    pub part_rot: Vec<[f64; 4]>,
    /// Each part's `Cd * A` at the last `aero` call, m^2.
    pub part_cda_m2: Vec<f64>,
    curves: DragCurves,
    last_air_speed_mps: f64,
    last_airflow: Option<Airflow>,
    /// Tanks and the flow graph engines draw through.
    pub net: FlowNet,
    /// Each part's engine mixture (`None` for parts without an engine).
    pub engine_mixture: Vec<Option<String>>,
    /// Engines shut down by the pilot (a part action): they give no thrust until switched on again.
    pub engine_shutdown: Vec<bool>,
    /// Each part's actions bound to action groups (`CraftPart::actions`).
    pub part_actions: Vec<Vec<(String, u32)>>,
    engine_nozzles: Vec<Vec<ose_data::ThrustTransform>>,
    /// Each engine's gimbal range (`Data_Gimbal.gimbalRange`), rad; 0 for parts that do not gimbal.
    pub gimbal_range_rad: Vec<f64>,
    /// Each part's electric charge use and production, and crew capacity.
    pub electric: Vec<ose_data::Electric>,
    pub crew: Vec<u32>,
    /// Each command part's `Data_Command.minimumCrew` (None for parts without `Module_Command`): the
    /// Kerbals it needs to give control, and those KSP2 seats in it at launch.
    pub(crate) command_min_crew: Vec<Option<u32>>,
    /// Each part's crash tolerance, m/s.
    pub crash_tolerance: Vec<f64>,
    /// Parts under the sea surface after the last surface step, and those that struck the water this
    /// step faster than they can take: (part, speed m/s).
    pub(crate) in_water: Vec<bool>,
    /// Parts that met the ground in the last surface step (`surface::resolve_surface`).
    pub(crate) on_ground: Vec<bool>,
    pub(crate) water_strikes: Vec<(usize, f64)>,
    /// Each part's `buoyancy` scale and the water it displaces fully under, m^3 (`water::displacement_m3`).
    pub buoyancy: Vec<f64>,
    pub(crate) buoyancy_center_m: Vec<DVec3>,
    pub(crate) water_bounds: Vec<[DVec3; 8]>,
    /// Each part's `angularDrag` (`PartData`), which damps its own spin in air.
    pub angular_drag: Vec<f64>,
    pub displacement_m3: Vec<f64>,
    /// Each part's water drag state.
    pub(crate) water_drag: Vec<crate::water::WaterDrag>,
    pub(crate) water_pending: Vec<crate::water::PendingWater>,
    /// Deployable solar panels (and antennas) folded out.
    pub deployed: Vec<bool>,
    /// Antennas that extend and retract (`Data_Deployable` beside `Data_Transmitter`); they start retracted.
    pub antenna_deployable: Vec<bool>,
    pub deploy_defs: Vec<Option<ose_data::Deployable>>,
    pub light_defs: Vec<Option<ose_data::PartLight>>,
    pub light_powered: Vec<bool>,
    /// Each part's id and family (like "0010-Probe").
    pub part_ids: Vec<String>,
    /// Stable source identities used by in-flight services across save and topology changes.
    pub part_guids: Vec<String>,
    pub families: Vec<String>,
    /// Experiments on the parts: (part, experiment).
    pub experiments: Vec<(usize, ose_data::science::PartExperiment)>,
    /// Engine thrust on the structure, kN, lagging the flight model's thrust (see `apply`), and this step's
    /// target.
    engine_load_kn: Vec<f64>,
    engine_load_target_kn: Vec<f64>,
    /// Delivered forces for this step, retained even when its final fuel was just consumed.
    resolved_engine_thrust: Option<Vec<f64>>,
    /// Per-part airflow force in inertial axes, with a craft-frame application offset.
    resolved_aero_forces: Option<Vec<PartForce>>,
    /// Last tick's airflow forces in the craft's own axes, applied this tick (`airflow_one_tick_late`).
    airflow_last_tick: Option<Vec<PartForce>>,
    /// Parts each flight stage activates (the craft's staging list for it).
    pub stage_activations: Vec<Vec<usize>>,
    /// Parachutes: definition, state and how far open (0..1).
    pub chute_defs: Vec<Option<ose_data::Parachute>>,
    /// Each chute's deploy mode (`DeploymentMode`); its opening pressure and height are in `chute_defs`.
    pub chute_modes: Vec<ose_data::craft::ChuteMode>,
    pub chutes: Vec<Chute>,
    pub chute_open: Vec<f64>,
    pub chute_heat: Vec<ChuteHeat>,
    /// A chute part's packed drag cube (its stowed shape), blended with the open ones by weight.
    chute_packed: Vec<Option<ose_data::DragCube>>,
    /// Control settings each part was built with (`CraftPart::control`), given to the flight once.
    craft_controls: Vec<Option<ose_data::flight_geometry::PartControl>>,
    /// The attach nodes covering each part's faces (`SetExposedArea`), reapplied to a re-weighted shape.
    face_covers: Vec<Vec<FaceCover>>,
    /// Each part's own faces before any attach node covers them.
    base_faces: Vec<Option<Faces>>,
    /// Attachment mask when the covered faces were last worked out.
    faces_for_parts: Vec<bool>,
    /// Part temperatures and limits, K, thermal masses, and the re-entry heat each took last step, kW.
    pub temperature_k: Vec<f64>,
    pub max_temp_k: Vec<f64>,
    pub thermal_mass: Vec<f64>,
    pub reentry_flux_kw: Vec<f64>,
    /// How much of each part the airflow reached at the last heat step (`ExposedAreaProportion`), 0..1.
    pub exposed: Vec<f64>,
    /// Heat each part takes from engine exhaust blasting it (`exhaust`), kW, as of the last step.
    pub exhaust_flux_kw: Vec<f64>,
    /// Heat each part takes from other craft's exhaust (`Universe::exhaust_on_other_vessels`), kW.
    pub outside_exhaust_flux_kw: Vec<f64>,
    /// The exhaust sweeps of this craft's engines as of the last step, vessel frame.
    pub(crate) jets: Vec<crate::exhaust::Jet>,
    exhaust_defs: Vec<Option<ose_data::ExhaustDamage>>,
    exhaust_diameter_m: Vec<f64>,
    /// Heat shields on the parts, and whether each is ablating.
    pub heatshields: Vec<Option<ose_data::Heatshield>>,
    pub ablating: Vec<bool>,
    /// Each part's bounds as a box (centre relative to the part origin, half size), vessel frame; landing
    /// gear also folded out.
    stowed_box: Vec<(DVec3, DVec3)>,
    /// The corners of each part's bounds turned with it (vessel frame, from its rest position): its outline
    /// across the airflow (`ThermalOcclusionData.CreateCornerArray`), folded and folded out.
    stowed_corners: Vec<Option<[DVec3; 8]>>,
    extended_corners: Vec<Option<[DVec3; 8]>>,
    /// Each stack part's hull as the frustum between its bottom and top stack nodes (`None` for any other
    /// part, which keeps its box): a Mk1 pod narrows from 1.25 m at its base to 0.625 m at its top.
    hull_taper: Vec<Option<Taper>>,
    /// Each part's model as a contact sees it up close: the convex hull of its meshes (part frame, Z mirrored
    /// into the vessel frame's sense) and the part's turn in the vessel frame (`None`: the part keeps its box).
    model_hulls: Vec<Option<crate::collide::ModelHull>>,
    extended_box: Vec<Option<(DVec3, DVec3)>>,
    /// Landing gear: definition and whether it is out.
    pub gear_defs: Vec<Option<ose_data::LandingGear>>,
    pub gear_out: Vec<bool>,
    /// Resource converters: definition, switched on, and the share of their rate they ran at last step.
    pub converter_defs: Vec<Option<ose_data::Converter>>,
    pub converter_on: Vec<bool>,
    pub converter_running: Vec<f64>,
    /// Ore in the ground where the vessel stands (0..1), for drills; 0 off the ground. Set by the universe
    /// each step for vessels that carry a drill (`harvests`).
    pub ground_abundance: f64,
    /// Each part's decoupler push (`ejectionForce`, 0 for other parts).
    pub ejection_force: Vec<f64>,
    /// Fairings: for each fairing base, the parts it covers (everything stacked on its top node) and
    /// whether it was jettisoned; cargo bays and whether they are open; and which parts the airflow cannot
    /// reach (no drag, no re-entry heat).
    pub fairing_payload: Vec<Option<Vec<usize>>>,
    pub fairing_deployed: Vec<bool>,
    /// A shaped fairing's wall and base definition (`CraftPart::fairing`), and its panels' mass, t.
    pub fairing_shape: Vec<
        Option<(
            ose_data::fairing::FairingShape,
            ose_data::fairing::FairingDef,
        )>,
    >,
    pub fairing_panel_t: Vec<f64>,
    /// A shaped fairing's procedural drag cube (`Module_Fairing.GenerateDragCubes`).
    fairing_cube: Vec<Option<ose_data::DragCube>>,
    /// An engine's shroud, or a tube's or engine mount's wall, while a part sits on its node
    /// (`ose_data::engine_shroud`): the part's drag cube with the wall, its corners turned with the part
    /// (vessel frame, from its position), and the part holding it up.
    wall_cube: Vec<Option<WallCube>>,
    /// Whether an engine's shroud, sealed by the part under it, takes the engine out of the airflow
    /// (`CraftPart::shroud_shields`).
    shroud_shields: Vec<bool>,
    pub cargo_bay: Vec<bool>,
    /// Parts whose crossfeed the pilot can switch (`PartDef::crossfeed_toggle`).
    pub crossfeed_toggle: Vec<bool>,
    pub bay_open: Vec<bool>,
    pub shielded: Vec<bool>,
    /// The craft's +Z in flight (`flight::vessel_top`), inertial, kept current by the universe: with the
    /// facing it places the parts (a plane's belly down). Zero falls back to the unrolled frame.
    pub frame_top: DVec3,
    /// The direction to the sun in the craft's axes, while the vessel is flown (`None` on rails: there the
    /// original credits panels their full rating in sunlight, `PartComponentModule_SolarPanel`).
    pub sun_local: Option<DVec3>,
    /// Each tracking panel's turn about its pivot from rest, degrees, and each panel's sun dot this step.
    pub solar_angle_deg: Vec<f64>,
    pub solar_flow_ec_per_s: Vec<f64>,
    solar_dot: Vec<Option<f64>>,
    /// Each part's lift and drag at the last `aero_torque` call, kN, inertial (the aero overlay).
    pub part_aero_kn: Vec<(DVec3, DVec3)>,
    /// RCS thrusters on the parts.
    pub rcs_defs: Vec<Option<ose_data::Rcs>>,
    /// Lifting surfaces (their curves resolved), intake areas, and each engine's jet curves.
    lift_defs: Vec<Option<(ose_data::LiftingSurface, aero::LiftCurves)>>,
    /// Parts connected to a valid, authored lift-gating node. Presence is checked each step.
    lift_node_links: Vec<Vec<usize>>,
    pressure_offsets_m: Vec<DVec3>,
    lift_offsets_m: Vec<DVec3>,
    drag_properties: Vec<ose_data::DragProperties>,
    body_lift_curves: aero::LiftCurves,
    control_pressure_offsets_m: Vec<DVec3>,
    pub intake_area_m2: Vec<f64>,
    /// Control surfaces: deflection range (rad) and moving share of the surface.
    ctrl: Vec<(f64, f64)>,
    engine_jet: Vec<Option<crate::flight::Jet>>,
    /// Built nose-forward (a plane): craft +Z is the belly and -Z is up, in right-handed vessel axes.
    pub level: bool,
    /// Flight stage the structure was last trimmed to.
    staged_to: usize,
    /// The first stage holds decouplers and has not fired: the parts they drop are still on the craft (KSP2
    /// builds the whole craft on the pad, and its first `ActivateNextStage` fires them).
    first_stage_pending: bool,
}

pub use ose_data::craft::{level_layout, rotated};

/// A parachute's state (`DeploymentStates`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Chute {
    #[default]
    Stowed,
    /// Waiting for the air to thicken.
    Armed,
    SemiDeployed,
    Deployed,
    /// Cut away (after landing, in airless space) or burned away (opened too fast).
    Cut,
}

/// Whether an armed chute may open now (`DeploymentSafeStates`): the canopy is predicted to stay below its
/// maximum temperature (`Safe`), to pass it within `SecondsForRisky` (`Risky`) or within `SecondsForUnsafe`
/// (`Unsafe`); `None` out of the air or once open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DeploySafety {
    #[default]
    Safe,
    Risky,
    Unsafe,
    None,
}

/// Whether a deploy mode lets an armed chute open at a safety (`ShouldDeployWhenArmed`): SAFE only when safe,
/// RISKY when safe or risky, IMMEDIATE always.
pub fn mode_allows(mode: ose_data::craft::ChuteMode, safety: DeploySafety) -> bool {
    use ose_data::craft::ChuteMode as M;
    match mode {
        M::Safe => safety == DeploySafety::Safe,
        M::Risky => matches!(safety, DeploySafety::Safe | DeploySafety::Risky),
        M::Immediate => true,
    }
}

/// A canopy's heat (`Module_Parachute.CalculateThermalProperties` / `UpdateCut`): its temperature, the
/// re-entry and air fluxes on it (kW) and how fast the re-entry flux is rising (kW/s).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChuteHeat {
    pub temp_k: f64,
    pub entry_kw: f64,
    pub d_entry_kw_s: f64,
    pub atmo_kw: f64,
    pub atmo_max_kw: f64,
    pub safety: DeploySafety,
    /// "Deploy" rather than arm: open at once whatever the safety (`_safetyBeDamned`).
    pub now: bool,
    /// The canopy overheated and was lost (`ParachuteDestroyed` notification).
    pub destroyed: bool,
}

impl ChuteHeat {
    fn new(c: Option<&ose_data::Parachute>) -> ChuteHeat {
        ChuteHeat {
            temp_k: c.map(|c| c.safety.starting_temp_k).unwrap_or(200.0),
            entry_kw: 0.0,
            d_entry_kw_s: 0.0,
            atmo_kw: 0.0,
            atmo_max_kw: 0.0,
            safety: DeploySafety::Safe,
            now: false,
            destroyed: false,
        }
    }
}

/// The air the parachutes are in this step, besides the airflow (`Module_Parachute` reads these from the
/// vessel).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChuteAir {
    pub pressure_atm: f64,
    /// Height above the ground under the vessel (`AltitudeFromSurface`), m.
    pub height_m: f64,
    pub temperature_k: f64,
    /// `GetThermalConductivity` at that height.
    pub conductivity: f64,
    pub landed: bool,
    pub splashed: bool,
}

/// `Module_Parachute.chuteFluxThermalScale`.
const CHUTE_FLUX_THERMAL_SCALE: f64 = 0.1;
/// `PhysicsSettings.SpaceTemperature`, K.
const SPACE_TEMPERATURE_K: f64 = 4.0;

/// Drag coefficients of a fairing shell end on (a nose cone) and side on (a cylinder): our own figures.
const FAIRING_CD_FRONT: f64 = 0.3;
const FAIRING_CD_SIDE: f64 = 0.6;

/// How hard a leg's or wheel's suspension stops the craft over its travel, m/s^2.
const SUSPENSION_DECEL: f64 = 30.0;

/// Time constant of engine thrust reaching the structure, s.
const THRUST_LAG_S: f64 = 0.4;

/// A piece that broke off this step.
#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    pub parts: Vec<usize>,
    pub mass_t: f64,
    /// Propellant of the current stage that went with it, t.
    pub propellant_t: f64,
    /// Position and velocity relative to the vessel, inertial frame.
    pub offset_m: DVec3,
    pub dv_mps: DVec3,
    /// How it tumbles as it goes, rad/s, inertial (zero: the universe picks).
    pub spin: DVec3,
}

/// A part's bounds (part space, Unity axes) as a box in the vessel frame: centre relative to the part
/// origin and half size of the rotated box.
/// A stack part's hull between its stack nodes, vessel frame: the part's axis, and the distance along it
/// from the part origin and the hull radius at its bottom and top nodes, m.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Taper {
    pub axis: DVec3,
    pub bottom: (f64, f64),
    pub top: (f64, f64),
}

impl Taper {
    /// Hull radius this far along the axis from the part origin (straight between the nodes, on past them).
    pub fn radius_at(&self, along: f64) -> f64 {
        let (y0, r0) = self.bottom;
        let (y1, r1) = self.top;
        if (y1 - y0).abs() < 1e-6 {
            return r0.max(r1);
        }
        (r0 + (r1 - r0) * (along - y0) / (y1 - y0)).max(0.05)
    }
}

/// Diameter of a stack node size, m (the original's 0.625 / 1.25 / 2.5 / 3.75 / 5 m sizes).
fn node_diameter_m(size: i32) -> Option<f64> {
    [0.625, 1.25, 2.5, 3.75, 5.0]
        .get(usize::try_from(size).ok()?)
        .copied()
}

fn part_taper(q: ose_data::craft::Quat, def: &PartDef, half: DVec3) -> Option<Taper> {
    let node = |id: &str| {
        def.attach_nodes
            .iter()
            .find(|n| n.id == id && n.node_type == "Stack")
            .and_then(|n| Some((n.position.y, node_diameter_m(n.size)? * 0.5)))
    };
    let (bottom, top) = (node("bottom")?, node("top")?);
    if top.0 <= bottom.0 {
        return None;
    }
    let q = q.normalized();
    let u = aero::rotate([q.x, q.y, q.z, q.w], DVec3::new(0.0, 1.0, 0.0));
    let axis = DVec3::new(u.x, u.y, -u.z).normalized();
    // no wider than the part's own box across its axis
    let across = (half.x * (1.0 - axis.x.abs()))
        .max(half.y * (1.0 - axis.y.abs()))
        .max(half.z * (1.0 - axis.z.abs()));
    let fit = |(y, r): (f64, f64)| (y, r.min(across.max(0.05)));
    Some(Taper {
        axis,
        bottom: fit(bottom),
        top: fit(top),
    })
}

/// `Module_Drag.FaceDirections` in the cube order `+X, -X, +Y, -Y, +Z, -Z`.
const NODE_FACE_DIRS: [DVec3; 6] = [
    DVec3::new(1.0, 0.0, 0.0),
    DVec3::new(-1.0, 0.0, 0.0),
    DVec3::new(0.0, 1.0, 0.0),
    DVec3::new(0.0, -1.0, 0.0),
    DVec3::new(0.0, 0.0, 1.0),
    DVec3::new(0.0, 0.0, -1.0),
];

/// `Data_Gimbal.minRollOffset`: a gimbal this far off the control axis rolls the craft, m.
const MIN_ROLL_OFFSET_M: f64 = 0.1;

fn vessel_box(q: ose_data::craft::Quat, b: ose_data::PartBounds) -> (DVec3, DVec3) {
    let q = q.normalized();
    let q = [q.x, q.y, q.z, q.w];
    let to_vessel = |v: DVec3| {
        let u = aero::rotate(q, v);
        DVec3::new(u.x, u.y, -u.z)
    };
    let h = b.size_m * 0.5;
    let (ax, ay, az) = (
        to_vessel(DVec3::new(h.x, 0.0, 0.0)),
        to_vessel(DVec3::new(0.0, h.y, 0.0)),
        to_vessel(DVec3::new(0.0, 0.0, h.z)),
    );
    let half = DVec3::new(
        ax.x.abs() + ay.x.abs() + az.x.abs(),
        ax.y.abs() + ay.y.abs() + az.y.abs(),
        ax.z.abs() + ay.z.abs() + az.z.abs(),
    );
    (to_vessel(b.center_m), half)
}

/// The cube a procedurally built part drags and is outlined with (`Data_Drag.SetDragWeightsList`): KSP2 weighs
/// its rendered cube 1 and means to weigh the part's default cube 0 (`Module_Fairing.SetDragCubes`), but it
/// asks for that cube by the name "Default" and most parts' default cube has none. Those keep their weight of 1,
/// so the part counts as the mean of the two (KSP2's K2 Poodle takes the heat of half its shroud, side on).
fn with_base_cube(
    rendered: ose_data::DragCube,
    base: Option<&ose_data::DragCube>,
) -> ose_data::DragCube {
    let Some(b) = base.filter(|b| b.name != "Default") else {
        return rendered;
    };
    let mean = |x: [f64; 6], y: [f64; 6]| std::array::from_fn(|k| 0.5 * (x[k] + y[k]));
    ose_data::DragCube {
        name: rendered.name.clone(),
        area: mean(rendered.area, b.area),
        drag: mean(rendered.drag, b.drag),
        depth: mean(rendered.depth, b.depth),
        drag_multiplier: mean(rendered.drag_multiplier, b.drag_multiplier),
        center: (rendered.center + b.center) * 0.5,
        size: (rendered.size + b.size) * 0.5,
    }
}

/// The eight corners of a part's bounds turned with it, in the vessel frame from the part's position.
fn vessel_corners(q: ose_data::craft::Quat, b: ose_data::PartBounds) -> [DVec3; 8] {
    let q = q.normalized();
    let q = [q.x, q.y, q.z, q.w];
    thermal::box_corners(b.center_m, b.size_m * 0.5).map(|c| {
        let u = aero::rotate(q, c);
        DVec3::new(u.x, u.y, -u.z)
    })
}

/// An orthonormal basis with `y` along the vessel axis.
pub(crate) fn basis(facing: DVec3) -> (DVec3, DVec3, DVec3) {
    let y = facing.normalized();
    let reference = if y.z.abs() < 0.9 {
        DVec3::new(0.0, 0.0, 1.0)
    } else {
        DVec3::new(1.0, 0.0, 0.0)
    };
    let x = y.cross(reference).normalized();
    let z = x.cross(y);
    (x, y, z)
}

/// The longest piece of a time-warp step the electric services take at once while a converter runs (s).
pub const WARP_SERVICE_STEP_S: f64 = 1.0;
/// The most pieces a time-warp step is cut into.
pub const WARP_SERVICE_PIECES: usize = 100;

impl Structure {
    /// A position offset in the vessel frame (as the rigid body keeps them) in the inertial frame.
    pub fn offset_inertial(&self, facing: DVec3, v: DVec3) -> DVec3 {
        let (bx, by, bz) = self.frame(facing);
        bx * v.x + by * v.y + bz * v.z
    }

    /// A part axis (craft coordinates, as the part data gives it) in the inertial frame.
    pub fn axis_inertial(&self, facing: DVec3, u: DVec3) -> DVec3 {
        let (bx, by, bz) = self.frame(facing);
        bx * u.x + by * u.y + bz * (-u.z)
    }

    /// Start every RCS module as if its last propellant request had received `fraction` (a craft that
    /// has fired before; a new one starts at 0).
    pub fn retain_rcs_delivery(&mut self, fraction: f64) {
        self.rcs_retained_delivery.fill(fraction);
    }

    /// Take over what the parts of `old` were doing (`map`: old part index to this structure's): panels,
    /// chutes, heat, gear, converters, fairings, bays.
    pub fn carry_state_from(&mut self, old: &Structure, map: &[Option<usize>]) {
        for (i, j) in map.iter().enumerate() {
            let Some(j) = *j else { continue };
            if i >= old.rigid.len() || j >= self.rigid.len() {
                continue;
            }
            self.deployed[j] = old.deployed[i];
            self.occupied_mass_t[j] = old.occupied_mass_t[i];
            self.surface_angles[j] = old.surface_angles[i];
            self.surface_deploy_angles[j] = old.surface_deploy_angles[i];
            self.wheel_actuation_knm[j] = old.wheel_actuation_knm[i];
            self.wheel_previous_command[j] = old.wheel_previous_command[i];
            self.wheel_previous_manual[j] = old.wheel_previous_manual[i];
            self.wheel_queued_torque[j] = old.wheel_queued_torque[i];
            self.wheel_accepted_power[j] = old.wheel_accepted_power[i];
            self.in_water[j] = old.in_water[i];
            self.on_ground[j] = old.on_ground[i];
            self.solar_angle_deg[j] = old.solar_angle_deg[i];
            self.water_drag[j] = old.water_drag[i];
            self.rcs_retained_delivery[j] = old.rcs_retained_delivery[i];
            self.rcs_queued_inputs[j] = old.rcs_queued_inputs[i].clone();
            self.gimbal_angles[j] = old.gimbal_angles[i].clone();
            self.chutes[j] = old.chutes[i];
            self.chute_open[j] = old.chute_open[i];
            self.chute_heat[j] = old.chute_heat[i];
            self.temperature_k[j] = old.temperature_k[i];
            self.ablating[j] = old.ablating[i];
            self.gear_out[j] = old.gear_out[i];
            self.converter_on[j] = old.converter_on[i];
            self.fairing_deployed[j] = old.fairing_deployed[i];
            if old.fairing_deployed[i] {
                // panels already gone: so is their mass
                self.shed_fairing_panels(j);
            }
            self.bay_open[j] = old.bay_open[i];
            self.engine_shutdown[j] = old.engine_shutdown[i];
        }
        self.rigid.carry_inertia_reference(&old.rigid, map);
        self.frame_top = old.frame_top;
        self.update_shielding();
    }

    /// The craft's axes in the inertial frame: +Y along `facing`, +Z toward `frame_top`.
    /// An inertial direction in the craft's axes (the inverse of `axis_inertial`).
    pub fn to_craft_axis(&self, facing: DVec3, d: DVec3) -> DVec3 {
        let (bx, by, bz) = self.frame(facing);
        DVec3::new(d.dot(bx), d.dot(by), -d.dot(bz))
    }

    /// How squarely a fixed panel faces the sun, 0..1: its `PanelIncidenceDirection` (the part's +X, as the
    /// stock panels' `raycastTransform` lies) against the sun (`Module_SolarPanel`). Tracking panels turn
    /// to it; on rails every panel counts in full.
    /// A solar panel's sun dot as of the last `update_solar` (1 with no sun direction or panel data).
    pub fn solar_incidence(&self, i: usize) -> f64 {
        if let Some(dot) = self.solar_dot[i] {
            return dot;
        }
        match self.sun_local {
            Some(sun) if !self.electric[i].solar_tracking => {
                aero::rotate(self.part_rot[i], DVec3::new(1.0, 0.0, 0.0))
                    .dot(sun)
                    .clamp(0.0, 1.0)
            }
            _ => 1.0,
        }
    }

    pub(crate) fn frame(&self, facing: DVec3) -> (DVec3, DVec3, DVec3) {
        let y = facing.normalized();
        let z = self.frame_top - y * self.frame_top.dot(y);
        if z.length_squared() < 0.25 {
            return basis(facing);
        }
        let z = z.normalized();
        (y.cross(z), y, z)
    }

    pub fn build(craft: &Craft, defs: &[PartDef], resources: &[ResourceDef]) -> Structure {
        let rigid = RigidVessel::build(craft, defs, resources);
        let report = ose_data::staging::delta_v_by_stage(craft, defs, resources);
        let mut stage_parts = Vec::new();
        let mut stage_engines = Vec::new();
        // the same stage filter as `FlightSpec::from_report`
        let mut stage_activations = Vec::new();
        for s in &report.stages {
            if s.thrust_kn <= 0.0 && s.start_mass_t <= 0.0 {
                continue;
            }
            stage_parts.push(s.alive.clone());
            stage_engines.push(s.engines.clone());
            stage_activations.push(craft.stages.get(s.stage_id).cloned().unwrap_or_default());
        }
        let engine_thrust_kn = craft
            .parts
            .iter()
            .map(|p| {
                defs.iter()
                    .find(|d| d.id == p.part_id)
                    .and_then(|d| d.engines.first())
                    .map(|e| e.max_thrust_kn)
                    .unwrap_or(0.0)
            })
            .collect();
        let sizes = rigid.sizes_m.clone();
        let thermal_mass: Vec<f64> = (0..craft.parts.len())
            .map(|i| {
                let def = defs.iter().find(|d| d.id == craft.parts[i].part_id);
                let modifier = def.map(|d| d.thermal_mass_modifier).unwrap_or(1.0);
                // `PartComponent.OnStart` takes the part's own mass: a fairing's panels are a mass modifier
                // (`Data_Fairing.MassModifierAmount`) it leaves out (KSP2's 1.25 m fairing heats as its
                // 0.19 t base however tall its shell)
                let mass = match def {
                    Some(d) if ose_data::fairing::def(&d.id).is_some() => {
                        rigid.dry_masses_t[i].min(d.mass_t)
                    }
                    _ => rigid.dry_masses_t[i],
                };
                (mass * thermal::SPECIFIC_HEAT * modifier).max(thermal::MIN_THERMAL_MASS)
            })
            .collect();
        let root = craft
            .parts
            .iter()
            .position(|p| p.parent.is_none())
            .unwrap_or(0);
        let effective: Vec<_> = craft
            .parts
            .iter()
            .map(|p| {
                defs.iter()
                    .find(|d| d.id == p.part_id)
                    .map(|d| p.flight_definition(d))
            })
            .collect();
        let def_of = |i: usize| effective[i].as_ref();
        // a procedural wing as shaped: its baked meshes (`ose_data::procedural`)
        let shaped = |i: usize| {
            let part = &craft.parts[i];
            let shape = part.shape.as_ref().filter(|s| s.valid_for(&part.part_id))?;
            let mirrored = part.flight.as_ref().is_some_and(|f| f.mirrored);
            ose_data::procedural::evaluate_cached(&part.part_id, shape, mirrored)
        };
        let mut faces: Vec<Option<Faces>> = (0..craft.parts.len())
            .map(|i| {
                def_of(i)
                    .and_then(|d| d.drag_cubes.first())
                    .map(Faces::from_cube)
            })
            .collect();
        let base_faces = faces.clone();
        // `Module_Drag.SetExposedArea`: each stack node takes the cross-section of the part on it (its full
        // drag-cube area facing back along the node) off the face the node points through; a part on it
        // thinner than 1 m along the node also lets the part beyond it cover that face.
        let mut face_covers: Vec<Vec<FaceCover>> = vec![Vec::new(); craft.parts.len()];
        let stack_links: Vec<Vec<(DVec3, usize)>> = {
            let mut links: Vec<Vec<(DVec3, usize)>> = vec![Vec::new(); craft.parts.len()];
            for (i, p) in craft.parts.iter().enumerate() {
                let Some(parent) = p.parent else { continue };
                for (part, node, other) in [
                    (i, p.own_node.as_deref(), parent),
                    (parent, p.parent_node.as_deref(), i),
                ] {
                    let Some(n) = node.and_then(|n| {
                        def_of(part).and_then(|d| d.attach_nodes.iter().find(|a| a.id == n))
                    }) else {
                        continue;
                    };
                    if !n.node_type.eq_ignore_ascii_case("stack") {
                        continue;
                    }
                    links[part].push((n.orientation, other));
                }
            }
            links
        };
        let rot = |k: usize| {
            let q = craft.parts[k].local_rotation.normalized();
            [q.x, q.y, q.z, q.w]
        };
        // a direction in part `from`'s frame, in part `to`'s
        let carry = |d: DVec3, from: usize, to: usize| {
            aero::rotate_inverse(rot(to), aero::rotate(rot(from), d)).normalized()
        };
        let cube = |k: usize| def_of(k).and_then(|d| d.drag_cubes.first());
        let cross_section = |k: usize, d: DVec3| {
            cube(k).map_or(0.0, |c| {
                NODE_FACE_DIRS
                    .iter()
                    .zip(c.area)
                    .map(|(f, a)| f.dot(d).max(0.0) * a)
                    .sum()
            })
        };
        let depth = |k: usize, d: DVec3| {
            cube(k).map_or(f64::INFINITY, |c| {
                NODE_FACE_DIRS
                    .iter()
                    .zip(c.depth)
                    .map(|(f, x)| f.dot(d).abs() * x)
                    .sum()
            })
        };
        for (i, links) in stack_links.iter().enumerate() {
            for &(dir, other) in links {
                let d = carry(dir, i, other);
                face_covers[i].push(FaceCover {
                    direction: dir,
                    area: cross_section(other, d),
                    blocker: other,
                    through: None,
                });
                if depth(other, d) >= 1.0 {
                    continue;
                }
                // the part beyond a thin one, on its node that points the same way (KSP2 compares the two
                // nodes' own orientation vectors)
                for &(dir2, beyond) in &stack_links[other] {
                    if beyond != i && (dir2 - dir).length() < 1e-6 {
                        let d2 = carry(dir2, other, beyond);
                        face_covers[i].push(FaceCover {
                            direction: dir,
                            area: cross_section(beyond, d2),
                            blocker: beyond,
                            through: Some(other),
                        });
                    }
                }
            }
        }
        for (i, f) in faces.iter_mut().enumerate() {
            if let Some(f) = f.as_mut() {
                for cover in &face_covers[i] {
                    f.cover(cover.direction, cover.area);
                }
            }
        }
        let part_rot = craft
            .parts
            .iter()
            .map(|p| {
                let q = p.local_rotation.normalized();
                [q.x, q.y, q.z, q.w]
            })
            .collect();
        let n = craft.parts.len();
        let gimbal_range_rad = (0..n)
            .map(|i| {
                def_of(i)
                    .and_then(|d| d.engines.first())
                    .and_then(|e| e.gimbal_range_deg)
                    .unwrap_or(0.0)
                    .to_radians()
            })
            .collect();
        let engine_shutdown = vec![false; n];
        let part_actions = craft.parts.iter().map(|p| p.actions.clone()).collect();
        let engine_mixture = (0..n)
            .map(|i| {
                def_of(i)
                    .and_then(|d| d.engines.first())
                    .map(|e| e.propellant_mixture.clone())
            })
            .collect();
        let antenna_deployable = (0..n)
            .map(|i| {
                def_of(i).is_some_and(|d| {
                    d.electric.comm_range_m > 0.0
                        && d.module_names
                            .iter()
                            .any(|m| m == "PartComponentModule_Deployable")
                })
            })
            .collect();
        let electric = (0..n)
            .map(|i| def_of(i).map(|d| d.electric).unwrap_or_default())
            .collect();
        let crew = (0..n)
            .map(|i| def_of(i).map(|d| d.crew_capacity).unwrap_or(0))
            .collect();
        let command_min_crew = (0..n)
            .map(|i| {
                def_of(i)
                    .filter(|d| {
                        d.module_names
                            .iter()
                            .any(|m| m == "PartComponentModule_Command")
                    })
                    // the stock crewed command parts need one Kerbal, probe cores none (the catalog
                    // keeps no Data_Command; KSP2 seats one in a crewed pod at launch)
                    .map(|d| d.crew_capacity.min(1))
            })
            .collect();
        let experiments = (0..n)
            .flat_map(|i| {
                def_of(i)
                    .map(|d| d.experiments.clone())
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |e| (i, e))
            })
            .collect();
        let mut s = Structure {
            part_log: Vec::new(),
            eva_hatches: crate::crew::frames_in_craft(craft, crate::crew::hatch_frames()),
            eva_obstacles: crate::crew::frames_in_craft(craft, crate::crew::obstacle_frames()),
            rigid,
            root,
            stage_parts,
            stage_engines,
            engine_thrust_kn,
            wheel_axes_knm: (0..n)
                .map(|i| {
                    def_of(i)
                        .map(|d| {
                            d.reaction_wheel_axes_knm.unwrap_or(DVec3::new(
                                d.reaction_wheel_torque_knm,
                                d.reaction_wheel_torque_knm,
                                d.reaction_wheel_torque_knm,
                            ))
                        })
                        .unwrap_or(DVec3::ZERO)
                })
                .collect(),
            controls: vec![Default::default(); n],
            control_sources: (0..n)
                .map(|i| {
                    def_of(i).is_some_and(|d| {
                        d.module_names.iter().any(|m| {
                            m == "PartComponentModule_Command"
                                || m == "PartComponentModule_DockingNode"
                        })
                    })
                })
                .collect(),
            resolved_actuators: None,
            engine_gimbals: Vec::new(),
            wheel_actuation_knm: vec![DVec3::ZERO; n],
            wheel_previous_command: vec![DVec3::ZERO; n],
            wheel_previous_manual: vec![DVec3::ZERO; n],
            wheel_queued_torque: vec![DVec3::ZERO; n],
            wheel_accepted_power: vec![false; n],
            rcs_retained_delivery: vec![0.; n],
            rcs_queued_inputs: vec![Vec::new(); n],
            occupied_mass_t: vec![0.; n],
            mirrored: craft
                .parts
                .iter()
                .map(|p| {
                    p.flight
                        .as_ref()
                        .is_some_and(|f| f.part_id == p.part_id && f.mirrored)
                })
                .collect(),
            geometry: (0..n)
                .map(|i| {
                    def_of(i)
                        .map(|d| d.flight_geometry.clone())
                        .unwrap_or_default()
                })
                .collect(),
            gimbal_angles: (0..n)
                .map(|i| {
                    vec![
                        [0.0; 2];
                        def_of(i)
                            .map(|d| d.flight_geometry.gimbals.len())
                            .unwrap_or(0)
                    ]
                })
                .collect(),
            surface_angles: vec![0.0; n],
            surface_deploy_angles: vec![0.0; n],
            resolved_nozzle_forces: Vec::new(),
            gimbal_poses: Vec::new(),
            rcs_nozzles: Vec::new(),
            last_rcs_pressure_atm: 0.0,
            surface_loads: Vec::new(),
            in_water: vec![false; n],
            on_ground: vec![false; n],
            water_strikes: Vec::new(),
            water_pending: vec![crate::water::PendingWater::default(); n],
            buoyancy: (0..n)
                .map(|i| def_of(i).map(|d| d.buoyancy).unwrap_or(1.0))
                .collect(),
            buoyancy_center_m: (0..n)
                .map(|i| {
                    def_of(i)
                        .map(|d| d.buoyancy_center_m)
                        .unwrap_or(DVec3::ZERO)
                })
                .collect(),
            water_bounds: (0..n)
                .map(|i| crate::water::bounds_corners(def_of(i)))
                .collect(),
            angular_drag: (0..n)
                .map(|i| def_of(i).map(|d| d.angular_drag).unwrap_or(1.0))
                .collect(),
            displacement_m3: (0..n)
                .map(|i| {
                    def_of(i)
                        .map(crate::water::displacement_m3)
                        .unwrap_or(crate::water::settings().default_volume_m3)
                })
                .collect(),
            water_drag: vec![Default::default(); n],
            suspension_compression_m: vec![0.0; n],
            wheel_bottom_kn: vec![0.0; n],
            wheel_springs: vec![Default::default(); n],
            engine_isp: (0..n)
                .map(|i| {
                    def_of(i)
                        .and_then(|d| d.engines.first())
                        .map(|e| e.isp_curve.clone())
                })
                .collect(),
            engine_throttle_locked: (0..n)
                .map(|i| {
                    def_of(i)
                        .and_then(|d| d.engines.first())
                        .is_some_and(|e| e.throttle_locked)
                })
                .collect(),
            engine_response: (0..n)
                .map(|i| {
                    def_of(i)
                        .and_then(|d| d.engines.first())
                        .and_then(|e| e.response)
                })
                .collect(),
            engine_now: vec![0.0; n],
            engine_spool: vec![0.0; n],
            engine_modes: (0..n)
                .map(|i| def_of(i).map(|d| d.engines.clone()).unwrap_or_default())
                .collect(),
            engine_mode: vec![0; n],
            engine_switch: vec![None; n],
            engine_flameout: vec![false; n],
            engine_auto_switch: vec![true; n],
            engine_thrust_last: vec![0.0; n],
            intakes: (0..n)
                .map(|i| def_of(i).and_then(|d| d.intake.clone()))
                .collect(),
            intake_occluders: (0..n)
                .map(|i| {
                    let Some(node) = def_of(i)
                        .and_then(|d| d.intake.as_ref())
                        .map(|k| k.occlude_node.as_str())
                        .filter(|n| !n.is_empty())
                    else {
                        return Vec::new();
                    };
                    craft
                        .parts
                        .iter()
                        .enumerate()
                        .filter_map(|(j, part)| {
                            if j == i && part.own_node.as_deref() == Some(node) {
                                part.parent.filter(|&parent| parent < n)
                            } else if part.parent == Some(i)
                                && part.parent_node.as_deref() == Some(node)
                            {
                                Some(j)
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .collect(),
            intake_air_capacity: (0..n)
                .map(|i| {
                    def_of(i)
                        .map(|d| {
                            d.resource_containers
                                .iter()
                                .filter(|c| c.resource == "IntakeAir")
                                .map(|c| c.capacity_units)
                                .sum()
                        })
                        .unwrap_or(0.0)
                })
                .collect(),
            intake_air: 0.0,
            intake_air_rate: 0.0,
            intake_air_fraction: 1.0,
            massless: (0..n)
                .map(|i| i != root && def_of(i).is_some_and(|d| d.physics_mode == "None"))
                .collect(),
            faces,
            part_rot,
            part_cda_m2: vec![0.0; n],
            curves: DragCurves::default(),
            last_air_speed_mps: 0.0,
            last_airflow: None,
            net: FlowNet::build(craft, defs, resources),
            engine_mixture,
            engine_shutdown,
            part_actions,
            engine_nozzles: (0..n)
                .map(|i| {
                    def_of(i)
                        .and_then(|d| d.engines.first())
                        .map(|e| e.thrust_transforms.clone())
                        .unwrap_or_default()
                })
                .collect(),
            gimbal_range_rad,
            deployed: (0..n)
                .map(|i| {
                    def_of(i)
                        .and_then(|d| d.deployable)
                        .is_some_and(|d| d.starts_extended)
                })
                .collect(),
            deploy_defs: (0..n)
                .map(|i| def_of(i).and_then(|d| d.deployable))
                .collect(),
            light_defs: (0..n).map(|i| def_of(i).and_then(|d| d.light)).collect(),
            light_powered: vec![false; n],
            crash_tolerance: (0..n)
                .map(|i| def_of(i).map(|d| d.crash_tolerance).unwrap_or(0.0))
                .collect(),
            electric,
            antenna_deployable,
            crew,
            command_min_crew,
            experiments,
            part_ids: craft.parts.iter().map(|p| p.part_id.clone()).collect(),
            part_guids: craft.parts.iter().map(|p| p.guid.clone()).collect(),
            families: (0..n)
                .map(|i| def_of(i).map(|d| d.family.clone()).unwrap_or_default())
                .collect(),
            stage_activations,
            chute_defs: (0..n)
                .map(|i| {
                    let mut c = def_of(i).and_then(|d| d.parachute.clone())?;
                    if let Some(set) = craft.parts[i].chute {
                        c.min_pressure_atm = set.min_pressure_atm as f64;
                        c.deploy_altitude_m = set.deploy_altitude_m as f64;
                    }
                    Some(c)
                })
                .collect(),
            chute_modes: craft
                .parts
                .iter()
                .map(|p| p.chute.map(|c| c.mode).unwrap_or_default())
                .collect(),
            chutes: vec![Chute::Stowed; n],
            chute_open: vec![0.0; n],
            chute_heat: (0..n)
                .map(|i| ChuteHeat::new(def_of(i).and_then(|d| d.parachute.as_ref())))
                .collect(),
            craft_controls: craft
                .parts
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    p.control
                        .map(|mut c| {
                            // A KSP2 craft file states `AuthorityLimiter` in degrees of the part's range and
                            // seldom carries the range; the importer leaves such a limit negative for the part
                            // definition to resolve. Resolve it here, or the whole of the part's settings
                            // (the limit, which axes it answers) would be dropped as invalid.
                            if c.surface_authority < 0.0 {
                                c.surface_authority = def_of(i)
                                    .map(|d| d.ctrl_range_deg)
                                    .filter(|r| *r > 0.0)
                                    .map_or(1.0, |r| (-c.surface_authority / r).clamp(0.0, 1.0));
                            }
                            c
                        })
                        .filter(|c| c.valid())
                })
                .collect(),
            chute_packed: (0..n)
                .map(|i| {
                    def_of(i)
                        .filter(|d| d.parachute.is_some())
                        .and_then(|d| d.drag_cubes.first().cloned())
                })
                .collect(),
            face_covers,
            base_faces,
            faces_for_parts: vec![true; n],
            temperature_k: vec![thermal::INITIAL_TEMPERATURE_K; n],
            max_temp_k: (0..n)
                .map(|i| def_of(i).map(|d| d.max_temp_k).unwrap_or(0.0))
                .collect(),
            thermal_mass,
            reentry_flux_kw: vec![0.0; n],
            exposed: vec![0.0; n],
            exhaust_flux_kw: vec![0.0; n],
            outside_exhaust_flux_kw: vec![0.0; n],
            jets: Vec::new(),
            exhaust_defs: (0..n)
                .map(|i| def_of(i).and_then(|d| d.exhaust_damage))
                .collect(),
            exhaust_diameter_m: (0..n)
                .map(|i| {
                    def_of(i)
                        .map(|d| crate::exhaust::size_diameter_m(&d.size_category))
                        .unwrap_or(0.0)
                })
                .collect(),
            heatshields: (0..n)
                .map(|i| def_of(i).and_then(|d| d.heatshield.clone()))
                .collect(),
            ablating: vec![false; n],
            level: false,
            stowed_box: (0..n)
                .map(|i| {
                    let q = craft.parts[i].local_rotation;
                    match def_of(i).and_then(|d| d.bounds) {
                        Some(b) => vessel_box(q, b),
                        None => (DVec3::ZERO, sizes[i] * 0.5),
                    }
                })
                .collect(),
            hull_taper: (0..n)
                .map(|i| {
                    let q = craft.parts[i].local_rotation;
                    let def = def_of(i)?;
                    let half = def.bounds.map(|b| vessel_box(q, b).1)?;
                    part_taper(q, def, half)
                })
                .collect(),
            model_hulls: (0..n)
                .map(|i| {
                    let def = def_of(i)?;
                    // deployables fold and unfold: they keep their boxes
                    if def.landing_gear.is_some() {
                        return None;
                    }
                    if let Some(r) = shaped(i) {
                        let pts: Vec<[f64; 3]> = r
                            .meshes
                            .iter()
                            .flat_map(|m| m.positions.iter().copied())
                            .collect();
                        return crate::collide::model_hull_from_points(
                            &pts,
                            craft.parts[i].local_rotation,
                        );
                    }
                    crate::collide::model_hull(&def.id, craft.parts[i].local_rotation)
                })
                .collect(),
            stowed_corners: (0..n)
                .map(|i| {
                    let b = def_of(i).and_then(|d| d.bounds)?;
                    Some(vessel_corners(craft.parts[i].local_rotation, b))
                })
                .collect(),
            extended_corners: (0..n)
                .map(|i| {
                    let g = def_of(i).and_then(|d| d.landing_gear.as_ref())?;
                    Some(vessel_corners(craft.parts[i].local_rotation, g.extended?))
                })
                .collect(),
            extended_box: (0..n)
                .map(|i| {
                    let q = craft.parts[i].local_rotation;
                    def_of(i)
                        .and_then(|d| d.landing_gear.as_ref())
                        .and_then(|g| g.extended)
                        .map(|b| vessel_box(q, b))
                })
                .collect(),
            converter_defs: (0..n)
                .map(|i| def_of(i).and_then(|d| d.converter.clone()))
                .collect(),
            converter_on: vec![false; n],
            lift_offsets_m: (0..n)
                .map(|i| def_of(i).map(|d| d.lift_offset_m).unwrap_or(DVec3::ZERO))
                .collect(),
            drag_properties: (0..n)
                .map(|i| def_of(i).map(|d| d.drag_properties).unwrap_or_default())
                .collect(),
            body_lift_curves: aero::body_lift_curves(),
            pressure_offsets_m: (0..n)
                .map(|i| {
                    def_of(i)
                        .map(|d| d.pressure_offset_m)
                        .unwrap_or(DVec3::ZERO)
                })
                .collect(),
            control_pressure_offsets_m: (0..n)
                .map(|i| {
                    def_of(i)
                        .map(|d| d.ctrl_pressure_offset_m)
                        .unwrap_or(DVec3::ZERO)
                })
                .collect(),
            lift_node_links: (0..n)
                .map(|i| {
                    let Some(def) = def_of(i) else {
                        return Vec::new();
                    };
                    let Some(lift) = &def.lifting_surface else {
                        return Vec::new();
                    };
                    if !lift.node_enabled
                        || lift.attach_node_name.is_empty()
                        || !def
                            .attach_nodes
                            .iter()
                            .any(|node| node.id == lift.attach_node_name)
                    {
                        return Vec::new();
                    }
                    let node = lift.attach_node_name.as_str();
                    craft
                        .parts
                        .iter()
                        .enumerate()
                        .filter_map(|(j, part)| {
                            if j == i && part.own_node.as_deref() == Some(node) {
                                part.parent.filter(|&parent| parent < n)
                            } else if part.parent == Some(i)
                                && part.parent_node.as_deref() == Some(node)
                            {
                                Some(j)
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .collect(),
            lift_defs: (0..n)
                .map(|i| {
                    def_of(i).and_then(|d| d.lifting_surface.clone()).map(|l| {
                        let curves = if l.curve_set == "Custom" {
                            aero::LiftCurves {
                                lift: l.lift_curve.clone(),
                                lift_mach: l.lift_mach_curve.clone(),
                                drag: l.drag_curve.clone(),
                                drag_mach: l.drag_mach_curve.clone(),
                            }
                        } else {
                            aero::settings()
                                .lift_curves
                                .get(&l.curve_set)
                                .cloned()
                                .unwrap_or_else(aero::default_lift_curves)
                        };
                        (l, curves)
                    })
                })
                .collect(),
            ctrl: (0..n)
                .map(|i| {
                    def_of(i)
                        .map(|d| (d.ctrl_range_deg.to_radians(), d.ctrl_area))
                        .unwrap_or((0.0, 0.0))
                })
                .collect(),
            intake_area_m2: (0..n)
                .map(|i| def_of(i).map(|d| d.intake_area_m2).unwrap_or(0.0))
                .collect(),
            engine_jet: (0..n)
                .map(|i| {
                    def_of(i)
                        .and_then(|d| d.engines.first())
                        .filter(|e| e.air_breathing)
                        .map(crate::flight::Jet::of)
                })
                .collect(),
            rcs_defs: (0..n)
                .map(|i| def_of(i).and_then(|d| d.rcs.clone()))
                .collect(),
            fairing_payload: (0..n)
                .map(|i| {
                    def_of(i).filter(|d| d.fairing).map(|_| {
                        // the subtree on the fairing's top node
                        let mut out = Vec::new();
                        let mut stack: Vec<usize> = (0..n)
                            .filter(|&j| {
                                craft.parts[j].parent == Some(i)
                                    && craft.parts[j].parent_node.as_deref() == Some("top")
                            })
                            .collect();
                        while let Some(j) = stack.pop() {
                            out.push(j);
                            stack.extend((0..n).filter(|&k| craft.parts[k].parent == Some(j)));
                        }
                        out
                    })
                })
                .collect(),
            fairing_deployed: vec![false; n],
            fairing_shape: craft
                .parts
                .iter()
                .map(|p| {
                    let f = p.fairing.as_ref().filter(|f| f.valid_for(&p.part_id))?;
                    Some((f.clone(), ose_data::fairing::def(&p.part_id)?.clone()))
                })
                .collect(),
            fairing_cube: craft
                .parts
                .iter()
                .map(|p| {
                    let f = p.fairing.as_ref().filter(|f| f.valid_for(&p.part_id))?;
                    Some(with_base_cube(
                        f.drag_cube(ose_data::fairing::def(&p.part_id)?),
                        defs.iter()
                            .find(|d| d.id == p.part_id)
                            .and_then(|d| d.drag_cubes.first()),
                    ))
                })
                .collect(),
            shroud_shields: craft
                .parts
                .iter()
                .map(|p| p.shroud_shields == Some(true))
                .collect(),
            wall_cube: (0..n)
                .map(|i| {
                    let w = ose_data::engine_shroud::wall_for(craft, i)?;
                    let base = def_of(i).and_then(|d| d.drag_cubes.first());
                    let cube = with_base_cube(w.drag_cube(base), base);
                    let corners = vessel_corners(
                        craft.parts[i].local_rotation,
                        ose_data::PartBounds {
                            size_m: cube.size,
                            center_m: cube.center,
                        },
                    );
                    Some((cube, corners, ose_data::engine_shroud::node_part(craft, i)))
                })
                .collect(),
            fairing_panel_t: craft
                .parts
                .iter()
                .map(|p| {
                    let f = p.fairing.as_ref().filter(|f| f.valid_for(&p.part_id))?;
                    Some(f.panel_mass_t(ose_data::fairing::def(&p.part_id)?))
                })
                .map(|m| m.unwrap_or(0.0))
                .collect(),
            crossfeed_toggle: craft
                .parts
                .iter()
                .map(|p| {
                    defs.iter()
                        .any(|d| d.id == p.part_id && d.crossfeed_toggle())
                })
                .collect(),
            cargo_bay: (0..n)
                .map(|i| def_of(i).is_some_and(|d| d.cargo_bay))
                .collect(),
            bay_open: vec![false; n],
            shielded: vec![false; n],
            frame_top: DVec3::ZERO,
            sun_local: None,
            solar_angle_deg: vec![0.0; n],
            solar_flow_ec_per_s: vec![0.0; n],
            solar_dot: vec![None; n],
            part_aero_kn: vec![(DVec3::ZERO, DVec3::ZERO); n],
            ejection_force: (0..n)
                .map(|i| def_of(i).map(|d| d.ejection_force).unwrap_or(0.0))
                .collect(),
            converter_running: vec![0.0; n],
            ground_abundance: 0.0,
            gear_defs: (0..n)
                .map(|i| def_of(i).and_then(|d| d.landing_gear.clone()))
                .collect(),
            gear_out: (0..n)
                .map(|i| {
                    def_of(i)
                        .and_then(|d| d.landing_gear.as_ref())
                        .is_some_and(|g| g.starts_extended)
                })
                .collect(),
            engine_load_kn: vec![0.0; n],
            engine_load_target_kn: vec![0.0; n],
            resolved_engine_thrust: None,
            resolved_aero_forces: None,
            airflow_last_tick: None,
            staged_to: 0,
            first_stage_pending: false,
        };
        // what the first stage's decouplers drop stays on until that stage fires
        s.first_stage_pending = s.stage_parts.first().is_some_and(|alive| {
            (0..s.rigid.len()).any(|i| {
                s.rigid.present[i] && !alive.contains(&i) && !s.rigid.launch_clamps.contains(&i)
            })
        });
        if !s.first_stage_pending {
            s.trim_to(0);
        }
        s.enclose_shaped_fairings();
        s.update_exposed_faces();
        s
    }

    /// A shaped fairing covers what fits inside its wall (`Module_Fairing.FindEnclosedParts`), not the stack
    /// on its top node; the wall stands along the vessel's long axis from the fairing node.
    fn enclose_shaped_fairings(&mut self) {
        for f in 0..self.rigid.len() {
            let Some((shape, def)) = self.fairing_shape[f].clone() else {
                continue;
            };
            let base = self.rigid.rest_position(f);
            let payload = (0..self.rigid.len())
                .filter(|&j| j != f && self.rigid.present[j])
                .filter(|&j| {
                    let (c, h) = self.part_box(j);
                    let d = c - base;
                    shape.encloses(&def, [d.x, d.y, d.z], [h.x, h.y, h.z])
                })
                .collect();
            self.fairing_payload[f] = Some(payload);
        }
        self.update_shielding();
    }

    /// Drop the parts that are not attached in flight stage `stage` (they were staged away).
    /// Whether the parts the first stage's decouplers drop are still on (it has not fired).
    pub fn first_stage_pending(&self) -> bool {
        self.first_stage_pending
    }

    /// Whether the parts on the craft lag `stage`: the stage moved on, or the first stage just fired.
    fn untrimmed(&self, stage: usize) -> bool {
        if self.first_stage_pending {
            return false;
        }
        stage != self.staged_to
    }

    pub fn trim_to(&mut self, stage: usize) {
        self.staged_to = stage;
        let Some(alive) = self.stage_parts.get(stage) else {
            return;
        };
        let gone: Vec<usize> = (0..self.rigid.len())
            .filter(|i| {
                self.rigid.present[*i]
                    && !alive.contains(i)
                    && !self.rigid.launch_clamps.contains(i)
            })
            .collect();
        self.rigid.remove_parts(&gone);
        self.net.remove_parts(&gone);
    }

    /// Engines of `stage` still attached, with their rated thrust.
    pub fn live_engines(&self, stage: usize) -> Vec<usize> {
        self.stage_engines
            .get(stage)
            .map(|e| {
                e.iter()
                    .copied()
                    .filter(|&i| {
                        self.rigid.present[i]
                            && self.engine_thrust_kn[i] > 0.0
                            && !self.engine_shutdown[i]
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Run one part's action (`ose_data::craft::ACTIONS`) on or off; whether it applied to that part.
    pub fn part_action(&mut self, i: usize, action: &str, on: bool) -> bool {
        if i >= self.rigid.len() || !self.rigid.present[i] {
            return false;
        }
        match action {
            "engine" if self.engine_thrust_kn[i] > 0.0 => {
                self.engine_shutdown[i] = !on;
                true
            }
            // Module_Engine's SetEngineModeTwo (on) / SetEngineModeOne (off)
            "mode" if self.engine_modes[i].len() > 1 => {
                let running = self.engine_thrust_last[i] > 0.0;
                self.change_engine_mode(i, usize::from(on), running);
                true
            }
            // the part window's Auto Switch
            "automode" if self.engine_modes[i].len() > 1 => {
                self.engine_auto_switch[i] = on;
                true
            }
            "deploy" => {
                let panel =
                    self.electric[i].solar_deployable && self.electric[i].solar_output > 0.0;
                let mut done = false;
                if panel || self.antenna_deployable[i] {
                    self.deployed[i] = on;
                    done = true;
                }
                if self.gear_defs[i].as_ref().is_some_and(|g| g.retractable) {
                    self.gear_out[i] = on;
                    done = true;
                }
                if self.cargo_bay[i] {
                    self.bay_open[i] = on;
                    self.update_shielding();
                    done = true;
                }
                done
            }
            "chute" if on && self.chute_defs[i].is_some() => {
                self.arm_chute(i);
                true
            }
            "converter" if self.converter_defs[i].is_some() => {
                self.converter_on[i] = on;
                true
            }
            "crossfeed" if self.crossfeed_toggle.get(i).copied().unwrap_or(false) => {
                self.net.set_crossfeed(i, on);
                true
            }
            "fairing" if on && self.fairing_payload[i].is_some() => {
                self.fairing_deployed[i] = true;
                self.update_shielding();
                true
            }
            _ => false,
        }
    }

    /// Run every part action bound to a group in `mask` (`KSPActionGroup` bits); how many ran.
    pub fn run_action_groups(&mut self, mask: u32, on: bool) -> usize {
        let mut ran = 0;
        for i in 0..self.part_actions.len() {
            let bound: Vec<String> = self.part_actions[i]
                .iter()
                .filter(|(_, m)| m & mask != 0)
                .map(|(a, _)| a.clone())
                .collect();
            for a in bound {
                if self.part_action(i, &a, on) {
                    ran += 1;
                }
            }
        }
        ran
    }

    /// Engines eligible to produce thrust in this stage (attached and supplied with all propellants).
    pub fn fed_engines(&self, stage: usize) -> Vec<usize> {
        self.live_engines(stage)
            .into_iter()
            .filter(|&i| self.fed(i))
            .collect()
    }

    /// Supplied engines producing thrust at this throttle setting.
    pub fn firing_engines(&self, stage: usize, throttle: f64) -> Vec<usize> {
        self.fed_engines(stage)
            .into_iter()
            .filter(|&i| self.engine_throttle_locked[i] || throttle > 0.0)
            .collect()
    }

    fn engine_duty(&self, engine: usize, throttle: f64) -> f64 {
        if self.engine_throttle_locked[engine] {
            1.0
        } else {
            throttle.clamp(0.0, 1.0)
        }
    }

    /// Requested thrust and mass flow per engine, using the full authored pressure curve.
    /// Jet flow modifiers affect only that engine, never the other engines in its stage.
    pub fn engine_demands(
        &self,
        stage: usize,
        throttle: f64,
        env: crate::flight::EngineEnvironment,
    ) -> Vec<EngineDemand> {
        self.engine_demands_at(stage, throttle, env, false)
    }

    /// `lagged`: engines that lag their throttle burn and push as they have spooled so far (the step's
    /// propulsion); otherwise every engine is taken at the requested throttle (readouts, planning).
    fn engine_demands_at(
        &self,
        stage: usize,
        throttle: f64,
        env: crate::flight::EngineEnvironment,
        lagged: bool,
    ) -> Vec<EngineDemand> {
        let intakes =
            (0..self.rigid.len()).any(|i| self.rigid.present[i] && self.intake_area_m2[i] > 0.0);
        self.fed_engines(stage)
            .into_iter()
            .filter_map(|part| {
                let curve = self.engine_isp[part].as_ref()?;
                let vacuum_isp = curve.evaluate(0.0);
                if vacuum_isp <= 0.0 {
                    return None;
                }
                // a flamed-out jet waits for air (the flow check relights it); a flamed-out rocket keeps
                // asking for propellant and lights again once enough arrives (CheckDeprived)
                if lagged
                    && ((self.engine_flameout[part] && self.engine_jet[part].is_some())
                        || self.engine_switch[part].is_some())
                {
                    return None;
                }
                // stepped: the flow multiplier alone (the intakes' air limits the burn after it);
                // readouts and planning: nothing without an intake on the vessel
                let air = self.engine_jet[part]
                    .as_ref()
                    .map(|jet| jet.factor(env.mach, env.density, env.oxygen, lagged || intakes))
                    .unwrap_or(1.0);
                // a lagging engine burns at its own throttle and pushes with that throttle's thrust
                // times its spool (PartComponentModule_Engine: FinalThrustValue = thrust * EngineSpool)
                let (duty, spool) = match self.engine_response[part] {
                    Some(_) if lagged => (self.engine_now[part], self.engine_spool[part]),
                    _ => (self.engine_duty(part, throttle), 1.0),
                };
                let mass_flow_tps = self.engine_thrust_kn[part] / (vacuum_isp * ose_data::G0)
                    * duty
                    * self.controls[part].thrust_limiter
                    * air;
                let air_per_unit = self.engine_modes[part]
                    .get(self.engine_mode[part])
                    .map_or(0.0, |m| m.intake_air_per_unit);
                let unit_mass = self.engine_mixture[part]
                    .as_ref()
                    .map_or(0.0, |mix| self.net.mixture_unit_mass_t(mix));
                (mass_flow_tps > 0.0).then(|| EngineDemand {
                    part,
                    mass_flow_tps,
                    air_units_per_s: if unit_mass > 0.0 {
                        mass_flow_tps / unit_mass * air_per_unit
                    } else {
                        0.0
                    },
                    thrust_kn: mass_flow_tps
                        * curve.evaluate(env.pressure_atm.max(0.0)).max(0.0)
                        * ose_data::G0
                        * spool,
                })
            })
            .collect()
    }

    pub fn can_control_from(&self, i: usize) -> bool {
        self.control_sources.get(i) == Some(&true) && self.rigid.present.get(i) == Some(&true)
    }
    pub fn control_rotation(&self, i: usize) -> [f64; 4] {
        let mount = glam::DQuat::from_array(self.part_rot[i]);
        let local = glam::DQuat::from_array(
            self.geometry[i]
                .control_rotation
                .unwrap_or([0., 0., 0., 1.]),
        );
        let q = (mount * local).normalize().to_array();
        [-q[0], -q[1], q[2], q[3]]
    }
    pub fn control_capabilities(&self) -> Vec<(u16, u8)> {
        (0..self.rigid.len())
            .filter(|&i| self.rigid.present[i])
            .map(|i| {
                (
                    i as u16,
                    u8::from(self.wheel_axes_knm[i].length_squared() > 0.0)
                        | (u8::from(self.gimbal_range_rad[i] > 0.0) << 1)
                        | (u8::from(self.rcs_defs[i].is_some()) << 2)
                        | (u8::from(self.ctrl[i].0 > 0.0) << 3)
                        | (u8::from(self.engine_thrust_kn[i] > 0.0) << 4)
                        | (u8::from(self.can_control_from(i)) << 5),
                )
            })
            .collect()
    }

    fn part_axes(&self, i: usize) -> [DVec3; 3] {
        [
            DVec3::new(1.0, 0.0, 0.0),
            DVec3::new(0.0, 1.0, 0.0),
            DVec3::new(0.0, 0.0, -1.0),
        ]
        .map(|v| crate::rigid::to_vessel(aero::rotate(self.part_rot[i], v)).normalized())
    }

    fn part_point(&self, i: usize, point: DVec3) -> DVec3 {
        self.rigid.rest_position(i) + crate::rigid::to_vessel(aero::rotate(self.part_rot[i], point))
    }

    fn engine_forces(&self, i: usize, thrust: f64) -> Vec<PartForce> {
        let mode = &self.geometry[i].engines;
        let Some(jets) = mode
            .get(self.engine_mode[i])
            .or(mode.first())
            .filter(|j| !j.is_empty())
        else {
            if self.engine_nozzles[i].is_empty() {
                return vec![PartForce {
                    part: i,
                    force_kn: self.part_axes(i)[1] * thrust,
                    offset_m: DVec3::ZERO,
                }];
            }
            return self.engine_nozzles[i]
                .iter()
                .map(|point| PartForce {
                    part: i,
                    force_kn: crate::rigid::to_vessel(aero::rotate(
                        self.part_rot[i],
                        point.direction,
                    )) * (thrust * point.weight),
                    offset_m: crate::rigid::to_vessel(aero::rotate(
                        self.part_rot[i],
                        point.position_m,
                    )),
                })
                .collect();
        };
        jets.iter()
            .map(|jet| {
                let mut position = jet.position_m;
                let mut direction = jet.direction;
                if let Some(g) = jet
                    .gimbal
                    .and_then(|g| self.geometry[i].gimbals.get(g).map(|d| (g, d)))
                {
                    let angles = self.gimbal_angles[i][g.0];
                    let frame = glam::DQuat::from_array(g.1.rotation);
                    let turn = frame
                        * glam::DQuat::from_rotation_x(angles[0] * g.1.axis_mult[0])
                        * glam::DQuat::from_rotation_y(angles[1] * g.1.axis_mult[1])
                        * frame.inverse();
                    let v = position - g.1.position_m;
                    let p = turn * glam::DVec3::new(v.x, v.y, v.z);
                    position = g.1.position_m + DVec3::new(p.x, p.y, p.z);
                    let d = turn * glam::DVec3::new(direction.x, direction.y, direction.z);
                    direction = DVec3::new(d.x, d.y, d.z);
                }
                PartForce {
                    part: i,
                    offset_m: self.part_point(i, position) - self.rigid.rest_position(i),
                    force_kn: crate::rigid::to_vessel(aero::rotate(self.part_rot[i], direction))
                        * thrust
                        * jet.weight,
                }
            })
            .collect()
    }

    /// Current attached mass distribution. As in PartComponent, the authored centre
    /// applies to the part's total mass; its own inertia still uses the existing box proxy.
    pub fn mass_properties(&self) -> crate::dynamics::MassProperties {
        let masses = self.part_masses();
        let mut out = crate::dynamics::MassProperties::default();
        for (i, &mass) in masses.iter().enumerate() {
            if self.rigid.present[i] && self.net.present[i] {
                out.mass_t += mass;
                out.centre_m = out.centre_m + self.rigid.rest_mass_position(i) * mass;
            }
        }
        if out.mass_t > 0.0 {
            out.centre_m = out.centre_m * (1.0 / out.mass_t);
        }
        for (i, &mass) in masses.iter().enumerate() {
            if self.rigid.present[i] && self.net.present[i] {
                if let Some(tensor) = self.geometry[i].inertia_per_t {
                    let factor = self.rigid.inertia_factor(
                        i,
                        self.geometry[i].inertia_mode,
                        mass.max(0.001),
                    );
                    let tensor = tensor.map(|v| v * factor);
                    let axes = self.part_axes(i);
                    out.inertia.add_tensor(
                        mass,
                        tensor,
                        [axes[0], axes[1], -axes[2]],
                        self.rigid.rest_mass_position(i) - out.centre_m,
                    );
                    continue;
                }
                out.inertia.add_box(
                    mass,
                    self.rigid.sizes_m[i],
                    self.part_axes(i),
                    self.rigid.rest_mass_position(i) - out.centre_m,
                );
            }
        }
        out
    }

    pub(crate) fn part_own_inertia(&self, i: usize) -> crate::dynamics::Inertia {
        let mass = self.rigid.masses_t[i];
        let axes = self.part_axes(i);
        let mut own = crate::dynamics::Inertia::default();
        if let Some(tensor) = self.geometry[i].inertia_per_t {
            let factor =
                self.rigid
                    .inertia_factor(i, self.geometry[i].inertia_mode, mass.max(0.001));
            own.add_tensor(
                mass,
                tensor.map(|v| v * factor),
                [axes[0], axes[1], -axes[2]],
                DVec3::ZERO,
            );
        } else {
            own.add_box(mass, self.rigid.sizes_m[i], axes, DVec3::ZERO);
        }
        own
    }

    /// The vessel's mass in flight: every part's dry, stored and occupied-seat mass, physicsless parts
    /// left out (the resource network's own total still counts them).
    pub fn flight_mass_t(&self) -> f64 {
        self.part_masses()
            .iter()
            .zip(&self.rigid.present)
            .filter(|(_, present)| **present)
            .map(|(m, _)| m)
            .sum()
    }

    fn part_masses(&self) -> Vec<f64> {
        let mut masses = self.net.dry_t.clone();
        for (mass, crew) in masses.iter_mut().zip(&self.occupied_mass_t) {
            *mass += crew;
        }
        for tank in &self.net.tanks {
            masses[tank.part] += tank.stored * self.net.unit_mass_t[tank.resource];
        }
        for (mass, massless) in masses.iter_mut().zip(&self.massless) {
            if *massless {
                *mass = 0.0;
            }
        }
        masses
    }

    /// PartComponent.UpdateMass includes occupied-seat IVA mass at the part's COM.
    pub(crate) fn set_occupied_seats(&mut self, members: &[(usize, String)]) -> f64 {
        self.occupied_mass_t.fill(0.);
        let iva_mass = crate::crew::KERBAL_MASS_T + crate::crew::JETPACK_PROPELLANT_T;
        for (part, _) in members {
            if *part < self.rigid.len() && self.rigid.present[*part] && self.crew[*part] > 0 {
                self.occupied_mass_t[*part] += iva_mass;
            }
        }
        self.sync_structural_mass();
        self.mass_properties().mass_t
    }

    fn sync_structural_mass(&mut self) {
        self.rigid.set_part_masses(&self.part_masses());
    }

    /// Module_Engine's response for lagging engines, once per tick before their demand: the engine's
    /// throttle moves toward the requested one at `engineAccelerationSpeed` (or the deceleration speed),
    /// snapping within 1e-4, and the spool toward `max(engineSpoolIdle, throttle)` at `engineSpoolTime`;
    /// an engine that is not running (unfed, unignited, detached) has no spool.
    fn respond_engines(&mut self, p: &Powered, dt: f64) {
        if dt <= 0.0 || self.engine_response.iter().all(Option::is_none) {
            return;
        }
        let running: Vec<usize> = if p.ignited && !p.crashed {
            self.fed_engines(p.stage)
        } else {
            Vec::new()
        };
        let lerp = |from: f64, to: f64, k: f64| from + (to - from) * k.clamp(0.0, 1.0);
        for part in 0..self.engine_response.len() {
            let Some(r) = self.engine_response[part] else {
                continue;
            };
            if !running.contains(&part) || self.engine_flameout[part] {
                self.engine_now[part] = 0.0;
                self.engine_spool[part] = 0.0;
                continue;
            }
            let want = self.engine_duty(part, p.throttle);
            let now = self.engine_now[part];
            self.engine_now[part] = if (now - want).abs() <= 1e-4 {
                want
            } else if now < want {
                lerp(now, want, r.acceleration_per_s * dt)
            } else {
                lerp(now, want, r.deceleration_per_s * dt)
            };
            if self.engine_switch[part].is_some() {
                continue;
            }
            let target = r.spool_idle.max(self.engine_now[part]);
            self.engine_spool[part] = lerp(self.engine_spool[part], target, r.spool_per_s * dt);
        }
    }

    /// Thrust the attached engines delivered at the last propulsion step, kN: after spool, intake air,
    /// fuel and flameouts (the original's summed `FinalThrustValue`).
    pub fn delivered_thrust_kn(&self) -> f64 {
        (0..self.engine_thrust_last.len())
            .filter(|&i| self.rigid.present[i])
            .map(|i| self.engine_thrust_last[i])
            .sum()
    }

    /// The ignited engines (`EngineIgnited`: staged, attached and not shut down, on a vessel whose engines
    /// are lit) and the thrust each delivered at the last propulsion step, kN (`FinalThrustValue`).
    pub fn ignited_engine_thrust(&self, p: &Powered) -> Vec<(usize, f64)> {
        if !p.ignited || p.crashed {
            return Vec::new();
        }
        self.live_engines(p.stage)
            .into_iter()
            .map(|i| (i, self.engine_thrust_last[i]))
            .collect()
    }

    /// Switch engine `i` to `mode` (Module_Engine.ChangeEngineMode): the engine stops drawing propellant,
    /// keeps its last thrust, and runs in the new mode after the old mode's exit wait and the new mode's
    /// enter wait (the "running" waits only for an engine without a response time that is running, the
    /// original's `EngineStatePriorChangeMode == Running`). Asking again mid-switch restarts the waits.
    /// Whether the engine has that mode to change to.
    pub fn change_engine_mode(&mut self, i: usize, mode: usize, running: bool) -> bool {
        let Some(modes) = self.engine_modes.get(i) else {
            return false;
        };
        if modes.len() <= 1
            || mode >= modes.len()
            || (self.engine_switch[i].is_none() && mode == self.engine_mode[i])
        {
            return false;
        }
        let (from, to) = (&modes[self.engine_mode[i]], &modes[mode]);
        let steady = running && from.response.is_none();
        let wait = if steady {
            from.mode_exit_running_s + to.mode_enter_running_s
        } else {
            from.mode_exit_s + to.mode_enter_s
        };
        self.engine_switch[i] = Some((mode, wait));
        true
    }

    /// How many modes engine `i` has (0 for a part that is no engine).
    pub fn engine_mode_count(&self, i: usize) -> usize {
        self.engine_modes.get(i).map_or(0, Vec::len)
    }

    /// The mode engine `i` is changing to, while it waits out a mode change (`EngineState.ChangingMode`).
    pub fn engine_changing_to(&self, i: usize) -> Option<usize> {
        self.engine_switch.get(i).copied().flatten().map(|(m, _)| m)
    }

    /// Engine `i` takes up `mode`'s rated thrust, Isp, mixture, response, jet curves and nozzles.
    fn take_engine_mode(&mut self, i: usize, mode: usize) {
        let Some(m) = self.engine_modes[i].get(mode).cloned() else {
            return;
        };
        self.engine_mode[i] = mode;
        self.engine_thrust_kn[i] = m.max_thrust_kn;
        self.engine_isp[i] = Some(m.isp_curve.clone());
        self.engine_throttle_locked[i] = m.throttle_locked;
        self.engine_response[i] = m.response;
        self.engine_mixture[i] = Some(m.propellant_mixture.clone());
        self.engine_nozzles[i] = m.thrust_transforms.clone();
        self.engine_jet[i] = m.air_breathing.then(|| crate::flight::Jet::of(&m));
    }

    /// Mode switches under way count down; a finished one takes up its mode.
    fn advance_mode_switches(&mut self, dt: f64) {
        for i in 0..self.engine_switch.len() {
            let Some((mode, left)) = self.engine_switch[i] else {
                continue;
            };
            if left - dt > 1e-9 {
                self.engine_switch[i] = Some((mode, left - dt));
            } else {
                self.engine_switch[i] = None;
                self.take_engine_mode(i, mode);
            }
        }
    }

    /// Whether intake `i` is occluded: shielded from the airstream (a fairing or cargo bay), or with a part
    /// on its `occludeNode` (Module_ResourceIntake: status "Occluded", no air).
    pub fn intake_occluded(&self, i: usize) -> bool {
        self.shielded.get(i).copied().unwrap_or(false)
            || self
                .intake_occluders
                .get(i)
                .is_some_and(|o| o.iter().any(|&j| self.rigid.present[j]))
    }

    /// IntakeAir the open intakes gather per second (Module_ResourceIntake.OnModuleFixedUpdate): in air
    /// with oxygen at or above each intake's pressure threshold, unshielded,
    /// `(clamp01(v . forward) * speed + intakeSpeed) * unitScalar * area * machCurve(Mach) * density`.
    /// The intake faces along its part's axis.
    fn intake_supply(&self, p: &Powered, env: &crate::flight::EngineEnvironment) -> f64 {
        let (bx, by, bz) = crate::flight::vessel_basis(p);
        let speed = env.airspeed.length();
        let kpa = env.pressure_atm * 101.325;
        (0..self.intakes.len())
            .filter(|&i| self.rigid.present[i] && !self.intake_occluded(i))
            .filter_map(|i| self.intakes[i].as_ref().map(|k| (i, k)))
            .filter(|(_, k)| (env.oxygen || !k.check_oxygen) && kpa >= k.kpa_threshold)
            .map(|(i, k)| {
                let a = self.part_axes(i)[1];
                let forward = bx * a.x + by * a.y + bz * a.z;
                let ram = env.airspeed.dot(forward).clamp(0.0, 1.0) * speed;
                let mach = k.mach_curve.as_ref().map_or(1.0, |c| c.evaluate(env.mach));
                ((ram + k.intake_speed_mps) * k.unit_scalar * k.area_m2 * mach * env.density)
                    .max(0.0)
            })
            .sum()
    }

    /// An engine that flames out with more than one mode switches, as Module_Engine.AutoSwitchModes does,
    /// to a mode burning another mixture whose every ingredient it can reach (intake air included).
    fn auto_switch_mode(&mut self, i: usize, running: bool) {
        if self.engine_modes[i].len() <= 1
            || self.engine_switch[i].is_some()
            || !self.engine_auto_switch[i]
        {
            return;
        }
        let current = self.engine_modes[i][self.engine_mode[i]]
            .propellant_mixture
            .clone();
        let target = (0..self.engine_modes[i].len()).find(|&m| {
            let mode = &self.engine_modes[i][m];
            m != self.engine_mode[i]
                && mode.propellant_mixture != current
                && (mode.intake_air_per_unit <= 0.0 || self.intake_air > 0.0)
                && self
                    .net
                    .ingredients(&mode.propellant_mixture)
                    .iter()
                    .all(|&(r, _)| self.net.available(i, r) > 0.0)
        });
        if let Some(m) = target {
            self.change_engine_mode(i, m, running);
        }
    }

    /// Resolve fuel before integrating motion so a starved engine cannot provide a free step of thrust.
    pub fn propulsion(
        &mut self,
        p: &Powered,
        env: crate::flight::EngineEnvironment,
        dt: f64,
    ) -> crate::flight::Propulsion {
        self.resolved_nozzle_forces.clear();
        for i in 0..self.controls.len() {
            self.controls[i] = p.part_control(i);
        }
        let mut delivered = vec![0.0; self.rigid.len()];
        let mut out = crate::flight::Propulsion {
            mass: self.mass_properties(),
            ..Default::default()
        };
        self.advance_mode_switches(dt);
        let fed = if p.ignited && !p.crashed {
            self.fed_engines(p.stage)
        } else {
            Vec::new()
        };
        // intake air: what the intakes gather this tick on top of what they hold
        let supply = self.intake_supply(p, &env);
        self.intake_air_rate = supply;
        let mut air = self.intake_air + supply * dt.max(0.0);
        let capacity: f64 = (0..self.intake_air_capacity.len())
            .filter(|&i| self.rigid.present[i])
            .map(|i| self.intake_air_capacity[i])
            .sum();
        // a running jet whose flow multiplier falls below its flameoutBar flames out
        // (PartComponentModule_Engine.CalculatePropellantReqs); a flamed-out one lights again once the
        // multiplier clears the bar and air comes in
        let mut starved = Vec::new();
        for &i in &fed {
            let Some(jet) = &self.engine_jet[i] else {
                continue;
            };
            if self.engine_switch[i].is_some() {
                continue;
            }
            let mode = &self.engine_modes[i][self.engine_mode[i]];
            let flow = jet.factor(env.mach, env.density, env.oxygen, true);
            if !self.engine_flameout[i] && flow < mode.flameout_bar {
                starved.push(i);
                self.engine_flameout[i] = true;
            } else if self.engine_flameout[i]
                && flow >= mode.flameout_bar
                && (mode.intake_air_per_unit <= 0.0 || supply > 0.0)
            {
                self.engine_flameout[i] = false;
            }
        }
        // an ignited engine asking for propellant that cannot reach any flames out
        // (PartComponentModule_Engine.CheckDeprived); one shut down, unstaged or idle at zero throttle
        // asks for nothing and keeps its state, as KSP2's sends no request then
        let live = if p.ignited && !p.crashed {
            self.live_engines(p.stage)
        } else {
            Vec::new()
        };
        for i in 0..self.engine_flameout.len() {
            if !live.contains(&i) {
                self.engine_flameout[i] = false;
            } else if !fed.contains(&i) && self.engine_duty(i, p.throttle) > 0.0 {
                self.engine_flameout[i] = true;
            }
        }
        self.respond_engines(p, dt);
        let mut held = vec![0.0; self.rigid.len()];
        if p.ignited && !p.crashed && dt > 0.0 {
            // an engine changing mode keeps its last thrust and draws nothing
            for &i in &fed {
                if self.engine_switch[i].is_some() {
                    held[i] = self.engine_thrust_last[i];
                }
            }
            let mut demands = self.engine_demands_at(p.stage, p.throttle, env, true);
            // the jets share the intake air: each gets the same share of what it asks for
            let need: f64 = demands.iter().map(|d| d.air_units_per_s * dt).sum();
            let air_share = if need > 0.0 {
                (air / need).clamp(0.0, 1.0)
            } else {
                1.0
            };
            self.intake_air_fraction = air_share;
            for d in &mut demands {
                if d.air_units_per_s > 0.0 {
                    d.mass_flow_tps *= air_share;
                    d.thrust_kn *= air_share;
                }
            }
            let mut active = Vec::new();
            let mut requests = Vec::new();
            for demand in demands {
                let Some(mix) = &self.engine_mixture[demand.part] else {
                    continue;
                };
                let unit_mass = self.net.mixture_unit_mass_t(mix);
                if unit_mass <= 0.0 {
                    continue;
                }
                requests.push(Request {
                    part: demand.part,
                    instructions: self
                        .net
                        .ingredients(mix)
                        .into_iter()
                        .map(|(resource, units)| Instruction {
                            resource,
                            units_per_s: units * demand.mass_flow_tps / unit_mass,
                        })
                        .collect(),
                    priority: 0,
                });
                active.push(demand);
            }
            let before = self.net.mass_t();
            let fractions = self.net.process(&requests, dt);
            out.burned_t = (before - self.net.mass_t()).max(0.0);
            let mut pushes: Vec<(usize, f64)> = Vec::new();
            for (demand, fraction) in active.iter().zip(fractions) {
                let fraction = fraction.clamp(0.0, 1.0);
                let share = if demand.air_units_per_s > 0.0 {
                    air -= demand.air_units_per_s * dt * air_share * fraction;
                    air_share * fraction
                } else {
                    fraction
                };
                // starved: less than its ignition threshold of the mixture it asked for arrives (intake air
                // and fuel together), PartComponentModule_Engine.CheckDeprived; a flamed-out rocket fed
                // again lights (UnFlameout) and pushes from the next tick
                let threshold = self.engine_modes[demand.part]
                    .get(self.engine_mode[demand.part])
                    .map_or(0.0, |m| m.ignition_threshold);
                if share < threshold {
                    starved.push(demand.part);
                    continue;
                }
                if self.engine_flameout[demand.part] {
                    self.engine_flameout[demand.part] = false;
                    continue;
                }
                pushes.push((demand.part, demand.thrust_kn * fraction));
            }
            for (i, &h) in held.iter().enumerate() {
                if h > 0.0 {
                    pushes.push((i, h));
                }
            }
            let running = p.throttle > 0.0;
            for i in starved {
                self.engine_flameout[i] = true;
                self.engine_now[i] = 0.0;
                self.engine_spool[i] = 0.0;
                self.auto_switch_mode(i, running);
            }
            let bent = self.rigid.bend_mapper();
            for (part, thrust) in pushes {
                delivered[part] = thrust;
                out.thrust_kn += thrust;
                for mut force in self.engine_forces(part, thrust) {
                    // A bent joint turns the engine, and its thrust with it.
                    if let Some(bend) = &bent {
                        (force.force_kn, force.offset_m) =
                            bend(force.part, force.force_kn, force.offset_m);
                    }
                    out.force_kn = out.force_kn + force.force_kn;
                    out.torque_knm = out.torque_knm
                        + (self.rigid.rest_position(force.part) + force.offset_m
                            - out.mass.centre_m)
                            .cross(force.force_kn);
                    self.resolved_nozzle_forces.push(force);
                }
            }
        }
        self.intake_air = air.clamp(0.0, capacity);
        self.engine_thrust_last.clone_from(&delivered);
        self.resolved_engine_thrust = Some(delivered);
        out
    }

    /// Build bounded channels from attached, powered actuators and this step's delivered thrust.
    pub fn configure_actuators(
        &mut self,
        p: &Powered,
        env: crate::flight::EngineEnvironment,
        propulsion: &mut crate::flight::Propulsion,
    ) {
        self.last_rcs_pressure_atm = env.pressure_atm;
        self.rcs_nozzles.clear();
        use crate::actuators::Actuator;
        let mut channels = Vec::new();
        let centre = propulsion.mass.centre_m;
        // KSP2 sets each part's PhysX angular drag to angularDrag x dynamic pressure (atm) x
        // AngularDragMultiplier (`RigidbodyBehavior`); PhysX damps each body's own spin by it, so the craft
        // loses angular momentum at that rate times each part's own inertia, not its lever about the centre
        let q_atm = 0.5 * env.density * env.airspeed.length_squared() / 101_325.0;
        let mut damped = crate::dynamics::Inertia::default();
        if q_atm > 0.0 {
            for (i, mass) in self.part_masses().into_iter().enumerate() {
                if !self.rigid.present[i] || !self.net.present[i] || self.angular_drag[i] <= 0.0 {
                    continue;
                }
                let axes = self.part_axes(i);
                let tensor = self.geometry[i].inertia_per_t.unwrap_or_else(|| {
                    let size = self.rigid.sizes_m[i];
                    [
                        DVec3::new((size.y * size.y + size.z * size.z) / 12., 0., 0.),
                        DVec3::new(0., (size.x * size.x + size.z * size.z) / 12., 0.),
                        DVec3::new(0., 0., (size.x * size.x + size.y * size.y) / 12.),
                    ]
                });
                let factor =
                    self.rigid
                        .inertia_factor(i, self.geometry[i].inertia_mode, mass.max(0.001));
                let rate = self.angular_drag[i] * q_atm * ANGULAR_DRAG_MULTIPLIER;
                damped.add_tensor(
                    mass * rate,
                    tensor.map(|v| v * factor),
                    [axes[0], axes[1], -axes[2]],
                    DVec3::ZERO,
                );
            }
        }
        propulsion.angular_damping = damped;
        if self.geometry.iter().any(|g| g.inertia_mode == 2) {
            let mut own = crate::dynamics::Inertia::default();
            let mut controller = crate::dynamics::Inertia::default();
            for (i, mass) in self.part_masses().into_iter().enumerate() {
                if !self.rigid.present[i] || !self.net.present[i] {
                    continue;
                }
                let axes = self.part_axes(i);
                let mut tensor = self.geometry[i].inertia_per_t.unwrap_or_else(|| {
                    let size = self.rigid.sizes_m[i];
                    [
                        DVec3::new((size.y * size.y + size.z * size.z) / 12., 0., 0.),
                        DVec3::new(0., (size.x * size.x + size.z * size.z) / 12., 0.),
                        DVec3::new(0., 0., (size.x * size.x + size.y * size.y) / 12.),
                    ]
                });
                let factor =
                    self.rigid
                        .inertia_factor(i, self.geometry[i].inertia_mode, mass.max(0.001));
                tensor = tensor.map(|v| v * factor);
                own.add_tensor(mass, tensor, [axes[0], axes[1], -axes[2]], DVec3::ZERO);
                controller.add_tensor(
                    mass,
                    tensor,
                    [axes[0], axes[1], -axes[2]],
                    self.rigid.rest_position(i) - centre,
                );
            }
            propulsion.gyroscopic_compensation = own;
            propulsion.controller_inertia = Some(controller);
        }

        for i in (0..self.rigid.len()).filter(|&i| self.rigid.present[i]) {
            let axes = self.part_axes(i);
            let cfg = p.part_control(i);
            let power_scale = if self.electric[i].wheel_acceptance_threshold.is_some() {
                1.0 // Reference potential torque is independent of the last power readout.
            } else {
                p.wheel_scale.clamp(0.0, 1.0)
            };
            let caps = self.wheel_axes_knm[i]
                * power_scale
                * cfg.wheel_authority
                * f64::from(cfg.wheel_enabled);
            let queued = if self.electric[i].wheel_acceptance_threshold.is_some() {
                aero::rotate_inverse(p.control_rotation, self.wheel_queued_torque[i])
            } else {
                DVec3::ZERO
            };
            let caps = DVec3::new(
                caps.x.max(queued.x.abs()),
                caps.y.max(queued.y.abs()),
                caps.z.max(queued.z.abs()),
            );
            for (j, cap) in [caps.x, caps.y, caps.z].into_iter().enumerate() {
                if cap > 0.0 {
                    channels.push(Actuator {
                        kind: crate::actuators::Kind::Other,
                        part: i,
                        // Module_ReactionWheel applies torque in the vessel control frame,
                        // regardless of the mounted part's orientation.
                        torque_knm: aero::rotate(
                            p.control_rotation,
                            [
                                DVec3::new(1., 0., 0.),
                                DVec3::new(0., 1., 0.),
                                DVec3::new(0., 0., 1.),
                            ][j],
                        ) * cap,
                        force_kn: DVec3::ZERO,
                        offset_m: DVec3::ZERO,
                        group: i * 8 + j,
                        axial: None,
                    });
                }
            }
            let r = self.rigid.rest_position(i) - centre;
            let thrust = self
                .resolved_engine_thrust
                .as_ref()
                .map(|t| t[i])
                .unwrap_or(0.0);
            let base = self.engine_forces(i, thrust);
            let axial = base.iter().fold(DVec3::ZERO, |v, f| v + f.force_kn);
            let weight: f64 = base.iter().map(|f| f.force_kn.length()).sum();
            let offset = if weight > 0.0 {
                base.iter()
                    .fold(DVec3::ZERO, |v, f| v + f.offset_m * f.force_kn.length())
                    * (1.0 / weight)
            } else {
                DVec3::ZERO
            };
            let lever = r + offset;
            let side = axial.length()
                * (self.gimbal_range_rad[i] * cfg.gimbal_limiter).sin()
                * f64::from(cfg.gimbal_enabled);
            let normal = if axial.length_squared() > 0.0 {
                axial.normalized()
            } else {
                axes[1]
            };
            let tangent = axes[0] - normal * axes[0].dot(normal);
            let tangent = if tangent.length_squared() > 1e-12 {
                tangent.normalized()
            } else {
                axes[2]
            };
            for axis in [tangent, normal.cross(tangent)] {
                if side > 0.0 {
                    let force = axis * side;
                    channels.push(Actuator {
                        kind: crate::actuators::Kind::Other,
                        part: i,
                        torque_knm: lever.cross(force),
                        force_kn: force,
                        offset_m: offset,
                        group: i * 8 + 3,
                        axial: Some((axial, lever)),
                    });
                }
            }
            // Old catalogs without nozzle transforms retain the mounted force fallback.
            if p.groups.rcs && cfg.rcs_enabled {
                if let Some(rcs) = self.rcs_defs[i].as_ref().filter(|_| self.rcs_fed(i)) {
                    let isp_scale = if rcs.isp_curve.evaluate(0.0) > 0.0 {
                        rcs.isp_curve.evaluate(env.pressure_atm) / rcs.isp_curve.evaluate(0.0)
                    } else {
                        0.0
                    };
                    if !self.geometry[i].rcs.is_empty() || !rcs.thrusters.is_empty() {
                        let points: Vec<_> = if self.geometry[i].rcs.is_empty() {
                            rcs.thrusters
                                .iter()
                                .map(|p| (p.position_m, p.direction, 1.0))
                                .collect()
                        } else {
                            self.geometry[i]
                                .rcs
                                .iter()
                                .map(|p| (p.position_m, p.direction, p.weight))
                                .collect()
                        };
                        for (position, direction, weight) in points {
                            let force =
                                crate::rigid::to_vessel(aero::rotate(self.part_rot[i], direction))
                                    * (rcs.limited_thrust_kn()
                                        * isp_scale.max(0.0)
                                        * cfg.rcs_limiter
                                        * weight);
                            let offset =
                                crate::rigid::to_vessel(aero::rotate(self.part_rot[i], position));
                            let precision = crate::actuators::rcs_precision_factor(
                                if force.length_squared() > 1e-16 {
                                    force.normalized()
                                } else {
                                    DVec3::ZERO
                                },
                                r + offset,
                                p.rcs.precision,
                                self.geometry[i].rcs_tuning.use_lever,
                            );
                            let force = force * precision;
                            channels.push(Actuator {
                                kind: crate::actuators::Kind::RcsNozzle,
                                part: i,
                                torque_knm: (r + offset).cross(force),
                                force_kn: force,
                                offset_m: offset,
                                group: self.rigid.len() * 8 + channels.len(),
                                axial: None,
                            });
                        }
                    } else {
                        for axis in axes {
                            let force = axis
                                * (rcs.limited_thrust_kn() * isp_scale.max(0.0) * cfg.rcs_limiter);
                            channels.push(Actuator {
                                kind: crate::actuators::Kind::RcsMount,
                                part: i,
                                torque_knm: r.cross(force),
                                force_kn: force,
                                offset_m: DVec3::ZERO,
                                group: i * 8 + 4,
                                axial: None,
                            });
                        }
                    }
                }
            }
            let (range, share) = self.ctrl[i];
            if let Some((l, curves)) = &self.lift_defs[i] {
                if range > 0.0 && share > 0.0 && self.lifting_surface_active(i) {
                    let (speed, mach) = self
                        .last_airflow
                        .map(|flow| {
                            let speed = self.part_air_velocity(i, flow, centre).length();
                            (speed, flow.mach(speed))
                        })
                        .unwrap_or((self.last_air_speed_mps, env.mach));
                    let q = 0.5 * env.density * speed.powi(2);
                    let cap = (q
                        * aero::settings().lift_multiplier
                        * self.control_lift_coeff(i)
                        * curves.lift.evaluate((range * cfg.surface_authority).sin())
                        * curves.lift_mach.evaluate(mach))
                    .max(0.0);
                    let axis = aero::rotate(
                        self.part_rot[i],
                        self.geometry[i]
                            .surface
                            .as_ref()
                            .map(|g| self.surface_normal(i, g))
                            .unwrap_or(l.axis),
                    );
                    let force = DVec3::new(axis.x, axis.y, -axis.z) * cap;
                    let offset = self.control_offset(i);
                    let at = self.rigid.rest_position(i) + offset;
                    channels.push(Actuator {
                        kind: crate::actuators::Kind::Other,
                        part: i,
                        torque_knm: (at - centre).cross(force),
                        force_kn: force,
                        offset_m: offset,
                        group: i * 8 + 5,
                        axial: None,
                    });
                }
            }
        }
        if !p.controlled {
            channels.clear();
        }
        // Module_ReactionWheel.GetPotentialTorque excludes ManualOnly wheels but
        // advertises rated torque independently of ToggleTorque/WheelAuthority.
        // Preserve other providers' current model until their source parity is measured.
        propulsion.controller_authority = self
            .electric
            .iter()
            .any(|e| e.wheel_acceptance_threshold.is_some())
            .then(|| {
                channels.iter().fold(DVec3::ZERO, |sum, a| {
                    if a.force_kn.length_squared() == 0.0
                        && a.axial.is_none()
                        && self.electric[a.part].wheel_acceptance_threshold.is_some()
                    {
                        return sum;
                    }
                    let v = aero::rotate_inverse(p.control_rotation, a.torque_knm);
                    sum + DVec3::new(v.x.abs(), v.y.abs(), v.z.abs())
                }) + if p.controlled {
                    (0..self.rigid.len())
                        .filter(|&i| {
                            self.rigid.present[i]
                                && self.electric[i].wheel_acceptance_threshold.is_some()
                                && p.part_control(i).wheel_mode != 1
                        })
                        .fold(DVec3::ZERO, |sum, i| sum + self.wheel_axes_knm[i])
                } else {
                    DVec3::ZERO
                }
            });
        self.resolved_actuators = Some(channels.clone());
        propulsion.actuators = Some(channels);
        propulsion.rcs_controls = self
            .rcs_defs
            .iter()
            .map(|r| r.as_ref().map(|r| r.controls))
            .collect();
    }

    /// Whether an engine can reach every ingredient of its mixture.
    fn fed(&self, engine: usize) -> bool {
        let Some(mix) = &self.engine_mixture[engine] else {
            return false;
        };
        let ing = self.net.ingredients(mix);
        !ing.is_empty()
            && ing
                .iter()
                .all(|&(r, _)| self.net.available(engine, r) > 1e-9)
    }

    /// Every resource aboard: (resource id, units stored, units of capacity), in the flow graph's order.
    pub fn resource_totals(&self) -> Vec<(String, f64, f64)> {
        self.totals(|t| self.net.present[self.net.tanks[t].part])
    }

    /// The same for the tanks the burning stage's engines draw from.
    pub fn stage_resource_totals(&self, stage: usize) -> Vec<(String, f64, f64)> {
        let mut reach = vec![false; self.net.tanks.len()];
        for e in self.live_engines(stage) {
            let Some(mix) = &self.engine_mixture[e] else {
                continue;
            };
            for (r, _) in self.net.ingredients(mix) {
                for t in self.net.groups(e, r).into_iter().flatten() {
                    reach[t] = true;
                }
            }
        }
        self.totals(|t| reach[t])
    }

    fn totals(&self, take: impl Fn(usize) -> bool) -> Vec<(String, f64, f64)> {
        let mut out: Vec<(String, f64, f64)> = Vec::new();
        for (t, tank) in self.net.tanks.iter().enumerate() {
            if !take(t) || tank.capacity <= 0.0 {
                continue;
            }
            let id = &self.net.resources[tank.resource];
            match out.iter_mut().find(|(n, _, _)| n == id) {
                Some(e) => {
                    e.1 += tank.stored;
                    e.2 += tank.capacity;
                }
                None => out.push((id.clone(), tank.stored, tank.capacity)),
            }
        }
        out
    }

    /// Propellant the burning stage's engines can reach, t (each tank counted once).
    pub fn reachable_propellant_t(&self, stage: usize) -> f64 {
        let mut seen = vec![false; self.net.tanks.len()];
        let mut total = 0.0;
        for e in self.live_engines(stage) {
            let Some(mix) = &self.engine_mixture[e] else {
                continue;
            };
            for (r, _) in self.net.ingredients(mix) {
                for t in self.net.groups(e, r).into_iter().flatten() {
                    if !seen[t] {
                        seen[t] = true;
                        let tank = &self.net.tanks[t];
                        total += tank.stored * self.net.unit_mass_t[tank.resource];
                    }
                }
            }
        }
        total
    }
    /// What the burning stage's engines' tanks hold when full, t (each tank counted once).
    pub fn reachable_capacity_t(&self, stage: usize) -> f64 {
        let mut seen = vec![false; self.net.tanks.len()];
        let mut total = 0.0;
        for e in self.live_engines(stage) {
            let Some(mix) = &self.engine_mixture[e] else {
                continue;
            };
            for (r, _) in self.net.ingredients(mix) {
                for t in self.net.groups(e, r).into_iter().flatten() {
                    if !seen[t] {
                        seen[t] = true;
                        let tank = &self.net.tanks[t];
                        total += tank.capacity * self.net.unit_mass_t[tank.resource];
                    }
                }
            }
        }
        total
    }

    /// How the attached parts meet the ground standing upright: (centre of mass height above the lowest
    /// point, radius of the parts it stands on, lowest crash tolerance among them).
    pub fn ground_profile(&self) -> (f64, f64, f64) {
        let (clearance, footprint, tolerance, _) = self.feet();
        (clearance, footprint, tolerance)
    }

    /// A part's box at rest (centre, half size), vessel frame, with landing gear as it is now.
    /// Part `i`'s outline for the airflow: the corners of its bounds turned with it (`part_box` is the box
    /// square to the vessel around them, a padded outline for a part mounted at an angle).
    pub fn part_corners(&self, i: usize) -> [DVec3; 8] {
        // a shroud or wall on: KSP2 outlines the weighted cube, the part and its wall together
        if let Some((_, corners)) = self.wall_on(i) {
            let at = self.rigid.rest_position(i);
            return corners.map(|k| at + k);
        }
        let corners = match (&self.extended_corners[i], self.gear_out[i]) {
            (Some(c), true) => Some(c),
            _ => self.stowed_corners[i].as_ref(),
        };
        match corners {
            Some(c) => {
                let at = self.rigid.rest_position(i);
                c.map(|k| at + k)
            }
            None => {
                let (c, h) = self.part_box(i);
                thermal::box_corners(c, h)
            }
        }
    }

    pub fn part_box(&self, i: usize) -> (DVec3, DVec3) {
        let (offset, half) = match (&self.extended_box[i], self.gear_out[i]) {
            (Some(b), true) => *b,
            _ => self.stowed_box[i],
        };
        (self.rigid.rest_position(i) + offset, half)
    }

    /// How far a folded-out leg's suspension gives under the craft at rest, m: its spring
    /// (`surface::suspension_force`) carries its share at half its travel. KSP2's legs settle under load
    /// (landingleg_1v at 0.44 m of 0.80), so a craft resting on them stands that much lower than their
    /// extended feet, down to any part that reaches the ground first (the run-1 lander rests on its
    /// engine bell, at the height it stood before the legs came out).
    pub fn rest_sag_m(&self, i: usize) -> f64 {
        match (&self.gear_defs[i], self.gear_out[i]) {
            (Some(g), true) if g.leg => 0.5 * g.suspension_m.max(0.0),
            // a wheel sits pushed in as far as KSP2's automatic spring holds it (`flight::static_sag`)
            (Some(g), true) if self.is_wheel(i) => {
                g.suspension_m.max(0.0) * crate::flight::static_sag(&self.part_ids[i])
            }
            _ => 0.0,
        }
    }

    /// A landing gear's wheel, out, whose KSP2 collider is known (`flight::wheel_collider_centre`): it meets
    /// the ground at its wheel collider (`wheel_hub`, `radius_m`), as KSP2's `WheelCollider` does, not on its
    /// part's box.
    pub fn is_wheel(&self, i: usize) -> bool {
        self.gear_out[i]
            && crate::flight::wheel_collider_centre(&self.part_ids[i]).is_some()
            && self.gear_defs[i]
                .as_ref()
                .is_some_and(|g| !g.leg && g.radius_m > 0.0)
    }

    /// Where a wheel's hub hangs with its suspension let all the way out, vessel frame. KSP2's
    /// `WheelCollider` sits `center` from its `wheelCol` transform (`wheel_position`), in the part's axes,
    /// and its wheel hangs up to `suspensionDistance` below that (strike taxi -geo: `colliders.csv` centre,
    /// `taxi-geometry.csv` `wheel_centre` and `wheel_pose`).
    pub fn wheel_hub(&self, i: usize) -> DVec3 {
        let travel = self.gear_defs[i]
            .as_ref()
            .map_or(0.0, |g| g.suspension_m.max(0.0));
        let [x, y, z] = crate::flight::wheel_collider_centre(&self.part_ids[i]).unwrap_or([0.0; 3]);
        self.wheel_position(i)
            + crate::rigid::to_vessel(aero::rotate(self.part_rot[i], DVec3::new(x, y - travel, z)))
    }

    /// Part `i`'s model hull, when it has one and is not folded out.
    pub(crate) fn model_hull(&self, i: usize) -> Option<&crate::collide::ModelHull> {
        self.model_hulls.get(i)?.as_ref()
    }

    /// Every part as its box (tests built on boxes of their own size).
    #[cfg(test)]
    pub(crate) fn drop_model_hulls(&mut self) {
        self.model_hulls.iter_mut().for_each(|h| *h = None);
    }

    /// Where part `i` meets the ground, in the vessel frame: the points of its model hull (KSP2's parts meet
    /// the terrain on their colliders, so a rolled fuselage touches down on its round side and a bell on its rim,
    /// not on the corners of their boxes), or its box's corners for a part without one and for landing gear,
    /// whose wheel or foot and suspension stand on the box (`gear_defs`).
    pub fn ground_points(&self, i: usize) -> Vec<DVec3> {
        if self.is_wheel(i) {
            // the wheel's rim: points round a sphere of its radius about its hub, hanging free
            let c = self.wheel_hub(i);
            // a rover wheel's tyre has no collider of its own: KSP2 leaves its `col_cylinder_32` disabled, and
            // only the WheelCollider's ray touches the ground (strike gear colliders.csv). Braked onto its
            // nose, the truck tips on over its front wheels' rays (strike truck "-springs")
            if self.part_ids[i].starts_with("wheel_") {
                return Vec::new();
            }
            let r = self.gear_defs[i].as_ref().map_or(0.0, |g| g.radius_m);
            let d = r / 3f64.sqrt();
            let mut out = Vec::with_capacity(14);
            for k in 0..3 {
                for s in [-1.0, 1.0] {
                    let mut v = [0.0; 3];
                    v[k] = s * r;
                    out.push(c + DVec3::new(v[0], v[1], v[2]));
                }
            }
            for k in 0..8 {
                out.push(
                    c + DVec3::new(
                        if k & 1 == 0 { -d } else { d },
                        if k & 2 == 0 { -d } else { d },
                        if k & 4 == 0 { -d } else { d },
                    ),
                );
            }
            return out;
        }
        if self.gear_defs[i].is_none() {
            if let Some(h) = self.model_hull(i) {
                return h.points_at(self.rigid.rest_position(i));
            }
        }
        let (c, h) = self.part_box(i);
        (0..8)
            .map(|k| {
                c + DVec3::new(
                    if k & 1 == 0 { -h.x } else { h.x },
                    if k & 2 == 0 { -h.y } else { h.y },
                    if k & 4 == 0 { -h.z } else { h.z },
                )
            })
            .collect()
    }

    /// A stack part's hull between its stack nodes (`None`: the part is its box).
    pub fn hull_taper(&self, i: usize) -> Option<Taper> {
        self.hull_taper[i]
    }

    /// The RCS thrusters still attached: thrust, turning torque (each thruster at its distance from the
    /// centre of mass) and Isp.
    fn sync_rcs(&self, p: &mut Powered) {
        let c = self.rigid.rest_centre();
        let (mut thrust, mut torque) = (0.0, 0.0);
        let mut isp = (0.0, 0.0);
        for i in (0..self.rigid.len()).filter(|&i| self.rigid.present[i]) {
            if let Some(r) = &self.rcs_defs[i] {
                thrust += r.limited_thrust_kn() * r.thrusters.len().max(1) as f64;
                torque += r.limited_thrust_kn() * (self.rigid.rest_position(i) - c).length();
                if isp.0 == 0.0 {
                    isp = (r.isp_curve.evaluate(0.0), r.isp_curve.evaluate(1.0));
                }
            }
        }
        p.rcs.thrust_kn = thrust;
        p.rcs.torque_knm = torque;
        p.rcs.isp_vac_s = isp.0;
        p.rcs.isp_asl_s = isp.1;
    }

    fn rcs_fed(&self, part: usize) -> bool {
        self.rcs_defs[part].as_ref().is_some_and(|r| {
            r.isp_curve.evaluate(0.0) > 0.0
                && r.limited_thrust_kn() > 0.0
                && (!self.shielded[part] || r.shielded_can_activate)
                && self.net.mixture_unit_mass_t(&r.propellant) > 0.0
                && self
                    .net
                    .ingredients(&r.propellant)
                    .iter()
                    .all(|&(resource, units)| {
                        units <= 0.0 || self.net.available(part, resource) > 1e-9
                    })
        })
    }

    fn resolves_nozzle_rcs(&self, actuator: &crate::actuators::Actuator) -> bool {
        actuator.kind == crate::actuators::Kind::RcsNozzle
            && (!self.geometry[actuator.part].rcs.is_empty()
                || self.rcs_defs[actuator.part]
                    .as_ref()
                    .is_some_and(|r| r.request_minimum.is_some()))
    }

    /// Each mount pays for its combined translation/rotation vector once, before motion.
    fn resolve_rcs_fuel(
        &mut self,
        p: &mut Powered,
        propulsion: &mut crate::flight::Propulsion,
        allocation: &mut crate::actuators::Allocation,
        dt: f64,
    ) {
        p.rcs.usage = 0.0;
        p.rcs.powered = 0.0;
        if propulsion
            .actuators
            .as_ref()
            .is_some_and(|a| a.iter().any(|a| self.resolves_nozzle_rcs(a)))
        {
            self.resolve_nozzle_rcs(p, propulsion, allocation, dt);
        }
        let nozzle_usage = p.rcs.usage;
        let nozzle_powered = p.rcs.powered;
        let channels = propulsion.actuators.as_ref().expect("configured actuators");
        let mut effort = vec![0.0; self.rigid.len()];
        for (a, input) in channels.iter().zip(&allocation.inputs) {
            if a.kind.is_rcs() && !self.resolves_nozzle_rcs(a) {
                effort[a.part] += if a.kind == crate::actuators::Kind::RcsNozzle {
                    *input
                } else {
                    input * input
                };
            }
        }
        let mut parts = Vec::new();
        let mut requests = Vec::new();
        let mut minimums = Vec::new();
        let mut demand = 0.0;
        for (i, norm) in effort.iter_mut().enumerate() {
            if self.rcs_defs[i]
                .as_ref()
                .is_some_and(|r| r.thrusters.is_empty())
            {
                *norm = norm.sqrt().min(1.0);
            }
            if !self.rigid.present[i] || *norm <= 0.0 {
                continue;
            }
            let r = self.rcs_defs[i].as_ref().expect("RCS channel definition");
            let unit_mass = self.net.mixture_unit_mass_t(&r.propellant);
            let flow = r.limited_thrust_kn() * *norm / (r.isp_curve.evaluate(0.0) * ose_data::G0);
            parts.push(i);
            minimums.push(r.request_minimum.unwrap_or(0.0));
            demand += r.limited_thrust_kn() * *norm;
            requests.push(Request {
                part: i,
                instructions: self
                    .net
                    .ingredients(&r.propellant)
                    .into_iter()
                    .map(|(resource, units)| Instruction {
                        resource,
                        units_per_s: units * flow / unit_mass,
                    })
                    .collect(),
                priority: 6,
            });
        }
        let before = self.net.mass_t();
        let mut delivered = vec![0.0; self.rigid.len()];
        let mut supplied = 0.0;
        for (i, fraction) in parts
            .into_iter()
            .zip(self.net.process_with_minimums(&requests, &minimums, dt))
        {
            delivered[i] = fraction;
            supplied +=
                self.rcs_defs[i].as_ref().unwrap().limited_thrust_kn() * effort[i] * fraction;
        }
        propulsion.burned_t += (before - self.net.mass_t()).max(0.0);
        p.rcs.powered = if demand > 0.0 {
            supplied / demand
        } else {
            nozzle_powered
        };
        p.rcs.usage = if p.rcs.thrust_kn > 0.0 {
            supplied / p.rcs.thrust_kn
        } else {
            nozzle_usage
        };
        for (a, input) in channels.iter().zip(&mut allocation.inputs) {
            if a.kind.is_rcs() && !self.resolves_nozzle_rcs(a) {
                let old = *input;
                *input *= delivered[a.part];
                allocation.force_kn = allocation.force_kn + a.force_kn * (*input - old);
                allocation.torque_knm = allocation.torque_knm + a.torque_knm * (*input - old);
            }
        }
    }

    /// The wheels out under the craft, its drive direction and wheelbase, into the flight state's `drive`.
    fn sync_drive(&self, p: &mut Powered) {
        // Old saves can retain an empty craft after its last part was detached/recovered.
        // Such a vessel has no root transform or wheel drive.
        let Some(root_rotation) = self.part_rot.get(self.root).copied() else {
            p.drive = Default::default();
            return;
        };
        let wheels: Vec<usize> = (0..self.rigid.len())
            .filter(|&i| {
                self.rigid.present[i]
                    && self.gear_out[i]
                    && self.gear_defs[i]
                        .as_ref()
                        .is_some_and(|g| !g.leg && g.radius_m > 0.0)
            })
            .collect();
        // the root part points the way it drives (a probe core's up), laid flat; craft +Z otherwise
        let up = aero::rotate(root_rotation, DVec3::new(0.0, 1.0, 0.0));
        let flat = (up.x * up.x + up.z * up.z).sqrt();
        p.drive.forward = if flat > 0.3 {
            [up.x / flat, up.z / flat]
        } else {
            [0.0, 1.0]
        };
        let mass = self.mass_properties();
        // wheel places from the centre of mass, along that direction and to its right (positions in
        // craft axes: vessel z is craft -Z; craft +X lies to the left of the drive direction on the
        // ground); a level craft drives along its nose with its belly down
        let [f0, f1] = p.drive.forward;
        let level = self.level;
        let place = |r: DVec3| -> [f64; 2] {
            if level {
                // a level craft's belly is craft +Z, toward the ground, so its craft +X is to its left
                [r.y, -r.x]
            } else {
                [r.x * f0 - r.z * f1, r.x * f1 + r.z * f0]
            }
        };
        let previous = std::mem::take(&mut p.drive.wheels);
        let carry = previous.len() == wheels.len();
        p.drive.wheels = wheels
            .iter()
            .enumerate()
            .map(|(k, &i)| {
                let g = self.gear_defs[i].as_ref().expect("gear");
                let cfg = p.part_control(i);
                crate::flight::DriveWheel {
                    radius_m: g.radius_m,
                    torque_knm: g.motor.as_ref().map(|m| m.torque_curve.clone()),
                    ec_per_s: g.motor.as_ref().map(|m| m.ec_per_s).unwrap_or(0.0),
                    brake_knm: g.brake_torque_knm,
                    steers: g.steerable && cfg.wheel_steering,
                    steer_invert: cfg.wheel_steer_invert,
                    steer_manual: cfg.wheel_steer_manual,
                    motor_off: !cfg.wheel_motor,
                    motor_invert: cfg.wheel_motor_invert,
                    drive_limit: (!cfg.wheel_auto_torque).then_some(cfg.wheel_drive_limiter),
                    brake_share: (cfg.wheel_brake != 1.0).then_some(cfg.wheel_brake),
                    at_m: place(self.wheel_position(i) - mass.centre_m),
                    sag_m: g.suspension_m.max(0.0) * crate::flight::static_sag(&self.part_ids[i]),
                    dynamics: {
                        let mut d = g.dynamics.clone();
                        if let Some(t) = cfg.wheel_traction {
                            d.traction_control = t;
                        }
                        d
                    },
                    state: if carry {
                        previous[k].state.clone()
                    } else {
                        Default::default()
                    },
                }
            })
            .collect();
        // turning about the vertical: a standing craft's Y, a level craft's Z; a level craft pitches about
        // its X (the wing span)
        p.drive.yaw_inertia_tm2 = if level {
            mass.inertia.z.z
        } else {
            mass.inertia.y.y
        };
        p.drive.pitch_inertia_tm2 = mass.inertia.x.x;
        // the centre of mass over the contact patches: along a level craft's Z (its belly), a standing
        // craft's Y, plus the wheels' radius
        let heights: Vec<f64> = wheels
            .iter()
            .map(|&i| {
                let r = self.wheel_position(i) - mass.centre_m;
                let below = if level { r.z } else { r.y };
                below.abs() + self.gear_defs[i].as_ref().map_or(0.0, |g| g.radius_m)
            })
            .collect();
        p.drive.cg_height_m = if heights.is_empty() {
            0.0
        } else {
            heights.iter().sum::<f64>() / heights.len() as f64
        };
        if level {
            let (rest, top) = self.level_pitch_limits(&wheels, mass.centre_m);
            if !carry {
                // set down where it rests
                p.drive.pitch_rad = rest;
                p.drive.pitch_rate_rad_s = 0.0;
            }
            p.drive.rest_pitch_rad = rest;
            p.drive.max_pitch_rad = top;
        }
        let along: Vec<f64> = p.drive.wheels.iter().map(|w| w.at_m[0]).collect();
        let spread = along.iter().cloned().fold(f64::MIN, f64::max)
            - along.iter().cloned().fold(f64::MAX, f64::min);
        p.drive.wheelbase_m = if spread.is_finite() {
            spread.max(0.5)
        } else {
            1.0
        };
    }

    /// Where part `i`'s wheel rolls, vessel frame: its model's `wheelCol` (`assets/own/wheel-colliders.json`,
    /// `tools/export_wheel_colliders.py`), the transform KSP2's WheelCollider sits on, or the part's origin for a
    /// part without one. The Mk1 main gear holds its wheel 0.52 m forward of where it is attached, which puts
    /// KSP2's jet on its mains with 11.3 kN on the nose wheel (strike taxi -geo).
    pub fn wheel_position(&self, i: usize) -> DVec3 {
        static WHEELS: std::sync::OnceLock<std::collections::HashMap<String, [f64; 3]>> =
            std::sync::OnceLock::new();
        let wheels = WHEELS.get_or_init(|| {
            serde_json::from_str(include_str!("../../../assets/own/wheel-colliders.json"))
                .expect("wheel colliders")
        });
        let origin = self.rigid.rest_position(i);
        match wheels.get(&self.part_ids[i]) {
            Some(&[x, y, z]) => {
                origin
                    + crate::rigid::to_vessel(aero::rotate(self.part_rot[i], DVec3::new(x, y, z)))
            }
            None => origin,
        }
    }

    /// A level craft's (nose +Y, belly +Z) pitch where it rests on its gear and the most it can rotate nose up
    /// on its main gear, rad (`flight::Drive`). It rests where its centre of mass sits lowest over its
    /// ground points (every wheel at its resting sag), as KSP2's craft settles onto its nose and main legs;
    /// it rotates until a part that is not gear comes down to the gear behind its centre of mass with
    /// those legs fully compressed (KSP2 strike tail run 6: Stock04_Jet's engine scraped at 18.0°).
    fn level_pitch_limits(&self, wheels: &[usize], centre: DVec3) -> (f64, f64) {
        let present: Vec<usize> = (0..self.rigid.len())
            .filter(|&i| self.rigid.present[i])
            .collect();
        if wheels.is_empty() {
            return (0.0, crate::flight::MAX_ROTATE_RAD);
        }
        let points: Vec<(usize, Vec<DVec3>)> = present
            .iter()
            .map(|&i| {
                (
                    i,
                    self.ground_points(i)
                        .into_iter()
                        .map(|q| q - centre)
                        .collect(),
                )
            })
            .collect();
        // nose up by `t`, how far below the centre of mass point `q` lies
        let below = |q: DVec3, t: f64| q.z * t.cos() - q.y * t.sin();
        let deepest = |qs: &[DVec3], t: f64, lift: f64| {
            qs.iter()
                .map(|&q| below(q, t))
                .fold(f64::NEG_INFINITY, f64::max)
                - lift
        };
        let step = 0.0005;
        let angle = |k: i32| k as f64 * step;
        let rest = (-700..=700)
            .map(angle)
            .map(|t| {
                let h = points
                    .iter()
                    .map(|(i, qs)| deepest(qs, t, self.rest_sag_m(*i)))
                    .fold(f64::NEG_INFINITY, f64::max);
                (t, h)
            })
            .fold(
                (0.0, f64::INFINITY),
                |a, b| if b.1 < a.1 - 1e-9 { b } else { a },
            )
            .0;
        // the gear it rotates on: behind the centre of mass
        let mains: Vec<&(usize, Vec<DVec3>)> = points
            .iter()
            .filter(|(i, _)| wheels.contains(i) && self.rigid.rest_position(*i).y < centre.y)
            .collect();
        if mains.is_empty() {
            return (rest, crate::flight::MAX_ROTATE_RAD.max(rest));
        }
        let top = (0..=2400)
            .map(angle)
            .filter(|&t| t > rest)
            .find(|&t| {
                let gear = mains
                    .iter()
                    .map(|(i, qs)| {
                        // a wheel pivots on its rim pushed in as at rest; a gear box fully compressed
                        let travel = if self.is_wheel(*i) {
                            self.rest_sag_m(*i)
                        } else {
                            self.gear_defs[*i]
                                .as_ref()
                                .map_or(0.0, |g| g.suspension_m.max(0.0))
                        };
                        deepest(qs, t, travel)
                    })
                    .fold(f64::NEG_INFINITY, f64::max);
                points
                    .iter()
                    .filter(|(i, _)| self.gear_defs[*i].is_none())
                    .any(|(_, qs)| deepest(qs, t, 0.0) >= gear)
            })
            .unwrap_or(1.2);
        (rest, top)
    }

    /// Whether it carries a drill (a converter that `harvests`).
    pub fn harvests(&self) -> bool {
        (0..self.rigid.len()).any(|i| {
            self.rigid.present[i] && self.converter_defs[i].as_ref().is_some_and(|c| c.harvests)
        })
    }

    /// Switch the resource converters (fuel cells, reactors) on or off; returns how many changed.
    pub fn set_converters(&mut self, on: bool) -> usize {
        let mut changed = 0;
        for i in 0..self.converter_on.len() {
            if self.converter_defs[i].is_some()
                && self.rigid.present[i]
                && self.converter_on[i] != on
            {
                self.converter_on[i] = on;
                changed += 1;
            }
        }
        changed
    }

    /// Fold the landing gear out (or in); returns how many changed.
    pub fn deploy_gear(&mut self, out: bool) -> usize {
        let mut changed = 0;
        for i in 0..self.gear_out.len() {
            let foldable = self.gear_defs[i].as_ref().is_some_and(|g| g.retractable);
            if foldable && self.rigid.present[i] && self.gear_out[i] != out {
                self.gear_out[i] = out;
                changed += 1;
            }
        }
        changed
    }

    /// `ground_profile` and the parts that touch the ground first.
    /// How far above its lowest point a part's model still stands on the ground, m (our own figure).
    const FOOT_BAND_M: f64 = 0.05;

    fn feet(&self) -> (f64, f64, f64, Vec<usize>) {
        self.feet_along(self.up_axis())
    }

    /// `feet` with "up" along `u` (vessel frame): the parts first in line when the blow comes from -`u`.
    fn feet_along(&self, u: DVec3) -> (f64, f64, f64, Vec<usize>) {
        let present: Vec<usize> = (0..self.rigid.len())
            .filter(|&i| self.rigid.present[i])
            .collect();
        if present.is_empty() {
            return (0.0, 0.0, 0.0, Vec::new());
        }
        let c = self.rigid.rest_centre();
        let bottom = |i: usize| {
            let (centre, half) = self.part_box(i);
            centre.dot(u) - (half.x * u.x.abs() + half.y * u.y.abs() + half.z * u.z.abs())
        };
        let lowest = present
            .iter()
            .map(|&i| bottom(i))
            .fold(f64::INFINITY, f64::min);
        // at rest the legs give under the craft; a blow still lands on their extended feet
        let resting = present
            .iter()
            .map(|&i| bottom(i) + self.rest_sag_m(i))
            .fold(f64::INFINITY, f64::min);
        // the parts within half a metre of the lowest point carry it
        let feet: Vec<usize> = present
            .iter()
            .copied()
            .filter(|&i| bottom(i) < lowest + 0.5)
            .collect();
        let footprint = feet
            .iter()
            .map(|&i| {
                // a part with a model stands on the rim of its model, not on its box (KSP2's colliders: the
                // Swivel's bell is 0.76 m across where its box is 1.25 m, so a tall stack on it falls over
                // on a gentler slope)
                if let Some(h) = self.model_hull(i) {
                    let pts = h.points_at(self.rigid.rest_position(i));
                    let low = pts.iter().map(|q| q.dot(u)).fold(f64::INFINITY, f64::min);
                    return pts
                        .iter()
                        .filter(|q| q.dot(u) < low + Self::FOOT_BAND_M)
                        .map(|q| {
                            let p = *q - c;
                            (p - u * p.dot(u)).length()
                        })
                        .fold(0.0, f64::max);
                }
                let (centre, half) = self.part_box(i);
                let p = centre - c;
                let across = p - u * p.dot(u);
                let spread = if self.level {
                    half.x.max(half.y)
                } else {
                    half.x.max(half.z)
                };
                across.length() + spread
            })
            .fold(0.0, f64::max);
        // the impact lands on the parts that touch first (within 15 cm of the lowest point)
        let contact: Vec<usize> = feet
            .iter()
            .copied()
            .filter(|&i| bottom(i) < lowest + 0.15)
            .collect();
        let tolerance = contact
            .iter()
            .map(|&i| self.crash_tolerance[i])
            .filter(|t| *t > 0.0)
            .fold(f64::INFINITY, f64::min);
        (
            (c.dot(u) - resting).max(0.0),
            footprint,
            if tolerance.is_finite() {
                tolerance
            } else {
                0.0
            },
            contact,
        )
    }

    /// Uncover the faces whose neighbour has gone (`Module_Drag.OnPartDetached` / `OnPartDestroyed` recompute
    /// `SetExposedArea`): a capsule whose decoupler has dropped meets the air with its whole base.
    fn update_exposed_faces(&mut self) {
        if self.rigid.present == self.faces_for_parts {
            return;
        }
        self.faces_for_parts.clone_from(&self.rigid.present);
        for i in 0..self.faces.len() {
            let Some(mut f) = self.base_faces[i] else {
                continue;
            };
            for cover in &self.face_covers[i] {
                if cover.attached(&self.rigid.present) {
                    f.cover(cover.direction, cover.area);
                }
            }
            self.faces[i] = Some(f);
        }
    }

    /// Up on the ground in vessel axes: +Y standing, -Z with the craft lying level.
    fn up_axis(&self) -> DVec3 {
        if self.level {
            DVec3::new(0.0, 0.0, -1.0)
        } else {
            DVec3::new(0.0, 1.0, 0.0)
        }
    }

    /// Bring a flight state in line with the structure: trimmed to its stage, mass from what the tanks hold,
    /// propellant the engines can reach, thrust from the engines that are attached and fed.
    pub fn sync(&mut self, p: &mut Powered) {
        // a lit craft has fired its first stage (also one restored from a save)
        if self.first_stage_pending && p.ignited {
            self.first_stage_pending = false;
            self.trim_to(p.stage);
        }
        // The craft's own settings, until the player changes them in flight.
        for (i, c) in self.craft_controls.iter_mut().enumerate() {
            if let Some(c) = c.take() {
                if !p.part_controls.iter().any(|(k, _)| *k as usize == i) {
                    p.part_controls.push((i as u16, c));
                }
            }
        }
        if self.untrimmed(p.stage) {
            self.trim_to(p.stage);
        }
        if p.control_point
            .is_some_and(|i| !self.can_control_from(i as usize))
        {
            p.control_point = None;
            p.sas.reset();
        }
        // with no part chosen to control from, the vessel is flown from its root part's control frame
        // (KSP2's default control transform); a plane laid level has its cockpit turned in the craft
        if p.control_point.is_none() && self.root < self.part_rot.len() {
            p.control_rotation = self.control_rotation(self.root);
        }
        p.ground_anchored = p.landed && self.rigid.has_launch_clamps();
        self.sync_structural_mass();
        p.mass_t = self.mass_properties().mass_t.max(0.001);
        self.update_exposed_faces();
        self.update_shielding();
        self.sync_drive(p);
        self.sync_rcs(p);
        p.jet = self
            .live_engines(p.stage)
            .into_iter()
            .find_map(|i| self.engine_jet[i].clone());
        p.intakes =
            (0..self.rigid.len()).any(|i| self.rigid.present[i] && self.intake_area_m2[i] > 0.0);
        let (clearance, footprint, tolerance) = self.ground_profile();
        p.ground_clearance_m = clearance;
        p.footprint_m = footprint;
        p.crash_tolerance_mps = tolerance;
        p.propellant_t = self.reachable_propellant_t(p.stage);
        let fed = self.fed_engines(p.stage);
        let supplied: f64 = fed.iter().map(|&i| self.engine_thrust_kn[i]).sum();
        let locked: f64 = fed
            .iter()
            .filter(|&&i| self.engine_throttle_locked[i])
            .map(|&i| self.engine_thrust_kn[i])
            .sum();
        p.locked_thrust_fraction = if supplied > 0.0 {
            locked / supplied
        } else {
            0.0
        };
        p.thrust_scale = match self.stage_engines.get(p.stage) {
            Some(all) => {
                let rated: f64 = all.iter().map(|&i| self.engine_thrust_kn[i]).sum();
                let running: f64 = self
                    .live_engines(p.stage)
                    .into_iter()
                    .filter(|&i| self.fed(i))
                    .map(|i| self.engine_thrust_kn[i])
                    .sum();
                if rated > 0.0 {
                    running / rated
                } else {
                    1.0
                }
            }
            None => 1.0,
        };
    }

    /// Independent producers run before propulsion. Engine alternators require resolved thrust instead.
    /// Turn the tracking panels toward the sun and take each panel's sun dot, as `Module_Deployable.
    /// CalculateTracking` and `Module_SolarPanel` do: a tracking panel turns about its pivot's own Y, closing
    /// `trackingSpeed` of the gap each second, until the sun sits `TrackingAlignmentOffset` round from the
    /// pivot's +Z (out of that plane it loses the cosine of the angle); a panel whose ray toward the sun meets
    /// another part of the craft is shaded (and does not turn); a fixed panel's face is its own.
    pub fn update_solar(&mut self, sun: f64, dt: f64) {
        self.solar_dot.fill(None);
        let Some(sun_dir) = self.sun_local.filter(|s| s.length_squared() > 1e-12) else {
            return;
        };
        let sun_dir = sun_dir.normalized();
        let boxes: Vec<(usize, DVec3, DVec3)> = (0..self.rigid.len())
            .filter(|&j| self.rigid.present[j])
            .map(|j| {
                let (c, h) = self.part_box(j);
                (j, c, h)
            })
            .collect();
        // Unity's Euler turn about Y: +Z toward +X
        let yaw = |v: DVec3, deg: f64| {
            let (s, c) = deg.to_radians().sin_cos();
            DVec3::new(v.x * c + v.z * s, v.y, -v.x * s + v.z * c)
        };
        for i in 0..self.rigid.len() {
            if !self.rigid.present[i] || self.electric[i].solar_output <= 0.0 {
                continue;
            }
            let Some(g) = self.geometry[i].solar.clone() else {
                continue;
            };
            let s_part = aero::rotate_inverse(self.part_rot[i], sun_dir);
            let pivot = g.pivot_rotation.filter(|_| g.tracking);
            let (face_part, origin_part, s_rest) = match pivot {
                Some(q) => {
                    let s_rest = aero::rotate_inverse(q, s_part);
                    let angle = self.solar_angle_deg[i];
                    (
                        aero::rotate(q, yaw(g.incidence, angle)),
                        g.pivot_m + aero::rotate(q, yaw(g.raycast_m, angle)),
                        Some(s_rest),
                    )
                }
                None => (g.incidence, g.raycast_m, None),
            };
            let mut dot = face_part.dot(s_part).clamp(0.0, 1.0);
            // the ray toward the sun from the raycast origin, past the panel's own part
            let mut clear = sun > 0.0;
            if clear && face_part.dot(s_part) > 0.0 {
                let to_vessel = crate::rigid::to_vessel;
                let dir = to_vessel(sun_dir);
                let origin = self.rigid.rest_position(i)
                    + to_vessel(aero::rotate(self.part_rot[i], origin_part))
                    + dir * g.raycast_offset_m;
                if boxes.iter().any(|&(j, c, h)| {
                    j != i && crate::exhaust::sweep_box(origin, dir, 0.0, c, h).is_some()
                }) {
                    clear = false;
                    dot = 0.0;
                }
            }
            let extended = !self.electric[i].solar_deployable || self.deployed[i];
            if let (Some(s_rest), true, true) = (s_rest, clear, extended) {
                // `num`: how far the pivot still has to turn, degrees
                let phi = s_rest.x.atan2(s_rest.z).to_degrees() - self.solar_angle_deg[i];
                let num = (g.alignment_offset_deg + phi + 540.0).rem_euclid(360.0) - 180.0;
                let step = (g.tracking_speed * dt).clamp(0.0, 1.0);
                // Unity Quaternion.Lerp normalizes a linear quaternion blend. Interpolating Euler
                // angles instead turns 10–36% too quickly for large tracking errors.
                let half = num.to_radians() * 0.5;
                let delta = 2.0 * (step * half.sin()).atan2(1.0 - step + step * half.cos());
                self.solar_angle_deg[i] = (self.solar_angle_deg[i] + delta.to_degrees() + 540.0)
                    .rem_euclid(360.0)
                    - 180.0;
            }
            self.solar_dot[i] = Some(dot);
        }
    }

    fn electric_producers(&mut self, sun: f64, dt: f64) {
        self.update_solar(sun, dt);
        self.solar_flow_ec_per_s.fill(0.0);
        let Some(ec) = self.net.resource("ElectricCharge") else {
            return;
        };
        let mut requests = Vec::new();
        let instruction = |units_per_s: f64| Instruction {
            resource: ec,
            units_per_s,
        };
        for i in 0..self.rigid.len() {
            if !self.rigid.present[i] {
                continue;
            }
            let e = self.electric[i];
            let mut made = 0.0;
            if e.solar_output > 0.0 && (!e.solar_deployable || self.deployed[i]) {
                self.solar_flow_ec_per_s[i] = e.solar_output * sun * self.solar_incidence(i);
                made += self.solar_flow_ec_per_s[i];
            }
            if self.engine_isp[i].is_none() {
                made += e.generator_output;
            }
            if made > 0.0 {
                requests.push(Request {
                    part: i,
                    instructions: vec![instruction(-made)],
                    priority: 10,
                });
            }
        }
        // converters that are on take their inputs and make their outputs in one go (none when the outputs
        // have no room, so a fuel cell idles on full batteries)
        let mut converting = Vec::new();
        for i in 0..self.rigid.len() {
            let Some(c) = self.converter_defs[i].as_ref() else {
                continue;
            };
            self.converter_running[i] = 0.0;
            if !self.converter_on[i] || !self.rigid.present[i] {
                continue;
            }
            // a drill makes in proportion to the ore in the ground, and nothing off it
            let yield_share = if c.harvests {
                self.ground_abundance
            } else {
                1.0
            };
            if yield_share <= 1e-6 {
                continue;
            }
            let mut instructions = Vec::new();
            let mut known = true;
            for (res, rate, sign) in c
                .inputs
                .iter()
                .map(|(r, u)| (r, u, 1.0))
                .chain(c.outputs.iter().map(|(r, u)| (r, u, -yield_share)))
            {
                match self.net.resource(res) {
                    Some(id) => instructions.push(Instruction {
                        resource: id,
                        units_per_s: sign * rate * c.conversion_rate,
                    }),
                    None => known = false,
                }
            }
            if known && !instructions.is_empty() {
                converting.push((requests.len(), i));
                requests.push(Request {
                    part: i,
                    instructions,
                    priority: 9,
                });
            }
        }
        let fractions = self.net.process(&requests, dt);
        for &(r, i) in &converting {
            self.converter_running[i] = fractions[r];
        }
    }

    /// Match the reference generator's FinalThrust / mode.maxThrust output at each engine mount.
    /// A final partial burn supplies partial charge; dry, air-starved and idle engines supply none.
    fn engine_alternators(&mut self, dt: f64) {
        let (Some(ec), Some(thrust)) = (
            self.net.resource("ElectricCharge"),
            self.resolved_engine_thrust.as_ref(),
        ) else {
            return;
        };
        let requests: Vec<_> = thrust
            .iter()
            .enumerate()
            .filter(|&(i, t)| {
                self.rigid.present[i]
                    && self.engine_thrust_kn[i] > 0.0
                    && self.electric[i].generator_output > 0.0
                    && *t > 0.0
            })
            .map(|(i, t)| Request {
                part: i,
                instructions: vec![Instruction {
                    resource: ec,
                    units_per_s: -self.electric[i].generator_output * t / self.engine_thrust_kn[i],
                }],
                priority: 10,
            })
            .collect();
        self.net.process(&requests, dt);
    }

    /// Probe cores and drive motors draw once after producers, before wheel actuation is planned.
    fn electric_consumers(&mut self, p: &mut Powered, dt: f64) {
        let Some(ec) = self.net.resource("ElectricCharge") else {
            return;
        };
        let instruction = |units_per_s| Instruction {
            resource: ec,
            units_per_s,
        };
        let mut requests = Vec::new();
        for i in 0..self.rigid.len() {
            if self.rigid.present[i] && self.electric[i].command_use > 0.0 {
                requests.push(Request {
                    part: i,
                    instructions: vec![instruction(self.electric[i].command_use)],
                    priority: 5,
                });
            }
        }
        let cores = requests.len();
        // wheel motors: KSP2's PartComponentModule_WheelMotor.CheckMotorState asks each motor for its drive input
        // times the share of its peak torque the curve gives at its rim speed (plus `idleDrain`, 0 on every stock
        // wheel) in charge units a second. It never multiplies by the part's `requiredResource.Rate`, as the
        // reaction wheels and lights do, so the stock truck's eight wheels draw at most 8/s, not 28/s.
        let motor_use: f64 = p
            .drive
            .wheels
            .iter()
            .filter_map(|w| {
                let curve = w.torque_knm.as_ref()?;
                let peak = curve.keys.iter().map(|k| k.v).fold(0.0, f64::max);
                if peak <= 0.0 {
                    return None;
                }
                let rim = (w.state.spin_rad_s * w.radius_m).abs();
                let torque = (curve.evaluate(rim).max(0.0) * 100.0).round() / 100.0;
                Some(w.state.drive.abs().min(1.0) * torque / peak)
            })
            .sum();
        let motors = (motor_use > 0.0).then(|| {
            requests.push(Request {
                part: self.root,
                instructions: vec![instruction(motor_use)],
                priority: 4,
            });
            requests.len() - 1
        });
        self.light_powered.fill(false);
        let mut lamps = Vec::new();
        if p.groups.lights {
            for i in 0..self.light_defs.len() {
                if !self.rigid.present[i] {
                    continue;
                }
                if let Some(light) = self.light_defs[i] {
                    if light.use_per_s > 0.0 {
                        lamps.push((requests.len(), i));
                        requests.push(Request {
                            part: i,
                            instructions: vec![instruction(light.use_per_s)],
                            priority: 5,
                        });
                    } else {
                        self.light_powered[i] = true;
                    }
                }
            }
        }
        let fractions = self.net.process(&requests, dt);
        for (r, i) in lamps {
            self.light_powered[i] = fractions[r] >= 0.1;
        }
        p.drive.powered = match motors {
            // a motor given half its charge or less stops (`MotorState.NotEnoughResources`)
            Some(r) if fractions[r] > 0.5 => fractions[r],
            Some(_) => 0.0,
            None => {
                if self.net.available(self.root, ec) > 1e-9 {
                    1.0
                } else {
                    0.0
                }
            }
        };
        let crewed = (0..self.rigid.len()).any(|i| self.rigid.present[i] && self.crew[i] > 0);
        p.controlled = crewed || cores == 0 || fractions[..cores].iter().any(|&f| f > 0.0);
        if !p.controlled {
            p.throttle = 0.0;
        }
    }

    /// Coast/rails services have no resolved burn and therefore cannot run an engine alternator.
    pub fn electric_services(&mut self, p: &mut Powered, sun: f64, dt: f64) {
        self.electric_producers(sun, dt);
        self.electric_consumers(p, dt);
    }

    /// Resolve propulsion and its electrical output together, retaining same-tick control and wheel power.
    pub fn powered_services(
        &mut self,
        p: &mut Powered,
        sun: f64,
        env: crate::flight::EngineEnvironment,
        dt: f64,
    ) -> crate::flight::Propulsion {
        self.electric_producers(sun, dt);
        self.sync(p);
        // An uncrewed controller may cut throttle after electrical delivery. Keep that trial's resource
        // state transactional: discarded thrust must not consume fuel or leave alternator charge behind.
        let needs_control = !(0..self.rigid.len())
            .any(|i| self.rigid.present[i] && self.crew[i] > 0)
            && (0..self.rigid.len())
                .any(|i| self.rigid.present[i] && self.electric[i].command_use > 0.0);
        let before = (needs_control && p.throttle > 0.0).then(|| self.net.tanks.clone());
        let throttle = p.throttle;
        let mut propulsion = self.propulsion(p, env, dt);
        self.engine_alternators(dt);
        self.electric_consumers(p, dt);
        if p.throttle != throttle {
            if let Some(before) = before {
                self.net.tanks = before;
                propulsion = self.propulsion(p, env, dt);
                self.engine_alternators(dt);
                self.electric_consumers(p, dt);
            }
        }
        propulsion
    }

    /// Legacy scalar-demand entry point for coast/debris services and callers without part control plans.
    pub fn electric(&mut self, p: &mut Powered, sun: f64, wheel_input: f64, dt: f64) {
        self.electric_services(p, sun, dt);
        let torques: Vec<_> = self
            .electric
            .iter()
            .map(|e| e.wheel_torque_vec_knm * wheel_input.clamp(0.0, 1.0))
            .collect();
        self.consume_wheel_charge(p, &torques, dt);
    }

    /// Electric services over a long time-warp step, for a vessel on rails or at rest. With a converter
    /// running (a drill, a fuel cell) the step is cut into pieces of up to [`WARP_SERVICE_STEP_S`] (at most
    /// [`WARP_SERVICE_PIECES`] of them), so what the panels or a reactor make in one piece is there for the
    /// converters in the next and a small battery does not throttle them.
    pub fn electric_over(&mut self, p: &mut Powered, sun: f64, dt: f64) {
        let converting =
            (0..self.converter_on.len()).any(|i| self.converter_on[i] && self.rigid.present[i]);
        let pieces = if converting {
            ((dt / WARP_SERVICE_STEP_S).ceil() as usize).clamp(1, WARP_SERVICE_PIECES)
        } else {
            1
        };
        for _ in 0..pieces {
            self.electric(p, sun, 0.0, dt / pieces as f64);
        }
    }

    /// Consume charge once at the actual wheel mounts, before applying their torque.
    fn consume_wheel_charge(&mut self, p: &mut Powered, torques: &[f64], dt: f64) -> Vec<f64> {
        let ec = self.net.resource("ElectricCharge");
        let mut requests = Vec::new();
        let mut parts = Vec::new();
        let mut minimums = Vec::new();
        let mut delivered = vec![0.0; self.rigid.len()];
        for (i, &torque) in torques.iter().enumerate() {
            if !self.rigid.present[i] {
                continue;
            }
            let cost = self.electric[i].wheel_use_per_knm;
            if cost <= 0.0 {
                delivered[i] = 1.0;
            } else if let Some(ec) = ec {
                if torque > 0.0 && p.controlled {
                    parts.push(i);
                    minimums.push(self.electric[i].wheel_acceptance_threshold.unwrap_or(0.0));
                    requests.push(Request {
                        part: i,
                        instructions: vec![Instruction {
                            resource: ec,
                            units_per_s: cost * torque,
                        }],
                        priority: 4,
                    });
                } else if self.electric[i].wheel_acceptance_threshold.is_none()
                    && self.net.available(i, ec) > 1e-9
                {
                    delivered[i] = 1.0;
                }
            }
        }
        for (i, fraction) in parts
            .into_iter()
            .zip(self.net.process_with_minimums(&requests, &minimums, dt))
        {
            // Module_ReactionWheel gates full torque on WasLastTickDeliveryAccepted;
            // it does not multiply torque by LastTickDeliveryNormalized.
            delivered[i] = if self.electric[i].wheel_acceptance_threshold.is_some() {
                f64::from(fraction > 0.0)
            } else {
                fraction
            };
        }
        let mut total = 0.0;
        let mut powered = 0.0;
        for (i, axes) in self.wheel_axes_knm.iter().enumerate() {
            if self.rigid.present[i] {
                total += axes.length();
                powered += axes.length() * delivered[i];
            }
        }
        p.wheel_scale = if total > 0.0 { powered / total } else { 1.0 };
        delivered
    }

    /// Freeze planned controls to this tick's delivered wheel charge and RCS propellant.
    pub fn resolve_wheel_power(
        &mut self,
        p: &mut Powered,
        body: &crate::bodies::Body,
        propulsion: &mut crate::flight::Propulsion,
        dt: f64,
    ) {
        // A dry wheel must not win the allocation ahead of a usable gimbal or surface.
        let ec = self.net.resource("ElectricCharge");
        for a in propulsion.actuators.as_mut().expect("configured actuators") {
            if a.force_kn.length_squared() == 0.0
                && a.axial.is_none()
                && self.electric[a.part].wheel_acceptance_threshold.is_none()
                && self.electric[a.part].wheel_use_per_knm > 0.0
                && !ec.is_some_and(|ec| self.net.available(a.part, ec) > 1e-9)
            {
                a.torque_knm = DVec3::ZERO;
            }
        }
        let mut allocation = crate::flight::plan_actuators(p, body, propulsion, dt);
        self.resolve_authored_gimbals(p, propulsion, &mut allocation, dt);
        self.resolve_surface_geometry(p, propulsion, &mut allocation, dt);
        let channels = propulsion.actuators.as_ref().expect("configured actuators");
        let mut wheel_outputs = vec![DVec3::ZERO; self.rigid.len()];
        let mut previous_demands = vec![0.0; self.rigid.len()];
        // Reference wheels receive the same axis commands. They do not compete for a
        // least-squares allocation or let the first available wheel consume the request.
        for i in 0..self.rigid.len() {
            let cfg = p.part_control(i);
            let cap = self.wheel_axes_knm[i] * cfg.wheel_authority * f64::from(cfg.wheel_enabled);
            let manual = p.manual_axes();
            let combined = aero::rotate_inverse(p.control_rotation, p.control_axes);
            let select = |command: DVec3, manual: DVec3| match cfg.wheel_mode {
                1 => manual,
                2 => {
                    if p.attitude == crate::flight::Attitude::Free {
                        DVec3::ZERO
                    } else {
                        command - manual
                    }
                }
                _ => command,
            };
            let command = select(combined, manual);
            let desired = if self.rigid.present[i] && p.controlled {
                DVec3::new(cap.x * command.x, cap.y * command.y, cap.z * command.z)
            } else {
                DVec3::ZERO
            };
            if self.electric[i].wheel_acceptance_threshold.is_some() {
                // Source stages: modules see the preceding input FixedUpdate; the
                // component posts the preceding filtered demand; torque reads the
                // previous resource acceptance; RigidbodyBehavior applies its already
                // queued local torque before the module replaces it for the next tick.
                let previous = self.wheel_actuation_knm[i];
                if self.rigid.present[i] && cfg.wheel_enabled {
                    previous_demands[i] = previous.x.abs() + previous.y.abs() + previous.z.abs();
                }
                wheel_outputs[i] = self.wheel_queued_torque[i];
                if cfg.wheel_enabled
                    && !(cfg.wheel_mode == 2 && p.attitude == crate::flight::Attitude::Free)
                {
                    // Mode/authority apply now to the preceding global input state.
                    let delayed = select(
                        self.wheel_previous_command[i],
                        self.wheel_previous_manual[i],
                    );
                    let delayed =
                        DVec3::new(cap.x * delayed.x, cap.y * delayed.y, cap.z * delayed.z);
                    self.wheel_actuation_knm[i] =
                        crate::actuators::wheel_response(previous, delayed, dt);
                    self.wheel_queued_torque[i] = if self.wheel_accepted_power[i]
                        || self.electric[i].wheel_use_per_knm <= 0.0
                    {
                        aero::rotate(p.control_rotation, self.wheel_actuation_knm[i])
                    } else {
                        DVec3::ZERO
                    };
                } else {
                    // The source early return clears torque without advancing its filter.
                    self.wheel_queued_torque[i] = DVec3::ZERO;
                }
                self.wheel_previous_command[i] = if p.controlled { combined } else { DVec3::ZERO };
                self.wheel_previous_manual[i] = if p.controlled { manual } else { DVec3::ZERO };
            } else {
                self.wheel_actuation_knm[i] = crate::actuators::wheel_response(
                    self.wheel_actuation_knm[i],
                    aero::rotate(p.control_rotation, desired),
                    dt,
                );
                wheel_outputs[i] = self.wheel_actuation_knm[i];
            }
        }
        for (a, input) in channels.iter().zip(&mut allocation.inputs) {
            if a.force_kn.length_squared() == 0.0 && a.axial.is_none() {
                let old = *input;
                let norm = a.torque_knm.length_squared();
                *input = if norm > 0.0 {
                    wheel_outputs[a.part].dot(a.torque_knm) / norm
                } else {
                    0.0
                };
                allocation.torque_knm = allocation.torque_knm + a.torque_knm * (*input - old);
            }
        }
        let mut magnitudes = vec![0.0; self.rigid.len()];
        for (a, input) in channels.iter().zip(&allocation.inputs) {
            if a.force_kn.length_squared() == 0.0 && a.axial.is_none() {
                let t = a.torque_knm * *input;
                magnitudes[a.part] += t.x.abs() + t.y.abs() + t.z.abs();
            }
        }
        for (i, magnitude) in magnitudes.iter_mut().enumerate() {
            if self.electric[i].wheel_acceptance_threshold.is_some() {
                *magnitude = previous_demands[i];
            }
        }
        let delivered = self.consume_wheel_charge(p, &magnitudes, dt);
        for (accepted, fraction) in self.wheel_accepted_power.iter_mut().zip(&delivered) {
            *accepted = *fraction > 0.0;
        }
        for (a, input) in channels.iter().zip(&mut allocation.inputs) {
            if a.force_kn.length_squared() == 0.0 && a.axial.is_none() {
                let old = *input;
                if self.electric[a.part].wheel_acceptance_threshold.is_none() {
                    *input *= delivered[a.part];
                }
                allocation.torque_knm = allocation.torque_knm + a.torque_knm * (*input - old);
            }
        }
        self.resolve_rcs_fuel(p, propulsion, &mut allocation, dt);
        propulsion.control_allocation = Some(allocation);
    }

    fn resolve_authored_gimbals(
        &mut self,
        p: &Powered,
        propulsion: &crate::flight::Propulsion,
        allocation: &mut crate::actuators::Allocation,
        dt: f64,
    ) {
        self.gimbal_poses.clear();
        let channels = propulsion.actuators.as_ref().unwrap();
        for i in 0..self.geometry.len() {
            if !self.rigid.present[i]
                || self.geometry[i]
                    .engines
                    .first()
                    .is_none_or(|j| j.is_empty())
            {
                continue;
            }
            for (a, input) in channels.iter().zip(&mut allocation.inputs) {
                if a.part == i && a.axial.is_some() {
                    allocation.force_kn = allocation.force_kn - a.force_kn * *input;
                    allocation.torque_knm = allocation.torque_knm - a.torque_knm * *input;
                    *input = 0.0;
                }
            }
            allocation.axial_corrections.retain(|f| {
                if f.part == i {
                    allocation.force_kn = allocation.force_kn - f.force_kn;
                    allocation.torque_knm = allocation.torque_knm
                        - (self.rigid.rest_position(i) + f.offset_m - propulsion.mass.centre_m)
                            .cross(f.force_kn);
                    false
                } else {
                    true
                }
            });
            for g in 0..self.geometry[i].gimbals.len() {
                let definition = &self.geometry[i].gimbals[g];
                let cfg = p.part_control(i);
                let at = self.part_point(i, definition.position_m);
                let lever = aero::rotate_inverse(p.control_rotation, at - propulsion.mass.centre_m);
                let command = aero::rotate_inverse(p.control_rotation, p.control_axes);
                let mut input = glam::DVec3::new(
                    if cfg.pitch { command.x } else { 0. },
                    if cfg.roll { command.y } else { 0. },
                    if cfg.yaw { -command.z } else { 0. },
                );
                if !cfg.gimbal_enabled {
                    input = glam::DVec3::ZERO;
                }
                let sign = if lever.y > 0.0 { -1.0 } else { 1.0 };
                input.x *= sign;
                input.z *= sign;
                // roll: by where the gimbal sits off the control transform's axis, not the centre of mass
                // (`Module_Gimbal.GetLocalActuation`, `minRollOffset` 0.1 m)
                let control = self
                    .rigid
                    .rest_position(p.control_point.map(|c| c as usize).unwrap_or(self.root));
                let off_axis = aero::rotate_inverse(p.control_rotation, at - control);
                if off_axis.x.abs() > MIN_ROLL_OFFSET_M {
                    input.x += input.y * off_axis.x.signum();
                }
                if off_axis.z.abs() > MIN_ROLL_OFFSET_M {
                    input.z -= input.y * off_axis.z.signum();
                }
                let body = aero::rotate(p.control_rotation, DVec3::new(input.x, input.y, -input.z));
                input = glam::DVec3::new(body.x, body.y, -body.z);
                let mount = glam::DQuat::from_array(self.part_rot[i]);
                let frame = glam::DQuat::from_array(definition.rotation);
                let local = (mount * frame).inverse() * input;
                let old = self.gimbal_angles[i][g];
                let target = [
                    local.x.clamp(-1.0, 1.0)
                        * definition.limits_rad[if local.x > 0.0 { 0 } else { 1 }]
                        * cfg.gimbal_limiter,
                    local.y.clamp(-1.0, 1.0)
                        * definition.limits_rad[if local.y > 0.0 { 2 } else { 3 }]
                        * cfg.gimbal_limiter,
                ];
                let t = definition
                    .response_speed
                    .map(|s| (s * dt).clamp(0.0, 1.0))
                    .unwrap_or(1.0);
                let next = [
                    old[0] + (target[0] - old[0]) * t,
                    old[1] + (target[1] - old[1]) * t,
                ];
                self.gimbal_angles[i][g] = next;
                let turn = frame
                    * glam::DQuat::from_rotation_x(next[0] * definition.axis_mult[0])
                    * glam::DQuat::from_rotation_y(next[1] * definition.axis_mult[1])
                    * frame.inverse();
                let q = turn.to_array();
                self.gimbal_poses.push((
                    i as u16,
                    DVec3::new(
                        -definition.position_m.x,
                        definition.position_m.y,
                        definition.position_m.z,
                    ),
                    [q[0], -q[1], -q[2], q[3]],
                ));
            }
            let thrust = self
                .resolved_engine_thrust
                .as_ref()
                .map(|t| t[i])
                .unwrap_or(0.0);
            let next = self.engine_forces(i, thrust);
            let old: Vec<_> = self
                .resolved_nozzle_forces
                .iter()
                .filter(|f| f.part == i)
                .copied()
                .collect();
            for (forces, sign) in [(&next, 1.0), (&old, -1.0)] {
                for f in forces {
                    allocation.force_kn = allocation.force_kn + f.force_kn * sign;
                    allocation.torque_knm = allocation.torque_knm
                        + (self.rigid.rest_position(i) + f.offset_m - propulsion.mass.centre_m)
                            .cross(f.force_kn)
                            * sign;
                }
            }
            self.resolved_nozzle_forces.retain(|f| f.part != i);
            self.resolved_nozzle_forces.extend(next);
        }
    }

    fn control_lift_coeff(&self, i: usize) -> f64 {
        let Some((lift, _)) = &self.lift_defs[i] else {
            return 0.;
        };
        if let Some(surface) = &self.geometry[i].surface {
            if surface.ignore_sas {
                return 0.;
            }
            let deployed = if let Some(deploy) = surface.deploy.as_ref().filter(|d| d.separate) {
                if self.surface_deploy_angles[i] < deploy.min_control_angle_rad {
                    return 0.;
                }
                (self.surface_deploy_angles[i] / deploy.angle_rad.max(1e-10)).clamp(0., 1.)
            } else {
                1.
            };
            surface
                .moving_lift_coeff
                .unwrap_or(lift.deflection_lift_coeff * self.ctrl[i].1)
                * deployed
        } else {
            lift.deflection_lift_coeff * self.ctrl[i].1
        }
    }

    fn surface_normal(
        &self,
        i: usize,
        surface: &ose_data::flight_geometry::ControlSurface,
    ) -> DVec3 {
        let mut normal = glam::DVec3::new(surface.normal.x, surface.normal.y, surface.normal.z);
        if let Some(deploy) = surface.deploy.as_ref().filter(|d| d.separate) {
            let axis = glam::DVec3::new(deploy.axis.x, deploy.axis.y, deploy.axis.z).normalize();
            normal = glam::DQuat::from_axis_angle(axis, self.surface_deploy_angles[i]) * normal;
        }
        DVec3::new(normal.x, normal.y, normal.z)
    }

    pub fn surface_deployments(&self) -> Vec<(u16, f32)> {
        self.geometry
            .iter()
            .enumerate()
            .filter(|(i, g)| {
                self.rigid.present[*i]
                    && g.surface
                        .as_ref()
                        .and_then(|s| s.deploy.as_ref())
                        .is_some_and(|d| d.separate)
            })
            .map(|(i, _)| (i as u16, self.surface_deploy_angles[i] as f32))
            .collect()
    }

    fn resolve_surface_geometry(
        &mut self,
        p: &Powered,
        propulsion: &crate::flight::Propulsion,
        allocation: &mut crate::actuators::Allocation,
        dt: f64,
    ) {
        let Some(_) = self.last_airflow else {
            return;
        };
        let centre = propulsion.mass.centre_m;
        let command = if p.controlled {
            p.control_axes
        } else {
            DVec3::ZERO
        };
        for i in 0..self.geometry.len() {
            let Some(surface) = self.geometry[i].surface.clone() else {
                continue;
            };
            if !self.rigid.present[i] || !self.lifting_surface_active(i) {
                continue;
            }
            let input = if !p.controlled {
                DVec3::ZERO
            } else if surface.ignore_sas {
                aero::rotate(p.control_rotation, p.manual_axes())
            } else {
                command
            };
            let cfg = p.part_control(i);
            let input = aero::rotate_inverse(p.control_rotation, input);
            let input = DVec3::new(
                if cfg.surface_axes[0] { input.x } else { 0. },
                if cfg.surface_axes[1] { input.y } else { 0. },
                if cfg.surface_axes[2] { input.z } else { 0. },
            );
            let input = aero::rotate(p.control_rotation, input);
            let deploy_target = surface
                .deploy
                .as_ref()
                .map(|d| {
                    if cfg.surface_deploy {
                        d.angle_rad * cfg.surface_deploy_fraction
                    } else {
                        0.
                    }
                })
                .unwrap_or(0.);
            if surface.deploy.as_ref().is_some_and(|d| d.separate) {
                let previous = self.surface_deploy_angles[i];
                self.surface_deploy_angles[i] = if surface.exponential {
                    previous + (deploy_target - previous) * (surface.speed * dt).clamp(0., 1.)
                } else {
                    previous
                        + (deploy_target - previous).clamp(
                            -surface.speed.to_radians() * dt,
                            surface.speed.to_radians() * dt,
                        )
                };
            }
            let hinge =
                crate::rigid::to_vessel(aero::rotate(self.part_rot[i], surface.axis)).normalized();
            let normal = crate::rigid::to_vessel(aero::rotate(
                self.part_rot[i],
                self.surface_normal(i, &surface),
            ))
            .normalized();
            let pivot = self.part_point(i, surface.pivot_m);
            let up = aero::rotate(p.control_rotation, DVec3::new(0., 1., 0.));
            let mut target = crate::actuators::surface_mix_mirrored(
                up,
                input,
                centre - pivot,
                hinge,
                normal,
                self.surface_angles[i],
                if self.mirrored[i] {
                    surface.mirror_sign
                } else {
                    1.
                },
            ) * self.ctrl[i].0
                * cfg.surface_authority;
            if let Some(deploy) = &surface.deploy {
                if deploy.separate {
                    if self.surface_deploy_angles[i] < deploy.min_control_angle_rad {
                        target = 0.;
                        self.surface_angles[i] = 0.;
                    }
                } else {
                    target += deploy_target;
                }
            }
            target = (target * if cfg.surface_invert { -1. } else { 1. })
                .clamp(-1.5 * self.ctrl[i].0, 1.5 * self.ctrl[i].0);
            let previous = self.surface_angles[i];
            self.surface_angles[i] = if surface.exponential {
                previous + (target - previous) * (surface.speed * dt).clamp(0., 1.)
            } else {
                previous
                    + (target - previous).clamp(
                        -surface.speed.to_radians() * dt,
                        surface.speed.to_radians() * dt,
                    )
            };
            for (a, u) in propulsion
                .actuators
                .as_ref()
                .unwrap()
                .iter()
                .zip(&mut allocation.inputs)
            {
                if a.part == i && a.group == i * 8 + 5 {
                    allocation.force_kn = allocation.force_kn - a.force_kn * *u;
                    allocation.torque_knm = allocation.torque_knm - a.torque_knm * *u;
                    *u = 0.;
                }
            }
            // Aerodynamics already contains this tick's pre-actuation force. The new
            // deflection drives the next tick, as Module_ControlSurface does.
        }
    }

    /// Resolve authored nozzle commands against their combined propellant budgets.
    fn resolve_nozzle_rcs(
        &mut self,
        p: &mut Powered,
        propulsion: &mut crate::flight::Propulsion,
        allocation: &mut crate::actuators::Allocation,
        dt: f64,
    ) {
        let channels = propulsion.actuators.as_ref().unwrap();
        let indices: Vec<_> = channels
            .iter()
            .enumerate()
            .filter(|(_, a)| self.resolves_nozzle_rcs(a))
            .map(|(i, _)| i)
            .collect();
        let nozzles: Vec<_> = indices.iter().map(|&i| channels[i].clone()).collect();

        let inputs: Vec<_> = nozzles
            .iter()
            .map(|a| {
                let cfg = p.part_control(a.part);
                let controls = self.rcs_defs[a.part].as_ref().unwrap().controls;
                let translation = if p.controlled && !p.crashed {
                    aero::rotate(
                        p.control_rotation,
                        controls.translation(p.rcs.translate, p.throttle),
                    )
                } else {
                    DVec3::ZERO
                };
                let rotation = aero::rotate_inverse(p.control_rotation, p.control_axes);
                let axes = controls.rotation_axes();
                let rotation = aero::rotate(
                    p.control_rotation,
                    DVec3::new(
                        rotation.x * axes.x,
                        rotation.y * axes.y,
                        rotation.z * axes.z,
                    ),
                );
                let mask = |v: DVec3, offset: usize| {
                    let v = aero::rotate_inverse(p.control_rotation, v);
                    aero::rotate(
                        p.control_rotation,
                        DVec3::new(
                            if cfg.rcs_axes[offset] && (v.x as f32).abs() >= 0.05_f32 {
                                v.x
                            } else {
                                0.
                            },
                            if cfg.rcs_axes[offset + 1]
                                && (offset == 3 || (v.y as f32).abs() >= 0.05_f32)
                            {
                                v.y
                            } else {
                                0.
                            },
                            if cfg.rcs_axes[offset + 2] && (v.z as f32).abs() >= 0.05_f32 {
                                v.z
                            } else {
                                0.
                            },
                        ),
                    )
                };
                if a.force_kn.length_squared() < 1e-16 {
                    0.
                } else {
                    let direction = a.force_kn.normalized();
                    let lever =
                        self.rigid.rest_position(a.part) + a.offset_m - propulsion.mass.centre_m;
                    let input = crate::actuators::rcs_input(
                        direction,
                        lever,
                        mask(rotation, 0),
                        mask(translation, 3),
                    );
                    let tuning = ose_data::flight_geometry::RcsTuning {
                        full_thrust: controls.full_thrust,
                        full_thrust_min: controls.full_thrust_min,
                        ..self.geometry[a.part].rcs_tuning
                    };
                    let factor = crate::actuators::rcs_precision_factor(
                        direction,
                        lever,
                        p.rcs.precision,
                        tuning.use_lever,
                    );
                    crate::actuators::rcs_power(input, direction, lever, p.rcs.precision, tuning)
                        / factor
                }
            })
            .collect();
        let request = nozzles
            .iter()
            .zip(&inputs)
            .fold(DVec3::ZERO, |s, (a, u)| s + a.torque_knm * *u);
        let force = nozzles
            .iter()
            .zip(&inputs)
            .fold(DVec3::ZERO, |s, (a, u)| s + a.force_kn * *u);
        let parts: Vec<_> = self
            .rcs_defs
            .iter()
            .enumerate()
            .filter(|(i, d)| d.is_some() && nozzles.iter().any(|a| a.part == *i))
            .map(|(i, _)| i)
            .collect();
        let mut budgets: Vec<_> = parts
            .iter()
            .map(|&i| (i, nozzles.iter().filter(|a| a.part == i).count() as f64))
            .collect();
        let mut planned = crate::actuators::Allocation {
            inputs,
            torque_knm: request,
            force_kn: force,
            ..Default::default()
        };
        let source_broadcast = parts.iter().any(|&part| {
            self.rcs_defs[part]
                .as_ref()
                .unwrap()
                .request_minimum
                .is_some()
        });
        let minimums: Vec<_> = parts
            .iter()
            .map(|&part| {
                self.rcs_defs[part]
                    .as_ref()
                    .unwrap()
                    .request_minimum
                    .unwrap_or(0.0)
            })
            .collect();
        let tanks = (!source_broadcast).then(|| self.net.tanks.clone());
        let before = self.net.mass_t();
        let make_requests = |inputs: &[f64], net: &FlowNet| {
            parts
                .iter()
                .map(|&part| {
                    let def = self.rcs_defs[part].as_ref().unwrap();
                    let mut nozzle_thrusts = nozzles
                        .iter()
                        .zip(inputs)
                        .filter(|(a, _)| a.part == part)
                        .map(|(a, u)| a.force_kn.length() * *u);
                    let thrust = if def.request_minimum.is_some() {
                        // Module_RCS.CalculateThrust calls SetCommands on the same
                        // PropellantState handle for every active nozzle, in transform
                        // order. The final positive command replaces earlier commands.
                        // The live two-nozzle capsule capture consumes one nozzle's
                        // flow per tick while both nozzles apply their force.
                        nozzle_thrusts.rfind(|thrust| *thrust > 0.0).unwrap_or(0.0)
                    } else {
                        nozzle_thrusts.sum::<f64>()
                    };
                    let pressure = self.last_rcs_pressure_atm;
                    let isp = def.isp_curve.evaluate(pressure);
                    let rate = if isp > 0.0 {
                        thrust
                            / (isp
                                * ose_data::G0
                                * net.mixture_unit_mass_t(&def.propellant).max(1e-12))
                    } else {
                        0.0
                    };
                    Request {
                        part,
                        priority: 6,
                        instructions: net
                            .ingredients(&def.propellant)
                            .into_iter()
                            .map(|(resource, units)| Instruction {
                                resource,
                                units_per_s: units * rate,
                            })
                            .collect(),
                    }
                })
                .collect::<Vec<_>>()
        };
        let requested = planned.inputs.iter().sum::<f64>();
        let delivered = self.net.process_with_minimums(
            &make_requests(&planned.inputs, &self.net),
            &minimums,
            dt,
        );
        if source_broadcast {
            // Module_RCS broadcasts each nozzle's command. Scarce propellant scales
            // that module's delivery; it does not move the command to another nozzle.
            // The command is scaled by the delivery its previous request received: the
            // request posted now is filled after the module has computed its thrust, so
            // a module's first request yields nothing and an idle module keeps its last
            // delivery. RigidbodyBehavior applies that thrust on the following tick.
            let mut computed = vec![Vec::new(); self.rigid.len()];
            for (a, input) in nozzles.iter().zip(&planned.inputs) {
                computed[a.part].push(input * self.rcs_retained_delivery[a.part]);
            }
            for (index, &part) in parts.iter().enumerate() {
                let demanded = nozzles
                    .iter()
                    .zip(&planned.inputs)
                    .any(|(a, u)| a.part == part && *u > 0.0);
                if demanded {
                    self.rcs_retained_delivery[part] = delivered[index];
                }
            }
            let mut cursor = vec![0; self.rigid.len()];
            for (a, input) in nozzles.iter().zip(&mut planned.inputs) {
                *input = self.rcs_queued_inputs[a.part]
                    .get(cursor[a.part])
                    .copied()
                    .unwrap_or(0.0);
                cursor[a.part] += 1;
            }
            for &part in &parts {
                self.rcs_queued_inputs[part] = std::mem::take(&mut computed[part]);
            }
        } else if delivered.iter().any(|f| *f < 1.0 - 1e-10) {
            for ((part, budget), fraction) in budgets.iter_mut().zip(delivered) {
                *budget = nozzles
                    .iter()
                    .zip(&planned.inputs)
                    .filter(|(a, _)| a.part == *part)
                    .map(|(_, u)| *u)
                    .sum::<f64>()
                    * fraction;
            }
            self.net.tanks = tanks.expect("legacy RCS request snapshot");
            planned = crate::actuators::nozzle_wrench(&nozzles, request, force, &budgets);
            let delivered = self
                .net
                .process(&make_requests(&planned.inputs, &self.net), dt);
            for (a, u) in nozzles.iter().zip(&mut planned.inputs) {
                let index = parts.iter().position(|i| *i == a.part).unwrap();
                *u *= delivered[index];
            }
        }
        for (&i, input) in indices.iter().zip(&planned.inputs) {
            let a = &channels[i];
            let mounted = self.rigid.rest_position(a.part) + a.offset_m;
            let local = aero::rotate_inverse(
                self.part_rot[a.part],
                crate::rigid::to_vessel(mounted - self.rigid.rest_position(a.part)),
            );
            let rated = self.rcs_defs[a.part].as_ref().unwrap().thrust_kn;
            self.rcs_nozzles.push((
                a.part as u16,
                DVec3::new(-local.x, local.y, local.z),
                (if rated > 0. {
                    a.force_kn.length() / rated * *input
                } else {
                    0.
                }) as f32,
            ));
            let old = allocation.inputs[i];
            allocation.inputs[i] = *input;
            allocation.force_kn = allocation.force_kn + channels[i].force_kn * (*input - old);
            allocation.torque_knm = allocation.torque_knm + channels[i].torque_knm * (*input - old);
        }
        propulsion.burned_t += (before - self.net.mass_t()).max(0.0);
        p.rcs.usage = planned.inputs.iter().sum();
        p.rcs.powered = if requested > 0.0 {
            (p.rcs.usage / requested).min(1.0)
        } else if p.rcs.usage > 0.0 {
            1.0 // the queued thrust of a command already released
        } else {
            0.0
        };
    }

    /// Heat the parts for one step (see `thermal`): `v_air` is the velocity through the air (inertial), the
    /// air at the vessel has `density`, `mach`, `ambient_k` and `conductivity`. Returns the parts that went
    /// past their maximum temperature (when parts may burn up).
    #[allow(clippy::too_many_arguments)]
    pub fn update_heat(
        &mut self,
        frame: (DVec3, DVec3, DVec3),
        v_air: DVec3,
        density: f64,
        mach: f64,
        ambient_k: f64,
        conductivity: f64,
        settings: &thermal::HeatSettings,
        dt: f64,
    ) -> Vec<usize> {
        self.update_heat_in_flow(
            Airflow::uniform(frame, v_air, density, mach),
            ambient_k,
            conductivity,
            settings,
            dt,
        )
    }

    pub fn update_heat_in_flow(
        &mut self,
        flow: Airflow,
        ambient_k: f64,
        conductivity: f64,
        settings: &thermal::HeatSettings,
        dt: f64,
    ) -> Vec<usize> {
        self.update_exposed_faces();
        let present: Vec<usize> = (0..self.rigid.len())
            .filter(|&i| self.rigid.present[i])
            .collect();
        let (bx, by, bz) = flow.frame;
        let centre = self.mass_properties().centre_m;
        let boxes: Vec<[DVec3; 8]> = present.iter().map(|&i| self.part_corners(i)).collect();
        let local =
            |velocity: DVec3| DVec3::new(velocity.dot(bx), velocity.dot(by), velocity.dot(bz));
        // KSP2 shadows parts once for the whole craft (`OcclusionAlgorithmJob`), along its velocity through space
        // and with each outline boxed along the world's x and y axes: the corners projected square to the flow
        // keep only those two components (`OcclusionUpdateParallelJob`). KSP2's y is the spin axis and its x
        // lies in the equator, so for a craft in an equatorial orbit that is north and across the flow, which
        // is what is used here for every flow (KSP2's x itself would collapse every outline twice an orbit,
        // where the flow runs along it); a flow along the spin axis takes the craft's own axes. A craft only
        // spinning in still air takes each part's own upstream direction instead.
        let travel = if flow.orbital_velocity.length_squared() > 0.0 {
            flow.orbital_velocity
        } else {
            flow.velocity
        };
        let exposed = if flow.velocity.length_squared() > 0.0 {
            let d = local(travel).normalized();
            let north = local(DVec3::new(0.0, 0.0, 1.0));
            let side = d.cross(north);
            thermal::exposed_proportions_across(
                &boxes,
                d,
                flow.mach(flow.velocity.length()),
                (side.length_squared() > 1e-6).then_some((side, north)),
            )
        } else {
            present
                .iter()
                .enumerate()
                .map(|(k, &i)| {
                    let velocity = local(self.part_air_velocity(i, flow, centre));
                    thermal::exposed_proportion_at(
                        &boxes,
                        k,
                        velocity,
                        flow.mach(velocity.length()),
                    )
                })
                .collect()
        };
        let mut burned = Vec::new();
        for (k, &i) in present.iter().enumerate() {
            let velocity = local(self.part_air_velocity(i, flow, centre));
            let speed = velocity.length();
            let mach = flow.mach(speed);
            let d = if speed > 0.0 {
                velocity * (1.0 / speed)
            } else {
                DVec3::ZERO
            };
            let du = DVec3::new(d.x, d.y, -d.z);
            let local = aero::rotate_inverse(self.part_rot[i], du);
            let (airstream, cd) = match &self.drag_faces(i) {
                Some(f) => f.airstream(&self.curves, local, mach),
                None => (0.0, 0.0),
            };
            let wetted = self.wetted_m2(i);
            // under a fairing or in a closed bay the airflow does not reach it
            let reach = if self.shielded[i] { 0.0 } else { exposed[k] };
            let mut flux = thermal::reentry_flux(mach, reach, airstream, flow.density, cd);
            // a heat shield above its ablation temperature turns the heat away while it faces the flow
            // (`Module_Heatshield.ThermalUpdate`) and burns ablator for the heat it takes
            // (`PartComponentModule_Heatshield`)
            self.ablating[i] = false;
            if let Some(h) = self.heatshields[i].clone() {
                let left = self.resource_fraction(i, &h.ablator);
                if self.temperature_k[i] > h.ablation_temp_k && left > 0.001 {
                    self.ablating[i] = true;
                    let over = ((self.temperature_k[i] - h.ablation_temp_k)
                        / h.ablation_max_over_k.max(1e-6))
                    .clamp(0.0, 1.0);
                    let dir = aero::rotate(self.part_rot[i], h.shielding_direction);
                    let dir = DVec3::new(dir.x, dir.y, -dir.z);
                    let facing_flow = (d * speed).dot(dir).clamp(0.0, 1.0);
                    flux -= flux * over * facing_flow * h.shielding_scale;
                    let removed = if facing_flow < 1.0 {
                        flux / (1.0 - facing_flow)
                    } else {
                        flux
                    };
                    let units = removed.max(0.0) * h.pyrolysis_loss_factor * h.ablator_rate * dt;
                    self.drain_part(i, &h.ablator, units);
                }
            }
            self.reentry_flux_kw[i] = flux;
            self.exposed[i] = reach;
            self.temperature_k[i] = thermal::step_temperature(
                self.temperature_k[i],
                self.thermal_mass[i],
                wetted,
                ambient_k,
                conductivity,
                flux + self.exhaust_flux_kw[i] + self.outside_exhaust_flux_kw[i],
                settings.scale,
                dt,
            );
            if settings.part_destruction
                && self.max_temp_k[i] > 0.0
                && self.temperature_k[i] > self.max_temp_k[i]
            {
                burned.push(i);
            }
        }
        burned
    }

    /// An inertial offset in the vessel frame (the inverse of `offset_inertial`).
    pub fn inertial_to_vessel(&self, facing: DVec3, v: DVec3) -> DVec3 {
        let (bx, by, bz) = self.frame(facing);
        DVec3::new(v.dot(bx), v.dot(by), v.dot(bz))
    }

    /// Whether any attached engine's exhaust can blast parts (`exhaust_damage`).
    pub fn has_exhaust_engines(&self) -> bool {
        (0..self.rigid.len()).any(|i| self.rigid.present[i] && self.exhaust_defs[i].is_some())
    }

    /// Out of the air, where nothing else heats or cools a part here: exhaust blasting parts heats them, and
    /// returns those past their maximum temperature.
    pub fn apply_exhaust_heat(&mut self, settings: &thermal::HeatSettings, dt: f64) -> Vec<usize> {
        let mut burned = Vec::new();
        for i in (0..self.rigid.len()).filter(|&i| self.rigid.present[i]) {
            let flux = (self.exhaust_flux_kw[i] + self.outside_exhaust_flux_kw[i]) * settings.scale;
            if flux <= 0.0 {
                continue;
            }
            self.temperature_k[i] +=
                flux * thermal::POSITIVE_RATE_SCALE / self.thermal_mass[i] * dt;
            if settings.part_destruction
                && self.max_temp_k[i] > 0.0
                && self.temperature_k[i] > self.max_temp_k[i]
            {
                burned.push(i);
            }
        }
        burned
    }

    /// Engine exhaust meeting the craft's own parts this step (see `exhaust`), from the thrust each nozzle
    /// delivered: sets each part's `exhaust_flux_kw` and returns the pushes on the parts hit (vessel frame,
    /// offsets from their rest positions).
    pub fn exhaust_blast(&mut self, throttle: f64) -> Vec<PartForce> {
        self.exhaust_flux_kw.fill(0.0);
        self.jets.clear();
        let mut pushes = Vec::new();
        let boxes: Vec<(usize, [DVec3; 8])> = (0..self.rigid.len())
            .filter(|&i| self.rigid.present[i])
            .map(|i| (i, self.part_corners(i)))
            .collect();
        for i in 0..self.rigid.len() {
            let Some(def) = self.exhaust_defs[i].filter(|_| self.rigid.present[i]) else {
                continue;
            };
            // Module_Engine.EngineExhaustDamage returns at once for a mode without `exhaustDamage`
            if self.engine_modes[i]
                .get(self.engine_mode[i])
                .is_some_and(|m| !m.exhaust_damage)
            {
                continue;
            }
            let radius = self.exhaust_diameter_m[i] * 0.5 * def.radius_multiplier;
            let range = def.max_range_m - 2.0 * radius;
            for nozzle in self
                .resolved_nozzle_forces
                .iter()
                .filter(|f| f.part == i && f.force_kn.length_squared() > 0.0)
            {
                let thrust = nozzle.force_kn.length();
                let dir = nozzle.force_kn * (-1.0 / thrust);
                let exit = self.rigid.rest_position(i) + nozzle.offset_m;
                let origin = exit + dir * (def.distance_offset_m + radius);
                self.jets.push(crate::exhaust::Jet {
                    part: i,
                    exit,
                    origin,
                    dir,
                    radius,
                    range,
                    thrust_kn: thrust,
                    damage_kw: def.damage_kw * throttle,
                    falloff_power: def.falloff_power,
                    max_multiplier: def.max_multiplier,
                });
                let hits: Vec<(usize, f64)> = boxes
                    .iter()
                    .filter(|&&(j, _)| j != i)
                    .filter_map(|&(j, corners)| {
                        crate::exhaust::sweep_part(&corners, origin, dir, radius)
                            .filter(|&d| d <= range)
                            .map(|d| (j, d))
                    })
                    .collect();
                let shared = 1.0 / hits.len().max(1) as f64;
                for (j, d) in hits {
                    let scale =
                        crate::exhaust::damage_scale(d, def.falloff_power, def.max_multiplier);
                    self.exhaust_flux_kw[j] += def.damage_kw * throttle * scale;
                    let at = if d <= 0.0 { exit } else { origin + dir * d };
                    pushes.push(PartForce {
                        part: j,
                        force_kn: dir * (thrust * scale * shared),
                        offset_m: at - self.rigid.rest_position(j),
                    });
                }
            }
        }
        pushes
    }

    /// How full a part's own tanks of `resource` are, 0..1.
    fn resource_fraction(&self, part: usize, resource: &str) -> f64 {
        let Some(r) = self.net.resource(resource) else {
            return 0.0;
        };
        let (stored, capacity) = self
            .net
            .tanks
            .iter()
            .filter(|t| t.part == part && t.resource == r)
            .fold((0.0, 0.0), |(s, c), t| (s + t.stored, c + t.capacity));
        if capacity > 0.0 {
            stored / capacity
        } else {
            0.0
        }
    }

    fn drain_part(&mut self, part: usize, resource: &str, mut units: f64) {
        let Some(r) = self.net.resource(resource) else {
            return;
        };
        for t in self
            .net
            .tanks
            .iter_mut()
            .filter(|t| t.part == part && t.resource == r)
        {
            let take = units.min(t.stored);
            t.stored -= take;
            units -= take;
        }
    }

    /// A touchdown at `speed`, m/s, harder than the parts it lands on can take (`crashTolerance`): those parts
    /// break, taking up the impact their tolerance allows (speed² less tolerance²), and the next parts down
    /// meet what is left. Returns the broken parts and the pieces that came loose, or `None` when the root
    /// broke (the vessel is lost).
    ///
    /// `against` is where the blow comes from in the vessel frame (the parts furthest the other way take it
    /// first); `None` takes it on the parts the vessel stands on.
    pub fn impact(
        &mut self,
        speed: f64,
        facing: DVec3,
        against: Option<DVec3>,
    ) -> Option<(Vec<usize>, Vec<Piece>)> {
        let c = self.rigid.rest_centre();
        match self.crash(speed, facing, against, c) {
            (broken, pieces, false) => Some((broken, pieces)),
            _ => None,
        }
    }

    /// `impact`, carried on when the root breaks: the blow goes on through the parts in line until it is
    /// spent, and what is left falls apart into its connected pieces (`true`: the vessel is lost; its pieces
    /// are offset from `centre`, the vessel frame point the vessel's position stands for). The parts it
    /// breaks are gone; the pieces leave the structure.
    pub fn crash(
        &mut self,
        mut speed: f64,
        facing: DVec3,
        against: Option<DVec3>,
        centre: DVec3,
    ) -> (Vec<usize>, Vec<Piece>, bool) {
        let (bx, by, bz) = self.frame(facing);
        let mut broken = Vec::new();
        let mut pieces = Vec::new();
        let mut lost = false;
        let u = against
            .filter(|a| a.length_squared() > 1e-12)
            .map(|a| a.normalized())
            .unwrap_or_else(|| self.up_axis());
        loop {
            let (_, _, tolerance, feet) = self.feet_along(u);
            let tolerance = if tolerance > 0.0 {
                tolerance
            } else {
                crate::flight::CRASH_SPEED_MPS
            };
            // legs and wheels out take part of the blow on their suspension (decelerating at about 3 g over
            // their travel: our own figure)
            let travel = feet
                .iter()
                .filter(|&&i| self.gear_out[i])
                .filter_map(|&i| self.gear_defs[i].as_ref().map(|g| g.suspension_m))
                .fold(0.0, f64::max);
            let speed_on_parts = (speed * speed - 2.0 * SUSPENSION_DECEL * travel)
                .max(0.0)
                .sqrt();
            if feet.is_empty() || speed_on_parts <= tolerance {
                break;
            }
            lost |= feet.contains(&self.root);
            self.part_log
                .extend(feet.iter().map(|&i| PartLoss::Crashed(i)));
            self.rigid.remove_parts(&feet);
            self.net.remove_parts(&feet);
            broken.extend(feet);
            if !lost {
                pieces.extend(self.split_off(bx, by, bz));
            }
            // a layer broken well over its tolerance does not slow what is behind it, which strikes in
            // turn; one broken barely over it stops the craft (KSP2 crash drops)
            if speed - tolerance <= crate::flight::CRASH_PASS_THROUGH_MPS {
                speed = 0.0;
            }
        }
        if lost {
            // the wreck: every piece still holding together goes its own way
            let to_inertial = |v: DVec3| bx * v.x + by * v.y + bz * v.z;
            for g in self.rigid.groups() {
                let mass = self.net.mass_of(&g);
                let dry: f64 = g.iter().map(|&i| self.net.dry_t[i]).sum();
                let m: f64 = g.iter().map(|&i| self.rigid.masses_t[i]).sum();
                let c = if m > 0.0 {
                    g.iter()
                        .map(|&i| self.rigid.rest_position(i) * self.rigid.masses_t[i])
                        .fold(DVec3::ZERO, |a, b| a + b)
                        * (1.0 / m)
                } else {
                    self.rigid.rest_position(g[0])
                };
                pieces.push(Piece {
                    mass_t: mass,
                    propellant_t: mass - dry,
                    offset_m: to_inertial(c - centre),
                    dv_mps: DVec3::ZERO,
                    spin: DVec3::ZERO,
                    parts: g,
                });
            }
            for piece in &pieces {
                self.rigid.remove_parts(&piece.parts);
                self.net.remove_parts(&piece.parts);
            }
        }
        (broken, pieces, lost)
    }

    /// Parts have just left the structure (broken, burned, staged or torn off): the parts that remain do not
    /// move, so the vessel's position, which stands for its centre of mass, moves with that centre from
    /// `centre_before` (vessel frame, `mass_properties().centre_m` before the change) to where it is now, and
    /// its velocity becomes that point's velocity on the turning hull. Without this the remaining parts
    /// jump by the shift: an engine broken off on touchdown dropped the tank above it into the ground.
    pub fn keep_in_place(&self, p: &mut crate::flight::Powered, centre_before: DVec3) {
        let shift = self.mass_properties().centre_m - centre_before;
        if !shift.length_squared().is_finite() || shift.length_squared() < 1e-18 {
            return;
        }
        let (x, y, z) = crate::flight::vessel_basis(p);
        let world = x * shift.x + y * shift.y + z * shift.z;
        let omega = p.angvel + p.facing * p.roll_rate;
        p.r = p.r + world;
        p.v = p.v + omega.cross(world);
    }

    /// Remove the actual parts struck by the bounds contact solver, preserving craft roll for debris.
    pub fn contact_damage(&mut self, parts: &[usize], p: &Powered) -> Option<Vec<Piece>> {
        self.part_log
            .extend(parts.iter().map(|&i| PartLoss::Crashed(i)));
        if parts.contains(&self.root) {
            return None;
        }
        self.rigid.remove_parts(parts);
        self.net.remove_parts(parts);
        let (x, y, z) = crate::flight::vessel_basis(p);
        Some(self.split_off(x, y, z))
    }

    /// The root struck the ground harder than it takes (with whatever else broke in the same blow): those parts
    /// go, and everything they held comes apart into pieces, one per part tree left, each carrying on with its
    /// own motion. KSP2 destroys just the struck root (`PartBehavior.HandlePartDestruction`) and its children
    /// become vessels of their own: its Stock04_Jet nosing into the runway lost its cockpit, nose gear and front
    /// tank, and the other nine parts slid on together (reference\ksp2-strike-tail-run2). Offsets and
    /// velocities are from the craft's centre of mass as it was.
    pub fn root_struck(&mut self, parts: &[usize], p: &Powered) -> Vec<Piece> {
        let all: Vec<usize> = (0..self.rigid.len())
            .filter(|&i| self.rigid.present[i])
            .collect();
        let (all_c, all_v) = self.rigid.centre_of(&all);
        self.rigid.remove_parts(parts);
        self.net.remove_parts(parts);
        self.airflow_last_tick = None;
        let (x, y, z) = crate::flight::vessel_basis(p);
        let to_inertial = |v: DVec3| x * v.x + y * v.y + z * v.z;
        let mut pieces = Vec::new();
        for g in self.rigid.groups() {
            if g.iter().all(|&i| !self.rigid.present[i]) {
                continue;
            }
            let (c, v) = self.rigid.centre_of(&g);
            let mass = self.net.mass_of(&g);
            let dry: f64 = g.iter().map(|&i| self.net.dry_t[i]).sum();
            pieces.push(Piece {
                mass_t: mass,
                propellant_t: mass - dry,
                offset_m: to_inertial(c - all_c),
                dv_mps: to_inertial(v - all_v),
                spin: DVec3::ZERO,
                parts: g,
            });
        }
        for piece in &pieces {
            self.rigid.remove_parts(&piece.parts);
            self.net.remove_parts(&piece.parts);
        }
        pieces
    }

    /// Destroy parts that burned up: they leave the structure, and whatever only they held on breaks off
    /// as pieces. `None` when the root burned (the vessel is lost).
    pub fn burn_up(&mut self, parts: &[usize], facing: DVec3) -> Option<Vec<Piece>> {
        self.part_log
            .extend(parts.iter().map(|&i| PartLoss::Overheated(i)));
        if parts.contains(&self.root) {
            return None;
        }
        self.rigid.remove_parts(parts);
        self.net.remove_parts(parts);
        let (bx, by, bz) = self.frame(facing);
        Some(self.split_off(bx, by, bz))
    }

    /// The push the decouplers in flight stage `stage` give the parts they let go, kN·s
    /// (`Module_Decouple`: half the ejection force over one 50 Hz step each way).
    pub fn ejection_impulse(&self, stage: usize) -> f64 {
        self.stage_activations
            .get(stage)
            .map(|parts| {
                parts
                    .iter()
                    .map(|&i| self.ejection_force.get(i).copied().unwrap_or(0.0))
                    .sum::<f64>()
            })
            .unwrap_or(0.0)
            * 0.5
            * 0.02
    }

    /// Fill this structure's tanks from `tanks`, another structure's tanks whose parts `map` sends to
    /// this one's (a piece that came off keeps the propellant it carried).
    pub fn carry_tanks_from(&mut self, tanks: &[crate::resources::Tank], map: &[Option<usize>]) {
        for t in &mut self.net.tanks {
            if let Some(old) = tanks.iter().find(|o| {
                map.get(o.part).copied().flatten() == Some(t.part) && o.resource == t.resource
            }) {
                t.stored = old.stored.clamp(0.0, t.capacity);
            }
        }
    }

    /// Run exactly `engines` in flight stage `stage` (engines still burning when their piece came off).
    pub fn run_engines(&mut self, stage: usize, engines: &[usize]) {
        if self.stage_engines.len() <= stage {
            self.stage_engines.resize(stage + 1, Vec::new());
        }
        self.stage_engines[stage] = engines.to_vec();
        for &i in engines {
            self.engine_shutdown[i] = false;
        }
    }

    /// Fire flight stage `stage`'s activations: parachutes in it arm, fairings in it jettison.
    pub fn activate_stage(&mut self, stage: usize) {
        let parts = self
            .stage_activations
            .get(stage)
            .cloned()
            .unwrap_or_default();
        for i in parts {
            if self.rigid.launch_clamps.contains(&i) {
                self.rigid.remove_parts(&[i]);
                self.net.remove_parts(&[i]);
            }
            self.arm_chute(i);
            if self.fairing_payload[i].is_some()
                && self.rigid.present[i]
                && !self.fairing_deployed[i]
            {
                self.fairing_deployed[i] = true;
                self.shed_fairing_panels(i);
            }
        }
        self.update_shielding();
    }

    /// The panels' mass leaves with them (`Data_Fairing.MassModifierAmount`).
    fn shed_fairing_panels(&mut self, i: usize) {
        let panels = std::mem::take(&mut self.fairing_panel_t[i]);
        if panels > 0.0 {
            self.net.dry_t[i] = (self.net.dry_t[i] - panels).max(0.001);
            self.sync_structural_mass();
        }
    }

    /// Jettison every fairing; returns how many.
    pub fn deploy_fairings(&mut self) -> usize {
        let mut n = 0;
        for i in 0..self.fairing_deployed.len() {
            if self.fairing_payload[i].is_some()
                && self.rigid.present[i]
                && !self.fairing_deployed[i]
            {
                self.fairing_deployed[i] = true;
                self.shed_fairing_panels(i);
                n += 1;
            }
        }
        self.update_shielding();
        n
    }

    /// Open (or close) the cargo bays; returns how many changed.
    pub fn open_bays(&mut self, open: bool) -> usize {
        let mut n = 0;
        for i in 0..self.bay_open.len() {
            if self.cargo_bay[i] && self.rigid.present[i] && self.bay_open[i] != open {
                self.bay_open[i] = open;
                n += 1;
            }
        }
        self.update_shielding();
        n
    }

    /// Which parts the airflow cannot reach: under a fairing still on, or inside a closed cargo bay.
    pub fn update_shielding(&mut self) {
        let n = self.rigid.len();
        let mut shielded = vec![false; n];
        for f in 0..n {
            // `ShieldEnclosedParts(IsCapped)`: an open-topped wall leaves its contents in the airflow.
            let open_top = self.fairing_shape[f]
                .as_ref()
                .is_some_and(|(sh, _)| !sh.capped);
            if let Some(payload) = self.fairing_payload[f].as_ref().filter(|_| !open_top) {
                if self.rigid.present[f] && !self.fairing_deployed[f] {
                    for &j in payload {
                        shielded[j] = true;
                    }
                }
            }
            // a sealed shroud set to shield covers its own engine (`FindEnclosedParts` adds the shroud's part)
            if self.shroud_shields[f] && self.rigid.present[f] && self.wall_on(f).is_some() {
                shielded[f] = true;
            }
            if self.cargo_bay[f] && self.rigid.present[f] && !self.bay_open[f] {
                let (bc, bh) = self.part_box(f);
                for (j, s) in shielded.iter_mut().enumerate() {
                    if j == f || !self.rigid.present[j] {
                        continue;
                    }
                    let (c, _) = self.part_box(j);
                    let d = c - bc;
                    if d.x.abs() <= bh.x && d.y.abs() <= bh.y && d.z.abs() <= bh.z {
                        *s = true;
                    }
                }
            }
        }
        self.shielded = shielded;
    }

    /// The fairings' shells still on, each around its payload: (part, frontal area, side area), m^2, about the
    /// vessel axis.
    fn fairing_shells(&self) -> Vec<(usize, f64, f64)> {
        (0..self.rigid.len())
            .filter_map(|f| {
                let payload = self.fairing_payload[f].as_ref()?;
                if !self.rigid.present[f] || self.fairing_deployed[f] {
                    return None;
                }
                // a shaped wall drags through its own cube (`fairing_faces`)
                if self.fairing_shape[f].is_some() {
                    return None;
                }
                if payload.is_empty() {
                    return None;
                }
                let (fc, _) = self.part_box(f);
                let (mut radius, mut top) = (0.0_f64, fc.y);
                for &j in payload.iter().filter(|&&j| self.rigid.present[j]) {
                    let (pc, ph) = self.part_box(j);
                    let d = pc - fc;
                    radius = radius.max((d.x * d.x + d.z * d.z).sqrt() + ph.x.max(ph.z));
                    top = top.max(pc.y + ph.y);
                }
                let height = (top - fc.y).max(0.1);
                Some((
                    f,
                    std::f64::consts::PI * radius * radius,
                    height * 2.0 * radius,
                ))
            })
            .collect()
    }

    /// Arm a packed chute (`ArmChute`): not under a fairing or in a closed bay unless it may open there.
    fn arm_chute(&mut self, i: usize) {
        let Some(c) = self.chute_defs.get(i).and_then(|c| c.as_ref()) else {
            return;
        };
        if self.rigid.present[i]
            && self.chutes[i] == Chute::Stowed
            && (!self.shielded[i] || c.shielded_can_deploy)
        {
            self.chutes[i] = Chute::Armed;
        }
    }

    /// Open a packed chute at once whatever its safety (`DeployNow`); whether it was packed.
    pub fn deploy_chute_now(&mut self, i: usize) -> bool {
        let before = self.chutes.get(i).copied();
        self.arm_chute(i);
        if before == Some(Chute::Stowed) && self.chutes[i] == Chute::Armed {
            self.chute_heat[i].now = true;
            return true;
        }
        false
    }

    /// Cut an open chute away (`CutParachute`), or disarm an armed one; whether anything changed.
    pub fn cut_chute(&mut self, i: usize) -> bool {
        match self.chutes.get(i) {
            Some(Chute::SemiDeployed | Chute::Deployed) => {
                self.chutes[i] = Chute::Cut;
                true
            }
            Some(Chute::Armed) => {
                self.chutes[i] = Chute::Stowed;
                self.chute_heat[i].now = false;
                true
            }
            _ => false,
        }
    }

    /// Arm every packed parachute (the original's deploy action); returns how many.
    pub fn arm_all_chutes(&mut self) -> usize {
        let before = self.chutes.iter().filter(|c| **c == Chute::Armed).count();
        for i in 0..self.chutes.len() {
            self.arm_chute(i);
        }
        self.chutes.iter().filter(|c| **c == Chute::Armed).count() - before
    }

    /// A chute part's drag faces as they are now (`SetDragCubes_Stowed`, `SetDragCube_SemiDeployed`,
    /// `SetDragCube_Deployed`): its packed, semi-deployed and deployed cubes weighted by how far it is open,
    /// blended face by face, then covered by its attach nodes again. `None` for other parts.
    pub fn chute_faces(&self, i: usize) -> Option<Faces> {
        let c = self.chute_defs.get(i)?.as_ref()?;
        let packed = self.chute_packed[i].as_ref()?;
        let t = self.chute_open[i].clamp(0.0, 1.0);
        let mut faces = match (self.chutes[i], &c.semi_cube, &c.deployed_cube) {
            (Chute::SemiDeployed, Some(semi), _) => {
                Faces::weighted(&[(packed, 1.0 - t), (semi, t)])
            }
            (Chute::Deployed, Some(semi), Some(open)) => {
                Faces::weighted(&[(semi, 1.0 - t), (open, t)])
            }
            _ => Some(Faces::from_cube(packed)),
        }?;
        for cover in &self.face_covers[i] {
            if cover.attached(&self.rigid.present) {
                faces.cover(cover.direction, cover.area);
            }
        }
        Some(faces)
    }

    /// The faces the airflow meets on part `i`: a parachute's current shape, otherwise its own.
    fn drag_faces(&self, i: usize) -> Option<Faces> {
        self.chute_faces(i)
            .or_else(|| self.fairing_faces(i))
            .or_else(|| self.gear_faces(i))
            .or_else(|| self.wall_faces(i))
            .or(self.faces[i])
    }

    /// Part `i`'s cube and corners with its shroud or wall on, while the part holding it up is still there.
    fn wall_on(&self, i: usize) -> Option<(&ose_data::DragCube, &[DVec3; 8])> {
        let (cube, corners, holder) = self.wall_cube.get(i)?.as_ref()?;
        holder
            .is_none_or(|h| self.rigid.present.get(h).copied().unwrap_or(false))
            .then_some((cube, corners))
    }

    /// An engine's shroud (or a tube's wall) on: the part drags as its model and the wall together, covered by
    /// its attach nodes as its own cube.
    fn wall_faces(&self, i: usize) -> Option<Faces> {
        self.faces[i]?;
        let mut faces = Faces::from_cube(self.wall_on(i)?.0);
        for cover in &self.face_covers[i] {
            if cover.attached(&self.rigid.present) {
                faces.cover(cover.direction, cover.area);
            }
        }
        Some(faces)
    }

    /// The airflow forces on each part at the last `aero` call (vessel frame, kN), where resolved.
    pub fn aero_forces(&self) -> &[PartForce] {
        self.resolved_aero_forces
            .as_deref()
            .or(self.airflow_last_tick.as_deref())
            .unwrap_or(&[])
    }

    /// Part `i`'s area open to the air, m^2 (`WettedArea`), what it cools into the air through.
    pub fn wetted_m2(&self, i: usize) -> f64 {
        // a shaped fairing's shell drags, but its wetted area stays its base's (`Module_Drag.SetExposedArea` is
        // not run again once the shell's cube is weighted in: KSP2's 1.25 m fairing cools through 2.0 m^2)
        let faces = if self.fairing_faces(i).is_some() || self.wall_on(i).is_some() {
            self.faces[i]
        } else {
            self.drag_faces(i)
        };
        match faces {
            Some(f) => f.wetted(),
            None => {
                let s = self.rigid.sizes_m[i];
                2.0 * (s.x * s.y + s.y * s.z + s.x * s.z)
            }
        }
    }

    /// A wheel or leg folded out: its `EXTENDED` cube (KSP2's gear on the jet reaches 2.9 m^2 of air out,
    /// 1.9 folded), covered by its attach nodes as the folded one.
    fn gear_faces(&self, i: usize) -> Option<Faces> {
        if !self.gear_out.get(i).copied().unwrap_or(false) || self.faces[i].is_none() {
            return None;
        }
        let cube = self.gear_defs.get(i)?.as_ref()?.extended_cube.as_ref()?;
        let mut faces = Faces::from_cube(cube);
        for cover in &self.face_covers[i] {
            if cover.attached(&self.rigid.present) {
                faces.cover(cover.direction, cover.area);
            }
        }
        Some(faces)
    }

    /// A shaped fairing's faces while its panels are on: the shell's own cube (`SetDragCubes(jettisoned:
    /// false)` weights the procedural cube 1 and the base's 0), covered by its attach nodes as the base's.
    /// After jettison the base's own faces again.
    fn fairing_faces(&self, i: usize) -> Option<Faces> {
        if self.fairing_deployed.get(i).copied().unwrap_or(true) {
            return None;
        }
        let cube = self.fairing_cube.get(i)?.as_ref()?;
        let mut faces = Faces::from_cube(cube);
        for cover in &self.face_covers[i] {
            if cover.attached(&self.rigid.present) {
                faces.cover(cover.direction, cover.area);
            }
        }
        Some(faces)
    }

    /// A part's drag-cube `AreaDrag` for travel along `d` (unit, vessel frame) at `mach`.
    pub(crate) fn area_drag_along(&self, i: usize, d: DVec3, mach: f64) -> f64 {
        let du = DVec3::new(d.x, d.y, -d.z);
        let local = aero::rotate_inverse(self.part_rot[i], du);
        self.drag_faces(i)
            .map(|f| f.area_drag(&self.curves, local, mach))
            .unwrap_or(0.0)
    }

    /// Advance the parachutes one physics step as `Module_Parachute.OnModuleFixedUpdate` does: an armed chute
    /// opens partly once moving, below its deploy altitude or in air thicker than its minimum pressure, and
    /// (in its default SAFE mode) only while opening is safe for the canopy; it opens fully below its deploy
    /// altitude; each stage blends the drag cubes over `1 / speed` seconds. An open canopy heats above
    /// `MachSafetyScalar` and is lost past its maximum temperature; it is cut away once landed and nearly
    /// still, or out of the air.
    pub fn update_chutes(&mut self, flow: Airflow, air: ChuteAir, dt: f64) {
        let speed = flow.velocity.length();
        let mach = flow.mach(speed);
        let centre = self.mass_properties().centre_m;
        let (bx, by, bz) = flow.frame;
        for i in 0..self.chutes.len() {
            let Some(c) = self.chute_defs[i].clone() else {
                continue;
            };
            if !self.rigid.present[i] {
                continue;
            }
            let safety = c.safety;
            let area = safety.area_deployed_m2;
            let inv_thermal_mass = 1.0 / (area * safety.thermal_mass_per_area).max(1e-9);
            // `CalculateThermalProperties`: re-entry flux on the canopy above the safety Mach, from the
            // part's drag coefficient in its local airflow
            if mach > safety.mach_safety {
                let v = self.part_air_velocity(i, flow, centre);
                let part_speed = v.length();
                let cd = match self.chute_faces(i) {
                    Some(f) if part_speed > 0.0 => {
                        let d = v * (1.0 / part_speed);
                        let du = DVec3::new(d.dot(bx), d.dot(by), -d.dot(bz));
                        let local = aero::rotate_inverse(self.part_rot[i], du);
                        f.airstream(&self.curves, local, flow.mach(part_speed)).1
                    }
                    _ => 0.0,
                };
                let entry = thermal::REENTRY_FLUX_SCALE
                    * mach.powf(thermal::REENTRY_MACH_EXPONENT)
                    * flow
                        .density
                        .max(0.0)
                        .powf(thermal::REENTRY_DENSITY_EXPONENT)
                    * thermal::REENTRY_SKIN_FRICTION_SCALE
                    * cd.max(0.0).powf(thermal::THERMAL_SKIN_FRICTION)
                    * (safety.fraction_exposed * area)
                    * CHUTE_FLUX_THERMAL_SCALE;
                let heat = &mut self.chute_heat[i];
                if dt > 0.0 {
                    heat.d_entry_kw_s = ((entry - heat.entry_kw) / dt).max(0.0);
                }
                heat.entry_kw = entry;
            } else {
                self.chute_heat[i].entry_kw = 0.0;
            }
            let heat = &mut self.chute_heat[i];
            let air_flux = |t: f64| {
                (air.temperature_k - t)
                    * thermal::ATMOSPHERE_FLUX_SCALE
                    * air.conductivity
                    * area
                    * CHUTE_FLUX_THERMAL_SCALE
            };
            heat.atmo_kw = air_flux(heat.temp_k);
            heat.atmo_max_kw = air_flux(safety.max_temp_k);
            // `UpdateDeploySafety`, while packed or armed in the air
            heat.safety = DeploySafety::None;
            if flow.density > 0.0 && matches!(self.chutes[i], Chute::Stowed | Chute::Armed) {
                let lerp = (heat.atmo_max_kw + heat.atmo_kw) * safety.atmosphere_flux_safety_lerp;
                let after = |seconds: f64| {
                    heat.temp_k
                        + (heat.entry_kw + heat.d_entry_kw_s * seconds + lerp)
                            * inv_thermal_mass
                            * seconds
                };
                heat.safety = if heat.entry_kw + (heat.atmo_max_kw + heat.atmo_kw) / 2.0
                    < safety.flux_safety
                    || mach < safety.mach_safety
                {
                    DeploySafety::Safe
                } else if after(safety.seconds_for_unsafe) >= safety.max_temp_k {
                    DeploySafety::Unsafe
                } else if after(safety.seconds_for_risky) >= safety.max_temp_k {
                    DeploySafety::Risky
                } else {
                    DeploySafety::Safe
                };
            }
            match self.chutes[i] {
                Chute::Armed => {
                    // `ShouldDeployWhenArmed`: IMMEDIATE (or Deploy) opens at once; otherwise the chute needs
                    // speed and the air (thick enough, or low enough), and a safety its mode accepts.
                    let mode = self.chute_modes.get(i).copied().unwrap_or_default();
                    let open = if heat.now || mode == ose_data::craft::ChuteMode::Immediate {
                        heat.now = false;
                        true
                    } else {
                        speed * speed >= c.min_speed_to_deploy
                            && (air.height_m <= c.deploy_altitude_m
                                || air.pressure_atm >= c.min_pressure_atm)
                            && mode_allows(mode, heat.safety)
                    };
                    if open {
                        self.chutes[i] = Chute::SemiDeployed;
                        self.chute_open[i] = 0.0;
                    }
                }
                Chute::SemiDeployed => {
                    self.chute_open[i] += c.semi_deploy_rate.max(0.05) * dt;
                    if self.chute_open[i] >= 1.0 && air.height_m < c.deploy_altitude_m {
                        self.chutes[i] = Chute::Deployed;
                        self.chute_open[i] = 0.0;
                    } else {
                        self.chute_open[i] = self.chute_open[i].min(1.0);
                    }
                    self.update_cut(i, &c, speed, flow.density, air, dt);
                }
                Chute::Deployed => {
                    self.chute_open[i] =
                        (self.chute_open[i] + c.deploy_rate.max(0.05) * dt).min(1.0);
                    self.update_cut(i, &c, speed, flow.density, air, dt);
                }
                _ => {}
            }
        }
    }

    /// `Module_Parachute.UpdateCut`: an open chute is cut away once landed slower than its auto-cut speed or
    /// out of the air; otherwise its canopy takes the step's heat and is lost past its maximum temperature.
    fn update_cut(
        &mut self,
        i: usize,
        c: &ose_data::Parachute,
        speed: f64,
        density: f64,
        air: ChuteAir,
        dt: f64,
    ) {
        let safety = c.safety;
        let shielded = self.shielded[i] && !c.shielded_can_deploy;
        let heat = &mut self.chute_heat[i];
        if (speed < c.auto_cut_speed_mps && (air.landed || air.splashed))
            || density <= 1.401298464324817e-45
        {
            self.chutes[i] = Chute::Cut;
        } else if air.splashed {
            heat.temp_k = air.temperature_k;
        } else if !shielded {
            if heat.temp_k < SPACE_TEMPERATURE_K {
                heat.temp_k = safety.starting_temp_k;
            }
            let inv_thermal_mass =
                1.0 / (safety.area_deployed_m2 * safety.thermal_mass_per_area).max(1e-9);
            heat.temp_k += (heat.entry_kw + heat.atmo_kw) * inv_thermal_mass * dt;
            if heat.temp_k.is_nan() || heat.temp_k < SPACE_TEMPERATURE_K {
                heat.temp_k = SPACE_TEMPERATURE_K;
            }
            if heat.temp_k > safety.max_temp_k {
                heat.destroyed = true;
                self.chutes[i] = Chute::Cut;
            }
        }
    }

    /// Extend all deployable antennas (or retract them); returns how many changed.
    pub fn can_deploy(&self, i: usize, out: bool) -> bool {
        self.deploy_defs[i].is_none_or(|d| {
            if out {
                d.extendable && !(d.shielded_extension && self.shielded[i])
            } else {
                d.retractable
            }
        })
    }

    pub fn deploy_antennas(&mut self, out: bool) -> usize {
        let mut n = 0;
        for i in 0..self.deployed.len() {
            if self.rigid.present[i]
                && self.deploy_defs[i].is_some_and(|d| d.antenna && d.extendable)
                && self.can_deploy(i, out)
                && self.deployed[i] != out
            {
                self.deployed[i] = out;
                n += 1;
            }
        }
        n
    }

    /// Fold all deployable solar panels out (or back in); returns how many changed.
    pub fn deploy_panels(&mut self, out: bool) -> usize {
        let mut n = 0;
        for i in 0..self.electric.len() {
            if self.electric[i].solar_deployable
                && self.electric[i].solar_output > 0.0
                && self.rigid.present[i]
                && self.can_deploy(i, out)
                && self.deployed[i] != out
            {
                self.deployed[i] = out;
                n += 1;
            }
        }
        n
    }

    /// Fraction of `stage`'s rated thrust whose engines are still attached.
    pub fn thrust_scale(&self, stage: usize) -> f64 {
        let Some(engines) = self.stage_engines.get(stage) else {
            return 1.0;
        };
        let total: f64 = engines.iter().map(|&i| self.engine_thrust_kn[i]).sum();
        if total <= 0.0 {
            return 1.0;
        }
        let attached: f64 = engines
            .iter()
            .filter(|&&i| self.rigid.present[i])
            .map(|&i| self.engine_thrust_kn[i])
            .sum();
        attached / total
    }

    fn lifting_surface_active(&self, part: usize) -> bool {
        self.rigid.present[part]
            && !self.shielded[part]
            && !self.lift_node_links[part]
                .iter()
                .any(|&other| self.rigid.present[other])
    }

    fn lifting_force(
        &self,
        part: usize,
        frame: (DVec3, DVec3, DVec3),
        travel: DVec3,
        q: f64,
        mach: f64,
    ) -> DVec3 {
        let (fixed, moving) = self.lifting_components(part, frame, travel, q, mach);
        fixed + moving
    }
    fn lifting_at(&self, part: usize, flow: Airflow, centre: DVec3, moving: bool) -> DVec3 {
        let v = self.part_air_velocity(part, flow, centre);
        let speed = v.length();
        if speed <= 0. {
            return DVec3::ZERO;
        }
        let (fixed, control) = self.lifting_components(
            part,
            flow.frame,
            v * (1. / speed),
            0.5 * flow.density * speed * speed,
            flow.mach(speed),
        );
        if moving {
            control
        } else {
            fixed
        }
    }
    fn lifting_components(
        &self,
        part: usize,
        frame: (DVec3, DVec3, DVec3),
        travel: DVec3,
        q: f64,
        mach: f64,
    ) -> (DVec3, DVec3) {
        let Some((surface, curves)) = &self.lift_defs[part] else {
            return (DVec3::ZERO, DVec3::ZERO);
        };
        if !self.lifting_surface_active(part) {
            return (DVec3::ZERO, DVec3::ZERO);
        }
        let (x, y, z) = frame;
        let axis = surface
            .reference_frame
            .as_ref()
            .map(|f| f.direction(surface.axis))
            .unwrap_or(surface.axis);
        let axis = crate::rigid::to_vessel(aero::rotate(self.part_rot[part], axis));
        let normal = x * axis.x + y * axis.y + z * axis.z;
        let fixed = aero::surface_force(curves, surface, normal, travel, q, mach);
        if let Some(hinge) = &self.geometry[part].surface {
            let h =
                crate::rigid::to_vessel(aero::rotate(self.part_rot[part], hinge.axis)).normalized();
            let rotation = glam::DQuat::from_axis_angle(
                glam::DVec3::new(h.x, h.y, h.z),
                -self.surface_angles[part],
            );
            let neutral = crate::rigid::to_vessel(aero::rotate(
                self.part_rot[part],
                self.surface_normal(part, hinge),
            ));
            let rotated = rotation * glam::DVec3::new(neutral.x, neutral.y, neutral.z);
            let share = self.ctrl[part].1.clamp(0., 1.);
            let mut fixed_surface = surface.clone();
            fixed_surface.deflection_lift_coeff = hinge
                .fixed_lift_coeff
                .unwrap_or(surface.deflection_lift_coeff * (1. - share));
            let fixed = aero::surface_force(curves, &fixed_surface, normal, travel, q, mach);
            let mut moving_surface = surface.clone();
            let deployed = hinge
                .deploy
                .as_ref()
                .filter(|d| d.separate && d.angle_rad.abs() > 1e-10)
                .map(|d| (self.surface_deploy_angles[part] / d.angle_rad).clamp(0., 1.))
                .unwrap_or(1.);
            moving_surface.deflection_lift_coeff = hinge
                .moving_lift_coeff
                .unwrap_or(surface.deflection_lift_coeff * share)
                * deployed;
            let moving = aero::surface_force(
                curves,
                &moving_surface,
                x * rotated.x + y * rotated.y + z * rotated.z,
                travel,
                q,
                mach,
            );
            (fixed, moving)
        } else {
            (fixed, DVec3::ZERO)
        }
    }

    fn body_lifting_force(
        &self,
        part: usize,
        frame: (DVec3, DVec3, DVec3),
        travel: DVec3,
        q: f64,
        mach: f64,
    ) -> DVec3 {
        let props = self.drag_properties[part];
        if !self.rigid.present[part]
            || self.shielded[part]
            || !props.body_lift_enabled
            || props.body_lift_multiplier <= 0.0
        {
            return DVec3::ZERO;
        }
        let Some(faces) = &self.faces[part] else {
            return DVec3::ZERO;
        };
        let (x, y, z) = frame;
        let local = aero::rotate_inverse(
            self.part_rot[part],
            DVec3::new(travel.dot(x), travel.dot(y), -travel.dot(z)),
        );
        let vector = faces.body_lift_vector(&self.body_lift_curves.lift, local);
        let vector = self.mounted_offset(part, vector);
        let force = (x * vector.x + y * vector.y + z * vector.z)
            * (q / 1000.0
                * aero::settings().body_lift_multiplier
                * props.body_lift_multiplier
                * self.body_lift_curves.lift_mach.evaluate(mach));
        force - travel * force.dot(travel)
    }

    /// Lift plus induced drag of the exposed lifting surfaces, in inertial kN.
    /// `frame` includes craft roll and uses the same axes as propulsion and rendering.
    pub fn lift(&self, frame: (DVec3, DVec3, DVec3), v_air: DVec3, rho: f64, mach: f64) -> DVec3 {
        let speed = v_air.length();
        if speed <= 0.0 || rho <= 0.0 {
            return DVec3::ZERO;
        }
        (0..self.rigid.len()).fold(DVec3::ZERO, |sum, i| {
            sum + self.lifting_force(
                i,
                frame,
                v_air * (1.0 / speed),
                0.5 * rho * speed * speed,
                mach,
            )
        })
    }

    /// Actual per-surface lift and coefficient for condensation effects, using the same curves and
    /// attached-part mask as the flight force calculation.
    pub fn lifting_fx(
        &self,
        frame: (DVec3, DVec3, DVec3),
        v_air: DVec3,
        rho: f64,
        mach: f64,
    ) -> Vec<(u16, f32, f32)> {
        self.lifting_fx_local(Airflow::uniform(frame, v_air, rho, mach))
    }

    fn mounted_offset(&self, i: usize, offset: DVec3) -> DVec3 {
        crate::rigid::to_vessel(aero::rotate(self.part_rot[i], offset))
    }
    fn lift_offset(&self, i: usize) -> DVec3 {
        self.mounted_offset(
            i,
            self.lift_defs[i]
                .as_ref()
                .map(|(l, _)| {
                    l.reference_frame
                        .as_ref()
                        .map(|f| f.point(l.pressure_offset_m))
                        .unwrap_or(l.pressure_offset_m)
                })
                .unwrap_or(DVec3::ZERO),
        )
    }
    fn drag_offset(&self, i: usize) -> DVec3 {
        // Module_Drag adds raw module CoPOffset in the part frame, independently of
        // Module_LiftingSurface's optional named reference transform.
        self.mounted_offset(i, self.pressure_offsets_m[i] + self.raw_surface_offset(i))
    }
    fn body_lift_offset(&self, i: usize) -> DVec3 {
        self.mounted_offset(i, self.lift_offsets_m[i] + self.raw_surface_offset(i))
    }
    fn raw_surface_offset(&self, i: usize) -> DVec3 {
        self.lift_defs[i]
            .as_ref()
            .map(|(l, _)| l.pressure_offset_m)
            .unwrap_or(DVec3::ZERO)
    }
    fn control_offset(&self, i: usize) -> DVec3 {
        self.mounted_offset(
            i,
            self.pressure_offsets_m[i] + self.control_pressure_offsets_m[i],
        )
    }
    /// The air past part `i` as `Module_Drag` and `Module_LiftingSurface` see it: the part's own velocity
    /// (`PartBehavior.VelocityRelativeToSOIBodyFrame`, its rigidbody's centre of mass), not the velocity at
    /// its centre of pressure. A part spinning about its own centre of mass gets no damping from its drag, and
    /// a wing's flap lifts in the air its wing's centre of mass meets, however far behind it sits.
    fn part_air_velocity(&self, i: usize, flow: Airflow, centre: DVec3) -> DVec3 {
        let r = self.rigid.rest_mass_position(i) - centre;
        let (x, y, z) = flow.frame;
        flow.velocity + flow.angular_velocity.cross(x * r.x + y * r.y + z * r.z)
    }

    pub fn lifting_fx_local(&self, flow: Airflow) -> Vec<(u16, f32, f32)> {
        if flow.density <= 0.0 {
            return Vec::new();
        }
        let centre = self.mass_properties().centre_m;
        self.lift_defs
            .iter()
            .enumerate()
            .filter_map(|(i, def)| {
                let (surface, _) = def.as_ref()?;
                if !self.lifting_surface_active(i)
                    || (surface.deflection_lift_coeff <= 0.0
                        && self.geometry[i]
                            .surface
                            .as_ref()
                            .and_then(|s| s.moving_lift_coeff)
                            .unwrap_or(0.)
                            <= 0.)
                {
                    return None;
                }
                let v = self.part_air_velocity(i, flow, centre);
                let speed = v.length();
                if speed <= 0.0 {
                    return None;
                }
                let travel = v * (1.0 / speed);
                let force = self.lifting_force(
                    i,
                    flow.frame,
                    travel,
                    0.5 * flow.density * speed * speed,
                    flow.mach(speed),
                );
                let lift = force - travel * force.dot(travel);
                Some((
                    u16::try_from(i).ok()?,
                    surface.deflection_lift_coeff.max(
                        self.geometry[i]
                            .surface
                            .as_ref()
                            .and_then(|s| s.moving_lift_coeff)
                            .unwrap_or(0.),
                    ) as f32,
                    lift.length() as f32,
                ))
            })
            .collect()
    }

    /// Per-part inertial forces with craft-frame application offsets, following the last drag update.
    fn aero_loads(
        &self,
        frame: (DVec3, DVec3, DVec3),
        v_air: DVec3,
        rho: f64,
        mach: f64,
    ) -> Vec<PartForce> {
        let speed = v_air.length();
        if speed <= 0.0 || rho <= 0.0 {
            return Vec::new();
        }
        let travel = v_air * (1.0 / speed);
        let q = 0.5 * rho * speed * speed;
        (0..self.rigid.len())
            .filter(|&i| self.rigid.present[i] && !self.shielded[i])
            .flat_map(|i| {
                [
                    PartForce {
                        part: i,
                        force_kn: -travel * (q * self.part_cda_m2[i] / 1000.0),
                        offset_m: self.drag_offset(i),
                    },
                    PartForce {
                        part: i,
                        force_kn: self.lifting_components(i, frame, travel, q, mach).0,
                        offset_m: self.lift_offset(i),
                    },
                    PartForce {
                        part: i,
                        force_kn: self.lifting_components(i, frame, travel, q, mach).1,
                        offset_m: self.control_offset(i),
                    },
                    PartForce {
                        part: i,
                        force_kn: self.body_lifting_force(i, frame, travel, q, mach),
                        offset_m: self.body_lift_offset(i),
                    },
                ]
            })
            .collect()
    }

    fn airflow_moment(&self, frame: (DVec3, DVec3, DVec3), forces: &[PartForce]) -> DVec3 {
        let (x, y, z) = frame;
        let centre = self.mass_properties().centre_m;
        forces.iter().fold(DVec3::ZERO, |sum, f| {
            let r = self.rigid.rest_position(f.part) + f.offset_m - centre;
            sum + (x * r.x + y * r.y + z * r.z).cross(f.force_kn)
        })
    }

    /// Moment of the same part forces used by translation and structural loading, about current mass centre.
    pub fn aero_torque(
        &self,
        frame: (DVec3, DVec3, DVec3),
        v_air: DVec3,
        rho: f64,
        mach: f64,
    ) -> DVec3 {
        self.airflow_moment(frame, &self.aero_loads(frame, v_air, rho, mach))
    }

    /// Resolve airflow once for flight and preserve its per-part application points for the joint solver.
    pub fn aerodynamics(
        &mut self,
        stage: usize,
        frame: (DVec3, DVec3, DVec3),
        v_air: DVec3,
        rho: f64,
        mach: f64,
    ) -> AeroForces {
        self.aerodynamics_local(stage, Airflow::uniform(frame, v_air, rho, mach))
    }

    /// Forces at each part's local velocity, including rotation about the current mass centre.
    pub fn aerodynamics_local(&mut self, stage: usize, flow: Airflow) -> AeroForces {
        let cda_m2 = self.aero_local(stage, flow);
        self.part_aero_kn.fill((DVec3::ZERO, DVec3::ZERO));
        let centre = self.mass_properties().centre_m;
        let mut forces = Vec::new();
        let mut out = AeroForces {
            cda_m2,
            ..Default::default()
        };
        for i in 0..self.rigid.len() {
            if !self.rigid.present[i] || self.shielded[i] || flow.density <= 0.0 {
                continue;
            }
            let v = self.part_air_velocity(i, flow, centre);
            let speed = v.length();
            let drag = if speed > 0.0 {
                -v * (0.5 * flow.density * speed * self.part_cda_m2[i] / 1000.0)
            } else {
                DVec3::ZERO
            };
            let fixed_lift = self.lifting_at(i, flow, centre, false);
            let moving_lift = self.lifting_at(i, flow, centre, true);
            let lift = fixed_lift + moving_lift;
            let body_v = self.part_air_velocity(i, flow, centre);
            let body_speed = body_v.length();
            let body_lift = if body_speed > 0.0 {
                self.body_lifting_force(
                    i,
                    flow.frame,
                    body_v * (1.0 / body_speed),
                    0.5 * flow.density * body_speed * body_speed,
                    flow.mach(body_speed),
                )
            } else {
                DVec3::ZERO
            };
            self.part_aero_kn[i] = (lift + body_lift, drag);
            out.drag_kn = out.drag_kn + drag;
            out.lift_kn = out.lift_kn + lift + body_lift;
            forces.push(PartForce {
                part: i,
                force_kn: drag,
                offset_m: self.drag_offset(i),
            });
            forces.push(PartForce {
                part: i,
                force_kn: fixed_lift,
                offset_m: self.lift_offset(i),
            });
            forces.push(PartForce {
                part: i,
                force_kn: moving_lift,
                offset_m: self.control_offset(i),
            });
            forces.push(PartForce {
                part: i,
                force_kn: body_lift,
                offset_m: self.body_lift_offset(i),
            });
        }
        out.torque_knm = self.airflow_moment(flow.frame, &forces);
        self.resolved_aero_forces = Some(forces);
        out
    }

    /// A control surface's current deflection, rad.
    pub fn surface_angle(&self, part: usize) -> f64 {
        self.surface_angles[part]
    }

    /// Drop the airflow kept for the next tick (`airflow_one_tick_late`).
    pub fn forget_last_airflow(&mut self) {
        self.airflow_last_tick = None;
    }

    /// The airflow forces of `aerodynamics_local` as KSP2 applies them in flight: each part's drag and lift
    /// are worked out in the part's own frame (`Module_Drag` sets an `IForce`'s `RelativeForce`) after
    /// `RigidbodyBehavior` has already pushed this tick's forces into PhysX, so a tick flies on the forces of
    /// the tick before, turned with the craft. Traced on a free-falling Mk1 pod: KSP2's spin follows
    /// torque(previous pose) / inertia exactly, and that one-tick lag is what keeps a capsule tumbling
    /// through reentry instead of settling. `now` is this tick's result (from `aerodynamics_local`).
    pub fn airflow_one_tick_late(
        &mut self,
        frame: (DVec3, DVec3, DVec3),
        now: AeroForces,
    ) -> AeroForces {
        let (x, y, z) = frame;
        let local = |v: DVec3| DVec3::new(v.dot(x), v.dot(y), v.dot(z));
        let world = |v: DVec3| x * v.x + y * v.y + z * v.z;
        let current: Vec<PartForce> = self
            .resolved_aero_forces
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|f| PartForce {
                force_kn: local(f.force_kn),
                ..*f
            })
            .collect();
        let last = self.airflow_last_tick.replace(current);
        let Some(last) = last.filter(|l| {
            l.iter()
                .all(|f| f.part < self.rigid.len() && self.rigid.present[f.part])
        }) else {
            return now;
        };
        let forces: Vec<PartForce> = last
            .iter()
            .map(|f| PartForce {
                force_kn: world(f.force_kn),
                ..*f
            })
            .collect();
        // `aerodynamics_local` lists each part's drag, then its fixed, moving and body lift
        let (mut drag_kn, mut lift_kn) = (DVec3::ZERO, DVec3::ZERO);
        for (k, f) in forces.iter().enumerate() {
            if k % 4 == 0 {
                drag_kn = drag_kn + f.force_kn;
            } else {
                lift_kn = lift_kn + f.force_kn;
            }
        }
        let out = AeroForces {
            cda_m2: now.cda_m2,
            lift_kn,
            drag_kn,
            torque_knm: self.airflow_moment(frame, &forces),
        };
        self.resolved_aero_forces = Some(forces);
        out
    }

    /// How far each control surface deflects for steering command `cmd` (inertial, a share of full turning
    /// about each axis): the surface turns so its lift's torque helps the command, up to its range, rad.
    pub fn surface_deflections(
        &self,
        frame: (DVec3, DVec3, DVec3),
        cmd: DVec3,
    ) -> Vec<(usize, f64)> {
        let (bx, by, bz) = frame;
        let to_inertial = |v: DVec3| bx * v.x + by * v.y + bz * v.z;
        let c = self.mass_properties().centre_m;
        (0..self.rigid.len())
            .filter_map(|i| {
                let (range, share) = self.ctrl[i];
                if self.geometry[i].surface.is_some() {
                    return (self.rigid.present[i]
                        && self.lifting_surface_active(i)
                        && range > 0.0
                        && share > 0.0)
                        .then_some((i, self.surface_angles[i]));
                }
                let (l, _) = self.lift_defs[i].as_ref()?;
                if range <= 0.0 || share <= 0.0 || !self.lifting_surface_active(i) {
                    return None;
                }
                let u = aero::rotate(self.part_rot[i], l.axis);
                let axis = bx * u.x + by * u.y + bz * (-u.z);
                let centre = self.rigid.rest_position(i) + self.control_offset(i);
                // the torque a push along the surface's axis gives
                let lever = to_inertial(centre - c).cross(axis);
                let along = if lever.length() > 1e-6 {
                    cmd.dot(lever.normalized()).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                Some((i, along * range))
            })
            .collect()
    }

    /// How far each engine of flight stage `stage` gimbals for steering command `cmd` (as
    /// `surface_deflections`): (part, about its own X, about its own Z), rad, each up to its gimbal range,
    /// turned so the thrust's torque helps the command.
    pub fn gimbal_deflections(
        &self,
        stage: usize,
        facing: DVec3,
        cmd: DVec3,
    ) -> Vec<(usize, f64, f64)> {
        let c = self.rigid.rest_centre();
        let engines = self.stage_engines.get(stage).cloned().unwrap_or_default();
        engines
            .into_iter()
            .filter(|&i| self.rigid.present[i] && self.gimbal_range_rad[i] > 0.0)
            .map(|i| {
                let q = self.part_rot[i];
                let thrust = self.axis_inertial(facing, aero::rotate(q, DVec3::new(0.0, 1.0, 0.0)));
                let lever = self.offset_inertial(facing, self.rigid.rest_position(i) - c);
                let range = self.gimbal_range_rad[i];
                let about = |a: DVec3| {
                    // tilting the thrust about `a` pushes it sideways along a x thrust
                    let a = self.axis_inertial(facing, aero::rotate(q, a));
                    let torque = lever.cross(a.cross(thrust));
                    if torque.length() > 1e-6 {
                        cmd.dot(torque.normalized()).clamp(-1.0, 1.0) * range
                    } else {
                        0.0
                    }
                };
                (
                    i,
                    about(DVec3::new(1.0, 0.0, 0.0)),
                    about(DVec3::new(0.0, 0.0, 1.0)),
                )
            })
            .collect()
    }

    /// How much torque the control surfaces can give at full deflection in this airflow, kN·m: each moving
    /// surface's extra lift at its deflection range (dynamic pressure × 0.036 × lift coefficient × moving share
    /// × the lift curve at the range × its Mach curve) at its distance from the centre of mass.
    pub fn control_authority(&self, v_air: DVec3, rho: f64, mach: f64) -> f64 {
        self.control_authority_local(Airflow::uniform(
            basis(DVec3::new(0.0, 1.0, 0.0)),
            v_air,
            rho,
            mach,
        ))
    }

    pub fn control_authority_local(&self, flow: Airflow) -> f64 {
        if flow.density <= 0.0 {
            return 0.0;
        }
        let c = self.mass_properties().centre_m;
        let mut total = 0.0;
        for i in 0..self.rigid.len() {
            let (range, share) = self.ctrl[i];
            let Some((_l, curves)) = &self.lift_defs[i] else {
                continue;
            };
            if range <= 0.0 || share <= 0.0 || !self.lifting_surface_active(i) {
                continue;
            }
            let speed = self.part_air_velocity(i, flow, c).length();
            let q = 0.5 * flow.density * speed * speed;
            let mach = flow.mach(speed);
            let lift = q
                * aero::settings().lift_multiplier
                * self.control_lift_coeff(i)
                * curves
                    .lift
                    .evaluate((range * self.controls[i].surface_authority).sin())
                * curves.lift_mach.evaluate(mach);
            let centre = self.rigid.rest_position(i) + self.control_offset(i);
            total += lift.max(0.0) * (centre - c).length();
        }
        total
    }

    /// Drag in the rolled craft frame: sets each part's `Cd * A` and returns the total, m^2.
    /// Parts without a cube add none; a fairing's shell contribution belongs to its base part.
    pub fn aero(
        &mut self,
        stage: usize,
        frame: (DVec3, DVec3, DVec3),
        v_air: DVec3,
        rho: f64,
        mach: f64,
    ) -> f64 {
        self.aero_local(stage, Airflow::uniform(frame, v_air, rho, mach))
    }

    fn aero_local(&mut self, stage: usize, flow: Airflow) -> f64 {
        if self.untrimmed(stage) {
            self.trim_to(stage);
        }
        self.update_exposed_faces();
        self.last_air_speed_mps = flow.velocity.length();
        self.last_airflow = Some(flow);
        self.part_cda_m2.fill(0.0);
        if flow.density <= 0.0 {
            return 0.0;
        }
        let centre = self.mass_properties().centre_m;
        let (bx, by, bz) = flow.frame;
        let mut total = 0.0;
        for i in 0..self.rigid.len() {
            if !self.rigid.present[i] || self.shielded[i] {
                continue;
            }
            let v = self.part_air_velocity(i, flow, centre);
            let speed = v.length();
            if speed <= 0.0 {
                continue;
            }
            let d = v * (1.0 / speed);
            let du = DVec3::new(d.dot(bx), d.dot(by), -d.dot(bz));
            let mach = flow.mach(speed);
            let rho = flow.density;
            let local = aero::rotate_inverse(self.part_rot[i], du);
            // an opening parachute takes its weighted packed, semi-deployed and deployed shapes
            let area_drag = match self.drag_faces(i) {
                Some(f) => f.area_drag(&self.curves, local, mach),
                None => 0.0,
            };
            let cda = if self.drag_properties[i].drag_enabled {
                aero::cda_m2(&self.curves, area_drag, rho * speed)
            } else {
                0.0
            };
            self.part_cda_m2[i] = cda;
            total += cda;
        }
        // Fairing drag uses the local airflow at the base part, as do its structural loads.
        for (part, front, side) in self.fairing_shells() {
            if self.shielded[part] || !self.drag_properties[part].drag_enabled {
                continue;
            }
            let v = self.part_air_velocity(part, flow, centre);
            let speed = v.length();
            if speed <= 0.0 {
                continue;
            }
            let along = (v.dot(by) / speed).abs().min(1.0);
            let across = (1.0 - along * along).max(0.0).sqrt();
            let cda = front * FAIRING_CD_FRONT * along + side * FAIRING_CD_SIDE * across;
            self.part_cda_m2[part] += cda;
            total += cda;
        }
        total
    }

    /// Load the structure with one flight step's thrust and drag. Pieces that broke off are removed from the
    /// structure and returned; the caller takes their mass off the vessel and spawns them.
    pub fn apply(&mut self, p: &Powered, out: &StepOutcome, dt: f64) -> Vec<Piece> {
        // RCS and converters may have changed tank contents since the flight-state sync.
        self.sync_structural_mass();
        let resolved = self.resolved_engine_thrust.take();
        let nozzle_forces = std::mem::take(&mut self.resolved_nozzle_forces);
        let aero_forces = self.resolved_aero_forces.take();
        let surface_forces = std::mem::take(&mut self.surface_loads);
        let actuators = self.resolved_actuators.take();
        self.engine_gimbals.clear();
        if let (Some(channels), Some(thrusts)) = (&actuators, &resolved) {
            for i in self.live_engines(p.stage) {
                if self.geometry[i]
                    .engines
                    .first()
                    .is_some_and(|j| !j.is_empty())
                {
                    continue;
                }
                if thrusts[i] <= 0.0 || self.gimbal_range_rad[i] <= 0.0 {
                    continue;
                }
                let axes = self.part_axes(i);
                let mut force = axes[1] * thrusts[i];
                for (a, input) in channels.iter().zip(&out.actuator_inputs) {
                    if a.part == i && a.axial.is_some() {
                        force = force + a.force_kn * *input;
                    }
                }
                for correction in &out.actuator_axial_corrections {
                    if correction.part == i {
                        force = force + correction.force_kn;
                    }
                }
                if let Ok(part) = u16::try_from(i) {
                    self.engine_gimbals.push((
                        part,
                        DVec3::new(-force.dot(axes[0]), force.dot(axes[1]), -force.dot(axes[2]))
                            .normalized(),
                    ));
                }
            }
        }
        if self.untrimmed(p.stage) {
            self.trim_to(p.stage);
        }
        let (bx, by, bz) = crate::flight::vessel_basis(p);
        let to_vessel = |v: DVec3| DVec3::new(v.dot(bx), v.dot(by), v.dot(bz));
        let alpha = to_vessel(out.angular_accel);
        let turning = alpha.length() > 1e-4 || out.angvel.length() > 1e-3;
        let loaded = actuators.as_ref().is_some_and(|channels| {
            channels.iter().zip(&out.actuator_inputs).any(|(a, input)| {
                (a.force_kn * *input).length() >= QUIET_KN
                    || (a.torque_knm * *input).length() >= QUIET_KN
            })
        }) || !surface_forces.is_empty()
            || aero_forces
                .as_ref()
                .is_some_and(|forces| forces.iter().any(|f| f.force_kn.length() >= QUIET_KN));
        if p.crashed
            || (p.landed && !loaded)
            || (out.thrust_kn < QUIET_KN && out.drag_kn.length() < QUIET_KN && !turning && !loaded)
        {
            // nothing pushes the structure: let it ring down
            self.engine_load_kn.iter_mut().for_each(|x| *x = 0.0);
            self.rigid.relax(dt);
            return Vec::new();
        }
        let present: Vec<usize> = (0..self.rigid.len())
            .filter(|&i| self.rigid.present[i])
            .collect();
        let mut forces: Vec<PartForce> = surface_forces
            .into_iter()
            .filter(|f| self.rigid.present[f.part])
            .map(|f| PartForce {
                force_kn: to_vessel(f.force_kn),
                ..f
            })
            .collect();
        // thrust over the attached engines of the burning stage
        let fuel_resolved = resolved.is_some();
        if let Some(delivered) = resolved {
            self.engine_load_target_kn.copy_from_slice(&delivered);
        } else if out.thrust_kn > 0.0 {
            if let Some(engines) = self.stage_engines.get(p.stage) {
                // only engines that still have propellant push
                let live: Vec<usize> = engines
                    .iter()
                    .copied()
                    .filter(|&i| {
                        self.rigid.present[i] && self.engine_thrust_kn[i] > 0.0 && self.fed(i)
                    })
                    .collect();
                let rated: f64 = live
                    .iter()
                    .map(|&i| self.engine_thrust_kn[i] * self.engine_duty(i, p.throttle))
                    .sum();
                for &i in &live {
                    self.engine_load_target_kn[i] =
                        out.thrust_kn * self.engine_thrust_kn[i] * self.engine_duty(i, p.throttle)
                            / rated;
                }
            }
        }
        // Authored engine forces use the same nozzle positions/directions as flight dynamics.
        forces.extend(nozzle_forces.into_iter().filter(|f| {
            self.geometry[f.part]
                .engines
                .first()
                .is_some_and(|j| !j.is_empty())
        }));
        // Fuel-resolved flight and the structure must receive the same delivered force this tick.
        // A separate structural filter would invent a thrust tail after a partial/empty burn.
        // Legacy stage-only callers retain their existing response proxy.
        let k = if fuel_resolved {
            1.0
        } else {
            1.0 - (-dt / THRUST_LAG_S).exp()
        };
        for i in 0..self.engine_load_kn.len() {
            let target = self.engine_load_target_kn[i];
            self.engine_load_target_kn[i] = 0.0;
            self.engine_load_kn[i] += (target - self.engine_load_kn[i]) * k;
            if self.rigid.present[i]
                && self.engine_load_kn[i].abs() > 1e-6
                && self.geometry[i]
                    .engines
                    .first()
                    .is_none_or(|j| j.is_empty())
            {
                forces.push(PartForce {
                    part: i,
                    force_kn: self.part_axes(i)[1] * self.engine_load_kn[i],
                    offset_m: DVec3::ZERO,
                });
            }
        }
        // drag over the attached parts by frontal area on each axis
        let drag = DVec3::new(
            out.drag_kn.dot(bx),
            out.drag_kn.dot(by),
            out.drag_kn.dot(bz),
        );
        let cda_total: f64 = present.iter().map(|&i| self.part_cda_m2[i]).sum();
        if let Some(loads) = aero_forces {
            forces.extend(
                loads
                    .into_iter()
                    .filter(|f| self.rigid.present[f.part])
                    .map(|f| PartForce {
                        force_kn: to_vessel(f.force_kn),
                        ..f
                    }),
            );
        } else if drag.length() >= QUIET_KN && cda_total > 0.0 {
            for &i in &present {
                forces.push(PartForce {
                    part: i,
                    force_kn: drag * (self.part_cda_m2[i] / cda_total),
                    offset_m: DVec3::ZERO,
                });
            }
        } else if drag.length() >= QUIET_KN && !present.is_empty() {
            let area = |i: usize| {
                let s = self.rigid.sizes_m[i];
                DVec3::new(s.y * s.z, s.x * s.z, s.x * s.y)
            };
            let total = present.iter().fold(DVec3::ZERO, |a, &i| a + area(i));
            for &i in &present {
                let a = area(i);
                let share = |n: f64, t: f64| if t > 0.0 { n / t } else { 0.0 };
                forces.push(PartForce {
                    part: i,
                    force_kn: DVec3::new(
                        drag.x * share(a.x, total.x),
                        drag.y * share(a.y, total.y),
                        drag.z * share(a.z, total.z),
                    ),
                    offset_m: DVec3::ZERO,
                });
            }
        }
        // turning the vessel: the wheels twist it at the root, the gimbals push sideways at the engines
        let mut turn = turning.then(|| {
            let need = out.control_torque_knm.map(to_vessel).unwrap_or_else(|| {
                self.rigid
                    .torque_for(to_vessel(out.angular_accel - out.external_angular_accel))
            });
            let share = out.wheel_share.clamp(0.0, 1.0);
            let mut t = Turning {
                alpha,
                omega: to_vessel(out.angvel),
                torques: vec![(self.root, need * share)],
                forces: Vec::new(),
            };
            let engines = self.live_engines(p.stage);
            let c = self.rigid.rest_centre();
            let gimbal = need * (1.0 - share);
            if gimbal.length() > 0.0 && !engines.is_empty() {
                let each = gimbal * (1.0 / engines.len() as f64);
                for &e in &engines {
                    let r = self.rigid.rest_position(e) - c;
                    if r.length_squared() > 1e-6 {
                        t.forces.push(PartForce {
                            part: e,
                            force_kn: each.cross(r) * (1.0 / r.length_squared()),
                            offset_m: DVec3::ZERO,
                        });
                    }
                }
            } else if gimbal.length() > 0.0 {
                t.torques[0].1 = need;
            }
            t
        });
        if let Some(channels) = actuators {
            let t = turn.get_or_insert_with(|| Turning {
                alpha,
                omega: to_vessel(out.angvel),
                ..Default::default()
            });
            t.torques.clear();
            t.forces.clear();
            forces.extend(
                out.actuator_axial_corrections
                    .iter()
                    .filter(|f| self.rigid.present[f.part])
                    .copied(),
            );
            for (a, input) in channels.iter().zip(&out.actuator_inputs) {
                if self.rigid.present[a.part] {
                    if a.force_kn.length_squared() > 0.0 {
                        forces.push(PartForce {
                            part: a.part,
                            force_kn: a.force_kn * *input,
                            offset_m: a.offset_m,
                        });
                    } else {
                        t.torques.push((a.part, a.torque_knm * *input));
                    }
                }
            }
        }
        if p.ground_anchored {
            let clamps: Vec<_> = self
                .rigid
                .launch_clamps
                .iter()
                .copied()
                .filter(|&i| self.rigid.present[i])
                .collect();
            if !clamps.is_empty() {
                let reaction = forces.iter().fold(DVec3::ZERO, |sum, f| sum + f.force_kn)
                    * (-1.0 / clamps.len() as f64);
                for part in clamps {
                    forces.push(PartForce {
                        part,
                        force_kn: reaction,
                        offset_m: DVec3::ZERO,
                    });
                }
            }
        }
        let broken = self
            .rigid
            .step_turning(dt, DVec3::ZERO, &forces, turn.as_ref());
        if broken.is_empty() {
            return Vec::new();
        }
        self.part_log.extend(
            broken
                .iter()
                .map(|b| PartLoss::JointBroken(b.child, b.parent)),
        );
        self.split_off(bx, by, bz)
    }

    /// Take the groups no longer joined to the root out of the structure as pieces (`bx`..`bz`: the vessel
    /// frame in inertial axes).
    fn split_off(&mut self, bx: DVec3, by: DVec3, bz: DVec3) -> Vec<Piece> {
        // last tick's airflow belonged to the craft before it came apart
        self.airflow_last_tick = None;
        let groups = self.rigid.groups();
        let Some(keep) = groups.iter().find(|g| g.contains(&self.root)).cloned() else {
            return Vec::new();
        };
        let (keep_c, keep_v) = self.rigid.centre_of(&keep);
        let to_inertial = |v: DVec3| bx * v.x + by * v.y + bz * v.z;
        let mut pieces = Vec::new();
        for g in groups.into_iter().filter(|g| !g.contains(&self.root)) {
            let (c, v) = self.rigid.centre_of(&g);
            let mass = self.net.mass_of(&g);
            let dry: f64 = g.iter().map(|&i| self.net.dry_t[i]).sum();
            pieces.push(Piece {
                mass_t: mass,
                propellant_t: mass - dry,
                offset_m: to_inertial(c - keep_c),
                dv_mps: to_inertial(v - keep_v),
                spin: DVec3::ZERO,
                parts: g,
            });
        }
        for piece in &pieces {
            self.rigid.remove_parts(&piece.parts);
            self.net.remove_parts(&piece.parts);
        }
        pieces
    }
}

/// A Mk1 pod with its parachute on top and, if `shield`, a 1.25 m heat shield under it, with the stock part
/// catalog (for heat tests).
#[cfg(test)]
pub(crate) fn test_capsule(shield: bool) -> (Craft, Vec<PartDef>, Vec<ResourceDef>) {
    let crafts: Vec<Craft> =
        serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
    let defs: Vec<PartDef> =
        serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
    let res: Vec<ResourceDef> =
        serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
    let c = crafts
        .iter()
        .find(|c| c.name == "Stock12_StartRocket")
        .unwrap();
    let mut parts = vec![c.parts[0].clone()];
    if shield {
        let mut h = c.parts[1].clone();
        h.part_id = "heatshield_1v".into();
        h.local_position.y = -0.392;
        h.resources = vec![ose_data::craft::StoredResource {
            resource: "Ablator".into(),
            stored_units: 0.2,
            capacity_units: 0.2,
        }];
        parts.push(h);
    }
    let mut chute = c.parts[4].clone();
    chute.parent = Some(0);
    parts.push(chute);
    let craft = Craft {
        colors: None,
        loose: Vec::new(),
        name: "Capsule".into(),
        description: String::new(),
        stages: vec![vec![parts.len() - 1]],
        parts,
    };
    (craft, defs, res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flight::{FlightSpec, StageSpec};

    fn reentry_stack(thin: bool, rotated: bool) -> Structure {
        let (mut craft, mut defs, resources) = test_capsule(true);
        craft.parts.truncate(2);
        craft.stages = vec![Vec::new()];
        for (i, part) in craft.parts.iter_mut().enumerate() {
            part.resources.clear();
            part.local_position = DVec3::new(0.0, -2.0 * i as f64, 0.0);
            part.local_rotation = ose_data::craft::Quat {
                w: 1.0,
                ..Default::default()
            };
            part.parent = (i > 0).then_some(0);
            part.own_node = (i > 0).then(|| "test_top".into());
            part.parent_node = (i > 0).then(|| "test_bottom".into());
            let def = defs.iter_mut().find(|d| d.id == part.part_id).unwrap();
            let mut node = def.attach_nodes[0].clone();
            node.node_type = "stack".into();
            node.size = 4; // deliberately unrelated to the cube's cross-section
            node.id = "test_top".into();
            node.orientation = DVec3::new(0.0, 1.0, 0.0);
            let mut bottom = node.clone();
            bottom.id = "test_bottom".into();
            bottom.orientation = -node.orientation;
            def.attach_nodes = vec![node, bottom];
            let mut cube = def.drag_cubes[0].clone();
            cube.area = if i == 0 {
                [2.0; 6]
            } else {
                [0.75, 0.75, 0.25, 0.25, 0.5, 0.5]
            };
            cube.drag = [1.0; 6];
            cube.depth = [if thin && i == 1 { 0.1 } else { 1.0 }; 6];
            def.drag_cubes = vec![cube];
        }
        if rotated {
            let s = std::f64::consts::FRAC_1_SQRT_2;
            craft.parts[1].local_rotation = ose_data::craft::Quat {
                z: s,
                w: s,
                ..Default::default()
            };
        }
        if thin {
            let mut end = craft.parts[0].clone();
            end.guid = "end-cube".into();
            end.parent = Some(1);
            end.own_node = Some("test_top".into());
            end.parent_node = Some("test_bottom".into());
            end.local_position.y = -4.0;
            craft.parts.push(end);
        }
        let mut s = Structure::build(&craft, &defs, &resources);
        s.geometry.fill(Default::default());
        s.lift_defs.fill(None);
        s.heatshields.fill(None);
        s.stowed_box[0] = (DVec3::ZERO, DVec3::new(1.0, 1.0, 1.0));
        s.stowed_box[1] = (DVec3::ZERO, DVec3::new(0.5, 0.5, 0.5));
        s.stowed_corners[0] = Some(thermal::box_corners(DVec3::ZERO, DVec3::new(1.0, 1.0, 1.0)));
        s.stowed_corners[1] = Some(thermal::box_corners(DVec3::ZERO, DVec3::new(0.5, 0.5, 0.5)));
        s
    }

    #[test]
    fn reentry_uses_attached_cube_area_and_full_heating_cross_section() {
        let mut s = reentry_stack(false, false);
        assert_eq!(s.faces[0].unwrap().area[3], 1.75);
        let frame = (
            DVec3::new(1.0, 0.0, 0.0),
            DVec3::new(0.0, 1.0, 0.0),
            DVec3::new(0.0, 0.0, 1.0),
        );
        let flow = Airflow::uniform(frame, DVec3::new(0.0, -2100.0, 0.0), 0.01, 7.0);
        let before = s.temperature_k[0];
        s.update_heat_in_flow(flow, 220.0, 0.0, &thermal::HeatSettings::default(), 0.02);
        // The 1x1 upstream outline shadows a quarter of the 2x2 pod outline.
        // Source UpdateReentryFlux uses the full cube area (2), not the covered face (1.75).
        let expected = 500.0 * 7.0_f64.powi(3) * 0.75 * 2.0 * 0.01_f64.powf(0.53);
        assert!((s.reentry_flux_kw[0] - expected).abs() < 1e-8);
        assert!((s.temperature_k[0] - before - expected / s.thermal_mass[0] * 0.02).abs() < 1e-9);

        let rotated = reentry_stack(false, true);
        assert!(
            (rotated.faces[0].unwrap().area[3] - 1.25).abs() < 1e-12,
            "a rotated neighbour covers its X cross-section, independent of node size"
        );
    }

    #[test]
    fn reentry_drag_and_heat_recover_after_staging_or_loss_of_a_neighbour() {
        let mut s = reentry_stack(false, false);
        let frame = (
            DVec3::new(1.0, 0.0, 0.0),
            DVec3::new(0.0, 1.0, 0.0),
            DVec3::new(0.0, 0.0, 1.0),
        );
        let flow = Airflow::uniform(frame, DVec3::new(0.0, -2100.0, 0.0), 0.01, 7.0);
        s.aerodynamics_local(0, flow);
        let covered = s.part_cda_m2[0];
        s.stage_parts = vec![vec![0, 1], vec![0]];
        s.first_stage_pending = false;
        let force = s.aerodynamics_local(1, flow);
        assert_eq!(s.faces[0].unwrap().area[3], 2.0);
        assert!(s.part_cda_m2[0] > covered);
        let q_kn = 0.5 * 0.01 * 2100.0_f64.powi(2) / 1000.0;
        assert!((force.drag_kn.y - q_kn * s.part_cda_m2[0]).abs() < 1e-10);
        assert_eq!(s.part_cda_m2[1], 0.0);
        s.update_heat_in_flow(flow, 220.0, 0.0, &thermal::HeatSettings::default(), 0.02);
        let expected = 500.0 * 7.0_f64.powi(3) * 2.0 * 0.01_f64.powf(0.53);
        assert!((s.reentry_flux_kw[0] - expected).abs() < 1e-8);
        // Repeated evaluation must not accumulate face coverage.
        s.aerodynamics_local(1, flow);
        assert_eq!(s.faces[0].unwrap().area[3], 2.0);

        let mut damaged = reentry_stack(false, false);
        damaged.rigid.remove_parts(&[1]);
        damaged.update_heat_in_flow(flow, 220.0, 0.0, &thermal::HeatSettings::default(), 0.02);
        assert_eq!(damaged.faces[0].unwrap().area[3], 2.0);
        assert!((damaged.reentry_flux_kw[0] - expected).abs() < 1e-8);
    }

    #[test]
    fn thin_stack_neighbours_cover_the_next_cube_only_while_attached() {
        let mut s = reentry_stack(true, false);
        assert_eq!(
            s.faces[0].unwrap().area[3],
            0.0,
            "the thin neighbour also exposes the next 2 m2 cube"
        );
        s.rigid.remove_parts(&[2]);
        s.update_exposed_faces();
        assert_eq!(s.faces[0].unwrap().area[3], 1.75);
        s.rigid.remove_parts(&[1]);
        s.update_exposed_faces();
        assert_eq!(s.faces[0].unwrap().area[3], 2.0);
    }

    #[test]
    fn reentry_coverage_tracks_part_identity_and_the_thin_intermediate() {
        let mut s = reentry_stack(true, false);
        s.rigid.present[2] = false;
        s.update_exposed_faces();
        assert_eq!(s.faces[0].unwrap().area[3], 1.75);
        // The count stays at two; both the direct blocker and the link to the far cube changed.
        s.rigid.present[2] = true;
        s.rigid.present[1] = false;
        s.update_exposed_faces();
        assert_eq!(s.faces[0].unwrap().area[3], 2.0);

        let mut s = reentry_stack(true, false);
        s.rigid.present[1] = false;
        s.update_exposed_faces();
        assert_eq!(
            s.faces[0].unwrap().area[3],
            2.0,
            "a far cube cannot cover through a missing intermediate part"
        );
    }

    /// The starter rocket with three large landing legs on its tank.
    fn lander() -> (Craft, Vec<PartDef>, Vec<ResourceDef>) {
        let (crafts, defs, res) = assets();
        let mut c = crafts
            .iter()
            .find(|c| c.name == "Stock12_StartRocket")
            .unwrap()
            .clone();
        let tank = 2;
        for k in 0..3 {
            let a = k as f64 * std::f64::consts::TAU / 3.0;
            let mut leg = c.parts[tank].clone();
            leg.guid = format!("leg{k}");
            leg.part_id = "landingleg_2v".into();
            leg.parent = Some(tank);
            leg.own_node = None;
            leg.parent_node = None;
            leg.resources = Vec::new();
            leg.local_position = DVec3::new(0.65 * a.cos(), -0.9, 0.65 * a.sin());
            let half = -a * 0.5 + std::f64::consts::FRAC_PI_4;
            leg.local_rotation = ose_data::craft::Quat {
                x: 0.0,
                y: half.sin(),
                z: 0.0,
                w: half.cos(),
            };
            c.parts.push(leg);
        }
        (c, defs, res)
    }

    fn airflow_fixture() -> (Structure, Powered, usize) {
        let (crafts, defs, res) = assets();
        let craft = crafts.iter().find(|c| c.name == "Stock04_Jet").unwrap();
        let mut s = Structure::build(craft, &defs, &res);
        for props in &mut s.drag_properties {
            props.drag_enabled = true;
            props.body_lift_enabled = false;
        }
        let wing = s.lift_defs.iter().position(Option::is_some).unwrap();
        let mut lift = s.lift_defs[wing].clone().unwrap();
        lift.0.axis = DVec3::new(0.0, 0.0, 1.0);
        lift.0.deflection_lift_coeff = 1.0;
        lift.0.omnidirectional = true;
        let linear = ose_data::Curve {
            keys: [0.0, 1.0]
                .into_iter()
                .map(|t| ose_data::CurveKey {
                    t,
                    v: t,
                    in_tangent: 1.0,
                    out_tangent: 1.0,
                })
                .collect(),
        };
        let constant = |v| ose_data::Curve {
            keys: vec![ose_data::CurveKey {
                v,
                ..Default::default()
            }],
        };
        lift.1 = aero::LiftCurves {
            lift: linear,
            lift_mach: constant(1.0),
            drag: constant(0.0),
            drag_mach: constant(1.0),
        };
        s.lift_defs.fill(None);
        s.lift_defs[wing] = Some(lift);
        s.faces.fill(None);
        // This synthetic fixture has no body cubes, including after an attachment refresh.
        s.base_faces.fill(None);
        s.ctrl.fill((0.0, 0.0));
        s.ctrl[wing] = (0.2, 1.0);
        s.part_rot[wing] = [0.0, 0.0, 0.0, 1.0];
        (s, flying(DVec3::new(0.0, 1.0, 0.0)), wing)
    }

    #[test]
    fn spinning_surfaces_share_local_flow_with_control_authority_and_wing_effects() {
        let (mut s, mut p, wing) = airflow_fixture();
        s.pressure_offsets_m[wing] = DVec3::ZERO;
        s.control_pressure_offsets_m[wing] = DVec3::ZERO;
        let flow = Airflow {
            frame: crate::flight::vessel_basis(&p),
            velocity: DVec3::ZERO,
            orbital_velocity: DVec3::ZERO,
            angular_velocity: DVec3::new(3.0, 5.0, 7.0),
            density: 1.0,
            speed_of_sound: 100.0,
        };
        let velocity = s.part_air_velocity(wing, flow, s.mass_properties().centre_m);
        let travel = velocity.normalized();
        let expected = s.lifting_force(
            wing,
            flow.frame,
            travel,
            0.5 * velocity.length_squared(),
            flow.mach(velocity.length()),
        );
        assert!(expected.length() > 0.01);
        let forces = s.aerodynamics_local(0, flow);
        assert!((forces.lift_kn - expected).length() < 1e-10);
        let fx = s.lifting_fx_local(flow);
        let perpendicular = expected - travel * expected.dot(travel);
        assert!((fx[0].2 as f64 - perpendicular.length()).abs() < 1e-4);
        assert!(s.control_authority_local(flow) > 0.0);
        s.wheel_axes_knm.fill(DVec3::ZERO);
        s.rcs_defs.fill(None);
        p.ignited = false;
        let env = crate::flight::EngineEnvironment {
            density: 1.0,
            ..Default::default()
        };
        let mut engine = s.propulsion(&p, env, 0.02);
        s.configure_actuators(&p, env, &mut engine);
        assert!(
            engine
                .actuators
                .unwrap()
                .iter()
                .any(|a| a.force_kn.length() > 0.0),
            "a stationary mass centre must not disable a spinning control surface"
        );
        s.shielded[wing] = true;
        assert!(s.lifting_fx_local(flow).is_empty());
        assert_eq!(s.control_authority_local(flow), 0.0);
    }

    #[test]
    fn local_heating_uses_authored_point_velocity_and_shielding() {
        let (mut s, p, wing) = airflow_fixture();
        s.rigid.present.fill(false);
        s.rigid.present[wing] = true;
        s.net.present.fill(false);
        s.net.present[wing] = true;
        s.lift_defs[wing].as_mut().unwrap().0.pressure_offset_m = DVec3::ZERO;
        let offset =
            s.mass_properties().centre_m - s.rigid.rest_position(wing) + DVec3::new(2.0, 0.0, 0.0);
        s.pressure_offsets_m[wing] = crate::rigid::to_vessel(offset);
        s.faces[wing] = Some(Faces::new([1.0; 6], [1.0; 6]));
        let constant = ose_data::Curve {
            keys: vec![ose_data::CurveKey {
                v: 1.0,
                ..Default::default()
            }],
        };
        s.curves = DragCurves {
            tip: constant.clone(),
            tail: constant.clone(),
            surface: constant.clone(),
            multiplier: constant.clone(),
            cd: constant.clone(),
            cd_power: constant.clone(),
            pseudo_reynolds: constant,
        };
        let flow = Airflow {
            frame: crate::flight::vessel_basis(&p),
            velocity: DVec3::ZERO,
            orbital_velocity: DVec3::ZERO,
            angular_velocity: DVec3::new(0.0, 0.0, 10.0),
            density: 1.0,
            speed_of_sound: 1.0,
        };
        // spinning about its own centre of mass the part has no airspeed of its own (`PartMach` comes from
        // the part's rigidbody velocity, not the velocity at its pressure point): no re-entry heat
        s.update_heat_in_flow(flow, 288.0, 0.0, &thermal::HeatSettings::default(), 0.02);
        assert_eq!(s.reentry_flux_kw[wing], 0.0);
        // moving at Mach 20 along its own +x it heats, however it is rolled
        let flow = Airflow {
            velocity: flow.frame.0 * 20.0,
            angular_velocity: DVec3::ZERO,
            ..flow
        };
        s.update_heat_in_flow(flow, 288.0, 0.0, &thermal::HeatSettings::default(), 0.02);
        let expected = thermal::reentry_flux(20.0, 1.0, 1.0, 1.0, 1.0);
        assert!(expected > 0.0);
        assert!((s.reentry_flux_kw[wing] - expected).abs() < 1e-8);
        let rolled = Airflow {
            frame: (flow.frame.2, flow.frame.1, -flow.frame.0),
            angular_velocity: flow.frame.0 * -10.0,
            ..flow
        };
        s.update_heat_in_flow(rolled, 288.0, 0.0, &thermal::HeatSettings::default(), 0.02);
        assert!((s.reentry_flux_kw[wing] - expected).abs() < 1e-8);
        s.shielded[wing] = true;
        s.update_heat_in_flow(flow, 288.0, 0.0, &thermal::HeatSettings::default(), 0.02);
        assert_eq!(s.reentry_flux_kw[wing], 0.0);
    }

    #[test]
    fn named_lifting_frame_rotates_force_and_scaled_pressure_point_under_mount_and_roll() {
        let (mut s, _, wing) = airflow_fixture();
        let h = 0.5_f64.sqrt();
        s.part_rot[wing] = [0.0, 0.0, h, h];
        let surface = &mut s.lift_defs[wing].as_mut().unwrap().0;
        surface.axis = DVec3::new(1.0, 0.0, 0.0);
        surface.pressure_offset_m = DVec3::new(1.0, 2.0, 3.0);
        surface.transform_name = "aero".into();
        surface.reference_frame = Some(ose_data::SurfaceFrame {
            position_m: DVec3::new(1.0, 2.0, 3.0),
            point_axes: [
                DVec3::new(0.0, 2.0, 0.0),
                DVec3::new(-3.0, 0.0, 0.0),
                DVec3::new(0.0, 0.0, 4.0),
            ],
            direction_axes: [
                DVec3::new(0.0, 1.0, 0.0),
                DVec3::new(-1.0, 0.0, 0.0),
                DVec3::new(0.0, 0.0, 1.0),
            ],
        });
        // Reference Rz(90) then mount Rz(90): +X becomes craft -X. Under a 90-degree
        // roll this is inertial +Z. Scale affects the pressure point, never this unit axis.
        let frame = (
            DVec3::new(0.0, 0.0, -1.0),
            DVec3::new(0.0, 1.0, 0.0),
            DVec3::new(1.0, 0.0, 0.0),
        );
        let air = DVec3::new(0.0, 100.0, -10.0);
        let expected_force = DVec3::new(
            0.0,
            0.0,
            0.5 * air.length_squared() * aero::LIFT_MULTIPLIER * 10.0 / air.length(),
        );
        let offset = DVec3::new(-4.0, -5.0, -15.0);
        assert!((s.lift_offset(wing) - offset).length() < 1e-12);
        let out = s.aerodynamics(0, frame, air, 1.0, 0.3);
        assert!((out.lift_kn - expected_force).length() < 1e-9);
        let lever = s.rigid.rest_position(wing) + offset - s.mass_properties().centre_m;
        let world_lever = frame.0 * lever.x + frame.1 * lever.y + frame.2 * lever.z;
        assert!((out.torque_knm - world_lever.cross(expected_force)).length() < 1e-8);
        let forces = s.resolved_aero_forces.as_ref().unwrap();
        assert!(forces.iter().any(|f| f.part == wing
            && (f.offset_m - offset).length() < 1e-12
            && (f.force_kn - expected_force).length() < 1e-9));
        let fx = s.lifting_fx(frame, air, 1.0, 0.3);
        let perpendicular =
            expected_force - air.normalized() * expected_force.dot(air.normalized());
        assert!((fx[0].2 as f64 - perpendicular.length()).abs() < 1e-5);
        // Module_Drag's offsets stay part-local; a named surface transform cannot move them.
        s.pressure_offsets_m[wing] = DVec3::new(2.0, 0.0, 0.0);
        s.lift_offsets_m[wing] = DVec3::new(0.0, 4.0, 0.0);
        assert!((s.drag_offset(wing) - DVec3::new(-2.0, 3.0, -3.0)).length() < 1e-12);
        assert!((s.body_lift_offset(wing) - DVec3::new(-6.0, 1.0, -3.0)).length() < 1e-12);
    }

    #[test]
    fn a_named_lifting_point_places_the_force_while_the_part_centre_of_mass_sets_its_air() {
        let (mut s, p, wing) = airflow_fixture();
        let at =
            s.mass_properties().centre_m - s.rigid.rest_position(wing) + DVec3::new(2.0, 0.0, 0.0);
        let surface = &mut s.lift_defs[wing].as_mut().unwrap().0;
        surface.axis = DVec3::new(1.0, 0.0, 0.0);
        surface.pressure_offset_m = DVec3::ZERO;
        surface.reference_frame = Some(ose_data::SurfaceFrame {
            position_m: crate::rigid::to_vessel(at),
            point_axes: [
                DVec3::new(0.0, 2.0, 0.0),
                DVec3::new(-3.0, 0.0, 0.0),
                DVec3::new(0.0, 0.0, 4.0),
            ],
            direction_axes: [
                DVec3::new(0.0, 1.0, 0.0),
                DVec3::new(-1.0, 0.0, 0.0),
                DVec3::new(0.0, 0.0, 1.0),
            ],
        });
        let flow = Airflow {
            frame: crate::flight::vessel_basis(&p),
            velocity: DVec3::ZERO,
            orbital_velocity: DVec3::ZERO,
            angular_velocity: DVec3::new(0.0, 0.0, 1.0),
            density: 1.0,
            speed_of_sound: 100.0,
        };
        let out = s.aerodynamics_local(0, flow);
        // KSP2's `Module_LiftingSurface` lifts in the air its part's rigidbody meets
        // (`VelocityRelativeToSOIBodyFrameInPhysicsSpace`), whatever point it names: moving that point moves where
        // the lift acts, not how much of it there is.
        assert!(out.lift_kn.length() > 1e-4);
        let frame = s.lift_defs[wing]
            .as_mut()
            .unwrap()
            .0
            .reference_frame
            .as_mut()
            .unwrap();
        frame.position_m = crate::rigid::to_vessel(at + DVec3::new(0.0, 0.0, 3.0));
        let moved = s.aerodynamics_local(0, flow);
        assert!((moved.lift_kn - out.lift_kn).length() < 1e-12);
        assert!((moved.torque_knm - out.torque_knm).length() > 1e-4);
    }

    #[test]
    fn occupied_lift_nodes_gate_surfaces_and_controls_until_every_peer_detaches() {
        let flow = Airflow::uniform(
            basis(DVec3::new(0.0, 1.0, 0.0)),
            DVec3::new(0.0, 100.0, -10.0),
            1.0,
            0.3,
        );
        for (own, child) in [(true, false), (false, true), (true, true)] {
            let (mut s, mut p) = lift_node_fixture(true, "lift-gate", own, child);
            let env = crate::flight::EngineEnvironment {
                density: 1.0,
                mach: 0.3,
                ..Default::default()
            };
            let blocked = s.aerodynamics_local(0, flow);
            assert_eq!(blocked.lift_kn, DVec3::ZERO);
            assert!(
                blocked.drag_kn.length() > 0.0,
                "the independent drag cube must remain active"
            );
            assert!(s.lifting_fx_local(flow).is_empty());
            assert!(s
                .surface_deflections(flow.frame, DVec3::new(1.0, 0.0, 0.0))
                .is_empty());
            assert_eq!(s.control_authority_local(flow), 0.0);
            let mut engine = s.propulsion(&p, env, 0.02);
            s.configure_actuators(&p, env, &mut engine);
            assert!(!engine
                .actuators
                .unwrap()
                .iter()
                .any(|a| a.part == 1 && a.kind == crate::actuators::Kind::Other));
            let mut peers = Vec::new();
            if own {
                peers.push(0);
            }
            if child {
                peers.push(2);
            }
            for (step, peer) in peers.iter().enumerate() {
                s.rigid.remove_parts(&[*peer]);
                s.net.remove_parts(&[*peer]);
                let lift = s.aerodynamics_local(0, flow).lift_kn;
                if step + 1 < peers.len() {
                    assert_eq!(
                        lift,
                        DVec3::ZERO,
                        "another connection still occupies the gated node"
                    );
                } else {
                    assert!(lift.length() > 1.0);
                }
            }
            assert_eq!(s.lifting_fx_local(flow).len(), 1);
            assert_eq!(
                s.surface_deflections(flow.frame, DVec3::new(1.0, 0.0, 0.0))
                    .len(),
                1
            );
            s.sync(&mut p);
            let mut engine = s.propulsion(&p, env, 0.02);
            s.configure_actuators(&p, env, &mut engine);
            assert!(engine
                .actuators
                .unwrap()
                .iter()
                .any(|a| a.part == 1 && a.kind == crate::actuators::Kind::Other));
        }
    }

    #[test]
    fn disabled_missing_and_unoccupied_lift_nodes_preserve_the_analytical_surface_force() {
        let air = DVec3::new(0.0, 100.0, -10.0);
        let flow = Airflow::uniform(basis(DVec3::new(0.0, 1.0, 0.0)), air, 1.0, 0.3);
        let expected = DVec3::new(
            0.0,
            0.0,
            0.5 * air.length_squared() * aero::LIFT_MULTIPLIER * 10.0 / air.length(),
        ) - air.normalized()
            * (0.5 * air.length_squared() * aero::LIFT_DRAG_MULTIPLIER * 0.4);
        for (enabled, name, own, child) in [
            (false, "lift-gate", true, true),
            (true, "missing", true, true),
            (true, "", true, true),
            (true, "lift-gate", false, false),
        ] {
            let (mut s, _) = lift_node_fixture(enabled, name, own, child);
            let out = s.aerodynamics_local(0, flow);
            assert!(
                (out.lift_kn - expected).length() < 1e-9,
                "{enabled}/{name}: {:?}",
                out.lift_kn
            );
            assert_eq!(s.lifting_fx_local(flow).len(), 1);
            assert!(s.control_authority_local(flow) > 0.0);
        }
    }

    fn lift_node_fixture(
        enabled: bool,
        node_name: &str,
        own: bool,
        child: bool,
    ) -> (Structure, Powered) {
        let (base, _, wing) = airflow_fixture();
        let (crafts, mut defs, resources) = assets();
        let source = crafts.iter().find(|c| c.name == "Stock04_Jet").unwrap();
        let mut wing_part = source.parts[wing].clone();
        let def = defs.iter_mut().find(|d| d.id == wing_part.part_id).unwrap();
        let (mut surface, curves) = base.lift_defs[wing].clone().unwrap();
        surface.node_enabled = enabled;
        surface.attach_node_name = node_name.into();
        surface.pressure_offset_m = DVec3::ZERO;
        surface.curve_set = "Custom".into();
        surface.lift_curve = curves.lift;
        surface.lift_mach_curve = curves.lift_mach;
        surface.drag_curve = curves.drag;
        surface.use_internal_drag_model = true;
        surface.drag_curve.keys[0].v = 0.4;
        surface.drag_mach_curve = curves.drag_mach;
        def.lifting_surface = Some(surface);
        let mut gate = def.attach_nodes[0].clone();
        gate.id = "lift-gate".into();
        gate.node_type = "Surface".into();
        let mut other = gate.clone();
        other.id = "other".into();
        def.attach_nodes = vec![gate, other];
        def.ctrl_range_deg = 0.2_f64.to_degrees();
        def.ctrl_area = 1.0;
        let mut parent = source.parts[0].clone();
        parent.parent = None;
        parent.local_position = DVec3::ZERO;
        let mut peer = parent.clone();
        peer.guid = "node-child".into();
        peer.parent = Some(1);
        peer.parent_node = Some(if child { "lift-gate" } else { "other" }.into());
        peer.local_position = DVec3::new(0.0, 8.0, 0.0);
        wing_part.parent = Some(0);
        wing_part.own_node = Some(if own { "lift-gate" } else { "other" }.into());
        wing_part.local_position = DVec3::new(0.0, 3.0, 0.0);
        let mut parts = vec![parent, wing_part, peer];
        for part in &mut parts {
            part.resources.clear();
            part.stage_index = 0;
            part.local_rotation = ose_data::craft::Quat {
                w: 1.0,
                ..Default::default()
            };
        }
        let craft = Craft {
            name: "Node gating".into(),
            description: String::new(),
            parts,
            stages: vec![Vec::new()],
            colors: Default::default(),
            loose: Vec::new(),
        };
        let mut s = Structure::build(&craft, &defs, &resources);
        s.faces.fill(None);
        s.faces[1] = Some(Faces::new([1.0; 6], [1.0; 6]));
        for props in &mut s.drag_properties {
            props.body_lift_enabled = false;
            props.drag_enabled = true;
        }
        s.wheel_axes_knm.fill(DVec3::ZERO);
        s.rcs_defs.fill(None);
        s.shielded.fill(false);
        let mut p = flying(DVec3::new(0.0, 1.0, 0.0));
        p.ignited = false;
        (s, p)
    }

    #[test]
    fn banking_rotates_lift_and_matches_the_wing_effect_readout() {
        let (mut s, mut p, wing) = airflow_fixture();
        let air = DVec3::new(0.0, 100.0, -10.0);
        let expected = 0.5 * air.length_squared() * aero::LIFT_MULTIPLIER * 10.0 / air.length();
        let level = s.lift(crate::flight::vessel_basis(&p), air, 1.0, 0.3);
        assert!((level - DVec3::new(0.0, 0.0, expected)).length() < 1e-9);
        p.roll_rad = std::f64::consts::FRAC_PI_4;
        let frame = crate::flight::vessel_basis(&p);
        let banked = s.lift(frame, air, 1.0, 0.3);
        assert!((banked - DVec3::new(expected * 0.5, 0.0, expected * 0.5)).length() < 1e-9);
        let fx = s.lifting_fx(frame, air, 1.0, 0.3);
        let travel = air.normalized();
        let perpendicular = (banked - travel * banked.dot(travel)).length();
        assert!((fx[0].2 as f64 - perpendicular).abs() < 1e-5);
        // Rotating the wing mount is equivalent to rotating this single wing's craft frame.
        p.roll_rad = 0.0;
        let half = -std::f64::consts::FRAC_PI_8;
        s.part_rot[wing] = [0.0, half.sin(), 0.0, half.cos()];
        assert!((s.lift(crate::flight::vessel_basis(&p), air, 1.0, 0.3) - banked).length() < 1e-9);
    }

    #[test]
    fn shielding_removes_lift_drag_moment_control_and_wing_effects_together() {
        let (mut s, p, wing) = airflow_fixture();
        let frame = crate::flight::vessel_basis(&p);
        let air = DVec3::new(0.0, 100.0, -10.0);
        assert!(s.lift(frame, air, 1.0, 0.3).length() > 1.0);
        s.faces[wing] = Some(Faces::new([1.0; 6], [1.0; 6]));
        assert!(s.aerodynamics(0, frame, air, 1.0, 0.3).cda_m2 > 0.0);
        let (lift, drag) = s.part_aero_kn[wing];
        let resolved = s
            .resolved_aero_forces
            .as_ref()
            .unwrap()
            .iter()
            .filter(|f| f.part == wing)
            .fold(DVec3::ZERO, |sum, f| sum + f.force_kn);
        assert!((lift + drag - resolved).length() < 1e-10);
        assert!(drag.dot(air) < 0.0);
        s.shielded[wing] = true;
        let out = s.aerodynamics(0, frame, air, 1.0, 0.3);
        assert_eq!(out.cda_m2, 0.0);
        assert_eq!(out.lift_kn, DVec3::ZERO);
        assert_eq!(out.torque_knm, DVec3::ZERO);
        assert_eq!(s.part_aero_kn[wing], (DVec3::ZERO, DVec3::ZERO));
        assert!(s.lifting_fx(frame, air, 1.0, 0.3).is_empty());
        assert!(s
            .surface_deflections(frame, DVec3::new(1.0, 0.0, 0.0))
            .is_empty());
        assert_eq!(s.control_authority(air, 1.0, 0.3), 0.0);
        assert!(s
            .resolved_aero_forces
            .as_ref()
            .unwrap()
            .iter()
            .all(|f| f.force_kn == DVec3::ZERO));
    }

    #[test]
    fn distinct_authored_drag_and_lift_points_retain_their_moments_under_mount_rotation() {
        let (mut s, _, wing) = airflow_fixture();
        s.faces[wing] = Some(Faces::new([1.0; 6], [1.0; 6]));
        let h = 0.5_f64.sqrt();
        s.part_rot[wing] = [0.0, h, 0.0, h];
        s.pressure_offsets_m[wing] = DVec3::new(2.0, 0.0, 0.0);
        s.lift_defs[wing].as_mut().unwrap().0.pressure_offset_m = DVec3::new(0.0, 1.0, 0.0);
        let frame = (
            DVec3::new(1.0, 0.0, 0.0),
            DVec3::new(0.0, 1.0, 0.0),
            DVec3::new(0.0, 0.0, 1.0),
        );
        let air = DVec3::new(10.0, 100.0, -10.0);
        let out = s.aerodynamics(0, frame, air, 1.0, 0.3);
        let centre = s.mass_properties().centre_m;
        let origin = s.rigid.rest_position(wing) - centre;
        // Unity +X rotates to -Z, then the craft handedness conversion mirrors Z.
        let drag_offset = DVec3::new(0.0, 1.0, 2.0);
        let lift_offset = DVec3::new(0.0, 1.0, 0.0);
        let expected =
            (origin + drag_offset).cross(out.drag_kn) + (origin + lift_offset).cross(out.lift_kn);
        assert!((out.torque_knm - expected).length() < 1e-8);
        let forces = s.resolved_aero_forces.as_ref().unwrap();
        assert!(forces.iter().any(|f| f.part == wing
            && (f.offset_m - drag_offset).length() < 1e-12
            && (f.force_kn - out.drag_kn).length() < 1e-12));
        assert!(forces.iter().any(|f| f.part == wing
            && (f.offset_m - lift_offset).length() < 1e-12
            && (f.force_kn - out.lift_kn).length() < 1e-12));
    }

    #[test]
    fn perpendicular_lift_and_internal_drag_options_match_the_reference_projection() {
        let (s, _, wing) = airflow_fixture();
        let (mut surface, mut curves) = s.lift_defs[wing].clone().unwrap();
        curves.drag = ose_data::Curve {
            keys: vec![ose_data::CurveKey {
                t: 0.0,
                v: 2.0,
                in_tangent: 0.0,
                out_tangent: 0.0,
            }],
        };
        let axis = DVec3::new(0.0, 0.0, 1.0);
        let direction = DVec3::new(0.0, 0.8, 0.6);
        let force = aero::surface_force(&curves, &surface, axis, direction, 1000.0, 0.3);
        let lift = axis * (-1000.0 * aero::LIFT_MULTIPLIER * 0.6);
        let drag = direction * (-1000.0 * aero::LIFT_DRAG_MULTIPLIER * 2.0);
        assert!((force - lift - drag).length() < 1e-10);
        surface.perpendicular_only = true;
        let projected = aero::surface_force(&curves, &surface, axis, direction, 1000.0, 0.3);
        assert!((projected - (lift - direction * lift.dot(direction)) - drag).length() < 1e-10);
        surface.use_internal_drag_model = false;
        let without_drag = aero::surface_force(&curves, &surface, axis, direction, 1000.0, 0.3);
        assert!(without_drag.dot(direction).abs() < 1e-10);
        assert!((without_drag - lift + direction * lift.dot(direction)).length() < 1e-10);
    }

    #[test]
    fn a_wing_spinning_about_its_own_centre_of_mass_meets_no_air() {
        let (mut s, _, wing) = airflow_fixture();
        s.net.dry_t.fill(0.0);
        s.net.dry_t[wing] = 1.0;
        s.net.tanks.clear();
        s.part_rot[wing] = [0.0, 0.0, 0.0, 1.0];
        let surface = &mut s.lift_defs[wing].as_mut().unwrap().0;
        surface.axis = DVec3::new(0.0, 1.0, 0.0);
        surface.pressure_offset_m = DVec3::new(1.0, 0.0, 0.0);
        s.pressure_offsets_m[wing] = DVec3::new(1.0, 0.0, 0.0);
        s.faces[wing] = Some(Faces::new([1.0; 6], [1.0; 6]));
        let constant = ose_data::Curve {
            keys: vec![ose_data::CurveKey {
                t: 0.0,
                v: 1.0,
                in_tangent: 0.0,
                out_tangent: 0.0,
            }],
        };
        s.curves = aero::DragCurves {
            tip: constant.clone(),
            surface: constant.clone(),
            tail: constant.clone(),
            multiplier: constant.clone(),
            cd: constant.clone(),
            cd_power: constant.clone(),
            pseudo_reynolds: constant,
        };
        let flow = Airflow {
            frame: (
                DVec3::new(1.0, 0.0, 0.0),
                DVec3::new(0.0, 1.0, 0.0),
                DVec3::new(0.0, 0.0, 1.0),
            ),
            velocity: DVec3::ZERO,
            orbital_velocity: DVec3::ZERO,
            angular_velocity: DVec3::new(0.0, 0.0, 1.0),
            density: 1.0,
            speed_of_sound: 100.0,
        };
        let out = s.aerodynamics_local(0, flow);
        // Body drag (`Module_Drag`) and the lifting surface (`Module_LiftingSurface`) both see the part's own
        // velocity, its rigidbody's, which is still here: the wing spins about its own centre of mass, so though
        // its pressure point moves at 1 m/s it gets neither drag nor lift.
        assert_eq!(out.drag_kn, DVec3::ZERO);
        assert_eq!(out.lift_kn, DVec3::ZERO);
        assert_eq!(out.torque_knm, DVec3::ZERO);
    }

    #[test]
    fn drag_cube_body_lift_matches_projected_face_forces_and_uses_its_own_lift_point() {
        let (mut s, _, wing) = airflow_fixture();
        s.net.dry_t.fill(0.0);
        s.net.dry_t[wing] = 1.0;
        s.net.tanks.clear();
        s.part_rot[wing] = [0.0, 0.0, 0.0, 1.0];
        s.lift_defs.fill(None);
        s.faces[wing] = Some(Faces::new([2.0, 0.0, 1.0, 0.0, 0.0, 0.0], [1.0; 6]));
        s.drag_properties[wing] = ose_data::DragProperties {
            drag_enabled: false,
            body_lift_enabled: true,
            body_lift_multiplier: 1.0,
        };
        s.lift_offsets_m[wing] = DVec3::new(0.0, 0.0, 2.0);
        let frame = (
            DVec3::new(1.0, 0.0, 0.0),
            DVec3::new(0.0, 1.0, 0.0),
            DVec3::new(0.0, 0.0, 1.0),
        );
        let a = std::f64::consts::FRAC_1_SQRT_2;
        let air = DVec3::new(a, a, 0.0) * 1000.0_f64.sqrt();
        let expected = DVec3::new(-0.5 * a, 0.5 * a, 0.0) * (18.0 * 0.167);
        let out = s.aerodynamics(0, frame, air, 2.0, 0.3);
        assert_eq!(out.drag_kn, DVec3::ZERO);
        assert_eq!(out.cda_m2, 0.0);
        assert!((out.lift_kn - expected).length() < 1e-10);
        assert!(out.lift_kn.dot(air).abs() < 1e-10);
        assert!((out.torque_knm - DVec3::new(0.0, 0.0, -2.0).cross(expected)).length() < 1e-10);
        let fast = s.aerodynamics(0, frame, air, 2.0, 1.0);
        assert!((fast.lift_kn - expected * (0.125 / 0.167)).length() < 1e-10);
        s.drag_properties[wing].body_lift_multiplier = 2.0;
        assert!(
            (s.aerodynamics(0, frame, air, 2.0, 0.3).lift_kn - expected * 2.0).length() < 1e-10
        );
        s.shielded[wing] = true;
        assert_eq!(s.aerodynamics(0, frame, air, 2.0, 0.3).lift_kn, DVec3::ZERO);
        s.shielded[wing] = false;
        s.drag_properties[wing].body_lift_enabled = false;
        s.drag_properties[wing].drag_enabled = true;
        let drag_only = s.aerodynamics(0, frame, air, 2.0, 0.3);
        assert_eq!(drag_only.lift_kn, DVec3::ZERO);
        assert!(drag_only.drag_kn.dot(air) < 0.0);
        s.rigid.remove_parts(&[wing]);
        s.net.remove_parts(&[wing]);
        let removed = s.aerodynamics(0, frame, air, 2.0, 0.3);
        assert_eq!(removed.lift_kn, DVec3::ZERO);
        assert_eq!(removed.drag_kn, DVec3::ZERO);
    }

    #[test]
    fn named_speedbrake_family_does_not_fall_back_to_wing_lift() {
        let (crafts, mut defs, res) = assets();
        let craft = crafts.iter().find(|c| c.name == "Stock04_Jet").unwrap();
        for def in &mut defs {
            if let Some(surface) = &mut def.lifting_surface {
                surface.curve_set = "SpeedBrake".into();
            }
        }
        let s = Structure::build(craft, &defs, &res);
        let frame = (
            DVec3::new(1.0, 0.0, 0.0),
            DVec3::new(0.0, 1.0, 0.0),
            DVec3::new(0.0, 0.0, 1.0),
        );
        let velocity = DVec3::new(0.0, 100.0, 10.0);
        let direction = velocity.normalized();
        let force = s.lift(frame, velocity, 1.0, 0.3);
        assert!(force.dot(direction) < 0.0);
        assert!((force - direction * force.dot(direction)).length() < 1e-9);
    }

    #[test]
    fn aerodynamic_moment_tracks_fuel_mass_and_retains_each_parts_force() {
        let (mut s, p, wing) = airflow_fixture();
        // the moment arithmetic about the part's origin (a shaped wing lifts at its mesh centre otherwise)
        s.lift_defs[wing].as_mut().unwrap().0.pressure_offset_m = DVec3::ZERO;
        let frame = crate::flight::vessel_basis(&p);
        let air = DVec3::new(0.0, 100.0, -10.0);
        let first = s.aerodynamics(0, frame, air, 1.0, 0.3);
        let c0 = s.mass_properties().centre_m;
        let loads = s.resolved_aero_forces.as_ref().unwrap();
        let force = loads
            .iter()
            .filter(|f| f.part == wing)
            .fold(DVec3::ZERO, |sum, f| sum + f.force_kn);
        assert!((force - first.lift_kn).length() < 1e-10);
        assert!(
            (first.torque_knm - (s.rigid.rest_position(wing) - c0).cross(first.lift_kn)).length()
                < 1e-9
        );
        assert!(loads
            .iter()
            .filter(|f| f.part != wing)
            .all(|f| f.force_kn == DVec3::ZERO));
        for tank in &mut s.net.tanks {
            tank.stored = 0.0;
        }
        let c1 = s.mass_properties().centre_m;
        let second = s.aerodynamics(0, frame, air, 1.0, 0.3);
        assert!((c1 - c0).length() > 0.01);
        assert!(
            (second.torque_knm - first.torque_knm - (c0 - c1).cross(first.lift_kn)).length() < 1e-9
        );
        s.apply(
            &p,
            &StepOutcome {
                drag_kn: second.lift_kn,
                ..Default::default()
            },
            0.02,
        );
        assert!(
            s.resolved_aero_forces.is_none(),
            "a force sample is consumed exactly once"
        );
    }

    #[test]
    fn rolling_changes_anisotropic_drag_and_rotating_the_airflow_preserves_it() {
        let (mut s, mut p, wing) = airflow_fixture();
        s.lift_defs.fill(None);
        s.faces[wing] = Some(Faces::new([8.0, 8.0, 1.0, 1.0, 2.0, 2.0], [1.0; 6]));
        let air = DVec3::new(100.0, 0.0, 0.0);
        let face_x = s.aero(0, crate::flight::vessel_basis(&p), air, 1.0, 0.3);
        p.roll_rad = std::f64::consts::FRAC_PI_2;
        let frame = crate::flight::vessel_basis(&p);
        let face_z = s.aero(0, frame, air, 1.0, 0.3);
        assert!(
            face_x > face_z * 2.0,
            "broad face {face_x}, narrow face {face_z}"
        );
        let rotated = s.aerodynamics(0, frame, DVec3::new(0.0, 0.0, -100.0), 1.0, 0.3);
        assert!((rotated.cda_m2 - face_x).abs() < 1e-9);
        let total: DVec3 = s
            .resolved_aero_forces
            .as_ref()
            .unwrap()
            .iter()
            .fold(DVec3::ZERO, |sum, f| sum + f.force_kn);
        assert!((total - DVec3::new(0.0, 0.0, 5.0 * face_x)).length() < 1e-9);
    }

    #[test]
    fn local_wing_flow_produces_analytical_damping_and_matching_effects() {
        let (mut s, p, wing) = airflow_fixture();
        // the moment arithmetic about the part's origin (a shaped wing lifts at its mesh centre otherwise)
        s.lift_defs[wing].as_mut().unwrap().0.pressure_offset_m = DVec3::ZERO;
        let frame = crate::flight::vessel_basis(&p);
        let r = s.rigid.rest_position(wing) - s.mass_properties().centre_m;
        let axis = DVec3::new(0.0, 0.0, 1.0);
        let spin = r.cross(axis).normalized();
        let v = spin.cross(r);
        let speed = v.length();
        assert!(speed > 0.1);
        let flow = Airflow {
            frame,
            velocity: DVec3::ZERO,
            orbital_velocity: DVec3::ZERO,
            angular_velocity: spin,
            density: 1.0,
            speed_of_sound: 340.0,
        };
        let out = s.aerodynamics_local(0, flow);
        let expected = axis * (-0.5 * speed * v.z * aero::LIFT_MULTIPLIER);
        assert!((out.lift_kn - expected).length() < 1e-10);
        assert!((out.torque_knm - r.cross(expected)).length() < 1e-10);
        assert!(out.torque_knm.dot(spin) < 0.0);
        let fx = s.lifting_fx_local(flow);
        let perpendicular = expected - v.normalized() * expected.dot(v.normalized());
        assert!((fx[0].2 as f64 - perpendicular.length()).abs() < 1e-5);
        s.shielded[wing] = true;
        let out = s.aerodynamics_local(0, flow);
        assert_eq!(out.lift_kn, DVec3::ZERO);
        assert_eq!(out.torque_knm, DVec3::ZERO);
        assert!(s.lifting_fx_local(flow).is_empty());
    }

    #[test]
    fn local_drag_uses_local_mach_and_has_nonpositive_total_power() {
        let (mut s, p, wing) = airflow_fixture();
        s.lift_defs.fill(None);
        s.faces[wing] = Some(Faces::new([1.0; 6], [1.0; 6]));
        let frame = crate::flight::vessel_basis(&p);
        let flow = Airflow {
            frame,
            velocity: DVec3::new(2.0, 1.0, 0.0),
            orbital_velocity: DVec3::new(2.0, 1.0, 0.0),
            angular_velocity: DVec3::new(2.0, -1.0, 3.0),
            density: 1.0,
            speed_of_sound: 10.0,
        };
        let centre = s.mass_properties().centre_m;
        let v = s.part_air_velocity(wing, flow, centre);
        let uniform = s.aerodynamics(0, frame, v, flow.density, v.length() / flow.speed_of_sound);
        let out = s.aerodynamics_local(0, flow);
        assert!((out.drag_kn - uniform.drag_kn).length() < 1e-10);
        let power = out.drag_kn.dot(flow.velocity) + out.torque_knm.dot(flow.angular_velocity);
        assert!(power < 0.0);
        assert!((power - out.drag_kn.dot(v)).abs() < 1e-10);
        // Rotate the entire scenario: the force and torque must rotate with it.
        let turn = |v: DVec3| DVec3::new(v.z, v.y, -v.x);
        let rotated = s.aerodynamics_local(
            0,
            Airflow {
                frame: (turn(frame.0), turn(frame.1), turn(frame.2)),
                velocity: turn(flow.velocity),
                orbital_velocity: turn(flow.orbital_velocity),
                angular_velocity: turn(flow.angular_velocity),
                ..flow
            },
        );
        assert!((rotated.drag_kn - turn(out.drag_kn)).length() < 1e-10);
        assert!((rotated.torque_knm - turn(out.torque_knm)).length() < 1e-10);
        let vacuum = s.aerodynamics_local(
            0,
            Airflow {
                density: 0.0,
                ..flow
            },
        );
        assert_eq!(vacuum.drag_kn, DVec3::ZERO);
        assert_eq!(vacuum.torque_knm, DVec3::ZERO);
        assert!(s
            .part_aero_kn
            .iter()
            .all(|f| *f == (DVec3::ZERO, DVec3::ZERO)));
        assert!(s.resolved_aero_forces.as_ref().unwrap().is_empty());
    }

    #[test]
    fn rotating_atmosphere_does_not_damp_a_corotating_craft() {
        let (_, mut p, _) = airflow_fixture();
        let bodies: Vec<ose_data::CelestialBody> =
            serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
        let u = crate::Universe::with_bodies(&bodies);
        let body = u.body_entity("Kerbin").unwrap();
        let body = u.world.get::<crate::bodies::Body>(body).unwrap();
        let omega = DVec3::new(0.0, 0.0, std::f64::consts::TAU / body.rotation_period_s);
        p.v = omega.cross(p.r);
        p.angvel = omega - p.facing * omega.dot(p.facing);
        p.roll_rate = omega.dot(p.facing);
        let flow = Airflow::at(&p, body, None);
        assert_eq!(flow.velocity, DVec3::ZERO);
        assert_eq!(flow.angular_velocity, DVec3::ZERO);
        p.landed = true;
        p.angvel = DVec3::ZERO;
        p.roll_rate = 0.0;
        assert_eq!(Airflow::at(&p, body, None).angular_velocity, DVec3::ZERO);
    }

    #[test]
    fn local_drag_reduces_a_free_tumbles_kinetic_energy_over_time() {
        let (mut s, mut p, _) = airflow_fixture();
        s.lift_defs.fill(None);
        s.faces.fill(Some(Faces::new([1.0; 6], [1.0; 6])));
        let mass = s.mass_properties();
        p.mass_t = mass.mass_t;
        p.v = DVec3::ZERO;
        p.angvel = DVec3::new(0.7, 0.0, 0.4);
        p.roll_rate = 0.2;
        p.attitude = crate::flight::Attitude::Free;
        p.controlled = false;
        let bodies: Vec<ose_data::CelestialBody> =
            serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
        let u = crate::Universe::with_bodies(&bodies);
        let body = u.body_entity("Kerbin").unwrap();
        let mut body = u.world.get::<crate::bodies::Body>(body).unwrap().clone();
        body.mu = 0.0;
        body.rotation_period_s = 0.0;
        p.r = DVec3::new(body.radius_m + 100_000.0, 0.0, 0.0);
        let energy = |p: &Powered| {
            let (x, y, z) = crate::flight::vessel_basis(p);
            let w = p.angvel + p.facing * p.roll_rate;
            let w = DVec3::new(w.dot(x), w.dot(y), w.dot(z));
            0.5 * (mass.mass_t * p.v.length_squared() + w.dot(mass.inertia.apply(w)))
        };
        let initial = energy(&p);
        let mut previous = initial;
        for _ in 0..500 {
            let flow = Airflow {
                frame: crate::flight::vessel_basis(&p),
                velocity: p.v,
                orbital_velocity: p.v,
                angular_velocity: p.angvel + p.facing * p.roll_rate,
                density: 1.0,
                speed_of_sound: 340.0,
            };
            let out = s.aerodynamics_local(0, flow);
            p.aero_drag_kn = Some(out.drag_kn);
            p.lift_kn = out.lift_kn;
            p.aero_torque_knm = out.torque_knm;
            crate::flight::integrate_with_propulsion(
                &mut p,
                &body,
                None,
                None,
                0.0,
                0.002,
                Some(crate::flight::Propulsion {
                    mass,
                    ..Default::default()
                }),
            );
            let now = energy(&p);
            assert!(now <= previous + initial * 1e-9, "{previous} -> {now}");
            previous = now;
        }
        assert!(previous < initial * 0.999, "{initial} -> {previous}");
    }

    #[test]
    fn rolled_heating_matches_the_same_airflow_in_craft_coordinates() {
        let (mut a, mut p, _) = airflow_fixture();
        let (mut b, _, _) = airflow_fixture();
        let (crafts, defs, res) = assets();
        let craft = crafts.iter().find(|c| c.name == "Stock04_Jet").unwrap();
        a.faces = Structure::build(craft, &defs, &res).faces.clone();
        b.faces = a.faces.clone();
        let settings = thermal::HeatSettings::default();
        a.update_heat(
            crate::flight::vessel_basis(&p),
            DVec3::new(1200.0, 100.0, 200.0),
            0.02,
            4.0,
            220.0,
            0.02,
            &settings,
            0.02,
        );
        // the craft and the flow turned together about the spin axis: shadows are boxed on north and across the
        // flow (KSP2's world axes), so only a turn that keeps north leaves them as they were
        let _ = &mut p;
        let turn = |v: DVec3| DVec3::new(-v.y, v.x, v.z);
        let (x, y, z) = crate::flight::vessel_basis(&p);
        b.update_heat(
            (turn(x), turn(y), turn(z)),
            turn(DVec3::new(1200.0, 100.0, 200.0)),
            0.02,
            4.0,
            220.0,
            0.02,
            &settings,
            0.02,
        );
        assert!(a.reentry_flux_kw.iter().any(|f| *f > 0.0));
        for (a, b) in a.reentry_flux_kw.iter().zip(&b.reentry_flux_kw) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    #[test]
    fn a_planes_wings_lift_it_with_its_nose_up_and_its_jet_needs_air() {
        let (crafts, defs, res) = assets();
        let c = crafts.iter().find(|c| c.name == "Stock04_Jet").unwrap();
        let s = Structure::build(c, &defs, &res);
        // vessel axis (craft +Y, the plane's top) along world +Y; the nose (craft +Z) is world -Z
        let facing = DVec3::new(0.0, 1.0, 0.0);
        let (_, by, bz) = basis(facing);
        let nose = -bz;
        let at = |aoa_deg: f64| {
            let a = aoa_deg.to_radians();
            // flying 80 m/s along the nose, the flight path below it by the angle of attack
            let travel = nose * a.cos() - by * a.sin();
            s.lift(basis(facing), travel * 80.0, 1.2, 0.24)
        };
        let level = at(0.0);
        let up5 = at(5.0);
        let up10 = at(10.0);
        // lift grows with the angle of attack, pointing up through the wings
        assert!(up5.dot(by) > level.dot(by) + 1.0, "{level:?} {up5:?}");
        assert!(up10.dot(by) > up5.dot(by), "{up5:?} {up10:?}");
        // at 10 degrees the wings carry the plane (7.8 t) at 80 m/s
        let weight_kn = 7.78 * 9.81;
        assert!(
            up10.dot(by) > weight_kn,
            "lift {} kN vs weight {weight_kn}",
            up10.dot(by)
        );
        // and drag holds it back
        assert!(up10.dot(nose) < 0.0);
        // no air, no lift
        assert_eq!(s.lift(basis(facing), nose * 80.0, 0.0, 0.0), DVec3::ZERO);
        // the Wheesley breathes: thrust follows the air, nothing in vacuum or without intakes
        let mut p = flying(facing);
        let mut s = s;
        s.sync(&mut p);
        let jet = p.jet.clone().expect("a jet stage");
        assert!(p.intakes);
        let sea = jet.factor(0.3, 1.2, true, true);
        assert!(sea > 0.8 && sea <= 1.0, "{sea}");
        assert!(jet.factor(0.3, 0.2, true, true) < 0.5 * sea, "thin air");
        assert_eq!(jet.factor(0.3, 1.2, false, true), 0.0, "no oxygen");
        assert_eq!(jet.factor(3.0, 1.2, true, true), 0.0, "past its top speed");
        assert!(
            p.propellant_t > 0.5,
            "methane reaches the jet: {} t",
            p.propellant_t
        );
    }

    /// Stock04_Jet's Wheesley on the runway, sea level: Module_Engine's spool and Module_ResourceIntake's air.
    fn jet_on_the_runway() -> (Structure, Powered, usize, DVec3) {
        let (crafts, defs, res) = assets();
        let c = crafts.iter().find(|c| c.name == "Stock04_Jet").unwrap();
        let mut s = Structure::build(c, &defs, &res);
        let engine = (0..s.rigid.len())
            .find(|&i| s.engine_modes[i].len() == 2)
            .expect("the Wheesley has Cruise and Reverse");
        let facing = DVec3::new(0.0, 1.0, 0.0);
        let mut p = flying(facing);
        p.throttle = 1.0;
        p.ignited = true;
        s.sync(&mut p);
        let (_, _, bz) = basis(facing);
        (s, p, engine, -bz)
    }

    fn runway_air(airspeed: DVec3) -> crate::flight::EngineEnvironment {
        crate::flight::EngineEnvironment {
            pressure_atm: 1.0,
            density: 1.225,
            mach: airspeed.length() / 340.0,
            oxygen: true,
            airspeed,
        }
    }

    #[test]
    fn a_jet_spools_up_and_its_intake_air_limits_it_at_a_standstill() {
        let (mut s, p, engine, nose) = jet_on_the_runway();
        let dt = 0.02;
        let mut trace = Vec::new();
        for _ in 0..(30.0 / dt) as usize {
            trace.push(s.propulsion(&p, runway_air(DVec3::ZERO), dt).thrust_kn);
        }
        // the radial intake gathers (0 + 15 m/s) * 0.00496 * 0.3 m^2 * 1.225 kg/m^3 = 0.0273 IntakeAir/s
        let supply = 15.0 * 0.00496 * 0.3 * 1.225;
        assert!(
            (s.intake_air_rate - supply).abs() < 1e-9,
            "{}",
            s.intake_air_rate
        );
        // the Wheesley asks 150 units of air per unit of methane: 0.175 units/s at full flow, so it gets
        // 15.6% of its air and pushes 15.6% of 120 kN once spooled
        let full_air = 120.0 / (10500.0 * ose_data::G0) * 150.0;
        let capped = 120.0 * supply / full_air;
        let last = *trace.last().unwrap();
        assert!((last - capped).abs() < 0.05 * capped, "{last} vs {capped}");
        assert!(!s.engine_flameout[engine]);
        // spooling: thrust builds over seconds, not at once (engineAccelerationSpeed 0.12)
        assert!(
            trace[(1.0 / dt) as usize] < 0.5 * last,
            "{:?}",
            &trace[..60]
        );
        // rolling at 100 m/s along the nose, ram air feeds it fully
        let mut moving = 0.0;
        for _ in 0..(10.0 / dt) as usize {
            moving = s.propulsion(&p, runway_air(nose * 100.0), dt).thrust_kn;
        }
        assert!(
            (s.intake_air_fraction - 1.0).abs() < 1e-12,
            "{}",
            s.intake_air_fraction
        );
        assert!(moving > 100.0, "{moving}");
    }

    #[test]
    fn a_jet_switches_to_reverse_after_its_mode_wait_and_flames_out_in_vacuum() {
        let (mut s, p, engine, nose) = jet_on_the_runway();
        let dt = 0.02;
        let air = runway_air(nose * 100.0);
        let mut last = crate::flight::Propulsion::default();
        for _ in 0..(20.0 / dt) as usize {
            last = s.propulsion(&p, air, dt);
        }
        assert!(
            last.force_kn.length() > 80.0,
            "{:?} {}",
            last.force_kn,
            last.thrust_kn
        );
        let forward = last.force_kn.normalized();
        assert!(s.part_action(engine, "mode", true));
        // the Wheesley waits ModeEnterWaitTime (3 s) and keeps its last thrust meanwhile
        for _ in 0..(2.9 / dt) as usize {
            let now = s.propulsion(&p, air, dt);
            assert!((now.thrust_kn - last.thrust_kn).abs() < 1e-9);
            assert_eq!(s.engine_mode[engine], 0);
        }
        for _ in 0..(10.0 / dt) as usize {
            last = s.propulsion(&p, air, dt);
        }
        assert_eq!(s.engine_mode[engine], 1);
        assert!(
            last.force_kn.dot(forward) < -50.0,
            "reverse thrust {:?}",
            last.force_kn
        );
        // back to Cruise, then into vacuum: the flow multiplier drops below flameoutBar
        assert!(s.part_action(engine, "mode", false));
        for _ in 0..(4.0 / dt) as usize {
            s.propulsion(&p, air, dt);
        }
        assert_eq!(s.engine_mode[engine], 0);
        let space = s.propulsion(&p, Default::default(), dt);
        assert!(s.engine_flameout[engine]);
        assert_eq!(space.thrust_kn, 0.0);
        // air again: it relights from zero spool
        let relit = s.propulsion(&p, air, dt);
        assert!(!s.engine_flameout[engine]);
        assert!(relit.thrust_kn < 0.1 * last.force_kn.length());
    }

    #[test]
    fn a_rapier_switches_to_closed_cycle_when_its_air_runs_out() {
        let (mut s, p, engine, nose) = jet_on_the_runway();
        let (_, defs, _) = assets();
        let rapier = defs
            .iter()
            .find(|d| d.id == "engine_1v_methane-methalox_rapier")
            .unwrap();
        // the Wheesley's mount carries a RAPIER: Air Breathing, then Closed Cycle on methalox
        s.engine_modes[engine] = rapier.engines.clone();
        s.take_engine_mode(engine, 0);
        let dt = 0.02;
        for _ in 0..(5.0 / dt) as usize {
            s.propulsion(&p, runway_air(nose * 100.0), dt);
        }
        // airless and nothing to burn in Closed Cycle (no oxidizer aboard): it stays flamed out
        s.propulsion(&p, Default::default(), dt);
        assert!(s.engine_flameout[engine]);
        assert!(s.engine_switch[engine].is_none() && s.engine_mode[engine] == 0);
        // with oxidizer within reach, the flameout switches it (no mode waits on the RAPIER)
        s.engine_flameout[engine] = false;
        let ox = s.net.resource("Oxidizer").unwrap();
        s.net.tanks.push(crate::resources::Tank {
            part: engine,
            resource: ox,
            stored: 100.0,
            capacity: 100.0,
        });
        s.propulsion(&p, Default::default(), dt);
        s.propulsion(&p, Default::default(), dt);
        assert_eq!(s.engine_mode[engine], 1, "Closed Cycle");
        assert_eq!(s.engine_thrust_kn[engine], 180.0);
        assert_eq!(s.engine_mixture[engine].as_deref(), Some("Methalox"));
        assert!(s.engine_jet[engine].is_none() && s.engine_response[engine].is_none());
    }

    #[test]
    fn a_rocket_that_runs_dry_flames_out_and_lights_again_when_fed() {
        let (crafts, defs, res) = assets();
        let c = crafts
            .iter()
            .find(|c| c.name == "Stock12_StartRocket")
            .unwrap();
        let mut s = Structure::build(c, &defs, &res);
        let mut p = flying(DVec3::new(0.0, 1.0, 0.0));
        p.throttle = 1.0;
        p.ignited = true;
        p.stage = 0;
        s.sync(&mut p);
        let engine = s.live_engines(p.stage)[0];
        let dt = 0.02;
        let first = s.propulsion(&p, Default::default(), dt);
        assert!(first.thrust_kn > 0.0 && !s.engine_flameout[engine]);
        // drain the tanks, keeping a copy to pour back
        let full: Vec<f64> = s.net.tanks.iter().map(|t| t.stored).collect();
        for t in &mut s.net.tanks {
            t.stored = 0.0;
        }
        let dry = s.propulsion(&p, Default::default(), dt);
        assert_eq!(dry.thrust_kn, 0.0);
        assert!(s.engine_flameout[engine], "out of propellant: Flameout");
        // cutting the throttle asks for nothing and keeps the state; shutting it down clears it
        p.throttle = 0.0;
        s.propulsion(&p, Default::default(), dt);
        assert!(s.engine_flameout[engine]);
        p.throttle = 1.0;
        // fed again (a transfer, a docking): it lights on the first delivery and pushes after
        for (t, &u) in s.net.tanks.iter_mut().zip(&full) {
            t.stored = u;
        }
        let relit = s.propulsion(&p, Default::default(), dt);
        assert!(!s.engine_flameout[engine]);
        assert_eq!(relit.thrust_kn, 0.0);
        assert!(s.propulsion(&p, Default::default(), dt).thrust_kn > 0.0);
        assert!(s.part_action(engine, "engine", false));
        for t in &mut s.net.tanks {
            t.stored = 0.0;
        }
        s.propulsion(&p, Default::default(), dt);
        assert!(
            !s.engine_flameout[engine],
            "a shut-down engine is Off, not flamed out"
        );
    }

    #[test]
    fn a_goliath_mounted_by_its_top_node_has_its_intake_occluded() {
        let (crafts, defs, res) = assets();
        let jet = crafts.iter().find(|c| c.name == "Stock04_Jet").unwrap();
        let wheesley = jet
            .parts
            .iter()
            .position(|p| p.part_id.contains("wheesley"))
            .expect("the jet's Wheesley");
        let goliath = "engine_2v_turbofan_methane_goliath";
        assert_eq!(
            defs.iter()
                .find(|d| d.id == goliath)
                .and_then(|d| d.intake.as_ref())
                .map(|k| k.occlude_node.as_str()),
            Some("top")
        );
        let mut stacked = jet.clone();
        stacked.parts[wheesley].part_id = goliath.into();
        stacked.parts[wheesley].own_node = Some("top".into());
        let s = Structure::build(&stacked, &defs, &res);
        assert!(
            s.intake_occluded(wheesley),
            "its top node holds the fuselage"
        );
        // hung by its surface attachment, nothing on the top node: it breathes
        let mut hung = stacked.clone();
        hung.parts[wheesley].own_node = Some("srfAttach".into());
        hung.parts[wheesley].parent_node = None;
        let mut s = Structure::build(&hung, &defs, &res);
        assert!(!s.intake_occluded(wheesley));
        let mut p = flying(DVec3::new(0.0, 1.0, 0.0));
        let env = runway_air(DVec3::ZERO);
        let open = s.intake_supply(&p, &env);
        // a part on the top node closes it
        let mut capped = hung.clone();
        let mut nose = capped.parts[wheesley].clone();
        nose.part_id = "nosecone_1v_hemisphere".into();
        nose.guid = "cap".into();
        nose.parent = Some(wheesley);
        nose.own_node = Some("bottom".into());
        nose.parent_node = Some("top".into());
        capped.parts.push(nose);
        let mut c = Structure::build(&capped, &defs, &res);
        assert!(c.intake_occluded(wheesley));
        c.sync(&mut p);
        s.sync(&mut p);
        let shut = c.intake_supply(&p, &env);
        assert!(open > shut + 1e-6, "open {open} vs capped {shut}");
    }

    #[test]
    fn a_rapier_with_auto_switch_off_stays_flamed_out_in_its_mode() {
        let (mut s, p, engine, nose) = jet_on_the_runway();
        let (_, defs, _) = assets();
        let rapier = defs
            .iter()
            .find(|d| d.id == "engine_1v_methane-methalox_rapier")
            .unwrap();
        s.engine_modes[engine] = rapier.engines.clone();
        s.take_engine_mode(engine, 0);
        assert!(s.engine_auto_switch[engine], "Auto Switch is on by default");
        assert_eq!(s.engine_mode_count(engine), 2);
        let ox = s.net.resource("Oxidizer").unwrap();
        s.net.tanks.push(crate::resources::Tank {
            part: engine,
            resource: ox,
            stored: 100.0,
            capacity: 100.0,
        });
        // the part window's Auto Switch, off: Module_Engine skips AutoSwitchModes
        assert!(s.part_action(engine, "automode", false));
        let dt = 0.02;
        for _ in 0..(5.0 / dt) as usize {
            s.propulsion(&p, runway_air(nose * 100.0), dt);
        }
        for _ in 0..10 {
            s.propulsion(&p, Default::default(), dt);
        }
        assert!(s.engine_flameout[engine]);
        assert_eq!(s.engine_mode[engine], 0, "still Air Breathing");
        assert_eq!(s.engine_changing_to(engine), None);
        // the pilot picks Closed Cycle by hand
        assert!(s.part_action(engine, "mode", true));
        assert_eq!(s.engine_changing_to(engine), Some(1));
        s.propulsion(&p, Default::default(), dt);
        s.propulsion(&p, Default::default(), dt);
        assert_eq!(s.engine_mode[engine], 1);
        // a single-mode engine has no Auto Switch
        let other = (0..s.engine_modes.len()).find(|&i| i != engine && s.engine_mode_count(i) == 1);
        if let Some(i) = other {
            assert!(!s.part_action(i, "automode", false));
        }
    }

    #[test]
    fn the_resource_manager_totals_the_vessel_and_the_burning_stage() {
        let (crafts, defs, res) = assets();
        let c = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let s = Structure::build(c, &defs, &res);
        let all = s.resource_totals();
        let get = |v: &[(String, f64, f64)], id: &str| v.iter().find(|x| x.0 == id).cloned();
        let ec = get(&all, "ElectricCharge").expect("batteries");
        assert!(ec.1 > 0.0 && ec.1 <= ec.2);
        let methane = get(&all, "Methane").expect("methalox tanks");
        assert!((methane.1 - methane.2).abs() < 1e-9, "full at launch");
        // the first stage's engines reach methane and oxidizer, not the charge
        let stage = s.stage_resource_totals(0);
        assert!(get(&stage, "Methane").is_some() && get(&stage, "Oxidizer").is_some());
        assert!(get(&stage, "ElectricCharge").is_none(), "{stage:?}");
        assert!(get(&stage, "Methane").unwrap().2 <= methane.2);
    }

    #[test]
    fn an_engine_shroud_drags_as_its_shroud_until_the_part_under_it_goes() {
        let (crafts, defs, res) = assets();
        for (craft, engine) in [
            ("Kerbal K1", "engine_1v_methalox_terrier"),
            ("Kerbal K2", "engine_2v_methalox_poodle"),
        ] {
            let c = crafts.iter().find(|c| c.name == craft).unwrap();
            let mut s = Structure::build(c, &defs, &res);
            let i = c.parts.iter().position(|p| p.part_id == engine).unwrap();
            let wall = ose_data::engine_shroud::wall_for(c, i).expect("its shroud");
            let (cube, _) = s.wall_on(i).expect("on while the decoupler is there");
            // the cube reaches down the wall to the part under the engine
            assert!(
                cube.center.y - 0.5 * cube.size.y <= wall.rings[0].0 + 1e-2,
                "{craft}: {cube:?}"
            );
            assert!(s.wall_faces(i).is_some(), "{craft}: drags as its shroud");
            assert!(!s.shielded[i], "{craft}: a shroud covers nothing");
            // the decoupler under it gone (staged away): the shroud goes with it
            let holder = ose_data::engine_shroud::node_part(c, i).unwrap();
            s.rigid.present[holder] = false;
            assert!(s.wall_on(i).is_none(), "{craft}");
        }
    }

    #[test]
    fn a_fairing_shields_its_payload_until_it_is_jettisoned() {
        let (crafts, defs, res) = assets();
        // the starter rocket with a fairing between the decoupler and the pod: the pod and its parachute
        // ride inside
        let mut c = crafts
            .iter()
            .find(|c| c.name == "Stock12_StartRocket")
            .unwrap()
            .clone();
        let pod = 0;
        let fairing = c.parts.len();
        let mut f = c.parts[1].clone();
        f.guid = "fairing".into();
        f.part_id = "fairing_1v_procedural".into();
        c.parts.push(f);
        // re-root: the decoupler holds the fairing, the fairing's top holds the pod
        c.parts[fairing].parent = Some(1);
        c.parts[fairing].own_node = Some("bottom".into());
        c.parts[fairing].parent_node = Some("top".into());
        c.parts[1].parent = None;
        c.parts[pod].parent = Some(fairing);
        c.parts[pod].own_node = Some("bottom".into());
        c.parts[pod].parent_node = Some("top".into());
        c.stages.push(vec![fairing]);
        let mut s = Structure::build(&c, &defs, &res);
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        s.sync(&mut p);
        assert_eq!(
            s.fairing_payload[fairing].as_ref().map(|v| v.len()),
            Some(2),
            "pod and chute"
        );
        assert!(s.shielded[pod] && s.shielded[4], "inside");
        let facing = DVec3::new(1.0, 0.0, 0.0);
        let sideways = DVec3::new(0.0, 200.0, 0.0);
        s.aero(0, basis(facing), sideways, 1.0, 0.6);
        assert_eq!(s.part_cda_m2[pod], 0.0, "no drag inside");
        // re-entry heat does not reach it either
        s.update_heat(
            basis(facing),
            -facing * 2_300.0,
            0.01,
            7.0,
            220.0,
            0.026,
            &thermal::HeatSettings::default(),
            0.5,
        );
        assert_eq!(s.reentry_flux_kw[pod], 0.0);
        // jettisoned: the pod is in the air again
        assert_eq!(s.deploy_fairings(), 1);
        assert_eq!(s.deploy_fairings(), 0);
        assert!(!s.shielded[pod]);
        s.aero(0, basis(facing), sideways, 1.0, 0.6);
        assert!(s.part_cda_m2[pod] > 0.0);
    }

    /// A shaped fairing (`Data_Fairing.CrossSections`) covers what fits inside its wall, shields it only once
    /// capped, weighs its panels and loses them when jettisoned.
    #[test]
    fn a_shaped_fairing_encloses_by_its_wall_and_sheds_its_panels() {
        let (crafts, defs, res) = assets();
        let mut c = crafts
            .iter()
            .find(|c| c.name == "Stock12_StartRocket")
            .unwrap()
            .clone();
        let pod = 0;
        let fairing = c.parts.len();
        let mut f = c.parts[1].clone();
        f.guid = "fairing".into();
        f.part_id = "fairing_1v_procedural".into();
        c.parts.push(f);
        c.parts[fairing].parent = Some(1);
        c.parts[fairing].own_node = Some("bottom".into());
        c.parts[fairing].parent_node = Some("top".into());
        c.parts[1].parent = None;
        c.parts[pod].parent = Some(fairing);
        c.parts[pod].own_node = Some("bottom".into());
        c.parts[pod].parent_node = Some("top".into());
        c.stages.push(vec![fairing]);
        let fd = ose_data::fairing::def("fairing_1v_procedural").unwrap();
        // too narrow for the 1.25 m pod: it is not inside
        let mut narrow = ose_data::fairing::FairingShape::cylinder(fd, 3.0);
        for sec in &mut narrow.sections {
            sec.1 = sec.1.min(0.3);
        }
        c.parts[fairing].fairing = Some(narrow);
        let s = Structure::build(&c, &defs, &res);
        assert!(!s.fairing_payload[fairing].as_ref().unwrap().contains(&pod));
        // wide and tall enough, but open at the top: enclosed, still in the airflow
        let mut open = ose_data::fairing::FairingShape::cylinder(fd, 4.0);
        for sec in &mut open.sections {
            sec.1 = 0.9;
        }
        open.capped = false;
        c.parts[fairing].fairing = Some(open.clone());
        let s = Structure::build(&c, &defs, &res);
        assert!(s.fairing_payload[fairing].as_ref().unwrap().contains(&pod));
        assert!(!s.shielded[pod], "an open wall shields nothing");
        // capped: shielded, and the panels weigh in until they go
        open.capped = true;
        c.parts[fairing].fairing = Some(open.clone());
        c.apply_shapes(&defs);
        let mut s = Structure::build(&c, &defs, &res);
        assert!(s.shielded[pod]);
        // the shell's own drag cube while it is on, the base's after jettison
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        s.sync(&mut p);
        let facing = DVec3::new(1.0, 0.0, 0.0);
        let sideways = DVec3::new(0.0, 200.0, 0.0);
        s.aero(0, basis(facing), sideways, 1.0, 0.6);
        let shell_cda = s.part_cda_m2[fairing];
        let before = s.mass_properties().mass_t;
        let panels = open.panel_mass_t(fd);
        assert!(panels > 0.1, "{panels}");
        assert_eq!(s.deploy_fairings(), 1);
        assert!(!s.shielded[pod]);
        let after = s.mass_properties().mass_t;
        assert!(
            (before - after - panels).abs() < 1e-6,
            "{before} -> {after}, panels {panels}"
        );
        s.aero(0, basis(facing), sideways, 1.0, 0.6);
        let base_cda = s.part_cda_m2[fairing];
        assert!(
            shell_cda > 3.0 * base_cda.max(0.01),
            "shell {shell_cda} vs base {base_cda}"
        );
    }

    #[test]
    fn fins_turn_a_rocket_back_into_the_airflow() {
        let (crafts, defs, res) = assets();
        let flea = crafts.iter().find(|c| c.name == "Jumping Flea").unwrap();
        let mut bare = flea.clone();
        bare.parts.retain(|p| p.part_id != "fin_0v_procedural");
        bare.stages = vec![vec![1], vec![2]];
        // nose up, flying 10 degrees off its axis (in the plane its two fins face) at 150 m/s near the ground
        let facing = DVec3::new(0.0, 1.0, 0.0);
        let a = 10f64.to_radians();
        let travel = DVec3::new(0.0, a.cos(), a.sin());
        let restoring = |c: &Craft| {
            let mut s = Structure::build(c, &defs, &res);
            s.aero(0, basis(facing), travel * 150.0, 1.2, 0.45);
            let t = s.aero_torque(basis(facing), travel * 150.0, 1.2, 0.45);
            // positive: it turns the nose toward the direction of flight
            t.dot(facing.cross(travel).normalized())
        };
        let with_fins = restoring(flea);
        let without = restoring(&bare);
        assert!(
            with_fins > 0.0,
            "fins keep it pointing into the flow: {with_fins} kN m"
        );
        assert!(
            with_fins > without + 0.1,
            "fins {with_fins} vs none {without} kN m"
        );
    }

    #[test]
    fn engines_gimbal_with_the_steering_up_to_their_range() {
        let (crafts, defs, res) = assets();
        let c = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let s = Structure::build(c, &defs, &res);
        let facing = DVec3::new(0.0, 0.0, 1.0);
        let still = s.gimbal_deflections(0, facing, DVec3::ZERO);
        assert!(!still.is_empty(), "the first stage gimbals");
        assert!(still.iter().all(|g| g.1 == 0.0 && g.2 == 0.0));
        let pitch = s.gimbal_deflections(0, facing, DVec3::new(1.0, 0.0, 0.0));
        for (i, x, z) in &pitch {
            let range = s.gimbal_range_rad[*i];
            assert!(x.abs() <= range + 1e-9 && z.abs() <= range + 1e-9);
            assert!(
                x.abs().max(z.abs()) > 0.5 * range,
                "{i}: {x} {z} of {range}"
            );
        }
    }

    #[test]
    fn control_surfaces_steer_harder_the_faster_the_plane_flies() {
        let (crafts, defs, res) = assets();
        let c = crafts.iter().find(|c| c.name == "Stock04_Jet").unwrap();
        let c = level_layout(c).unwrap();
        let s = Structure::build(&c, &defs, &res);
        let facing = DVec3::new(0.0, 1.0, 0.0);
        let slow = s.control_authority(facing * 50.0, 1.2, 0.15);
        let fast = s.control_authority(facing * 150.0, 1.2, 0.45);
        assert!(slow > 1.0, "elevators bite at 50 m/s: {slow} kN m");
        assert!(fast > 4.0 * slow, "and more with speed: {slow} -> {fast}");
        assert_eq!(
            s.control_authority(facing * 150.0, 0.0, 0.0),
            0.0,
            "no air, no authority"
        );
        // asked to pitch, the surfaces deflect (some one way, some the other), never past their range
        let pitch = DVec3::new(1.0, 0.0, 0.0);
        let d = s.surface_deflections(basis(facing), pitch);
        assert!(!d.is_empty());
        assert!(d.iter().any(|(_, a)| a.abs() > 0.01), "{d:?}");
        assert!(d.iter().all(|(_, a)| a.abs() <= 30f64.to_radians() + 1e-9));
        assert!(s
            .surface_deflections(basis(facing), DVec3::ZERO)
            .iter()
            .all(|(_, a)| *a == 0.0));
    }

    #[test]
    fn a_fuel_cell_turns_methalox_into_charge_until_the_batteries_are_full() {
        // the starter rocket with a fuel cell on its tank
        let (crafts, defs, res) = assets();
        let mut c = crafts
            .iter()
            .find(|c| c.name == "Stock12_StartRocket")
            .unwrap()
            .clone();
        let mut cell = c.parts[2].clone();
        cell.guid = "cell".into();
        cell.part_id = "fuelcell_0v".into();
        cell.parent = Some(2);
        cell.own_node = None;
        cell.parent_node = None;
        cell.resources = Vec::new();
        cell.local_position = DVec3::new(0.7, -0.9, 0.0);
        c.parts.push(cell);
        let mut s = Structure::build(&c, &defs, &res);
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        let ec = s.net.resource("ElectricCharge").unwrap();
        let methane = s.net.resource("Methane").unwrap();
        let stored = |s: &Structure, r: usize| -> f64 {
            s.net
                .tanks
                .iter()
                .filter(|t| t.resource == r)
                .map(|t| t.stored)
                .sum()
        };
        // flatten the batteries, in the dark
        for t in s.net.tanks.iter_mut().filter(|t| t.resource == ec) {
            t.stored = 0.0;
        }
        let fuel0 = stored(&s, methane);
        assert!(fuel0 > 0.0, "the tank carries methalox");
        // off: nothing happens
        s.electric(&mut p, 0.0, 0.0, 10.0);
        assert!(stored(&s, ec) < 1e-9);
        assert_eq!(s.set_converters(true), 1);
        s.electric(&mut p, 0.0, 0.0, 10.0);
        let made = stored(&s, ec);
        assert!(made > 1.0, "charge from the fuel cells: {made}");
        assert!(stored(&s, methane) < fuel0, "methane burned");
        assert!(s.converter_running.iter().any(|f| *f > 0.99));
        // run until full: then they idle and burn nothing
        for _ in 0..2_000 {
            s.electric(&mut p, 0.0, 0.0, 10.0);
        }
        let full = stored(&s, methane);
        s.electric(&mut p, 0.0, 0.0, 10.0);
        assert!(
            stored(&s, methane) >= full - 1e-12,
            "full batteries: the cells idle"
        );
    }

    #[test]
    fn a_lander_standing_on_its_legs_reads_landed_and_its_feet_grip() {
        // KSP2 trace T15 (run 16): a craft on its deployed legs reads Landed, and after touching down with
        // some slide it settles in about a second; the legs grip with VehiclePhysics friction
        let (c, defs, res) = lander();
        let bodies: Vec<ose_data::CelestialBody> =
            serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
        let mut kerbin = bodies.into_iter().find(|b| b.id == "Kerbin").unwrap();
        kerbin.parent = None;
        kerbin.orbit = None;
        kerbin.soi_radius_m = None;
        let mut u = crate::Universe::with_bodies(&[kerbin]);
        let body = u.body_entity("Kerbin").unwrap();
        let report = ose_data::staging::delta_v_by_stage(&c, &defs, &res);
        let spec = crate::flight::FlightSpec::from_report(&report, &[], &[], 1.5);
        let v = u.spawn_powered_on_surface("lander", body, spec, 0.0, 0.0);
        let mut st = Structure::build(&c, &defs, &res);
        assert_eq!(st.deploy_gear(true), 3);
        u.set_structure(v, st);
        // dropped from just above the ground onto its legs
        let mut p = u.powered(v).unwrap().clone();
        let up = p.r.normalized();
        p.landed = false;
        p.r = p.r + up * 1.5;
        u.set_powered(v, p);
        for _ in 0..(3 * crate::TICKS_PER_SECOND) {
            u.step();
        }
        let p = u.powered(v).unwrap();
        assert!(!p.crashed, "it lands on its legs");
        assert_eq!(
            u.situation(v),
            Some(crate::flight::Situation::Landed),
            "standing on its legs"
        );
        // sliding sideways at 2 m/s, its feet stop it within a second
        let spin =
            |p: &Powered| DVec3::new(0.0, 0.0, std::f64::consts::TAU / 21_549.425).cross(p.r);
        let mut p = p.clone();
        let east = DVec3::new(0.0, 0.0, 1.0)
            .cross(p.r.normalized())
            .normalized();
        p.v = p.v + east * 2.0;
        u.set_powered(v, p);
        for _ in 0..crate::TICKS_PER_SECOND {
            u.step();
        }
        let p = u.powered(v).unwrap();
        let slide = p.v - spin(p);
        let sideways = slide - p.r.normalized() * slide.dot(p.r.normalized());
        assert!(
            sideways.length() < 0.2,
            "still sliding at {} m/s",
            sideways.length()
        );
    }

    #[test]
    fn landing_legs_fold_out_below_the_engine_widen_the_stance_and_take_a_hard_landing() {
        let (c, defs, res) = lander();
        let mut s = Structure::build(&c, &defs, &res);
        let (clear_in, foot_in, tol_in) = s.ground_profile();
        assert_eq!(tol_in, 10.0, "stowed, it stands on its engine");
        assert_eq!(s.deploy_gear(true), 3);
        assert_eq!(s.deploy_gear(true), 0, "already out");
        let (clear_out, foot_out, tol_out) = s.ground_profile();
        // the feet reach half a metre below the bell; under the craft the legs give half their travel
        // (0.475 m), so it stands on them just clear of the bell
        assert!(
            clear_out > clear_in && clear_out < clear_in + 0.1,
            "stands on its legs: {clear_in} -> {clear_out}"
        );
        let feet = (0..s.rigid.len())
            .filter(|&i| s.rest_sag_m(i) > 0.0)
            .map(|i| {
                let (c, h) = s.part_box(i);
                c.y - h.y
            })
            .fold(f64::INFINITY, f64::min);
        let (bell, h) = s.part_box(3);
        assert!(
            feet < bell.y - h.y - 0.4,
            "legs reach below the bell: {} vs {}",
            feet,
            bell.y - h.y
        );
        assert!(
            foot_out > foot_in + 0.5,
            "a wider stance: {foot_in} -> {foot_out}"
        );
        assert_eq!(tol_out, 20.0, "it lands on the legs");
        // 15 m/s: the legs take it; folded in, the engine breaks
        let (broken, _) = s.impact(15.0, DVec3::new(1.0, 0.0, 0.0), None).unwrap();
        assert!(broken.is_empty());
        // a bit over the legs' 20 m/s: their 0.95 m of suspension takes it
        let (broken, _) = s.impact(21.0, DVec3::new(1.0, 0.0, 0.0), None).unwrap();
        assert!(broken.is_empty(), "the suspension soaks it up");
        s.deploy_gear(false);
        let (broken, _) = s.impact(15.0, DVec3::new(1.0, 0.0, 0.0), None).unwrap();
        assert_eq!(broken, vec![3], "the engine breaks");
        // with the engine gone the vessel stands on its tank and legs
        assert!(
            s.impact(200.0, DVec3::new(1.0, 0.0, 0.0), None).is_none(),
            "far too fast"
        );
    }

    #[test]
    fn re_entry_burns_a_bare_pod_and_a_heat_shield_ablates_to_save_it() {
        let facing = DVec3::new(1.0, 0.0, 0.0);
        // falling bottom first at Mach 7 through thin upper air
        let v_air = DVec3::new(-2_300.0, 0.0, 0.0);
        let (rho, mach, ambient, k) = (0.01, 7.0, 220.0, 0.026);
        let settings = thermal::HeatSettings::default();
        let fly = |s: &mut Structure, seconds: f64| -> Option<f64> {
            let steps = (seconds / 0.02) as usize;
            for n in 0..steps {
                let burned =
                    s.update_heat(basis(facing), v_air, rho, mach, ambient, k, &settings, 0.02);
                if burned.contains(&s.root) {
                    return Some(n as f64 * 0.02);
                }
            }
            None
        };
        let (bare, defs, res) = test_capsule(false);
        let mut s = Structure::build(&bare, &defs, &res);
        let burned_at = fly(&mut s, 60.0).expect("the bare pod burns up");
        assert!(
            burned_at > 2.0,
            "heats over a few seconds, not at once: {burned_at} s"
        );
        // the parachute on top sits in the pod's shadow
        assert_eq!(s.reentry_flux_kw[1], 0.0);

        let (shielded, defs, res) = test_capsule(true);
        let mut s = Structure::build(&shielded, &defs, &res);
        assert_eq!(fly(&mut s, 60.0), None, "the shield saves it");
        let (pod, shield) = (0, 1);
        assert!(s.ablating[shield], "{:?} K", s.temperature_k);
        let t = s.temperature_k[shield];
        assert!(
            (1_000.0..1_100.0).contains(&t),
            "the shield holds near its ablation point: {t} K"
        );
        assert!(
            s.temperature_k[pod] < 400.0,
            "the pod stays cool: {} K",
            s.temperature_k[pod]
        );
        let left = s.resource_fraction(shield, "Ablator");
        assert!(left < 1.0 && left > 0.0, "ablator used: {left}");
        // flying the other way round the shield is in the pod's shadow and the pod burns
        let mut s = Structure::build(&shielded, &defs, &res);
        let nose_first = -v_air;
        for _ in 0..3_000 {
            s.update_heat(
                basis(facing),
                nose_first,
                rho,
                mach,
                ambient,
                k,
                &settings,
                0.02,
            );
        }
        assert!(
            s.temperature_k[pod] > 400.0 && !s.ablating[shield],
            "a capsule flying nose first is not protected: pod at {} K",
            s.temperature_k[pod]
        );
        // subsonic air only cools
        let mut s = Structure::build(&bare, &defs, &res);
        s.temperature_k[0] = 600.0;
        s.update_heat(
            basis(facing),
            v_air * 0.1,
            1.0,
            0.7,
            288.0,
            k,
            &settings,
            1.0,
        );
        assert!(s.temperature_k[0] < 600.0 && s.reentry_flux_kw[0] == 0.0);
    }

    fn assets() -> (Vec<Craft>, Vec<PartDef>, Vec<ResourceDef>) {
        let mut data: (Vec<Craft>, Vec<PartDef>, Vec<ResourceDef>) = (
            serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap(),
            serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap(),
            serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap(),
        );
        for craft in &mut data.0 {
            for part in &mut craft.parts {
                part.flight = None;
            }
        }
        // Analytical fixtures explicitly define their force points, bounds and inertia.
        for def in &mut data.1 {
            def.flight_geometry = Default::default();
            def.reinforced_connection = None;
            def.module_names
                .retain(|m| m != "PartComponentModule_ReinforcedConnection");
        }
        data
    }

    fn flying(facing: DVec3) -> Powered {
        let spec = FlightSpec {
            stages: vec![StageSpec {
                thrust_vac_kn: 200.0,
                propellant_t: 1.0,
                start_mass_t: 5.0,
                ..Default::default()
            }],
            drag_area_m2: 1.0,
            drag_cd: 0.3,
        };
        let mut p = Powered::new(spec, DVec3::new(700_000.0, 0.0, 0.0), DVec3::ZERO, false);
        p.facing = facing;
        p
    }

    fn ec_stored(s: &Structure) -> f64 {
        let ec = s.net.resource("ElectricCharge").unwrap();
        s.net
            .tanks
            .iter()
            .filter(|t| t.resource == ec && s.net.present[t.part])
            .map(|t| t.stored)
            .sum()
    }

    // Two independently fuelled engines with the same vacuum thrust but different Isp.
    // Their mass flow is analytically 1 and 0.5 t/s, rather than the old equal thrust split.
    fn propulsion_fixture() -> (Structure, Powered, [usize; 2]) {
        let (crafts, defs, res) = assets();
        let craft = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut s = Structure::build(craft, &defs, &res);
        let engines: Vec<_> = s
            .live_engines(0)
            .into_iter()
            .filter(|&i| s.engine_mixture[i].as_deref() == Some("SolidFuel"))
            .take(2)
            .collect();
        assert_eq!(engines.len(), 2);
        let pair = [engines[0], engines[1]];
        // Synthetic analytical engines use exact +Y origin geometry.
        s.engine_nozzles.iter_mut().for_each(Vec::clear);
        s.stage_engines[0] = engines;
        for (part, isp) in [(pair[0], 100.0), (pair[1], 200.0)] {
            s.engine_thrust_kn[part] = 100.0 * ose_data::G0;
            s.engine_isp[part] = Some(ose_data::Curve {
                keys: vec![ose_data::CurveKey {
                    t: 0.0,
                    v: isp,
                    in_tangent: 0.0,
                    out_tangent: 0.0,
                }],
            });
            s.engine_throttle_locked[part] = false;
            // analytical engines answer the throttle at once
            s.engine_response[part] = None;
        }
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        p.throttle = 1.0;
        s.sync(&mut p);
        (s, p, pair)
    }

    #[test]
    fn grid_fin_deploys_before_unlocking_control_and_stowed_fin_has_no_lift() {
        let (crafts, _, res) = assets();
        let defs: Vec<ose_data::PartDef> =
            serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
        let mut part = crafts[0].parts[0].clone();
        part.part_id = "gridfin_1v_radial".into();
        part.parent = None;
        part.local_position = DVec3::ZERO;
        part.local_rotation = ose_data::craft::Quat {
            x: 0.,
            y: 0.,
            z: 0.,
            w: 1.,
        };
        part.resources.clear();
        let craft = Craft {
            name: "grid fin".into(),
            description: String::new(),
            parts: vec![part],
            stages: vec![],
            ..Default::default()
        };
        let mut s = Structure::build(&craft, &defs, &res);
        let mut p = flying(DVec3::new(0., 1., 0.));
        p.rotation_input = DVec3::new(1., 0., 0.);
        let frame = basis(p.facing);
        let travel = DVec3::new(0., 1., 0.);
        s.last_airflow = Some(Airflow::uniform(frame, travel * 50., 1.2, 0.15));
        assert_eq!(s.lifting_force(0, frame, travel, 1500., 0.15), DVec3::ZERO);
        assert_eq!(s.control_lift_coeff(0), 0.);
        p.part_controls = vec![(
            0,
            ose_data::flight_geometry::PartControl {
                surface_deploy: true,
                ..Default::default()
            },
        )];
        let prop = crate::flight::Propulsion {
            mass: s.mass_properties(),
            actuators: Some(vec![]),
            ..Default::default()
        };
        s.resolve_surface_geometry(&p, &prop, &mut Default::default(), 0.02);
        assert!((s.surface_deploy_angles[0].to_degrees() - 18.).abs() < 1e-8);
        assert_eq!(s.surface_angles[0], 0.);
        for _ in 1..9 {
            s.resolve_surface_geometry(&p, &prop, &mut Default::default(), 0.02);
        }
        assert!(
            (s.surface_deploy_angles[0].to_degrees() - 90. * (1. - 0.8_f64.powi(9))).abs() < 1e-8
        );
        assert!(s.surface_angles[0].abs() > 0.01);
        assert_eq!(
            s.control_lift_coeff(0),
            0.,
            "authored grid fin ignores SAS and retains manual control"
        );
        assert!(s.lifting_force(0, frame, travel, 1500., 0.15).length() > 1e-6);
        p.part_controls[0].1.surface_deploy = false;
        s.resolve_surface_geometry(&p, &prop, &mut Default::default(), 0.02);
        assert_eq!(s.surface_angles[0], 0.);
        assert_eq!(s.control_lift_coeff(0), 0.);
    }

    fn rcs_fixture() -> (Structure, Powered, [usize; 2], crate::bodies::Body) {
        let (mut s, mut p, pair) = propulsion_fixture();
        s.wheel_axes_knm.fill(DVec3::ZERO);
        s.gimbal_range_rad.fill(0.0);
        s.ctrl.fill((0.0, 0.0));
        s.electric.fill(Default::default());
        s.crew[s.root] = 1;
        s.rcs_defs.fill(None);
        s.net.tanks.clear();
        for (i, isp, propellant) in [
            (pair[0], 100.0, "MonoPropellant"),
            (pair[1], 200.0, "SolidFuel"),
        ] {
            s.part_rot[i] = [0.0, 0.0, 0.0, 1.0];
            s.rcs_defs[i] = Some(ose_data::Rcs {
                request_minimum: None,
                controls: Default::default(),
                enabled: true,
                thrust_fraction: 1.0,
                shielded_can_activate: false,
                thrusters: Vec::new(),
                thrust_kn: 100.0 * ose_data::G0,
                propellant: propellant.into(),
                isp_curve: ose_data::Curve {
                    keys: [(0.0, isp), (1.0, isp * 0.8), (5.0, isp * 0.2)]
                        .into_iter()
                        .map(|(t, v)| ose_data::CurveKey {
                            t,
                            v,
                            in_tangent: 0.0,
                            out_tangent: 0.0,
                        })
                        .collect(),
                },
            });
            let resource = s.net.resource(propellant).unwrap();
            s.net.flow_mode[resource] = ose_data::FlowMode::NoFlow;
            s.net.tanks.push(crate::resources::Tank {
                part: i,
                resource,
                stored: 1.0 / s.net.unit_mass_t[resource],
                capacity: 2.0 / s.net.unit_mass_t[resource],
            });
        }
        p.ignited = false;
        p.throttle = 0.0;
        p.attitude = crate::flight::Attitude::Free;
        p.rotation_input = DVec3::ZERO;
        p.groups.rcs = true;
        p.rcs.translate = DVec3::new(0.0, 1.0, 0.0);
        let u = crate::Universe::with_bodies(
            &serde_json::from_str::<Vec<ose_data::CelestialBody>>(include_str!(
                "../../../assets/own/kerbol-system.json"
            ))
            .unwrap(),
        );
        let mut body = u
            .world
            .get::<crate::bodies::Body>(u.body_entity("Kerbin").unwrap())
            .unwrap()
            .clone();
        body.mu = 0.0;
        body.rotation_period_s = 0.0;
        s.sync(&mut p);
        (s, p, pair, body)
    }

    #[test]
    fn rcs_per_part_axis_switches_gate_commands_without_erasing_physical_moments() {
        for (axis, lever, force, command) in [
            (
                0,
                DVec3::new(0.0, 1.0, 0.0),
                DVec3::new(0.0, 0.0, 1.0),
                DVec3::new(1.0, 0.0, 0.0),
            ),
            (
                1,
                DVec3::new(0.0, 0.0, 1.0),
                DVec3::new(1.0, 0.0, 0.0),
                DVec3::new(0.0, 0.0, 1.0),
            ),
            (
                2,
                DVec3::new(1.0, 0.0, 0.0),
                DVec3::new(0.0, 1.0, 0.0),
                DVec3::new(0.0, -1.0, 0.0),
            ),
        ] {
            for enabled in [false, true] {
                let (mut s, mut p, pair, body) = rcs_fixture();
                s.rcs_defs[pair[1]] = None;
                let r = s.rcs_defs[pair[0]].as_mut().unwrap();
                r.thrust_kn = 1.0;
                match axis {
                    0 => r.controls.pitch = enabled,
                    1 => r.controls.roll = enabled,
                    _ => r.controls.yaw = enabled,
                }
                r.thrusters = vec![ose_data::ThrustTransform {
                    position_m: crate::rigid::to_vessel(lever),
                    direction: crate::rigid::to_vessel(force),
                    weight: 1.0,
                }];
                p.rcs.translate = DVec3::ZERO;
                p.rotation_input = command;
                let mut engine = s.propulsion(&p, Default::default(), 0.1);
                engine.mass.centre_m = s.rigid.rest_position(pair[0]);
                s.configure_actuators(&p, Default::default(), &mut engine);
                s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
                let allocation = engine.control_allocation.unwrap();
                let scale = if enabled { 1.0 } else { 0.0 };
                assert!((allocation.force_kn - force * scale).length() < 1e-9);
                assert!((allocation.torque_knm - lever.cross(force) * scale).length() < 1e-9);
                assert!((engine.burned_t - 0.1 * scale / (100.0 * ose_data::G0)).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn reference_rcs_last_active_nozzle_replaces_the_shared_module_request() {
        for reference in [false, true] {
            for reverse in [false, true] {
                let (mut s, mut p, pair, body) = rcs_fixture();
                s.rcs_defs[pair[1]] = None;
                let part = pair[0];
                let r = s.rcs_defs[part].as_mut().unwrap();
                r.request_minimum = reference.then_some(0.5);
                r.thrust_kn = 1.0;
                r.thrusters = vec![
                    ose_data::ThrustTransform {
                        position_m: DVec3::new(1., 0., 0.),
                        direction: DVec3::new(0., 1., 0.),
                        weight: 1.,
                    },
                    ose_data::ThrustTransform {
                        position_m: DVec3::new(0., 1., 0.),
                        direction: DVec3::new(1., 0., 0.),
                        weight: 1.,
                    },
                    // A later inactive nozzle must not erase the active request.
                    ose_data::ThrustTransform {
                        position_m: DVec3::new(-1., 0., 0.),
                        direction: DVec3::new(0., -1., 0.),
                        weight: 1.,
                    },
                ];
                if reverse {
                    r.thrusters.reverse();
                }
                // Authored geometry keeps legacy definitions on the nozzle path too.
                s.geometry[part].rcs = r
                    .thrusters
                    .iter()
                    .map(|t| ose_data::flight_geometry::Nozzle {
                        position_m: t.position_m,
                        direction: t.direction,
                        weight: t.weight,
                        gimbal: None,
                    })
                    .collect();
                p.rcs.translate = DVec3::new(0.4, 0.8, 0.0);
                // A module that has fired before: its thrust lands the tick after it is computed.
                s.retain_rcs_delivery(1.0);
                let mut engine = s.propulsion(&p, Default::default(), 0.02);
                for _ in 0..2 {
                    engine = s.propulsion(&p, Default::default(), 0.02);
                    s.configure_actuators(&p, Default::default(), &mut engine);
                    s.resolve_wheel_power(&mut p, &body, &mut engine, 0.02);
                }
                let allocation = engine.control_allocation.unwrap();
                assert!((allocation.force_kn - DVec3::new(0.4, 0.8, 0.)).length() < 1e-10);
                let charged = if reference {
                    if reverse {
                        0.8
                    } else {
                        0.4
                    }
                } else {
                    1.2
                };
                assert!((engine.burned_t - charged * 0.02 / (100.0 * ose_data::G0)).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn reference_rcs_rejects_below_half_delivery_and_retains_fuel_for_a_smaller_pulse() {
        for has_nozzle in [false, true] {
            for fraction in [0.25, 0.499, 0.5, 0.75, 1.0] {
                let (mut s, mut p, pair, body) = rcs_fixture();
                s.rcs_defs[pair[1]] = None;
                let r = s.rcs_defs[pair[0]].as_mut().unwrap();
                r.request_minimum = Some(0.5);
                r.thrusters = if has_nozzle {
                    vec![ose_data::ThrustTransform {
                        position_m: DVec3::new(1.0, 0.0, 0.0),
                        direction: DVec3::new(0.0, 1.0, 0.0),
                        weight: 1.0,
                    }]
                } else {
                    vec![]
                };
                let tank = s.net.tanks.iter_mut().find(|t| t.part == pair[0]).unwrap();
                tank.stored = 0.1 * fraction / s.net.unit_mass_t[tank.resource];
                let mut engine = s.propulsion(&p, Default::default(), 0.1);
                s.configure_actuators(&p, Default::default(), &mut engine);
                s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
                let expected = if fraction >= 0.5 { fraction } else { 0.0 };
                // A nozzle module's delivery scales its next thrust; a mount applies it now.
                let delivered = |s: &Structure, engine: &crate::flight::Propulsion| {
                    if has_nozzle {
                        s.rcs_retained_delivery[pair[0]]
                    } else {
                        engine.control_allocation.as_ref().unwrap().force_kn.y
                            / (100.0 * ose_data::G0)
                    }
                };
                assert!(
                    (delivered(&s, &engine) - expected).abs() < 1e-8,
                    "fraction={fraction}"
                );
                assert!((engine.burned_t - 0.1 * expected).abs() < 1e-9);
                let tank = s.net.tanks.iter().find(|t| t.part == pair[0]).unwrap();
                let retained = tank.stored * s.net.unit_mass_t[tank.resource];
                assert!((retained - 0.1 * (fraction - expected)).abs() < 1e-9);
                if fraction == 0.25 {
                    p.rcs.translate.y = 0.4;
                    let mut engine = s.propulsion(&p, Default::default(), 0.1);
                    s.configure_actuators(&p, Default::default(), &mut engine);
                    s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
                    assert!((engine.burned_t - 0.025).abs() < 1e-9);
                    // 0.025 of the 0.04 requested: above the half-delivery minimum.
                    let full = if has_nozzle { 1.0 } else { 0.4 };
                    assert!((delivered(&s, &engine) - 0.625 * full).abs() < 1e-8);
                }
            }
        }
    }

    #[test]
    fn reference_rcs_starvation_scales_the_requested_nozzles_without_redistribution() {
        for fraction in [0.25, 0.5, 1.0] {
            let (mut s, mut p, pair, body) = rcs_fixture();
            let mut wants = vec![];
            for (j, i) in pair.into_iter().enumerate() {
                let rest = s.rigid.rest_position(i);
                let r = s.rcs_defs[i].as_mut().unwrap();
                r.request_minimum = Some(0.5);
                r.thrust_kn = 1.0;
                r.thrusters = vec![ose_data::ThrustTransform {
                    position_m: crate::rigid::to_vessel(
                        DVec3::new(if j == 0 { 1.0 } else { -1.0 }, 0.0, 0.0) - rest,
                    ),
                    direction: DVec3::new(0.0, 1.0, 0.0),
                    weight: 1.0,
                }];
                let want = 0.1 / (r.isp_curve.evaluate(0.0) * ose_data::G0);
                wants.push(want);
                let tank = s.net.tanks.iter_mut().find(|t| t.part == i).unwrap();
                tank.stored =
                    want * if j == 0 { fraction } else { 2.0 } / s.net.unit_mass_t[tank.resource];
            }
            let mut engine = s.propulsion(&p, Default::default(), 0.1);
            engine.mass.centre_m = DVec3::ZERO;
            s.configure_actuators(&p, Default::default(), &mut engine);
            s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
            let first = if fraction >= 0.5 { fraction } else { 0.0 };
            // Each module keeps its own delivery; the starved one is not topped up by the other.
            assert!((s.rcs_retained_delivery[pair[0]] - first).abs() < 1e-9);
            assert!((s.rcs_retained_delivery[pair[1]] - 1.0).abs() < 1e-9);
            assert!((engine.burned_t - wants[0] * first - wants[1]).abs() < 1e-9);
        }
    }

    #[test]
    fn reference_rcs_thrust_uses_the_previous_delivery_and_lands_a_tick_later() {
        // Live KSP2 captures: a module's first request yields nothing, a module that fired before
        // keeps its delivery, and the computed thrust is applied on the following tick.
        for warm in [false, true] {
            let (mut s, mut p, pair, body) = rcs_fixture();
            s.rcs_defs[pair[1]] = None;
            let r = s.rcs_defs[pair[0]].as_mut().unwrap();
            r.request_minimum = Some(0.5);
            r.thrust_kn = 1.0;
            r.thrusters = vec![ose_data::ThrustTransform {
                position_m: DVec3::new(1.0, 0.0, 0.0),
                direction: DVec3::new(0.0, 1.0, 0.0),
                weight: 1.0,
            }];
            if warm {
                s.retain_rcs_delivery(1.0);
            }
            let mut forces = vec![];
            for command in [1.0, 1.0, 1.0, 0.0, 0.0] {
                p.rcs.translate.y = command;
                let mut engine = s.propulsion(&p, Default::default(), 0.02);
                s.configure_actuators(&p, Default::default(), &mut engine);
                s.resolve_wheel_power(&mut p, &body, &mut engine, 0.02);
                assert!(engine.burned_t > 0.0 || command == 0.0);
                forces.push(engine.control_allocation.unwrap().force_kn.y);
            }
            let expected = if warm {
                [0.0, 1.0, 1.0, 1.0, 0.0]
            } else {
                [0.0, 0.0, 1.0, 1.0, 0.0]
            };
            for (force, want) in forces.iter().zip(expected) {
                assert!((force - want).abs() < 1e-9, "warm={warm} {forces:?}");
            }
        }
    }

    #[test]
    fn reference_rcs_mixture_rejection_retains_every_ingredient() {
        let (mut s, mut p, pair, body) = rcs_fixture();
        s.rcs_defs[pair[1]] = None;
        let r = s.rcs_defs[pair[0]].as_mut().unwrap();
        r.request_minimum = Some(0.5);
        r.propellant = "Methalox".into();
        r.thrust_kn = 1.0;
        r.thrusters = vec![ose_data::ThrustTransform {
            position_m: DVec3::new(1.0, 0.0, 0.0),
            direction: DVec3::new(0.0, 1.0, 0.0),
            weight: 1.0,
        }];
        s.net.tanks.clear();
        let want = 0.1 / (100.0 * ose_data::G0);
        let units = want / s.net.mixture_unit_mass_t("Methalox");
        let ingredients = s.net.ingredients("Methalox");
        assert_eq!(ingredients.len(), 2);
        for (j, (resource, ratio)) in ingredients.into_iter().enumerate() {
            s.net.tanks.push(crate::resources::Tank {
                part: pair[0],
                resource,
                stored: units * ratio * if j == 0 { 1.0 } else { 0.25 },
                capacity: units * ratio * 2.0,
            });
        }
        let before = s.net.tanks.clone();
        let mut engine = s.propulsion(&p, Default::default(), 0.1);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
        assert_eq!(engine.control_allocation.unwrap().force_kn, DVec3::ZERO);
        assert_eq!(s.net.tanks, before);
        assert_eq!(engine.burned_t, 0.0);
        p.rcs.translate.y = 0.25;
        let mut engine = s.propulsion(&p, Default::default(), 0.1);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
        assert!((engine.burned_t - want * 0.25).abs() < 1e-12);
        assert_eq!(s.rcs_retained_delivery[pair[0]], 1.0);
    }

    #[test]
    fn rcs_throttle_and_full_thrust_options_resolve_before_final_partial_fuel() {
        for (fore, throttle, by_throttle, full, fore_enabled, stored, expected) in [
            (0.0, 0.5, true, false, true, 1.0, 0.5),
            (-0.5, 1.0, true, false, true, 1.0, 0.0),
            (0.03, 0.5, true, false, true, 1.0, 0.5),
            (0.0, 1.0, false, false, true, 1.0, 0.0),
            (0.0, 1.0, true, false, false, 1.0, 0.0),
            (0.1, 0.0, false, true, true, 1.0, 0.1),
            (0.2, 0.0, false, true, true, 1.0, 1.0),
            (0.8, 0.0, false, true, true, 0.025, 0.25),
        ] {
            let (mut s, mut p, pair, body) = rcs_fixture();
            s.rcs_defs[pair[1]] = None;
            let r = s.rcs_defs[pair[0]].as_mut().unwrap();
            r.controls.fore_by_throttle = by_throttle;
            r.controls.full_thrust = full;
            r.controls.z = fore_enabled;
            r.thrusters = vec![ose_data::ThrustTransform {
                position_m: DVec3::new(1.0, 0.0, 0.0),
                direction: DVec3::new(0.0, 1.0, 0.0),
                weight: 1.0,
            }];
            p.rcs.translate = DVec3::new(0.0, fore, 0.0);
            p.throttle = throttle;
            let tank = s.net.tanks.iter_mut().find(|t| t.part == pair[0]).unwrap();
            tank.stored = stored / s.net.unit_mass_t[tank.resource];
            let mut engine = s.propulsion(&p, Default::default(), 0.1);
            s.configure_actuators(&p, Default::default(), &mut engine);
            s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
            let allocation = engine.control_allocation.unwrap();
            assert!((allocation.force_kn.y - 100.0 * ose_data::G0 * expected).abs() < 1e-8, "fore={fore} throttle={throttle} by_throttle={by_throttle} full={full} enabled={fore_enabled} stored={stored} expected={expected} actual={:?}", allocation.force_kn);
            assert!((engine.burned_t - 0.1 * expected).abs() < 1e-9);
        }
    }

    #[test]
    fn rcs_activation_and_thrust_limits_bound_force_fuel_and_readouts() {
        for authored in [false, true] {
            for (enabled, limit, shielded, allow_shielded, stored, expected) in [
                (true, 1.0, false, false, 1.0, 1.0),
                (true, 0.25, false, false, 1.0, 0.25),
                (true, 0.25, false, false, 0.005, 0.05),
                (false, 1.0, false, false, 1.0, 0.0),
                (true, 0.0, false, false, 1.0, 0.0),
                (true, 1.0, true, false, 1.0, 0.0),
                (true, 1.0, true, true, 1.0, 1.0),
                (true, 2.0, false, false, 1.0, 1.0),
                (true, -1.0, false, false, 1.0, 0.0),
            ] {
                let (mut s, mut p, pair, body) = rcs_fixture();
                s.rcs_defs[pair[1]].as_mut().unwrap().enabled = false;
                let r = s.rcs_defs[pair[0]].as_mut().unwrap();
                r.enabled = enabled;
                r.thrust_fraction = limit;
                r.shielded_can_activate = allow_shielded;
                if authored {
                    r.thrusters.push(ose_data::ThrustTransform {
                        position_m: DVec3::new(1.0, 0.0, 0.0),
                        direction: DVec3::new(0.0, 1.0, 0.0),
                        weight: 1.0,
                    });
                }
                let tank = s.net.tanks.iter_mut().find(|t| t.part == pair[0]).unwrap();
                tank.stored = stored / s.net.unit_mass_t[tank.resource];
                s.sync(&mut p);
                s.shielded[pair[0]] = shielded;
                let before = s.net.mass_t();
                let other_before = s.net.mass_of(&[pair[1]]);
                let env = crate::flight::EngineEnvironment::default();
                let mut engine = s.propulsion(&p, env, 0.1);
                s.configure_actuators(&p, env, &mut engine);
                s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
                let allocation = engine.control_allocation.unwrap();
                assert!((allocation.force_kn.y - 100.0 * ose_data::G0 * expected).abs() < 1e-8,
                    "authored={authored}, enabled={enabled}, limit={limit}, shielded={shielded}: {:?}", allocation.force_kn);
                assert!((before - s.net.mass_t() - 0.1 * expected).abs() < 1e-9);
                assert!((engine.burned_t - 0.1 * expected).abs() < 1e-9);
                assert_eq!(s.net.mass_of(&[pair[1]]), other_before);
                if expected > 0.0 {
                    let rated_fraction = if stored < 0.1 * limit {
                        expected / limit
                    } else {
                        1.0
                    };
                    assert!((p.rcs.powered - rated_fraction).abs() < 1e-9);
                    assert!((p.rcs.usage - expected / limit.clamp(0.0, 1.0)).abs() < 1e-9);
                } else {
                    assert_eq!(p.rcs.powered, 0.0);
                    assert_eq!(p.rcs.usage, 0.0);
                }
            }
        }
    }

    #[test]
    fn rcs_mounts_use_their_own_propellant_isp_and_full_pressure_curve() {
        for pressure_atm in [0.0, 3.0, 5.0] {
            let (mut s, mut p, pair, body) = rcs_fixture();
            let before: Vec<_> = pair.iter().map(|&i| s.net.mass_of(&[i])).collect();
            let env = crate::flight::EngineEnvironment {
                pressure_atm,
                ..Default::default()
            };
            let mut engine = s.propulsion(&p, env, 0.1);
            s.configure_actuators(&p, env, &mut engine);
            s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
            let scale = match pressure_atm {
                0.0 => 1.0,
                3.0 => 0.5,
                _ => 0.2,
            };
            let allocation = engine.control_allocation.unwrap();
            assert!((allocation.force_kn.y - 200.0 * ose_data::G0 * scale).abs() < 1e-8);
            assert!((engine.burned_t - 0.15).abs() < 1e-9);
            assert!((before[0] - s.net.mass_of(&[pair[0]]) - 0.1).abs() < 1e-9);
            assert!((before[1] - s.net.mass_of(&[pair[1]]) - 0.05).abs() < 1e-9);
        }
    }

    #[test]
    fn rcs_empty_and_final_partial_fuel_limit_force_before_integration() {
        for fraction in [0.0, 0.25, 1.0] {
            let (mut s, mut p, pair, body) = rcs_fixture();
            s.rcs_defs[pair[1]] = None;
            s.net.tanks.retain(|t| t.part == pair[0]);
            let t = &mut s.net.tanks[0];
            t.stored = 0.1 * fraction / s.net.unit_mass_t[t.resource];
            s.sync(&mut p);
            let mass = p.mass_t;
            let v = p.v;
            // Control and engine impulses use the same mass at the start of this step.
            let expected = p.facing * (100.0 * ose_data::G0 * fraction * 0.1 / mass);
            let mut engine = s.propulsion(&p, Default::default(), 0.1);
            // Isotropic inertia keeps a constant body torque parallel to its inertial
            // rotation axis, giving the analytical angular impulse exactly.
            engine.mass.inertia = crate::dynamics::Inertia {
                x: DVec3::new(10.0, 0.0, 0.0),
                y: DVec3::new(0.0, 10.0, 0.0),
                z: DVec3::new(0.0, 0.0, 10.0),
            };
            s.configure_actuators(&p, Default::default(), &mut engine);
            p.rcs.powered = 1.0; // stale readout cannot create an impulse
            s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
            assert!((engine.burned_t - 0.1 * fraction).abs() < 1e-9);
            let inertia = engine.mass.inertia;
            let (x0, y0, z0) = crate::flight::vessel_basis(&p);
            let torque = engine.control_allocation.as_ref().unwrap().torque_knm;
            let expected_momentum = (x0 * torque.x + y0 * torque.y + z0 * torque.z) * 0.1;

            let out = crate::flight::integrate_with_propulsion(
                &mut p,
                &body,
                None,
                None,
                0.0,
                0.1,
                Some(engine),
            );
            assert!(
                (p.v - v - expected).length() < 1e-8,
                "fraction={fraction}, out={out:?}"
            );
            assert!((p.mass_t - s.flight_mass_t()).abs() < 1e-9);
            let (x, y, z) = crate::flight::vessel_basis(&p);
            let w = p.angvel + y * p.roll_rate;
            let momentum = inertia.apply(DVec3::new(w.dot(x), w.dot(y), w.dot(z)));
            assert!(
                (x * momentum.x + y * momentum.y + z * momentum.z - expected_momentum).length()
                    < 1e-8
            );

            let v = p.v;
            let mut engine = s.propulsion(&p, Default::default(), 0.1);
            s.configure_actuators(&p, Default::default(), &mut engine);
            s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
            crate::flight::integrate_with_propulsion(
                &mut p,
                &body,
                None,
                None,
                0.1,
                0.1,
                Some(engine),
            );
            assert!((p.v - v).length() < 1e-9, "empty subsequent tick");
        }
    }

    #[test]
    fn rcs_recipe_shortfall_limits_every_ingredient_at_the_requesting_mount() {
        let (mut s, mut p, pair, body) = rcs_fixture();
        s.rcs_defs[pair[1]] = None;
        s.rcs_defs[pair[0]].as_mut().unwrap().propellant = "Methalox".into();
        s.net.tanks.clear();
        let unit_mass = s.net.mixture_unit_mass_t("Methalox");
        let ingredients = s.net.ingredients("Methalox");
        assert_eq!(ingredients.len(), 2);
        let mut before = Vec::new();
        for (j, &(resource, ratio)) in ingredients.iter().enumerate() {
            s.net.flow_mode[resource] = ose_data::FlowMode::NoFlow;
            let full = 0.1 / unit_mass * ratio;
            let stored = full * if j == 0 { 0.25 } else { 2.0 };
            before.push(stored);
            s.net.tanks.push(crate::resources::Tank {
                part: pair[0],
                resource,
                stored,
                capacity: full * 4.0,
            });
            // An isolated tank at the root cannot supply a NoFlow mount.
            s.net.tanks.push(crate::resources::Tank {
                part: s.root,
                resource,
                stored: full * 4.0,
                capacity: full * 4.0,
            });
        }
        let mut engine = s.propulsion(&p, Default::default(), 0.1);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
        assert!((engine.burned_t - 0.025).abs() < 1e-9);
        assert!((engine.control_allocation.unwrap().force_kn.y - 25.0 * ose_data::G0).abs() < 1e-8);
        for (j, &(resource, ratio)) in ingredients.iter().enumerate() {
            let stored = s
                .net
                .tanks
                .iter()
                .find(|t| t.part == pair[0] && t.resource == resource)
                .unwrap()
                .stored;
            assert!((before[j] - stored - 0.025 / unit_mass * ratio).abs() < 1e-9);
        }
        assert!(!s.rcs_fed(pair[0]));
    }

    #[test]
    fn universe_rcs_resolves_the_last_fuel_once_and_joint_loads_receive_translation() {
        let (mut s, mut p, pair, _) = rcs_fixture();
        s.rcs_defs[pair[1]] = None;
        s.rcs_defs[pair[0]].as_mut().unwrap().thrust_kn = 1.0;
        s.net.tanks.retain(|t| t.part == pair[0]);
        let dt = 1.0 / crate::TICKS_PER_SECOND as f64;
        let fuel = dt * 0.25 / (100.0 * ose_data::G0);
        let t = &mut s.net.tanks[0];
        t.stored = fuel / s.net.unit_mass_t[t.resource];
        p.facing = DVec3::new(1.0, 0.0, 0.0);
        p.v = DVec3::new(0.0, 100.0, 0.0);
        s.sync(&mut p);
        let mass = p.mass_t;
        let radius = p.r.length();
        let mut u = crate::Universe::with_bodies(
            &serde_json::from_str::<Vec<ose_data::CelestialBody>>(include_str!(
                "../../../assets/own/kerbol-system.json"
            ))
            .unwrap(),
        );
        let body = u.body_entity("Kerbin").unwrap();
        let mu = u.world.get::<crate::bodies::Body>(body).unwrap().mu;
        let vessel = u.spawn_vessel("Fuel-limited RCS", body, p.r, p.v);
        u.set_powered(vessel, p);
        u.set_structure(vessel, s);
        u.set_crew(vessel, vec![]);
        u.step();
        let after = u.powered(vessel).unwrap();
        let expected = 0.25 * dt / (mass - fuel) - mu / radius.powi(2) * dt;
        assert!(
            (after.v.x - expected).abs() < 1e-8,
            "{} vs {expected}",
            after.v.x
        );
        assert!((after.mass_t - mass + fuel).abs() < 1e-9);
        let s = u.structure(vessel).unwrap();
        assert!((after.mass_t - s.flight_mass_t()).abs() < 1e-9);
        assert!(
            s.rigid.links.iter().any(|l| l.force_kn > 1e-4),
            "translation reaches joint solver even without net angular acceleration"
        );
        u.step();
        assert!((u.powered(vessel).unwrap().mass_t - mass + fuel).abs() < 1e-9);
    }

    #[test]
    fn rcs_nozzles_fire_only_in_their_authored_direction_and_partial_fuel_limits_them() {
        for (direction, fraction) in [(1.0, 0.0), (1.0, 0.25), (1.0, 1.0), (-1.0, 1.0)] {
            let (mut s, mut p, pair, body) = rcs_fixture();
            s.rcs_defs[pair[1]] = None;
            let rcs = s.rcs_defs[pair[0]].as_mut().unwrap();
            rcs.thrust_kn = 1.0;
            rcs.thrusters = vec![ose_data::ThrustTransform {
                position_m: DVec3::new(0.0, 1.0, 0.0),
                direction: DVec3::new(1.0, 0.0, 0.0),
                weight: 1.0,
            }];
            s.net.tanks.retain(|t| t.part == pair[0]);
            let t = &mut s.net.tanks[0];
            t.stored = 0.1 * fraction / (100.0 * ose_data::G0 * s.net.unit_mass_t[t.resource]);
            p.rcs.translate = DVec3::new(direction, 0.0, 0.0);
            let mut engine = s.propulsion(&p, Default::default(), 0.1);
            let centre = engine.mass.centre_m;
            s.configure_actuators(&p, Default::default(), &mut engine);
            s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
            let scale = if direction > 0.0 { fraction } else { 0.0 };
            let allocation = engine.control_allocation.unwrap();
            assert!((allocation.force_kn - DVec3::new(scale, 0.0, 0.0)).length() < 1e-9);
            assert!(
                (allocation.torque_knm
                    - (s.rigid.rest_position(pair[0]) + DVec3::new(0.0, 1.0, 0.0) - centre)
                        .cross(allocation.force_kn))
                .length()
                    < 1e-9
            );
            assert!((engine.burned_t - 0.1 * scale / (100.0 * ose_data::G0)).abs() < 1e-9);
            assert!(allocation.inputs.iter().all(|x| *x >= 0.0 && *x <= 1.0));
        }
    }

    #[test]
    fn rcs_opposing_nozzles_pay_for_both_forces_even_when_translation_cancels() {
        let (mut s, mut p, pair, body) = rcs_fixture();
        s.rcs_defs[pair[1]] = None;
        let rcs = s.rcs_defs[pair[0]].as_mut().unwrap();
        rcs.thrust_kn = 1.0;
        rcs.thrusters = [1.0, -1.0]
            .into_iter()
            .map(|sign| ose_data::ThrustTransform {
                position_m: DVec3::new(0.0, sign, 0.0),
                direction: DVec3::new(sign, 0.0, 0.0),
                weight: 1.0,
            })
            .collect();
        p.rcs.translate = DVec3::new(1.0, 0.0, 0.0);
        p.rotation_input = DVec3::new(0.0, 1.0, 0.0);
        let mut engine = s.propulsion(&p, Default::default(), 0.1);
        engine.mass.centre_m = s.rigid.rest_position(pair[0]);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
        let allocation = engine.control_allocation.unwrap();
        assert!(allocation.force_kn.length() < 1e-9);
        assert!((allocation.torque_knm - DVec3::new(0.0, 0.0, -2.0)).length() < 1e-9);
        assert!((engine.burned_t - 0.2 / (100.0 * ose_data::G0)).abs() < 1e-9);
        assert_eq!(allocation.inputs, vec![1.0, 1.0]);
    }

    #[test]
    fn committed_rcs_nozzles_cover_the_five_authored_modules() {
        let (_, defs, _) = assets();
        let modules: Vec<_> = defs.iter().filter_map(|p| p.rcs.as_ref()).collect();
        assert_eq!(modules.len(), 5);
        assert_eq!(modules.iter().map(|r| r.thrusters.len()).sum::<usize>(), 22);
        assert!(modules.iter().all(|r| !r.thrusters.is_empty()));
        let block = defs
            .iter()
            .find(|p| p.id == "rcs_0v_block_monoprop")
            .unwrap()
            .rcs
            .as_ref()
            .unwrap();
        assert!(
            block.thrusters.iter().all(|t| t.direction.x == 0.0),
            "the four-way block cannot synthesize a fifth direction"
        );
    }

    #[test]
    fn rcs_translation_and_rotation_share_each_mounts_force_and_fuel_budget() {
        let (mut s, mut p, pair, body) = rcs_fixture();
        p.rotation_input = DVec3::new(1.0, 1.0, 1.0);
        p.rcs.translate = DVec3::new(1.0, 1.0, 1.0);
        let mut engine = s.propulsion(&p, Default::default(), 0.1);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
        let channels = engine.actuators.as_ref().unwrap();
        let allocation = engine.control_allocation.as_ref().unwrap();
        let mut expected_burn = 0.0;
        for i in pair {
            let mut force = DVec3::ZERO;
            for (a, input) in channels.iter().zip(&allocation.inputs) {
                if a.part == i {
                    force = force + a.force_kn * *input;
                }
            }
            let r = s.rcs_defs[i].as_ref().unwrap();
            assert!(force.length() <= r.thrust_kn + 1e-9);
            expected_burn += force.length() * 0.1 / (r.isp_curve.evaluate(0.0) * ose_data::G0);
        }
        assert!((engine.burned_t - expected_burn).abs() < 1e-9);
        // Detached and disabled mounts cannot request propellant or contribute channels.
        s.rigid.remove_parts(&[pair[0]]);
        s.net.remove_parts(&[pair[0]]);
        p.groups.rcs = false;
        let before = s.net.mass_t();
        let mut engine = s.propulsion(&p, Default::default(), 0.1);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.1);
        assert_eq!(before, s.net.mass_t());
        assert!(engine.actuators.unwrap().is_empty());
    }

    #[test]
    fn legacy_wheel_charge_limits_the_first_tick_and_last_partial_angular_impulse() {
        for fraction in [0.0, 0.25, 1.0] {
            let (mut s, mut p, _) = wheel_power_fixture();
            let dt = 1.0 / crate::TICKS_PER_SECOND as f64;
            let ec = s.net.resource("ElectricCharge").unwrap();
            s.net.tanks.push(crate::resources::Tank {
                part: s.root,
                resource: ec,
                stored: 6.0 * dt * 0.6 * fraction,
                capacity: 10.0,
            });
            let bodies: Vec<ose_data::CelestialBody> =
                serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json"))
                    .unwrap();
            let mut u = crate::Universe::with_bodies(&bodies);
            let body = u.body_entity("Kerbin").unwrap();
            let vessel = u.spawn_vessel("Charge-limited wheel", body, p.r, p.v);
            p.wheel_scale = 1.0; // stale readout must not grant free torque
            u.set_powered(vessel, p);
            u.set_structure(vessel, s);
            let initial = u.structure(vessel).unwrap().mass_properties();
            u.step();
            let p = u.powered(vessel).unwrap();
            let (x, y, z) = crate::flight::vessel_basis(p);
            let w = p.angvel + p.facing * p.roll_rate;
            let momentum = initial
                .inertia
                .apply(DVec3::new(w.dot(x), w.dot(y), w.dot(z)));
            assert!(
                (momentum.y - 2.0 * dt * 0.6 * fraction).abs() < 1e-9,
                "fraction={fraction}: {momentum:?}"
            );
            assert!(ec_stored(u.structure(vessel).unwrap()) < 1e-10);
            // Empty on the following tick: no second impulse and no second charge draw.
            let rate = p.roll_rate;
            u.step();
            assert!((u.powered(vessel).unwrap().roll_rate - rate).abs() < 1e-8);
            assert!(ec_stored(u.structure(vessel).unwrap()) < 1e-10);
        }
    }

    #[test]
    fn reference_wheel_accepts_partial_power_without_scaling_torque_or_draining_rejections() {
        for fraction in [0.0, 0.005, 0.01, 0.25, 1.0] {
            let (mut s, mut p, _) = wheel_power_fixture();
            s.electric[s.root].wheel_acceptance_threshold = Some(0.01);
            let dt = 0.02;
            let want = 6.0 * dt * 0.6;
            let ec = s.net.resource("ElectricCharge").unwrap();
            s.net.tanks.push(crate::resources::Tank {
                part: s.root,
                resource: ec,
                stored: want * fraction,
                capacity: 10.0,
            });
            let mut torques = vec![0.0; s.rigid.len()];
            torques[s.root] = 1.2;
            let delivered = s.consume_wheel_charge(&mut p, &torques, dt);
            let accepted = fraction >= 0.01;
            assert_eq!(
                delivered[s.root],
                f64::from(accepted),
                "fraction={fraction}"
            );
            let expected_charge = if accepted { 0.0 } else { want * fraction };
            assert!((ec_stored(&s) - expected_charge).abs() < 1e-12);
            assert_eq!(p.wheel_scale, f64::from(accepted));
        }
    }

    #[test]
    fn reference_wheel_stages_input_charge_acceptance_and_queued_torque() {
        let (mut s, mut p, _) = wheel_power_fixture();
        s.electric[s.root].wheel_acceptance_threshold = Some(0.01);
        let ec = s.net.resource("ElectricCharge").unwrap();
        s.net.tanks.push(crate::resources::Tank {
            part: s.root,
            resource: ec,
            stored: 10.0,
            capacity: 10.0,
        });
        // The first two ticks draw no charge. Posting filtered demand precedes
        // acceptance, and RigidbodyBehavior applies the preceding torque object.
        let outputs = [0.0, 0.0, 0.0, 0.0, 1.872, 1.9488, 1.97952];
        for (tick, expected) in outputs.into_iter().enumerate() {
            let before = ec_stored(&s);
            let mut engine = s.propulsion(&p, Default::default(), 0.02);
            s.configure_actuators(&p, Default::default(), &mut engine);
            s.resolve_wheel_power(&mut p, &test_body(), &mut engine, 0.02);
            let actual = engine.control_allocation.unwrap().torque_knm.y;
            assert!((actual - expected).abs() < 1e-10, "tick={tick}: {actual}");
            if tick < 2 {
                assert_eq!(ec_stored(&s), before);
            } else {
                assert!(ec_stored(&s) < before);
            }
        }
        // Splitting/rebuilding preserves pending commands and already-paid torque.
        let (mut rebuilt, _, _) = wheel_power_fixture();
        rebuilt.carry_state_from(&s, &(0..s.rigid.len()).map(Some).collect::<Vec<_>>());
        assert_eq!(rebuilt.wheel_previous_command, s.wheel_previous_command);
        assert_eq!(rebuilt.wheel_previous_manual, s.wheel_previous_manual);
        assert_eq!(rebuilt.wheel_queued_torque, s.wheel_queued_torque);
        assert_eq!(rebuilt.wheel_accepted_power, s.wheel_accepted_power);
    }

    #[test]
    fn reference_wheel_delivers_only_the_impulse_queued_by_accepted_charge() {
        for fraction in [0.0, 0.005, 0.01, 0.25] {
            let (mut s, mut p, _) = wheel_power_fixture();
            s.electric[s.root].wheel_acceptance_threshold = Some(0.01);
            let ec = s.net.resource("ElectricCharge").unwrap();
            s.net.tanks.push(crate::resources::Tank {
                part: s.root,
                resource: ec,
                stored: 1.2 * 3.0 * 0.02 * fraction,
                capacity: 10.0,
            });
            for tick in 0..9 {
                let mut engine = s.propulsion(&p, Default::default(), 0.02);
                s.configure_actuators(&p, Default::default(), &mut engine);
                s.resolve_wheel_power(&mut p, &test_body(), &mut engine, 0.02);
                let actual = engine.control_allocation.unwrap().torque_knm.y;
                let expected = if tick == 4 && fraction >= 0.01 {
                    1.872
                } else {
                    0.0
                };
                assert!(
                    (actual - expected).abs() < 1e-10,
                    "fraction={fraction}, tick={tick}: {actual}"
                );
            }
        }
    }

    fn wheel_power_fixture() -> (Structure, Powered, usize) {
        let (mut s, mut p, pair) = propulsion_fixture();
        s.wheel_axes_knm.fill(DVec3::ZERO);
        s.wheel_axes_knm[s.root] = DVec3::new(0.0, 2.0, 0.0);
        s.gimbal_range_rad.fill(0.0);
        s.ctrl.fill((0.0, 0.0));
        s.rcs_defs.fill(None);
        s.electric.fill(Default::default());
        s.electric[s.root].wheel_use_per_knm = 3.0;
        s.electric[s.root].wheel_torque_vec_knm = 2.0;
        s.crew[s.root] = 1;
        s.part_rot[s.root] = [0.0, 0.0, 0.0, 1.0];
        let ec = s.net.resource("ElectricCharge").unwrap();
        s.net.tanks.retain(|t| t.resource != ec);
        s.net.flow_mode[ec] = ose_data::FlowMode::NoFlow;
        p.ignited = false;
        p.throttle = 0.0;
        p.attitude = crate::flight::Attitude::Free;
        p.rotation_input = DVec3::new(0.0, 0.0, 1.0);
        p.facing = DVec3::new(0.0, 1.0, 0.0);
        p.v = DVec3::new(0.0, 100.0, 0.0);
        (s, p, pair[0])
    }

    #[test]
    fn measured_stock_mass_physical_inertia_and_sas_moi_survive_crew_changes() {
        let crafts: Vec<Craft> =
            serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
        let defs: Vec<PartDef> =
            serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
        let res: Vec<ResourceDef> =
            serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
        let bodies: Vec<ose_data::CelestialBody> =
            serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
        let craft = crafts.iter().find(|c| c.name == "Jumping Flea").unwrap();
        let mut u = crate::Universe::with_bodies(&bodies);
        let body = u.body_entity("Kerbin").unwrap();
        let mut p = flying(DVec3::new(0., 1., 0.));
        p.ignited = false;
        let e = u.spawn_vessel("measured", body, p.r, p.v);
        u.set_powered(e, p);
        u.set_structure(e, Structure::build(craft, &defs, &res));
        let mass = u.structure(e).unwrap().mass_properties();
        assert!((mass.mass_t - 2.598231454062043).abs() < 1e-12);
        for (actual, expected) in [
            (mass.inertia.x.x, 3.42858863),
            (mass.inertia.y.y, 1.77359818),
            (mass.inertia.z.z, 3.59398574),
        ] {
            assert!((actual - expected).abs() < 3e-6);
        }
        let p = u.powered(e).unwrap().clone();
        {
            let mut st = u.world.get_mut::<Structure>(e).unwrap();
            let mut prop = st.propulsion(&p, Default::default(), 0.02);
            st.configure_actuators(&p, Default::default(), &mut prop);
            let controller = prop.controller_inertia.unwrap();
            for (actual, expected) in [
                (controller.x.x, 3.62023258),
                (controller.y.y, 1.77172685),
                (controller.z.z, 3.78375793),
            ] {
                assert!((actual - expected).abs() < 3e-6);
            }
        }
        u.set_crew(e, vec![]);
        let empty = u.structure(e).unwrap().mass_properties();
        assert!((mass.mass_t - empty.mass_t - 0.095).abs() < 1e-12);
        assert!((u.powered(e).unwrap().mass_t - empty.mass_t).abs() < 1e-12);
        assert!(
            (u.structure(e).unwrap().rigid.masses_t.iter().sum::<f64>() - empty.mass_t).abs()
                < 1e-12
        );
        u.set_crew(e, vec![(0, "Jebediah Kerman".into())]);
        assert!((u.powered(e).unwrap().mass_t - mass.mass_t).abs() < 1e-12);
    }

    #[test]
    fn moving_surface_uses_its_own_force_point_and_changes_force_on_the_next_tick() {
        let crafts: Vec<Craft> =
            serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
        let defs: Vec<PartDef> =
            serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
        let res: Vec<ResourceDef> =
            serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
        let craft = crafts.iter().find(|c| c.name == "Stock04_Jet").unwrap();
        let mut st = Structure::build(craft, &defs, &res);
        let mut p = flying(DVec3::new(0., 1., 0.));
        p.control_axes = DVec3::new(1., 0., 0.);
        st.sync(&mut p);
        let flow = Airflow::uniform(basis(p.facing), DVec3::new(0., 100., 5.), 1.2, 0.3);
        let first = st.aerodynamics_local(0, flow);
        let before = st.resolved_aero_forces.clone().unwrap();
        let mut prop = st.propulsion(&p, Default::default(), 0.02);
        st.configure_actuators(&p, Default::default(), &mut prop);
        let mut allocation = crate::actuators::Allocation {
            inputs: vec![0.; prop.actuators.as_ref().unwrap().len()],
            ..Default::default()
        };
        st.resolve_surface_geometry(&p, &prop, &mut allocation, 0.02);
        assert_eq!(st.resolved_aero_forces.as_ref().unwrap(), &before);
        assert!(st.surface_angles.iter().any(|a| a.abs() > 0.01));
        let second = st.aerodynamics_local(0, flow);
        assert!((second.torque_knm - first.torque_knm).length() > 1e-3);
        assert!(before
            .iter()
            .any(|f| (f.offset_m - st.lift_offset(f.part)).length() > 1.));
    }

    #[test]
    fn reference_sas_only_pauses_its_filter_and_clears_the_next_queued_torque() {
        use ose_data::flight_geometry::PartControl;
        let (mut s, mut p, _) = wheel_power_fixture();
        s.electric[s.root].wheel_acceptance_threshold = Some(0.01);
        s.wheel_actuation_knm[s.root] = DVec3::new(0.0, 1.0, 0.0);
        s.wheel_queued_torque[s.root] = DVec3::new(0.0, 0.6, 0.0);
        s.wheel_accepted_power[s.root] = true;
        p.rotation_input = DVec3::ZERO;
        p.part_controls = vec![(
            s.root as u16,
            PartControl {
                wheel_mode: 2,
                ..Default::default()
            },
        )];
        let ec = s.net.resource("ElectricCharge").unwrap();
        s.net.tanks.push(crate::resources::Tank {
            part: s.root,
            resource: ec,
            stored: 10.0,
            capacity: 10.0,
        });
        for expected in [0.6, 0.0, 0.0] {
            let mut engine = s.propulsion(&p, Default::default(), 0.02);
            s.configure_actuators(&p, Default::default(), &mut engine);
            s.resolve_wheel_power(&mut p, &test_body(), &mut engine, 0.02);
            assert!((engine.control_allocation.unwrap().torque_knm.y - expected).abs() < 1e-12);
            assert_eq!(s.wheel_actuation_knm[s.root].y, 1.0);
            assert_eq!(s.wheel_queued_torque[s.root], DVec3::ZERO);
        }
        p.attitude = crate::flight::Attitude::Fixed(p.facing);
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &test_body(), &mut engine, 0.02);
        assert!((s.wheel_actuation_knm[s.root].y - 0.4).abs() < 1e-12);
        assert_eq!(engine.control_allocation.unwrap().torque_knm, DVec3::ZERO);
    }

    #[test]
    fn reference_mode_switch_uses_previous_raw_input_with_current_mode_and_advertised_torque() {
        use ose_data::flight_geometry::PartControl;
        let (mut s, mut p, _) = wheel_power_fixture();
        s.electric[s.root].wheel_acceptance_threshold = Some(0.01);
        s.electric[s.root].wheel_use_per_knm = 0.0;
        s.wheel_previous_command[s.root] = DVec3::new(0.0, 0.1, 0.0);
        s.wheel_previous_manual[s.root] = DVec3::new(0.0, 1.0, 0.0);
        p.rotation_input = DVec3::new(0.0, 0.0, 0.1);
        p.raw_rotation_input = Some(DVec3::new(0.0, 0.0, 1.0));
        p.part_controls = vec![(
            s.root as u16,
            PartControl {
                wheel_mode: 1,
                ..Default::default()
            },
        )];
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        assert_eq!(engine.controller_authority, Some(DVec3::ZERO));
        s.resolve_wheel_power(&mut p, &test_body(), &mut engine, 0.02);
        assert!((s.wheel_actuation_knm[s.root].y - 1.2).abs() < 1e-12);
        p.part_controls[0].1.wheel_mode = 2;
        p.attitude = crate::flight::Attitude::Fixed(p.facing);
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        assert_eq!(engine.controller_authority, Some(DVec3::new(0.0, 2.0, 0.0)));
        s.resolve_wheel_power(&mut p, &test_body(), &mut engine, 0.02);
        assert!((s.wheel_actuation_knm[s.root].y + 0.6).abs() < 1e-12);
        assert!((engine.control_allocation.unwrap().torque_knm.y - 1.2).abs() < 1e-12);
    }

    #[test]
    fn reference_disable_retains_filter_and_paid_queue_then_uses_current_authority_on_resume() {
        use ose_data::flight_geometry::PartControl;
        let (mut s, mut p, _) = wheel_power_fixture();
        s.electric[s.root].wheel_acceptance_threshold = Some(0.01);
        s.wheel_actuation_knm[s.root] = DVec3::new(0.0, 1.0, 0.0);
        s.wheel_queued_torque[s.root] = DVec3::new(0.0, 0.6, 0.0);
        p.part_controls = vec![(
            s.root as u16,
            PartControl {
                wheel_enabled: false,
                wheel_authority: 0.25,
                ..Default::default()
            },
        )];
        for expected in [0.6, 0.0] {
            let mut engine = s.propulsion(&p, Default::default(), 0.02);
            s.configure_actuators(&p, Default::default(), &mut engine);
            assert_eq!(engine.controller_authority, Some(DVec3::new(0.0, 2.0, 0.0)));
            s.resolve_wheel_power(&mut p, &test_body(), &mut engine, 0.02);
            assert!((engine.control_allocation.unwrap().torque_knm.y - expected).abs() < 1e-12);
            assert_eq!(s.wheel_actuation_knm[s.root].y, 1.0);
        }
        p.part_controls[0].1.wheel_enabled = true;
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &test_body(), &mut engine, 0.02);
        assert!((s.wheel_actuation_knm[s.root].y - 0.7).abs() < 1e-12);
    }

    #[test]
    fn manual_wheel_mode_uses_raw_input_and_sas_only_subtracts_raw_input() {
        use ose_data::flight_geometry::PartControl;
        for (mode, expected) in [(1, 1.2), (2, -1.08)] {
            let (mut s, mut p, _) = wheel_power_fixture();
            p.rotation_input = DVec3::new(0., 0., 0.1);
            p.raw_rotation_input = Some(DVec3::new(0., 0., 1.));
            p.rcs.precision = true;
            if mode == 2 {
                p.attitude = crate::flight::Attitude::Fixed(p.facing);
            }
            p.part_controls = vec![(
                s.root as u16,
                PartControl {
                    wheel_mode: mode,
                    ..Default::default()
                },
            )];
            let ec = s.net.resource("ElectricCharge").unwrap();
            s.net.tanks.push(crate::resources::Tank {
                part: s.root,
                resource: ec,
                stored: 10.,
                capacity: 10.,
            });
            let mut engine = s.propulsion(&p, Default::default(), 0.02);
            s.configure_actuators(&p, Default::default(), &mut engine);
            s.resolve_wheel_power(&mut p, &test_body(), &mut engine, 0.02);
            assert!(
                (engine.control_allocation.unwrap().torque_knm.y - expected).abs() < 1e-8,
                "mode={mode}"
            );
        }
    }

    #[test]
    fn wheel_power_is_delivered_at_each_mount_and_recovers_without_tick_lag() {
        let (mut s, mut p, other) = wheel_power_fixture();
        s.wheel_axes_knm[other] = DVec3::new(0.0, 2.0, 0.0);
        s.part_rot[other] = [0.0, 0.0, 0.0, 1.0];
        s.electric[other] = s.electric[s.root];
        let ec = s.net.resource("ElectricCharge").unwrap();
        s.net.tanks.push(crate::resources::Tank {
            part: other,
            resource: ec,
            stored: 10.0,
            capacity: 10.0,
        });
        let u = crate::Universe::with_bodies(
            &serde_json::from_str::<Vec<ose_data::CelestialBody>>(include_str!(
                "../../../assets/own/kerbol-system.json"
            ))
            .unwrap(),
        );
        let body = u.body_entity("Kerbin").unwrap();
        let body = u.world.get::<crate::bodies::Body>(body).unwrap().clone();
        s.sync(&mut p);
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.02);
        let allocation = engine.control_allocation.as_ref().unwrap();
        assert!((allocation.torque_knm.y - 1.2).abs() < 1e-9);
        let channels = engine.actuators.as_ref().unwrap();
        for (a, input) in channels.iter().zip(&allocation.inputs) {
            if a.part == s.root {
                assert_eq!(*input, 0.0);
            }
            if a.part == other {
                assert!((*input - 0.6).abs() < 1e-9);
            }
        }
        assert!((ec_stored(&s) - 9.928).abs() < 1e-9);
        // The dry wheel must also leave allocation room for a non-electric force channel.
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        engine.actuators = Some(vec![
            crate::actuators::Actuator {
                kind: crate::actuators::Kind::Other,
                part: s.root,
                torque_knm: DVec3::new(0.0, 2.0, 0.0),
                force_kn: DVec3::ZERO,
                offset_m: DVec3::ZERO,
                group: 0,
                axial: None,
            },
            crate::actuators::Actuator {
                kind: crate::actuators::Kind::Other,
                part: other,
                torque_knm: DVec3::new(0.0, 2.0, 0.0),
                force_kn: DVec3::new(2.0, 0.0, 0.0),
                offset_m: DVec3::ZERO,
                group: 1,
                axial: None,
            },
        ]);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.02);
        let allocation = engine.control_allocation.unwrap();
        assert_eq!(allocation.inputs[0], 0.0);
        assert!((allocation.inputs[1] - 1.0).abs() < 1e-9);
        assert!((allocation.torque_knm.y - 2.0).abs() < 1e-9);
        assert!(
            (ec_stored(&s) - 9.928).abs() < 1e-9,
            "force channel draws no wheel charge"
        );
        // A generator supplies an empty wheel in this tick even if the last readout was zero.
        s.rigid.remove_parts(&[other]);
        s.net.remove_parts(&[other]);
        s.net.tanks.push(crate::resources::Tank {
            part: s.root,
            resource: ec,
            stored: 0.0,
            capacity: 10.0,
        });
        s.electric[s.root].generator_output = 6.0;
        s.engine_thrust_kn[s.root] = 0.0;
        s.electric_services(&mut p, 0.0, 0.02);
        p.wheel_scale = 1.0;
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.02);
        assert!((engine.control_allocation.unwrap().torque_knm.y - 1.872).abs() < 1e-9);
        assert!((ec_stored(&s) - 0.00768).abs() < 1e-9);
    }

    #[test]
    fn wheel_charge_tracks_vector_torque_and_sas_braking_but_not_idle_spin() {
        let (mut s, mut p, _) = wheel_power_fixture();
        s.wheel_axes_knm[s.root] = DVec3::new(3.0, 4.0, 0.0);
        let ec = s.net.resource("ElectricCharge").unwrap();
        s.net.tanks.push(crate::resources::Tank {
            part: s.root,
            resource: ec,
            stored: 10.0,
            capacity: 10.0,
        });
        let u = crate::Universe::with_bodies(
            &serde_json::from_str::<Vec<ose_data::CelestialBody>>(include_str!(
                "../../../assets/own/kerbol-system.json"
            ))
            .unwrap(),
        );
        let body = u
            .world
            .get::<crate::bodies::Body>(u.body_entity("Kerbin").unwrap())
            .unwrap()
            .clone();
        s.sync(&mut p);
        p.rotation_input = DVec3::new(-0.6, 0.0, 0.8);
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.02);
        assert!(
            (engine.control_allocation.unwrap().torque_knm - DVec3::new(-1.08, 1.92, 0.0)).length()
                < 1e-9
        );
        assert!(
            (ec_stored(&s) - (10.0 - 3.0 * (1.08 + 1.92) * 0.02)).abs() < 1e-9,
            "manual axes independently scale their rated torques"
        );
        // A settled idle wheel has no charge demand merely because the hull is spinning.
        // Residual commanded torque during the response ramp still consumes charge.
        s.wheel_actuation_knm.fill(DVec3::ZERO);
        p.rotation_input = DVec3::ZERO;
        p.roll_rate = 0.1;
        let before = ec_stored(&s);
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.02);
        assert_eq!(ec_stored(&s), before, "free spin draws no wheel charge");
        p.attitude = crate::flight::Attitude::Fixed(p.facing);
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.02);
        assert_eq!(engine.control_allocation.unwrap().torque_knm.y, 0.0);
        p.roll_rad += 0.002;
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &body, &mut engine, 0.02);
        assert!(engine.control_allocation.unwrap().torque_knm.y < 0.0);
        assert!(ec_stored(&s) < before, "SAS braking draws charge");
    }

    #[test]
    fn wheel_axes_use_control_frame_and_obey_power_and_attachment() {
        let (mut s, mut p, pair) = propulsion_fixture();
        s.wheel_axes_knm.fill(DVec3::ZERO);
        s.gimbal_range_rad.fill(0.0);
        s.ctrl.fill((0.0, 0.0));
        s.wheel_axes_knm[pair[0]] = DVec3::new(2.0, 0.0, 0.0);
        let h = 0.5_f64.sqrt();
        s.part_rot[pair[0]] = [0.0, 0.0, h, h]; // part X -> craft Y (roll)
        p.wheel_scale = 0.25;
        p.spec.stages[0].wheel_torque_knm = 1000.0; // stale scalar must have no effect
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        let a = engine.actuators.as_ref().unwrap();
        let roll = crate::actuators::allocate(a, DVec3::new(0.0, 100.0, 0.0));
        assert_eq!(roll.torque_knm, DVec3::ZERO);
        assert!(
            (crate::actuators::allocate(a, DVec3::new(100.0, 0.0, 0.0)).torque_knm
                - DVec3::new(0.5, 0.0, 0.0))
            .length()
                < 1e-10
        );
        p.wheel_scale = 0.0;
        s.configure_actuators(&p, Default::default(), &mut engine);
        assert!(engine.actuators.as_ref().unwrap().is_empty());
        p.wheel_scale = 1.0;
        s.rigid.remove_parts(&[pair[0]]);
        s.configure_actuators(&p, Default::default(), &mut engine);
        assert!(engine.actuators.as_ref().unwrap().is_empty());
    }

    #[test]
    fn gimbal_limits_follow_delivered_thrust_including_the_final_partial_burn() {
        let (mut s, p, pair) = propulsion_fixture();
        s.wheel_axes_knm.fill(DVec3::ZERO);
        s.gimbal_range_rad.fill(0.0);
        s.ctrl.fill((0.0, 0.0));
        s.stage_engines[0] = vec![pair[0]];
        s.gimbal_range_rad[pair[0]] = 5.0_f64.to_radians();
        let solid = s.net.resource("SolidFuel").unwrap();
        for tank in &mut s.net.tanks {
            if tank.resource == solid {
                tank.stored = if tank.part == pair[0] {
                    0.005 / s.net.unit_mass_t[solid]
                } else {
                    0.0
                };
            }
        }
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        assert!((engine.thrust_kn - 0.25 * s.engine_thrust_kn[pair[0]]).abs() < 1e-8);
        s.configure_actuators(&p, Default::default(), &mut engine);
        let channels = engine.actuators.as_ref().unwrap();
        assert_eq!(channels.len(), 2);
        let side = engine.thrust_kn * 5.0_f64.to_radians().sin();
        for a in channels {
            assert!((a.force_kn.length() - side).abs() < 1e-10);
        }
        let mut dry = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut dry);
        assert!(
            dry.actuators.as_ref().unwrap().is_empty(),
            "dry engines cannot steer"
        );
    }

    #[test]
    fn mounted_engines_produce_balanced_and_off_axis_forces() {
        let (mut s, p, pair) = propulsion_fixture();
        // Only two equal masses contribute, so their midpoint is the analytical mass centre.
        s.net.dry_t.fill(0.0);
        for &i in &pair {
            s.net.dry_t[i] = 1.0;
            s.part_rot[i] = [0.0, 0.0, 0.0, 1.0];
            s.engine_isp[i] = s.engine_isp[pair[0]].clone();
        }
        let solid = s.net.resource("SolidFuel").unwrap();
        for t in &mut s.net.tanks {
            t.stored = if pair.contains(&t.part) && t.resource == solid {
                1.0 / s.net.unit_mass_t[solid]
            } else {
                0.0
            };
        }
        let centre = (s.rigid.rest_position(pair[0]) + s.rigid.rest_position(pair[1])) * 0.5;
        let balanced = s.propulsion(&p, Default::default(), 0.01);
        let thrust = 100.0 * ose_data::G0;
        assert!((balanced.mass.centre_m - centre).length() < 1e-10);
        assert!((balanced.force_kn - DVec3::new(0.0, 2.0 * thrust, 0.0)).length() < 1e-9);
        assert!(balanced.torque_knm.length() < 1e-9);
        // Turn one mounting 90 degrees about Z: +Y thrust becomes -X.
        let h = 0.5_f64.sqrt();
        s.part_rot[pair[0]] = [0.0, 0.0, h, h];
        let tilted = s.propulsion(&p, Default::default(), 0.01);
        let first = DVec3::new(-thrust, 0.0, 0.0);
        let second = DVec3::new(0.0, thrust, 0.0);
        let moment = (s.rigid.rest_position(pair[0]) - centre).cross(first)
            + (s.rigid.rest_position(pair[1]) - centre).cross(second);
        assert!((tilted.force_kn - first - second).length() < 1e-9);
        assert!((tilted.torque_knm - moment).length() < 1e-9);
        assert!(moment.length() > 1.0);
    }

    #[test]
    fn mounted_rotation_scale_cannot_change_forces_contact_bounds_or_inertia() {
        let (mut craft, defs, res) = test_capsule(false);
        let h = 0.5_f64.sqrt();
        for part in &mut craft.parts {
            part.local_rotation = ose_data::craft::Quat {
                x: 0.0,
                y: 0.0,
                z: h,
                w: h,
            };
        }
        let mut baseline = Structure::build(&craft, &defs, &res);
        for scale in [0.5, -3.0, 1.0000003] {
            let mut scaled = craft.clone();
            for part in &mut scaled.parts {
                part.local_rotation.z *= scale;
                part.local_rotation.w *= scale;
            }
            let mut actual = Structure::build(&scaled, &defs, &res);
            let expected_mass = baseline.mass_properties();
            let actual_mass = actual.mass_properties();
            assert!((actual_mass.centre_m - expected_mass.centre_m).length() < 1e-11);
            for (a, b) in [
                (actual_mass.inertia.x, expected_mass.inertia.x),
                (actual_mass.inertia.y, expected_mass.inertia.y),
                (actual_mass.inertia.z, expected_mass.inertia.z),
            ] {
                assert!((a - b).length() < 1e-10);
            }
            for i in 0..actual.rigid.len() {
                let (actual_centre, actual_half) = actual.part_box(i);
                let (expected_centre, expected_half) = baseline.part_box(i);
                assert!((actual_centre - expected_centre).length() < 1e-11);
                assert!((actual_half - expected_half).length() < 1e-11);
                let axes = actual.part_axes(i);
                assert!((axes[0] - DVec3::new(0.0, 1.0, 0.0)).length() < 1e-12);
                assert!((axes[1] - DVec3::new(-1.0, 0.0, 0.0)).length() < 1e-12);
                for (force, expected) in actual
                    .engine_forces(i, 17.0)
                    .iter()
                    .zip(baseline.engine_forces(i, 17.0))
                {
                    assert!((force.force_kn - expected.force_kn).length() < 1e-10);
                    assert!((force.offset_m - expected.offset_m).length() < 1e-11);
                }
            }
            let frame = basis(DVec3::new(0.0, 1.0, 0.0));
            let velocity = DVec3::new(30.0, 80.0, 10.0);
            let flow = |s: &mut Structure| {
                s.aerodynamics_local(
                    0,
                    Airflow {
                        frame,
                        velocity,
                        orbital_velocity: velocity,
                        angular_velocity: DVec3::new(0.1, -0.2, 0.3),
                        density: 1.2,
                        speed_of_sound: 340.0,
                    },
                )
            };
            let expected = flow(&mut baseline);
            let aero = flow(&mut actual);
            assert!((aero.drag_kn - expected.drag_kn).length() < 1e-10);
            assert!((aero.lift_kn - expected.lift_kn).length() < 1e-10);
            assert!((aero.torque_knm - expected.torque_knm).length() < 1e-9);
            let level = level_layout(&scaled).unwrap();
            let level_base = level_layout(&craft).unwrap();
            for (a, b) in level.parts.iter().zip(level_base.parts) {
                assert!((a.local_position - b.local_position).length() < 1e-11);
            }
        }
        let rotation = ose_data::craft::Quat {
            x: 0.0,
            y: 0.0,
            z: 2.0 * h,
            w: 2.0 * h,
        };
        let rotated = rotated(&craft, rotation);
        for (a, b) in rotated.parts.iter().zip(&craft.parts) {
            let p = b.local_position;
            assert!((a.local_position - DVec3::new(-p.y, p.x, p.z)).length() < 1e-11);
        }
    }

    #[test]
    fn mass_offsets_shift_wet_centres_and_inertia_without_moving_geometry() {
        let (mut craft, mut defs, res) = test_capsule(false);
        craft.parts[0].local_position = DVec3::ZERO;
        craft.parts[1].local_position = DVec3::new(0.0, 3.0, 0.0);
        let h = 0.5_f64.sqrt();
        craft.parts[0].local_rotation = ose_data::craft::Quat {
            x: 0.0,
            y: 0.0,
            z: h,
            w: h,
        };
        craft.parts[1].local_rotation = ose_data::craft::Quat {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        };
        for (i, part) in craft.parts.iter_mut().enumerate() {
            part.resources.clear();
            let def = defs.iter_mut().find(|d| d.id == part.part_id).unwrap();
            def.flight_geometry = Default::default();
            def.mass_t = if i == 0 { 2.0 } else { 1.0 };
            def.mass_offset_m = if i == 0 {
                DVec3::new(1.0, 0.0, 0.0)
            } else {
                DVec3::new(0.0, 0.5, 0.0)
            };
            def.resource_containers.clear();
            def.bounds = Some(ose_data::PartBounds {
                center_m: DVec3::ZERO,
                size_m: DVec3::new(1.0, 1.0, 1.0),
            });
        }
        let mut s = Structure::build(&craft, &defs, &res);
        let dry = s.mass_properties();
        let c = 5.5 / 3.0;
        let moment = 0.5 + 2.0 * (1.0_f64 - c).powi(2) + (3.5_f64 - c).powi(2);
        assert!((dry.centre_m - DVec3::new(0.0, c, 0.0)).length() < 1e-12);
        assert!((dry.inertia.x.x - moment).abs() < 1e-12);
        assert!((dry.inertia.y.y - 0.5).abs() < 1e-12);
        let fuel = s.net.resource("SolidFuel").unwrap();
        s.net.tanks.push(crate::resources::Tank {
            part: 1,
            resource: fuel,
            stored: 1.0 / s.net.unit_mass_t[fuel],
            capacity: 1.0 / s.net.unit_mass_t[fuel],
        });
        s.sync_structural_mass();
        let wet = s.mass_properties();
        assert!((wet.mass_t - 4.0).abs() < 1e-12);
        assert!((wet.centre_m - DVec3::new(0.0, 2.25, 0.0)).length() < 1e-12);
        assert!((s.rigid.rest_centre() - wet.centre_m).length() < 1e-12);
        assert_eq!(s.rigid.rest_position(0), DVec3::ZERO);
        assert_eq!(s.part_box(0).0, DVec3::ZERO);
        s.rigid.remove_parts(&[1]);
        s.net.remove_parts(&[1]);
        let remaining = s.mass_properties();
        assert!((remaining.centre_m - DVec3::new(0.0, 1.0, 0.0)).length() < 1e-12);
        assert!((remaining.inertia.x.x - 1.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn fuel_drain_and_detachment_update_mass_centre_and_inertia() {
        let (mut s, mut p, pair) = propulsion_fixture();
        let before = s.mass_properties();
        let burn = s.propulsion(&p, Default::default(), 0.1);
        let after = s.mass_properties();
        let expected = (before.centre_m * before.mass_t
            - s.rigid.rest_mass_position(pair[0]) * 0.1
            - s.rigid.rest_mass_position(pair[1]) * 0.05)
            * (1.0 / after.mass_t);
        assert!((after.mass_t - before.mass_t + burn.burned_t).abs() < 1e-9);
        assert!((after.centre_m - expected).length() < 1e-9);
        assert!(after.inertia.x.x < before.inertia.x.x);
        s.sync(&mut p);
        for i in 0..s.rigid.len() {
            if s.rigid.present[i] {
                assert!((s.rigid.masses_t[i] - s.part_masses()[i].max(0.001)).abs() < 1e-9);
            }
        }
        // This synthetic fixture includes massless parts, for which Rapier retains a 1 kg floor.
        let rigid_total: f64 = (0..s.rigid.len())
            .filter(|&i| s.rigid.present[i])
            .map(|i| s.part_masses()[i].max(0.001))
            .sum();
        let rigid_centre = (0..s.rigid.len())
            .filter(|&i| s.rigid.present[i])
            .fold(DVec3::ZERO, |c, i| {
                c + s.rigid.rest_mass_position(i) * s.part_masses()[i].max(0.001)
            })
            * (1.0 / rigid_total);
        assert!((s.rigid.rest_centre() - rigid_centre).length() < 1e-9);
        let removed_mass = s.net.mass_of(&[pair[0]]);
        s.rigid.remove_parts(&[pair[0]]);
        s.net.remove_parts(&[pair[0]]);
        let detached = s.mass_properties();
        let expected = (after.centre_m * after.mass_t
            - s.rigid.rest_mass_position(pair[0]) * removed_mass)
            * (1.0 / detached.mass_t);
        assert!((detached.centre_m - expected).length() < 1e-9);
        assert!((detached.mass_t - after.mass_t + removed_mass).abs() < 1e-9);
    }

    fn assert_no_engine_impulse(out: crate::flight::Propulsion) {
        assert_eq!(
            out,
            crate::flight::Propulsion {
                mass: out.mass,
                ..Default::default()
            }
        );
    }

    #[test]
    fn authored_nozzles_preserve_weighted_directions_and_individual_application_points() {
        let (mut s, p, pair) = propulsion_fixture();
        let i = pair[0];
        s.stage_engines[0] = vec![i];
        s.engine_nozzles[i] = vec![
            ose_data::ThrustTransform {
                position_m: DVec3::new(1.0, -2.0, 0.0),
                direction: DVec3::new(0.6, 0.8, 0.0),
                weight: 0.25,
            },
            ose_data::ThrustTransform {
                position_m: DVec3::new(-1.0, -2.0, 0.0),
                direction: DVec3::new(-0.6, 0.8, 0.0),
                weight: 0.75,
            },
        ];
        let h = 0.5_f64.sqrt();
        s.part_rot[i] = [0.0, h, 0.0, h]; // Unity +X becomes -Z; handedness then makes it craft +Z.
        let out = s.propulsion(&p, Default::default(), 0.02);
        let thrust = 100.0 * ose_data::G0;
        let expected_force = DVec3::new(0.0, 0.8, -0.3) * thrust;
        let r = s.rigid.rest_position(i) - out.mass.centre_m;
        let expected_torque = (r + DVec3::new(0.0, -2.0, 1.0))
            .cross(DVec3::new(0.0, 0.8, 0.6) * (thrust * 0.25))
            + (r + DVec3::new(0.0, -2.0, -1.0)).cross(DVec3::new(0.0, 0.8, -0.6) * (thrust * 0.75));
        assert!((out.force_kn - expected_force).length() < 1e-9);
        assert!((out.torque_knm - expected_torque).length() < 1e-8);
        assert!(
            (out.thrust_kn - thrust).abs() < 1e-9,
            "rated scalar remains sum of nozzle magnitudes"
        );
        assert!(
            (out.burned_t - 0.02).abs() < 1e-9,
            "cant does not alter fuel demand"
        );
        let points = s.engine_forces(i, thrust);
        assert_eq!(points.len(), 2);
        assert!((points[0].offset_m - DVec3::new(0.0, -2.0, 1.0)).length() < 1e-9);
    }

    #[test]
    fn committed_nozzle_catalog_covers_every_engine_mode_and_authored_cant() {
        let (_, defs, _) = assets();
        let mut count = 0;
        let mut points = 0;
        for part in &defs {
            for mode in &part.engines {
                assert!(
                    !mode.thrust_transforms.is_empty(),
                    "{} {}",
                    part.id,
                    mode.id
                );
                let sum: f64 = mode.thrust_transforms.iter().map(|p| p.weight).sum();
                assert!((sum - 1.0).abs() < 1e-6);
                for p in &mode.thrust_transforms {
                    assert!((p.direction.length() - 1.0).abs() < 1e-9);
                }
                count += 1;
                points += mode.thrust_transforms.len();
            }
        }
        assert_eq!((count, points), (41, 63));
        let twitch = defs
            .iter()
            .find(|p| p.id == "engine_0v_methalox_twitch")
            .unwrap();
        assert!(
            (twitch.engines[0].thrust_transforms[0].direction.x - 0.08808842447530461).abs()
                < 1e-12
        );
        let cornet = defs
            .iter()
            .find(|p| p.id == "engine_1v_methalox_cornet")
            .unwrap();
        assert!(
            (cornet.engines[0].thrust_transforms[0].position_m.y + 1.0079088807106014).abs()
                < 1e-12
        );
    }

    #[test]
    fn per_engine_propulsion_uses_individual_isp_and_the_entire_pressure_curve() {
        let (mut s, p, pair) = propulsion_fixture();
        s.engine_isp[pair[0]] = Some(ose_data::Curve {
            keys: [(0.0, 100.0), (1.0, 80.0), (5.0, 20.0)]
                .into_iter()
                .map(|(t, v)| ose_data::CurveKey {
                    t,
                    v,
                    in_tangent: 0.0,
                    out_tangent: 0.0,
                })
                .collect(),
        });
        let before: Vec<_> = pair.iter().map(|&i| s.net.mass_of(&[i])).collect();
        let env = crate::flight::EngineEnvironment {
            pressure_atm: 5.0,
            ..Default::default()
        };
        let out = s.propulsion(&p, env, 0.1);
        // Pressure reduces the first engine's thrust, not its fuel flow. The second keeps its Isp.
        assert!((out.thrust_kn - 120.0 * ose_data::G0).abs() < 1e-9);
        assert!((out.burned_t - 0.15).abs() < 1e-9);
        assert!((before[0] - s.net.mass_of(&[pair[0]]) - 0.1).abs() < 1e-9);
        assert!((before[1] - s.net.mass_of(&[pair[1]]) - 0.05).abs() < 1e-9);
        // Mid-key interpolation is Hermite, not a clamped vacuum/sea-level straight line.
        let mid = s.engine_demands(
            0,
            1.0,
            crate::flight::EngineEnvironment {
                pressure_atm: 3.0,
                ..Default::default()
            },
        );
        assert!((mid[0].thrust_kn - 50.0 * ose_data::G0).abs() < 1e-9);
    }

    #[test]
    fn resolved_structural_thrust_delivers_the_exact_single_body_impulse() {
        let (mut craft, mut defs, res) = test_capsule(false);
        craft.parts.truncate(1);
        craft.parts[0].resources.clear();
        craft.parts[0].parent = None;
        craft.parts[0].local_position = DVec3::ZERO;
        craft.parts[0].local_rotation = ose_data::craft::Quat {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        };
        craft.stages = vec![vec![0]];
        let engine = defs
            .iter()
            .flat_map(|d| &d.engines)
            .find(|e| e.propellant_mixture == "SolidFuel")
            .unwrap()
            .clone();
        let def = defs
            .iter_mut()
            .find(|d| d.id == craft.parts[0].part_id)
            .unwrap();
        def.mass_t = 2.0;
        def.mass_offset_m = DVec3::ZERO;
        def.resource_containers.clear();
        def.engines = vec![engine];
        let mut s = Structure::build(&craft, &defs, &res);
        s.stage_engines = vec![vec![0]];
        s.engine_thrust_kn[0] = 100.0 * ose_data::G0;
        s.engine_throttle_locked[0] = false;
        s.engine_nozzles[0].clear();
        s.engine_isp[0] = Some(ose_data::Curve {
            keys: vec![ose_data::CurveKey {
                t: 0.0,
                v: 100.0,
                in_tangent: 0.0,
                out_tangent: 0.0,
            }],
        });
        let solid = s.net.resource("SolidFuel").unwrap();
        s.net.tanks = vec![crate::resources::Tank {
            part: 0,
            resource: solid,
            stored: 0.025 / s.net.unit_mass_t[solid],
            capacity: 0.1 / s.net.unit_mass_t[solid],
        }];
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        p.throttle = 1.0;
        p.ignited = true;
        s.sync(&mut p);
        let engine = s.propulsion(&p, Default::default(), 0.1);
        assert!((engine.burned_t - 0.025).abs() < 1e-12);
        let pieces = s.apply(
            &p,
            &StepOutcome {
                thrust_kn: engine.thrust_kn,
                ..Default::default()
            },
            0.1,
        );
        assert!(pieces.is_empty());
        let expected = DVec3::new(0.0, 0.025 * 100.0 * ose_data::G0 / 2.0, 0.0);
        assert!((s.rigid.centre_of(&[0]).1 - expected).length() < 1e-10);
        let idle = s.propulsion(&p, Default::default(), 0.1);
        assert_no_engine_impulse(idle);
        s.apply(
            &p,
            &StepOutcome {
                angvel: DVec3::new(0.1, 0.0, 0.0),
                ..Default::default()
            },
            0.1,
        );
        assert_eq!(s.engine_load_kn[0], 0.0);
    }

    #[test]
    fn propulsion_limits_the_last_impulse_to_the_fuel_delivered() {
        let (mut s, p, pair) = propulsion_fixture();
        let solid = s.net.resource("SolidFuel").unwrap();
        for tank in &mut s.net.tanks {
            if pair.contains(&tank.part) && tank.resource == solid {
                tank.stored =
                    if tank.part == pair[0] { 0.025 } else { 0.0 } / s.net.unit_mass_t[solid];
            }
        }
        let out = s.propulsion(&p, Default::default(), 0.1);
        assert!((out.burned_t - 0.025).abs() < 1e-9);
        assert!((out.thrust_kn * 0.1 - 0.025 * 100.0 * ose_data::G0).abs() < 1e-9);
        assert!(s.fed_engines(0).is_empty());
        // Structural loading retains this final impulse even though the tank is now empty.
        s.apply(
            &p,
            &StepOutcome {
                thrust_kn: out.thrust_kn,
                ..Default::default()
            },
            0.1,
        );
        assert!((s.engine_load_kn[pair[0]] - out.thrust_kn).abs() < 1e-9);
        assert_eq!(s.engine_load_kn[pair[1]], 0.0);
        let coast = s.propulsion(&p, Default::default(), 0.1);
        assert_no_engine_impulse(coast);
        // Keep structural stepping active with rotation: exhausted engines still cannot leave a tail.
        s.apply(
            &p,
            &StepOutcome {
                angvel: DVec3::new(0.1, 0.0, 0.0),
                ..Default::default()
            },
            0.1,
        );
        assert_eq!(s.engine_load_kn[pair[0]], 0.0);
        assert_eq!(s.engine_load_kn[pair[1]], 0.0);
    }

    #[test]
    fn mixed_jet_and_rocket_propulsion_does_not_apply_air_limits_to_the_rocket() {
        let (mut s, p, pair) = propulsion_fixture();
        s.engine_jet[pair[0]] = Some(crate::flight::Jet {
            vel_curve: None,
            atm_curve: None,
            flow_mult_cap: None,
            flow_mult_cap_sharpness: 2.0,
        });
        s.intake_area_m2[s.root] = 1.0;
        let vacuum = s.engine_demands(0, 1.0, Default::default());
        assert_eq!(vacuum.len(), 1);
        assert_eq!(vacuum[0].part, pair[1]);
        let air = crate::flight::EngineEnvironment {
            density: 1.2,
            oxygen: true,
            ..Default::default()
        };
        assert_eq!(s.engine_demands(0, 1.0, air).len(), 2);
        let before = s.net.mass_of(&[pair[0]]);
        let out = s.propulsion(&p, Default::default(), 0.1);
        assert!((out.thrust_kn - 100.0 * ose_data::G0).abs() < 1e-9);
        assert!((out.burned_t - 0.05).abs() < 1e-9);
        assert_eq!(
            s.net.mass_of(&[pair[0]]),
            before,
            "unlit jet consumes no fuel"
        );
    }

    #[test]
    fn propulsion_respects_ignition_throttle_locked_engines_and_detachment() {
        let (mut s, mut p, pair) = propulsion_fixture();
        p.ignited = false;
        assert_no_engine_impulse(s.propulsion(&p, Default::default(), 0.1));
        p.ignited = true;
        p.throttle = 0.0;
        assert_no_engine_impulse(s.propulsion(&p, Default::default(), 0.1));
        s.engine_throttle_locked[pair[0]] = true;
        let out = s.propulsion(&p, Default::default(), 0.1);
        assert!((out.thrust_kn - 100.0 * ose_data::G0).abs() < 1e-9);
        s.rigid.remove_parts(&[pair[0]]);
        assert_no_engine_impulse(s.propulsion(&p, Default::default(), 0.1));
    }

    #[test]
    fn universe_applies_only_the_fuel_limited_impulse_and_does_not_drain_twice() {
        let (mut st, mut p, pair) = propulsion_fixture();
        // A nondegenerate orbital state: the conic representation needs angular momentum.
        p.v = DVec3::new(0.0, 100.0, 0.0);
        let fuel = 0.005; // One quarter of the first engine's 0.02 s request.
        let solid = st.net.resource("SolidFuel").unwrap();
        for tank in &mut st.net.tanks {
            if pair.contains(&tank.part) && tank.resource == solid {
                tank.stored =
                    if tank.part == pair[0] { fuel } else { 0.0 } / st.net.unit_mass_t[solid];
            }
        }
        st.sync(&mut p);
        let mass = p.mass_t;
        let bodies: Vec<ose_data::CelestialBody> =
            serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
        let mut u = crate::Universe::with_bodies(&bodies);
        let body = u.body_entity("Kerbin").unwrap();
        let mu = u.world.get::<crate::bodies::Body>(body).unwrap().mu;
        let radius = p.r.length();
        let vessel = u.spawn_vessel("Fuel-limited impulse", body, p.r, p.v);
        u.set_powered(vessel, p);
        u.set_structure(vessel, st);
        u.set_crew(vessel, vec![]);
        u.step();
        let after = u.powered(vessel).unwrap();
        let dt = 1.0 / crate::TICKS_PER_SECOND as f64;
        let impulse = fuel * 100.0 * ose_data::G0;
        let expected_v = impulse / mass - mu / (radius * radius) * dt;
        assert!(
            (after.v.x - expected_v).abs() < 1e-8,
            "{} vs {expected_v}",
            after.v.x
        );
        assert!((after.mass_t - (mass - fuel)).abs() < 1e-9);
        assert!((after.mass_t - u.structure(vessel).unwrap().flight_mass_t()).abs() < 1e-9);
        u.step();
        assert!((u.powered(vessel).unwrap().mass_t - (mass - fuel)).abs() < 1e-9);
    }

    #[test]
    fn propulsion_impulse_and_fuel_are_invariant_when_splitting_a_step() {
        let (mut whole, p, pair) = propulsion_fixture();
        let (mut split, _, _) = propulsion_fixture();
        for s in [&mut whole, &mut split] {
            let solid = s.net.resource("SolidFuel").unwrap();
            for t in &mut s.net.tanks {
                if pair.contains(&t.part) && t.resource == solid {
                    t.stored = 0.015 / s.net.unit_mass_t[solid];
                }
            }
        }
        let one = whole.propulsion(&p, Default::default(), 0.08);
        let mut impulse = 0.0;
        let mut burned = 0.0;
        for _ in 0..4 {
            let step = split.propulsion(&p, Default::default(), 0.02);
            impulse += step.thrust_kn * 0.02;
            burned += step.burned_t;
        }
        assert!((impulse - one.thrust_kn * 0.08).abs() < 1e-9);
        assert!((burned - one.burned_t).abs() < 1e-9);
    }

    #[test]
    fn throttle_cut_keeps_solid_thrust_without_burning_liquid_fuel() {
        let (crafts, defs, res) = assets();
        let craft = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut s = Structure::build(craft, &defs, &res);
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        p.throttle = 1.0;
        s.sync(&mut p);
        let full = p.thrust_kn(0.0);
        p.throttle = 0.0;
        let cut = p.thrust_kn(0.0);
        assert!(
            cut > 0.0 && cut < full,
            "only the boosters should keep pushing"
        );
        let before = s.resource_totals();
        s.propulsion(&p, crate::flight::EngineEnvironment::default(), 0.02);
        s.sync(&mut p);
        let after = s.resource_totals();
        assert!(before
            .iter()
            .zip(&after)
            .any(|(a, b)| a.0 == "SolidFuel" && b.1 < a.1));
        for (a, b) in before.iter().zip(&after) {
            if a.0 == "Methane" || a.0 == "Oxidizer" {
                assert_eq!(a.1, b.1);
            }
        }
        let solid = s.net.resource("SolidFuel").unwrap();
        for tank in s.net.tanks.iter_mut().filter(|t| t.resource == solid) {
            tank.stored = 0.0;
        }
        s.sync(&mut p);
        assert_eq!(
            p.thrust_kn(0.0),
            0.0,
            "burned-out boosters produce no thrust"
        );
        assert!(s.firing_engines(p.stage, p.throttle).is_empty());
        p.throttle = 1.0;
        assert!(
            p.thrust_kn(0.0) > 0.0,
            "the liquid engine can still restart"
        );
    }

    #[test]
    fn effect_engines_require_fuel_and_attachment() {
        let (crafts, defs, res) = assets();
        let craft = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut s = Structure::build(craft, &defs, &res);
        let engines = s.fed_engines(0);
        assert!(!engines.is_empty());
        s.rigid.remove_parts(&[engines[0]]);
        assert!(!s.fed_engines(0).contains(&engines[0]));
        for tank in &mut s.net.tanks {
            tank.stored = 0.0;
        }
        assert!(s.fed_engines(0).is_empty());
    }

    fn alternator_fixture(fuel_t: f64) -> (Structure, Powered, usize) {
        let (mut s, mut p, pair) = propulsion_fixture();
        let engine = pair[0];
        s.stage_engines[0] = vec![engine];
        s.electric.fill(Default::default());
        s.converter_defs.fill(None);
        s.crew.fill(0);
        s.crew[s.root] = 1;
        s.wheel_axes_knm.fill(DVec3::ZERO);
        s.gimbal_range_rad.fill(0.0);
        s.ctrl.fill((0.0, 0.0));
        s.rcs_defs.fill(None);
        s.electric[engine].generator_output = 12.0;
        let solid = s.net.resource("SolidFuel").unwrap();
        let ec = s.net.resource("ElectricCharge").unwrap();
        s.net.flow_mode[ec] = ose_data::FlowMode::AllVessel;
        s.net.tanks = vec![
            crate::resources::Tank {
                part: engine,
                resource: solid,
                stored: fuel_t / s.net.unit_mass_t[solid],
                capacity: 10.0 / s.net.unit_mass_t[solid],
            },
            crate::resources::Tank {
                part: s.root,
                resource: ec,
                stored: 0.0,
                capacity: 10.0,
            },
        ];
        p.v = DVec3::new(0.0, 100.0, 0.0);
        p.attitude = crate::flight::Attitude::Free;
        p.rotation_input = DVec3::ZERO;
        s.sync(&mut p);
        (s, p, engine)
    }

    #[test]
    fn alternator_charge_and_impulse_share_the_same_final_partial_fuel() {
        let dt = 1.0 / crate::TICKS_PER_SECOND as f64;
        for fraction in [0.0, 0.25, 1.0] {
            let fuel = dt * fraction; // Synthetic engine requests exactly 1 t/s.
            let (s, p, _) = alternator_fixture(fuel);
            let mass = p.mass_t;
            let radius = p.r.length();
            let bodies = serde_json::from_str::<Vec<ose_data::CelestialBody>>(include_str!(
                "../../../assets/own/kerbol-system.json"
            ))
            .unwrap();
            let mut u = crate::Universe::with_bodies(&bodies);
            let body = u.body_entity("Kerbin").unwrap();
            let mu = u.world.get::<crate::bodies::Body>(body).unwrap().mu;
            let e = u.spawn_vessel("Fuel-limited alternator", body, p.r, p.v);
            u.set_powered(e, p);
            u.set_structure(e, s);
            u.set_crew(e, vec![]);
            u.step();
            let p = u.powered(e).unwrap();
            let expected_v = fuel * 100.0 * ose_data::G0 / mass - mu / radius.powi(2) * dt;
            assert!((p.v.x - expected_v).abs() < 1e-8);
            assert!((p.mass_t - (mass - fuel)).abs() < 1e-9);
            assert!((p.mass_t - u.structure(e).unwrap().flight_mass_t()).abs() < 1e-9);
            assert!((ec_stored(u.structure(e).unwrap()) - 12.0 * dt * fraction).abs() < 1e-9);
            u.step();
            assert!((ec_stored(u.structure(e).unwrap()) - 12.0 * dt * fraction).abs() < 1e-9);
        }
    }

    #[test]
    fn alternators_follow_pressure_throttle_air_and_engine_lifecycle() {
        for (throttle, locked, pressure, isp, expected) in [
            (0.5, false, 0.0, 100.0, 0.6),
            (0.0, true, 0.0, 100.0, 1.2),
            (1.0, false, 5.0, 20.0, 0.24),
        ] {
            let (mut s, mut p, engine) = alternator_fixture(1.0);
            p.throttle = throttle;
            s.engine_throttle_locked[engine] = locked;
            s.engine_isp[engine]
                .as_mut()
                .unwrap()
                .keys
                .push(ose_data::CurveKey {
                    t: 5.0,
                    v: isp,
                    in_tangent: 0.0,
                    out_tangent: 0.0,
                });
            let out = s.powered_services(
                &mut p,
                0.0,
                crate::flight::EngineEnvironment {
                    pressure_atm: pressure,
                    ..Default::default()
                },
                0.1,
            );
            assert!((ec_stored(&s) - expected).abs() < 1e-9);
            assert!(
                (ec_stored(&s) - 12.0 * out.thrust_kn / (100.0 * ose_data::G0) * 0.1).abs() < 1e-9
            );
        }
        // No actual output means no alternator charge, even with fuel and a stale running readout.
        for case in 0..6 {
            let (mut s, mut p, engine) = alternator_fixture(1.0);
            match case {
                0 => p.ignited = false,
                1 => p.crashed = true,
                2 => p.throttle = 0.0,
                3 => s.rigid.remove_parts(&[engine]),
                4 => s.stage_engines[0].clear(),
                _ => {
                    s.engine_jet[engine] = Some(crate::flight::Jet {
                        vel_curve: None,
                        atm_curve: None,
                        flow_mult_cap: None,
                        flow_mult_cap_sharpness: 2.0,
                    });
                    s.intake_area_m2[s.root] = 1.0;
                }
            }
            let out = s.powered_services(&mut p, 0.0, Default::default(), 0.1);
            assert_no_engine_impulse(out);
            assert_eq!(ec_stored(&s), 0.0, "case {case}");
        }
    }

    #[test]
    fn alternator_power_reaches_controls_and_wheels_in_the_current_tick() {
        let (mut s, mut p, _) = alternator_fixture(0.025);
        s.crew.fill(0);
        s.electric[s.root].command_use = 1.0;
        s.electric[s.root].wheel_use_per_knm = 1.0;
        s.wheel_axes_knm[s.root] = DVec3::new(0.0, 2.0, 0.0);
        s.part_rot[s.root] = [0.0, 0.0, 0.0, 1.0];
        p.rotation_input = DVec3::new(0.0, 0.0, 1.0);
        p.wheel_scale = 0.0;
        p.controlled = false; // Stale readout must not delay recovery.
        let bodies = serde_json::from_str::<Vec<ose_data::CelestialBody>>(include_str!(
            "../../../assets/own/kerbol-system.json"
        ))
        .unwrap();
        let u = crate::Universe::with_bodies(&bodies);
        let body = u
            .world
            .get::<crate::bodies::Body>(u.body_entity("Kerbin").unwrap())
            .unwrap();
        let mut out = s.powered_services(&mut p, 0.0, Default::default(), 0.1);
        assert!(p.controlled);
        assert!((ec_stored(&s) - 0.2).abs() < 1e-9); // 0.3 generated, 0.1 for the core.
        p.wheel_scale = 1.0;
        s.configure_actuators(&p, Default::default(), &mut out);
        s.resolve_wheel_power(&mut p, body, &mut out, 0.1);
        assert!((out.control_allocation.unwrap().torque_knm.y - 2.0).abs() < 1e-9);
        assert!(ec_stored(&s) < 1e-9);
        assert!((out.burned_t - 0.025).abs() < 1e-9);
    }

    #[test]
    fn isolated_unpowered_control_discards_trial_fuel_and_alternator_charge() {
        let (mut s, mut p, engine) = alternator_fixture(1.0);
        s.crew.fill(0);
        s.electric[s.root].command_use = 1.0;
        let ec = s.net.resource("ElectricCharge").unwrap();
        s.net.flow_mode[ec] = ose_data::FlowMode::NoFlow;
        // The engine can fill its own tank but cannot power the isolated command core.
        s.net.tanks.push(crate::resources::Tank {
            part: engine,
            resource: ec,
            stored: 0.0,
            capacity: 10.0,
        });
        let before = s.net.tanks.clone();
        let out = s.powered_services(&mut p, 0.0, Default::default(), 0.1);
        assert_no_engine_impulse(out);
        assert!(!p.controlled);
        assert_eq!(p.throttle, 0.0);
        assert_eq!(s.net.tanks, before);
        assert_eq!(s.resolved_engine_thrust.as_ref().unwrap()[engine], 0.0);
    }

    #[test]
    fn rails_services_do_not_reuse_an_old_burn_but_standalone_generators_still_run() {
        let (mut s, mut p, _) = alternator_fixture(1.0);
        s.powered_services(&mut p, 0.0, Default::default(), 0.1);
        let before = ec_stored(&s);
        let fuel = s.net.mass_t();
        // Deliberately leave ignition/throttle and the previous thrust snapshot set.
        s.electric_services(&mut p, 0.0, 10.0);
        assert_eq!(ec_stored(&s), before);
        assert_eq!(s.net.mass_t(), fuel);
        s.electric[s.root].generator_output = 0.2;
        s.electric_services(&mut p, 0.0, 10.0);
        assert!((ec_stored(&s) - before - 2.0).abs() < 1e-9);
    }

    #[test]
    fn alternator_fuel_impulse_and_charge_are_invariant_under_timestep_subdivision() {
        let mut totals = Vec::new();
        for steps in [1, 4, 20] {
            let (mut s, mut p, _) = alternator_fixture(0.025);
            let mut impulse = 0.0;
            let mut burned = 0.0;
            let dt = 0.1 / steps as f64;
            for _ in 0..steps {
                let out = s.powered_services(&mut p, 0.0, Default::default(), dt);
                impulse += out.thrust_kn * dt;
                burned += out.burned_t;
            }
            assert!((burned - 0.025).abs() < 1e-9);
            assert!((impulse - 0.025 * 100.0 * ose_data::G0).abs() < 1e-9);
            assert!((ec_stored(&s) - 0.3).abs() < 1e-9);
            totals.push((impulse, burned, ec_stored(&s)));
        }
        for pair in totals.windows(2) {
            assert!((pair[0].0 - pair[1].0).abs() < 1e-9);
        }
    }

    #[test]
    fn converter_fuel_is_reserved_once_before_alternator_output_is_resolved() {
        let (mut s, mut p, engine) = alternator_fixture(0.075);
        let solid = s.net.resource("SolidFuel").unwrap();
        s.converter_defs[engine] = Some(ose_data::Converter {
            formula: "Analytical generator sharing engine fuel".into(),
            inputs: vec![("SolidFuel".into(), 0.5 / s.net.unit_mass_t[solid])],
            outputs: vec![("ElectricCharge".into(), 1.0)],
            conversion_rate: 1.0,
            harvests: false,
        });
        s.converter_on[engine] = true;
        s.crew.fill(0);
        s.electric[s.root].command_use = 0.5;
        let mass = s.flight_mass_t();
        let net_mass = s.net.mass_t();
        let out = s.powered_services(&mut p, 0.0, Default::default(), 0.1);
        assert!(p.controlled);
        // The converter uses 0.05 t and makes 0.1 EC; the final 0.025 t burn makes 0.3 EC.
        assert!((s.converter_running[engine] - 1.0).abs() < 1e-9);
        assert!((out.burned_t - 0.025).abs() < 1e-9);
        assert!((out.mass.mass_t - (mass - 0.05)).abs() < 1e-9);
        assert!((s.net.mass_t() - (net_mass - 0.075)).abs() < 1e-9);
        assert!((ec_stored(&s) - 0.35).abs() < 1e-9); // One 0.05 EC core request.
        let coast = s.powered_services(&mut p, 0.0, Default::default(), 0.1);
        assert_no_engine_impulse(coast);
        assert!((ec_stored(&s) - 0.30).abs() < 1e-9);
    }

    #[test]
    fn a_probe_without_charge_loses_control_and_the_sun_brings_it_back() {
        let (crafts, defs, res) = assets();
        // a probe core, a battery and a reaction wheel, no panels
        let drone = crafts.iter().find(|c| c.name == "Stock03_Drone").unwrap();
        let mut s = Structure::build(drone, &defs, &res);
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        let start = ec_stored(&s);
        assert!(start > 0.0);
        // turning hard in the dark
        let mut steps = 0;
        while p.controlled && steps < 1_000_000 {
            s.electric(&mut p, 0.0, 1.0, 1.0);
            steps += 1;
        }
        assert!(!p.controlled, "battery never ran out");
        assert_eq!(p.wheel_scale, 0.0);
        assert_eq!(p.throttle, 0.0);
        assert!(ec_stored(&s) < 1e-9);
        // the drone has no panels: sunlight changes nothing
        s.electric(&mut p, 1.0, 0.0, 10.0);
        assert!(!p.controlled);
    }

    #[test]
    fn kerbal_k1_panels_charge_its_batteries_in_sunlight_only() {
        let (crafts, defs, res) = assets();
        let k1 = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut s = Structure::build(k1, &defs, &res);
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        let ec = s.net.resource("ElectricCharge").unwrap();
        for t in s.net.tanks.iter_mut().filter(|t| t.resource == ec) {
            t.stored *= 0.5;
        }
        let half = ec_stored(&s);
        s.electric(&mut p, 0.0, 0.0, 10.0);
        assert!(ec_stored(&s) <= half, "no sun, no charge");
        s.electric(&mut p, 1.0, 0.0, 10.0);
        let gained = ec_stored(&s) - half;
        // on rails the original credits every panel in full: eight fixed 0.15/s panels, 1.2 per second
        assert!((gained - 12.0).abs() < 0.5, "gained {gained}");
        assert!(p.controlled, "a crewed pod always has control");
        // flown, each fixed panel gives what its face catches: square to one of them, the ones round the
        // tank facing away give nothing and those edge-on little
        let panels: Vec<usize> = (0..s.rigid.len())
            .filter(|&i| s.electric[i].solar_output > 0.0)
            .collect();
        let face = aero::rotate(s.part_rot[panels[0]], DVec3::new(1.0, 0.0, 0.0));
        s.sun_local = Some(face);
        for t in s.net.tanks.iter_mut().filter(|t| t.resource == ec) {
            t.stored *= 0.5;
        }
        let before = ec_stored(&s);
        s.electric(&mut p, 1.0, 0.0, 10.0);
        let lit = ec_stored(&s) - before;
        assert!(lit > 1.4 && lit < 11.0, "one face to the sun: {lit}");
        s.sun_local = Some(-face);
        let before = ec_stored(&s);
        s.electric(&mut p, 1.0, 0.0, 10.0);
        assert!(ec_stored(&s) - before < lit, "the other side lit instead");
    }

    #[test]
    fn a_gust_bends_the_boosters_and_they_ring_down() {
        let (crafts, defs, res) = assets();
        let k1 = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut s = Structure::build(k1, &defs, &res);
        s.rigid.set_enhanced_joints(false);
        let p = flying(DVec3::new(1.0, 0.0, 0.0));
        // a sudden gust across the stack (engine thrust ramps in, so it would not ring the joints)
        let out = StepOutcome {
            drag_kn: DVec3::new(0.0, 0.0, -2_000.0),
            ..Default::default()
        };
        let booster = |s: &Structure| {
            s.rigid
                .links
                .iter()
                .find(|l| l.child == 21)
                .map(|l| l.bend.length())
                .unwrap()
        };
        let mut peak: f64 = 0.0;
        let mut settled = 0.0;
        for i in 0..100 {
            s.apply(&p, &out, 0.02);
            peak = peak.max(booster(&s));
            if i == 99 {
                settled = booster(&s);
            }
        }
        // the booster on its radial decoupler bends under the thrust, overshooting before it settles
        assert!(settled > 1e-4, "settled bend {settled}");
        assert!(peak >= settled);
        let flex = s.rigid.flex(1e-4, 1e-3);
        assert!(
            flex.iter().any(|f| f.part == 21),
            "the booster is reported as flexed"
        );
        assert!(s.rigid.links.iter().any(|l| l.force_kn > 0.0));
        assert_eq!(
            s.rigid.max_stress(),
            0.0,
            "spring drives do not load the hard limits"
        );
        // thrust off: it rings down to nothing
        let quiet = StepOutcome::default();
        for _ in 0..500 {
            s.apply(&p, &quiet, 0.02);
        }
        assert!(booster(&s) < 0.1 * settled, "{}", booster(&s));
    }

    #[test]
    fn physicsless_parts_weigh_nothing_in_flight_but_the_root_keeps_its_mass() {
        let (crafts, defs, res) = assets();
        let k1 = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let s = Structure::build(k1, &defs, &res);
        // PartOwnerComponent.CalculatePhysicsStats leaves PhysicsMode None parts out of TotalMass: the
        // K1's 8 flat solar panels (0.8 kg) and 4 radial batteries (5 kg, holding only massless charge)
        let gone = 8.0 * 0.0008 + 4.0 * 0.005;
        assert!((s.net.mass_t() - s.flight_mass_t() - gone).abs() < 1e-9);
        assert!((s.mass_properties().mass_t - s.flight_mass_t()).abs() < 1e-9);
        // a physicsless part as the root is promoted to a physical one (PartOwnerBehavior)
        let mut lone = k1.clone();
        let panel = lone
            .parts
            .iter()
            .position(|p| p.part_id == "solararray_0v_flat")
            .unwrap();
        lone.parts = vec![lone.parts[panel].clone()];
        lone.parts[0].parent = None;
        lone.stages.clear();
        lone.loose.clear();
        let s = Structure::build(&lone, &defs, &res);
        assert!((s.flight_mass_t() - 0.0008).abs() < 1e-12);
    }

    #[test]
    fn a_solid_booster_burns_at_once_but_its_thrust_spools_up() {
        let (crafts, defs, res) = assets();
        let k1 = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut s = Structure::build(k1, &defs, &res);
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        p.ignited = true;
        p.throttle = 1.0;
        let hammers: Vec<usize> = s
            .fed_engines(p.stage)
            .into_iter()
            .filter(|&e| s.engine_mixture[e].as_deref() == Some("SolidFuel"))
            .collect();
        assert_eq!(hammers.len(), 4);
        // Hammer: engineAccelerationSpeed 10, engineSpoolTime 2, engineSpoolIdle 0.05
        let r = s.engine_response[hammers[0]].expect("the Hammer lags its throttle");
        assert_eq!(
            (r.acceleration_per_s, r.spool_per_s, r.spool_idle),
            (10.0, 2.0, 0.05)
        );
        let env = crate::flight::EngineEnvironment::default();
        let full: f64 = s
            .engine_demands(p.stage, 1.0, env)
            .iter()
            .filter(|d| hammers.contains(&d.part))
            .map(|d| d.thrust_kn)
            .sum();
        let full_flow: f64 = s
            .engine_demands(p.stage, 1.0, env)
            .iter()
            .filter(|d| hammers.contains(&d.part))
            .map(|d| d.mass_flow_tps)
            .sum();
        let dt = 0.02;
        // the reference recurrence: the engine's throttle Lerps by 0.2 a tick, the spool by 0.04 toward it
        let (mut now, mut spool) = (0.0_f64, 0.0_f64);
        for tick in 1..=250 {
            // Module_Engine snaps when the old value is within 1e-4, else Lerps
            if (1.0 - now).abs() <= 1e-4 {
                now = 1.0;
            } else {
                now += (1.0 - now) * 10.0 * dt;
            }
            spool += (now.max(0.05) - spool) * 2.0 * dt;
            s.propulsion(&p, env, dt);
            let thrust: f64 = hammers
                .iter()
                .map(|&e| s.resolved_engine_thrust.as_ref().unwrap()[e])
                .sum();
            assert!(
                (thrust - full * now * spool).abs() < 1e-6 * full,
                "tick {tick}: {thrust} vs {}",
                full * now * spool
            );
            for &e in &hammers {
                assert!((s.engine_now[e] * full_flow / 4.0 - full_flow / 4.0 * now).abs() < 1e-9);
            }
            match tick {
                // the first tick burns a fifth of full flow for under 1% of full thrust
                1 => assert!(thrust < 0.01 * full),
                // after a second the fuel flows in full while the thrust is still building
                50 => assert!(now == 1.0 && spool > 0.8 && spool < 0.9, "{spool}"),
                250 => assert!(spool > 0.9999),
                _ => {}
            }
        }
    }

    #[test]
    fn a_bent_engine_pushes_the_way_it_points() {
        let (crafts, defs, res) = assets();
        let k1 = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut s = Structure::build(k1, &defs, &res);
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        p.ignited = true;
        p.throttle = 1.0;
        // a stage with an engine hanging on a joint
        let (stage, engine) = (0..k1.stages.len().max(1) + 1)
            .find_map(|st| {
                s.fed_engines(st)
                    .into_iter()
                    .find(|&e| s.rigid.links.iter().any(|l| l.child == e))
                    .map(|e| (st, e))
            })
            .expect("an engine on a joint");
        p.stage = stage;
        // every engine at full spool, so both pushes are equal
        s.engine_response.fill(None);
        let env = crate::flight::EngineEnvironment::default();
        let straight = s.propulsion(&p, env, 0.02);
        let thrust = s.resolved_engine_thrust.as_ref().unwrap()[engine];
        assert!(thrust > 0.0);
        let link = s
            .rigid
            .links
            .iter_mut()
            .find(|l| l.child == engine)
            .unwrap();
        link.bend = DVec3::new(0.05, 0.0, 0.0);
        let bent = s.propulsion(&p, env, 0.02);
        // the engine's thrust turns by the bend: a side force of about thrust * 0.05, and a torque from it
        let side = (bent.force_kn - straight.force_kn).length();
        assert!(
            (side - thrust * 0.05).abs() < thrust * 0.01,
            "side force {side} from {thrust} kN"
        );
        assert!((bent.torque_knm - straight.torque_knm).length() > 1e-3);
        assert!((bent.thrust_kn - straight.thrust_kn).abs() < 1e-9);
    }

    #[test]
    fn turning_hard_bends_the_stack() {
        let (crafts, defs, res) = assets();
        let k1 = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut s = Structure::build(k1, &defs, &res);
        // Isolate the original angular springs from enhanced support constraints.
        s.rigid.set_enhanced_joints(false);
        let p = flying(DVec3::new(1.0, 0.0, 0.0));
        // a hard pitch: 0.5 rad/s^2 across the vessel axis, from the wheels alone
        let out = StepOutcome {
            angular_accel: DVec3::new(0.0, 0.0, 0.5),
            angvel: DVec3::new(0.0, 0.0, 0.3),
            wheel_share: 1.0,
            ..Default::default()
        };
        for _ in 0..50 {
            s.apply(&p, &out, 0.02);
        }
        let worst = s
            .rigid
            .links
            .iter()
            .map(|l| l.torque_knm)
            .fold(0.0, f64::max);
        assert!(worst > 10.0, "turning loads the joints ({worst} kN*m)");
        assert!(
            !s.rigid.flex(1e-4, 1e-3).is_empty(),
            "something visibly bends"
        );
    }

    #[test]
    fn folded_panels_make_nothing_until_deployed() {
        let (crafts, defs, res) = assets();
        // the K2 carries folding 1x6 panels
        let k2 = crafts.iter().find(|c| c.name == "Kerbal K2").unwrap();
        let mut s = Structure::build(k2, &defs, &res);
        let mut p = flying(DVec3::new(1.0, 0.0, 0.0));
        let ec = s.net.resource("ElectricCharge").unwrap();
        for t in s.net.tanks.iter_mut().filter(|t| t.resource == ec) {
            t.stored *= 0.5;
        }
        let before = ec_stored(&s);
        s.electric(&mut p, 1.0, 0.0, 10.0);
        let folded = ec_stored(&s) - before;
        assert!(s.deploy_panels(true) > 0);
        s.electric(&mut p, 1.0, 0.0, 10.0);
        let open = ec_stored(&s) - before - folded;
        assert!(open > folded + 1.0, "folded {folded} open {open}");
        assert!(s.deploy_panels(true) == 0, "already out");
    }

    /// Air at sea level, standing still on the ground or falling through it.
    fn chute_air(pressure_atm: f64, height_m: f64, landed: bool) -> ChuteAir {
        ChuteAir {
            pressure_atm,
            height_m,
            temperature_k: 288.0,
            conductivity: thermal::conductivity(height_m, 70_000.0),
            landed,
            splashed: false,
        }
    }

    fn starter_chute() -> (Structure, usize) {
        let (crafts, defs, res) = assets();
        let c = crafts
            .iter()
            .find(|c| c.name == "Stock12_StartRocket")
            .unwrap();
        let s = Structure::build(c, &defs, &res);
        let chute = (0..c.parts.len())
            .find(|&i| s.chute_defs[i].is_some())
            .unwrap();
        (s, chute)
    }

    #[test]
    fn a_parachute_opens_in_thick_air_and_drags_hard_when_fully_open() {
        let (mut s, chute) = starter_chute();
        // falling nose up at 100 m/s
        let fall = DVec3::new(-100.0, 0.0, 0.0);
        let facing = DVec3::new(1.0, 0.0, 0.0);
        let flow = Airflow::uniform(basis(facing), fall, 1.0, 0.3);
        let packed = s.aero(0, basis(facing), fall, 1.0, 0.3);
        // its stage arms it; thin air high up keeps it packed
        let last = s.stage_activations.len() - 1;
        s.activate_stage(last);
        assert_eq!(s.chutes[chute], Chute::Armed);
        s.update_chutes(flow, chute_air(0.01, 5_000.0, false), 1.0);
        assert_eq!(s.chutes[chute], Chute::Armed);
        // thick air: opens partly over 1 / semiDeploymentSpeed = 2 s, and stays so above its 1 km
        s.update_chutes(flow, chute_air(0.8, 3_000.0, false), 0.02);
        assert_eq!(s.chutes[chute], Chute::SemiDeployed);
        for _ in 0..105 {
            s.update_chutes(flow, chute_air(0.8, 3_000.0, false), 0.02);
        }
        assert_eq!(s.chutes[chute], Chute::SemiDeployed);
        assert_eq!(s.chute_open[chute], 1.0);
        let semi = s.aero(0, basis(facing), fall, 1.0, 0.3);
        // below 1 km: opens fully over 1 / deploymentSpeed = 8.3 s
        s.update_chutes(flow, chute_air(0.9, 800.0, false), 0.02);
        assert_eq!(s.chutes[chute], Chute::Deployed);
        for _ in 0..410 {
            s.update_chutes(flow, chute_air(0.9, 800.0, false), 0.02);
        }
        assert!(s.chute_open[chute] < 1.0, "{}", s.chute_open[chute]);
        for _ in 0..10 {
            s.update_chutes(flow, chute_air(0.9, 800.0, false), 0.02);
        }
        assert_eq!(s.chute_open[chute], 1.0);
        let open = s.aero(0, basis(facing), fall, 1.0, 0.3);
        assert!(
            semi > packed && open > 5.0 * semi,
            "packed {packed} semi {semi} open {open}"
        );
        // landed and still: cut away
        let still = Airflow::uniform(basis(facing), DVec3::new(-0.1, 0.0, 0.0), 1.2, 0.0);
        s.update_chutes(still, chute_air(1.0, 0.0, true), 0.02);
        assert_eq!(s.chutes[chute], Chute::Cut);
        assert!(!s.chute_heat[chute].destroyed);
    }

    #[test]
    fn an_armed_chute_opens_below_its_deploy_altitude_even_in_thin_air_and_not_when_still() {
        let (mut s, chute) = starter_chute();
        let facing = DVec3::new(1.0, 0.0, 0.0);
        s.arm_all_chutes();
        // a slow drift (below `minimumSpeedToDeploy`) leaves it armed
        let drift = Airflow::uniform(basis(facing), DVec3::new(-0.5, 0.0, 0.0), 0.01, 0.0);
        s.update_chutes(drift, chute_air(0.01, 900.0, false), 0.02);
        assert_eq!(s.chutes[chute], Chute::Armed);
        // under 1 km it opens whatever the pressure (`ShouldDeployWhenArmed`)
        let fall = Airflow::uniform(basis(facing), DVec3::new(-20.0, 0.0, 0.0), 0.01, 0.1);
        s.update_chutes(fall, chute_air(0.01, 900.0, false), 0.02);
        assert_eq!(s.chutes[chute], Chute::SemiDeployed);
        // out of the air an open chute is cut away
        let space = Airflow::uniform(basis(facing), DVec3::new(-20.0, 0.0, 0.0), 0.0, 0.0);
        s.update_chutes(space, chute_air(0.0, 900.0, false), 0.02);
        assert_eq!(s.chutes[chute], Chute::Cut);
    }

    #[test]
    fn a_capsule_meets_the_air_with_its_whole_base_once_its_decoupler_drops() {
        // `Module_Drag.OnPartDetached` recomputes the exposed area: the stack node no longer covers the face
        let (crafts, defs, res) = assets();
        let c = crafts
            .iter()
            .find(|c| c.name == "Stock12_StartRocket")
            .unwrap();
        let mut s = Structure::build(c, &defs, &res);
        let base_first = DVec3::new(0.0, -1.0, 0.0);
        let curves = s.curves.clone();
        let covered = s.faces[s.root].unwrap().area_drag(&curves, base_first, 0.5);
        let mut p = flying(DVec3::new(0.0, 1.0, 0.0));
        p.stage = s.stage_parts.len() - 1;
        s.sync(&mut p);
        assert!(!s.rigid.present[1], "the decoupler is gone");
        let open = s.faces[s.root].unwrap().area_drag(&curves, base_first, 0.5);
        assert!(open > 3.0 * covered, "covered {covered} open {open}");
        // the base (-Y) is whole again; the top stays covered by the parachute still on it
        let (now, base) = (s.faces[s.root].unwrap(), s.base_faces[s.root].unwrap());
        assert_eq!(now.area[3], base.area[3]);
        assert!(now.area[2] < base.area[2]);
    }

    #[test]
    fn parachute_shapes_blend_by_weight_with_their_drag_multipliers() {
        // the original's Mk16 open cube carries DragMultiplier 2 on every face, its semi-deployed cube 1.6
        let (mut s, chute) = starter_chute();
        let def = s.chute_defs[chute].clone().unwrap();
        let open_cube = def.deployed_cube.clone().unwrap();
        assert_eq!(open_cube.drag_multiplier, [2.0; 6]);
        assert_eq!(def.semi_cube.as_ref().unwrap().drag_multiplier, [1.6; 6]);
        assert_eq!(def.safety.max_temp_k, 750.0);
        let curves = s.curves.clone();
        let down = DVec3::new(0.0, -1.0, 0.0);
        s.chutes[chute] = Chute::Deployed;
        s.chute_open[chute] = 1.0;
        let full = s.chute_faces(chute).unwrap();
        let mut plain = open_cube.clone();
        plain.drag_multiplier = [1.0; 6];
        let mut expected = Faces::from_cube(&plain);
        for cover in &s.face_covers[chute] {
            expected.cover(cover.direction, cover.area);
        }
        let ratio = full.area_drag(&curves, down, 0.03) / expected.area_drag(&curves, down, 0.03);
        assert!((ratio - 2.0).abs() < 1e-9, "{ratio}");
        // halfway the faces are averaged, not the drag
        s.chute_open[chute] = 0.5;
        let half = s.chute_faces(chute).unwrap();
        let semi = def.semi_cube.clone().unwrap();
        for k in 0..6 {
            assert!((half.drag[k] - 0.5 * (semi.drag[k] + open_cube.drag[k])).abs() < 1e-12);
            assert!((half.mult[k] - 1.8).abs() < 1e-12);
            assert!((half.full[k] - 0.5 * (semi.area[k] + open_cube.area[k])).abs() < 1e-12);
        }
        // packed again once cut
        s.chutes[chute] = Chute::Cut;
        let packed = s.chute_faces(chute).unwrap();
        assert_eq!(packed.mult, [1.0; 6]);
    }

    #[test]
    fn a_mk16_lowers_the_starter_rocket_slower_than_its_engine_can_take() {
        // `Module_Drag`: F = AreaDrag * 0.1 * pseudoRe * 8 * q / 1000. At sea level the open Mk16 holds up
        // the whole starter rocket, tanks empty, below 10 m/s (the engine's crash tolerance) and its capsule
        // alone below 6 m/s.
        let (mut s, chute) = starter_chute();
        s.chutes[chute] = Chute::Deployed;
        s.chute_open[chute] = 1.0;
        let facing = DVec3::new(0.0, 1.0, 0.0);
        for tank in &mut s.net.tanks {
            tank.stored = 0.0;
        }
        let terminal = |s: &mut Structure, mass_t: f64| {
            let mut v: f64 = 10.0;
            for _ in 0..50 {
                let cda = s.aero(0, basis(facing), DVec3::new(0.0, -v, 0.0), 1.225, v / 340.0);
                v = (2.0 * mass_t * 1000.0 * 9.81 / (1.225 * cda)).sqrt();
            }
            v
        };
        let whole = s.mass_properties().mass_t;
        let v_whole = terminal(&mut s, whole);
        assert!(
            v_whole < 10.0 && v_whole > 7.0,
            "{whole} t at {v_whole} m/s"
        );
        s.trim_to(s.stage_parts.len() - 1);
        let capsule = s.mass_properties().mass_t;
        let v_capsule = terminal(&mut s, capsule);
        assert!(
            v_capsule < 6.0 && v_capsule > 4.0,
            "{capsule} t at {v_capsule} m/s"
        );
    }

    #[test]
    fn a_chute_armed_too_fast_waits_and_one_opened_too_fast_burns_away() {
        let (mut s, chute) = starter_chute();
        let facing = DVec3::new(1.0, 0.0, 0.0);
        // Mach 2.5 through thick air, 1 km up
        let fast = Airflow::uniform(basis(facing), DVec3::new(-850.0, 0.0, 0.0), 1.0, 2.5);
        s.arm_all_chutes();
        for _ in 0..50 {
            s.update_chutes(fast, chute_air(0.9, 1_000.0, false), 0.02);
        }
        assert_eq!(s.chutes[chute], Chute::Armed, "SAFE mode waits");
        assert_eq!(s.chute_heat[chute].safety, DeploySafety::Unsafe);
        // slowed below Mach 0.95 it is safe again and opens
        let slow = Airflow::uniform(basis(facing), DVec3::new(-250.0, 0.0, 0.0), 1.0, 0.75);
        s.update_chutes(slow, chute_air(0.9, 1_000.0, false), 0.02);
        assert_eq!(s.chutes[chute], Chute::SemiDeployed);
        assert!(!s.chute_heat[chute].destroyed);
        // "Deploy" ignores safety: the canopy heats and is lost within seconds at Mach 2.5
        let (mut s, chute) = starter_chute();
        assert!(s.deploy_chute_now(chute));
        let mut t = 0.0;
        while s.chutes[chute] != Chute::Cut && t < 30.0 {
            s.update_chutes(fast, chute_air(0.9, 1_000.0, false), 0.02);
            t += 0.02;
        }
        assert_eq!(s.chutes[chute], Chute::Cut);
        assert!(s.chute_heat[chute].destroyed, "burned away after {t:.2} s");
        assert!(s.chute_heat[chute].temp_k > 750.0);
        assert!(t < 10.0, "{t}");
        // opened below the safety Mach the canopy only warms towards the air
        let (mut s, chute) = starter_chute();
        assert!(s.deploy_chute_now(chute));
        for _ in 0..500 {
            s.update_chutes(slow, chute_air(0.9, 1_000.0, false), 0.02);
        }
        assert!(!s.chute_heat[chute].destroyed);
        let temp = s.chute_heat[chute].temp_k;
        assert!(temp > 200.0 && temp <= 288.0, "{temp}");
    }

    /// T42: the deploy modes (`ShouldDeployWhenArmed`) and the part window's settings, from the craft.
    #[test]
    fn chute_deploy_modes_and_settings_follow_the_original() {
        use ose_data::craft::{ChuteMode, ChuteSettings};
        // SAFE opens only when safe; RISKY also when risky; IMMEDIATE always.
        assert!(mode_allows(ChuteMode::Safe, DeploySafety::Safe));
        assert!(!mode_allows(ChuteMode::Safe, DeploySafety::Risky));
        assert!(mode_allows(ChuteMode::Risky, DeploySafety::Risky));
        assert!(!mode_allows(ChuteMode::Risky, DeploySafety::Unsafe));
        assert!(mode_allows(ChuteMode::Immediate, DeploySafety::Unsafe));
        let facing = DVec3::new(1.0, 0.0, 0.0);
        let fast = Airflow::uniform(basis(facing), DVec3::new(-850.0, 0.0, 0.0), 1.0, 2.5);
        // RISKY still waits while opening would be unsafe (Mach 2.5 in thick air)
        let (mut s, chute) = starter_chute();
        s.chute_modes[chute] = ChuteMode::Risky;
        s.arm_all_chutes();
        for _ in 0..50 {
            s.update_chutes(fast, chute_air(0.9, 1_000.0, false), 0.02);
        }
        assert_eq!(s.chute_heat[chute].safety, DeploySafety::Unsafe);
        assert_eq!(s.chutes[chute], Chute::Armed, "RISKY waits while unsafe");
        // IMMEDIATE opens at once, even high in thin air
        let (mut s, chute) = starter_chute();
        s.chute_modes[chute] = ChuteMode::Immediate;
        s.arm_all_chutes();
        s.update_chutes(fast, chute_air(0.001, 20_000.0, false), 0.02);
        assert_eq!(
            s.chutes[chute],
            Chute::SemiDeployed,
            "IMMEDIATE ignores air and safety"
        );
        // the craft's settings replace the part's defaults: a 0.5 atm chute stays packed at 0.3 atm, 5 km up
        let (crafts, defs, res) = assets();
        let mut c = crafts
            .iter()
            .find(|c| c.name == "Stock12_StartRocket")
            .unwrap()
            .clone();
        c.parts[chute].chute = Some(ChuteSettings {
            mode: ChuteMode::Safe,
            min_pressure_atm: 0.5,
            deploy_altitude_m: 300.0,
        });
        let mut s = Structure::build(&c, &defs, &res);
        let slow = Airflow::uniform(basis(facing), DVec3::new(-100.0, 0.0, 0.0), 1.0, 0.3);
        s.arm_all_chutes();
        s.update_chutes(slow, chute_air(0.3, 5_000.0, false), 0.02);
        assert_eq!(s.chutes[chute], Chute::Armed, "waits for 0.5 atm");
        s.update_chutes(slow, chute_air(0.55, 4_000.0, false), 0.02);
        assert_eq!(s.chutes[chute], Chute::SemiDeployed);
        assert_eq!(
            s.chute_defs[chute].as_ref().unwrap().deploy_altitude_m,
            300.0
        );
    }

    #[test]
    fn stages_line_up_with_the_flight_spec_and_staging_trims_parts() {
        let (crafts, defs, res) = assets();
        let k1 = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let report = ose_data::staging::delta_v_by_stage(k1, &defs, &res);
        let spec = FlightSpec::from_report(&report, &[], &[], 1.0);
        let mut s = Structure::build(k1, &defs, &res);
        assert_eq!(s.stage_parts.len(), spec.stages.len());
        let before = s.rigid.present.iter().filter(|x| **x).count();
        assert_eq!(before, s.stage_parts[0].len());
        s.trim_to(1);
        let after = s.rigid.present.iter().filter(|x| **x).count();
        assert!(after < before, "{before} -> {after}");
        assert_eq!(s.thrust_scale(1), 1.0);
    }

    #[test]
    fn full_thrust_with_drag_on_the_nose_breaks_nothing() {
        let (crafts, defs, res) = assets();
        let k1 = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let report = ose_data::staging::delta_v_by_stage(k1, &defs, &res);
        let mut s = Structure::build(k1, &defs, &res);
        let p = flying(DVec3::new(1.0, 0.0, 0.0));
        let out = StepOutcome {
            thrust_kn: report.stages[0].thrust_kn,
            drag_kn: DVec3::new(-20.0, 0.0, 0.0),
            ..Default::default()
        };
        for _ in 0..150 {
            let broken = s.apply(&p, &out, 0.02);
            assert!(broken.is_empty(), "{broken:?}");
        }
    }

    #[test]
    fn rigid_mounts_break_under_broadside_drag_and_pieces_keep_their_mass() {
        let (crafts, defs, res) = assets();
        let k1 = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut s = Structure::build(k1, &defs, &res);
        // Locked mounts carry a breakable hard-constraint force, unlike flexible drives.
        for link in &mut s.rigid.links {
            link.limits.rigid = true;
        }
        let p = flying(DVec3::new(1.0, 0.0, 0.0));
        // flying sideways through dense air: the drag is across the stack
        let out = StepOutcome {
            thrust_kn: 0.0,
            drag_kn: DVec3::new(0.0, 0.0, -30_000.0),
            ..Default::default()
        };
        let mut pieces = Vec::new();
        for _ in 0..100 {
            pieces.extend(s.apply(&p, &out, 0.02));
        }
        assert!(!pieces.is_empty(), "something should tear off");
        for piece in &pieces {
            assert!(!piece.parts.contains(&s.root));
            assert!(piece.mass_t > 0.0);
            for &i in &piece.parts {
                assert!(!s.rigid.present[i], "broken-off parts leave the structure");
            }
        }
    }
    #[test]
    fn empty_structure_has_no_drive_root() {
        let craft = Craft {
            name: "empty legacy craft".into(),
            description: String::new(),
            parts: Vec::new(),
            stages: Vec::new(),
            colors: Default::default(),
            loose: Vec::new(),
        };
        let structure = Structure::build(&craft, &[], &[]);
        let mut p = Powered::new(
            FlightSpec {
                stages: Vec::new(),
                drag_area_m2: 0.0,
                drag_cd: 0.0,
            },
            DVec3::new(700000.0, 0.0, 0.0),
            DVec3::ZERO,
            false,
        );
        structure.sync_drive(&mut p);
        assert!(p.drive.wheels.is_empty());
    }

    #[test]
    fn control_frame_composes_authored_node_and_mount_and_resets_when_detached() {
        let (mut s, mut p, pair) = propulsion_fixture();
        let i = pair[0];
        s.control_sources[i] = true;
        let turn = glam::DQuat::from_rotation_z(std::f64::consts::FRAC_PI_2).to_array();
        s.part_rot[i] = turn;
        s.geometry[i].control_rotation = Some(turn);
        let rotation = s.control_rotation(i);
        assert!(
            (aero::rotate(rotation, DVec3::new(0., 1., 0.)) - DVec3::new(0., -1., 0.)).length()
                < 1e-10
        );
        p.control_point = Some(i as u16);
        p.control_rotation = rotation;
        s.rigid.present[i] = false;
        assert!(!s.can_control_from(i));
        s.sync(&mut p);
        assert_eq!(p.control_point, None);
        assert_eq!(p.control_rotation, [0., 0., 0., 1.]);
    }

    #[test]
    fn a_gimbal_on_the_control_axis_does_not_roll_however_far_the_centre_of_mass_is() {
        // KSP2's Module_Gimbal rolls with a gimbal by its offset from the control transform, not from the
        // centre of mass: an engine under the pod stays still on roll input even with the mass off to a side
        use ose_data::flight_geometry::{Gimbal, Nozzle};
        let (mut s, mut p, pair) = propulsion_fixture();
        let i = pair[0];
        s.part_rot[i] = [0., 0., 0., 1.];
        s.geometry[i].engines = vec![vec![Nozzle {
            position_m: DVec3::new(0., -1., 0.),
            direction: DVec3::new(0., 1., 0.),
            weight: 1.,
            gimbal: Some(0),
        }]];
        s.geometry[i].gimbals = vec![Gimbal {
            position_m: DVec3::ZERO,
            rotation: [0., 0., 0., 1.],
            limits_rad: [0.1; 4],
            response_speed: None,
            axis_mult: [1., 1.],
        }];
        s.gimbal_angles[i] = vec![[0., 0.]];
        // controlled from the gimbal's own part: it sits on the control axis
        s.control_sources[i] = true;
        p.control_point = Some(i as u16);
        p.control_axes = DVec3::new(0., 1., 0.);
        let mut thrust = vec![0.; s.rigid.len()];
        thrust[i] = 100.;
        s.resolved_engine_thrust = Some(thrust);
        s.resolved_nozzle_forces = s.engine_forces(i, 100.);
        let prop = |off: f64| crate::flight::Propulsion {
            mass: crate::dynamics::MassProperties {
                centre_m: s.rigid.rest_position(i) + DVec3::new(off, 2., 0.),
                ..Default::default()
            },
            actuators: Some(vec![]),
            ..Default::default()
        };
        let far = prop(0.5);
        s.resolve_authored_gimbals(&p, &far, &mut Default::default(), 0.02);
        // the nozzle turns about its own thrust axis (KSP2 passes the roll through as well) but does not
        // swing sideways to roll the craft
        assert_eq!(
            s.gimbal_angles[i][0][0], 0.,
            "no sideways swing with the mass 0.5 m off"
        );
    }

    #[test]
    fn authored_gimbal_moves_nozzle_about_pivot_with_limited_asymmetric_response() {
        use ose_data::flight_geometry::{Gimbal, Nozzle, PartControl};
        let (mut s, mut p, pair) = propulsion_fixture();
        let i = pair[0];
        s.part_rot[i] = [0., 0., 0., 1.];
        s.geometry[i].engines = vec![vec![Nozzle {
            position_m: DVec3::new(0., -1., 0.),
            direction: DVec3::new(0., 1., 0.),
            weight: 1.,
            gimbal: Some(0),
        }]];
        s.geometry[i].gimbals = vec![Gimbal {
            position_m: DVec3::ZERO,
            rotation: [0., 0., 0., 1.],
            limits_rad: [0.2, 0.4, 0.1, 0.3],
            response_speed: Some(10.),
            axis_mult: [1., 1.],
        }];
        s.gimbal_angles[i] = vec![[0., 0.]];
        p.control_axes = DVec3::new(1., 0., 0.);
        p.part_controls = vec![(
            i as u16,
            PartControl {
                gimbal_limiter: 0.5,
                ..Default::default()
            },
        )];
        let mut thrust = vec![0.; s.rigid.len()];
        thrust[i] = 100.;
        s.resolved_engine_thrust = Some(thrust);
        s.resolved_nozzle_forces = s.engine_forces(i, 100.);
        let prop = crate::flight::Propulsion {
            mass: crate::dynamics::MassProperties {
                centre_m: s.rigid.rest_position(i) + DVec3::new(0., 2., 0.),
                ..Default::default()
            },
            actuators: Some(vec![]),
            ..Default::default()
        };
        let mut allocation = crate::actuators::Allocation::default();
        s.resolve_authored_gimbals(&p, &prop, &mut allocation, 0.02);
        assert!((s.gimbal_angles[i][0][0] - 0.02).abs() < 1e-12);
        let force = s.engine_forces(i, 100.)[0];
        assert!(
            (force.force_kn - DVec3::new(0., 100. * 0.02_f64.cos(), -100. * 0.02_f64.sin()))
                .length()
                < 1e-10
        );
        assert!(
            (force.offset_m - DVec3::new(0., -0.02_f64.cos(), 0.02_f64.sin())).length() < 1e-10
        );
        assert!((force.force_kn.length() - 100.).abs() < 1e-10);
        assert!(
            (allocation.force_kn - (force.force_kn - DVec3::new(0., 100., 0.))).length() < 1e-10
        );
        p.control_axes = -p.control_axes;
        s.resolve_authored_gimbals(&p, &prop, &mut Default::default(), 0.02);
        assert!((s.gimbal_angles[i][0][0] - (-0.024)).abs() < 1e-12);
    }

    #[test]
    fn authored_nozzle_partial_fuel_limits_force_moment_and_consumes_only_once() {
        use ose_data::flight_geometry::Nozzle;
        for fraction in [0., 0.25, 1.] {
            let (mut s, mut p, _, _) = rcs_fixture();
            let i = s.root;
            let mut def = s.rcs_defs.iter().flatten().next().unwrap().clone();
            def.propellant = "SolidFuel".into();
            def.isp_curve.keys.iter_mut().for_each(|k| k.v = 100.);
            s.rcs_defs.fill(None);
            s.rcs_defs[i] = Some(def);
            let dt = 0.02;
            s.geometry[i].rcs = vec![Nozzle {
                position_m: DVec3::new(1., 0., 0.),
                direction: DVec3::new(0., 1., 0.),
                weight: 1.,
                gimbal: None,
            }];
            rcs_tank(&mut s, i, "SolidFuel", dt * fraction);
            let before = s.net.mass_t();
            let mut prop = crate::flight::Propulsion {
                mass: s.mass_properties(),
                ..Default::default()
            };
            s.configure_actuators(&p, Default::default(), &mut prop);
            let mut allocation =
                crate::actuators::allocate(prop.actuators.as_ref().unwrap(), DVec3::ZERO);
            s.resolve_nozzle_rcs(&mut p, &mut prop, &mut allocation, dt);
            assert!(
                (allocation.force_kn.length() - 100. * ose_data::G0 * fraction).abs() < 1e-5,
                "{fraction}: {allocation:?}"
            );
            assert!(((before - s.net.mass_t()) - dt * fraction).abs() < 1e-9);
            let force = allocation.force_kn;
            let lever = s.part_point(i, DVec3::new(1., 0., 0.)) - prop.mass.centre_m;
            assert!((allocation.torque_knm - lever.cross(force)).length() < 1e-6);
        }
    }

    #[test]
    fn powered_wheels_share_commands_instead_of_competing_for_allocation() {
        let (mut s, mut p, other) = wheel_power_fixture();
        s.wheel_axes_knm[other] = DVec3::new(0.0, 2.0, 0.0);
        s.electric[other] = s.electric[s.root];
        let ec = s.net.resource("ElectricCharge").unwrap();
        for part in [s.root, other] {
            s.net.tanks.push(crate::resources::Tank {
                part,
                resource: ec,
                stored: 10.0,
                capacity: 10.0,
            });
        }
        p.rotation_input.z = 0.5;
        p.wheel_scale = 1.0;
        let mut engine = s.propulsion(&p, Default::default(), 0.02);
        s.configure_actuators(&p, Default::default(), &mut engine);
        s.resolve_wheel_power(&mut p, &test_body(), &mut engine, 0.02);
        let allocation = engine.control_allocation.unwrap();
        assert!((allocation.torque_knm.y - 1.2).abs() < 1e-10);
        for (a, input) in engine.actuators.unwrap().iter().zip(allocation.inputs) {
            if a.force_kn.length_squared() == 0.0 && a.axial.is_none() {
                assert!((input - 0.3).abs() < 1e-10);
            }
        }
        assert!((ec_stored(&s) - (20.0 - 2.0 * 0.6 * 3.0 * 0.02)).abs() < 1e-10);
    }
    fn rcs_tank(s: &mut Structure, part: usize, name: &str, mass_t: f64) {
        let resource = s.net.resource(name).unwrap();
        s.net.flow_mode[resource] = ose_data::FlowMode::NoFlow;
        s.net.tanks.push(crate::resources::Tank {
            part,
            resource,
            stored: mass_t / s.net.unit_mass_t[resource],
            capacity: 10000.0,
        });
    }
    fn test_body() -> crate::bodies::Body {
        let bodies = serde_json::from_str::<Vec<ose_data::CelestialBody>>(include_str!(
            "../../../assets/own/kerbol-system.json"
        ))
        .unwrap();
        let u = crate::Universe::with_bodies(&bodies);
        u.world
            .get::<crate::bodies::Body>(u.body_entity("Kerbin").unwrap())
            .unwrap()
            .clone()
    }
}
