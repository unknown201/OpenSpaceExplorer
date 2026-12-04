//! The flight view: the player's vessel in 3D near its reference body, after the original's flight scene.
//!
//! Frame: the body's own model frame (the exported scaled sphere, glTF Y-up, not rotated), in metres, with
//! everything else placed by body-fixed latitude, longitude and radius. That is the frame the original uses
//! near the surface (the ground holds still, the sky turns), and it places the KSC campus and the vessel on
//! the texture where they belong: the server's inertial position is turned into latitude and longitude with
//! the body rotation (`initial_rotation_deg + 2 pi t / rotation_period`, `ose_sim::flight::rotation_angle`).
//! The exported sphere's UVs put longitude `L` at azimuth `180 - L`, so east runs clockwise seen from the
//! north pole: the sphere is drawn mirrored along Z, which puts `L` at azimuth `180 + L` with east, north and
//! up right-handed. That is what the campus needs: its four pads fit the pad sites with a proper rotation
//! (yaw about -5 degrees, residual about 340 m) and not with a mirror (1.9 km), and the texture has the
//! KSC on its coast with the ocean to the east, as in the game.
//!
//! Drawn: the body sphere (slightly sunk so its facets never poke through the campus ground), the KSC campus
//! anchored on launch pad 1 at the server's pad site, the vessel from the craft's part meshes oriented by its
//! attitude hold, with jettisoned stages hidden; a chase camera orbits the vessel (drag, wheel).

use crate::render::{DrawItem, Renderer};
use glam::{DMat3, DQuat, DVec3};
use ose_data::craft::Craft;
use ose_net::{AttitudeMode, VesselState};
use std::collections::HashMap;

#[derive(Clone, serde::Deserialize)]
struct Nozzle {
    position: [f64; 3],
    direction: [f64; 3],
    #[serde(default)]
    mode: u32,
    #[serde(default)]
    rotate: bool,
}

/// Launch pad 1 (`kerbin_KSCLaunchpad_spawn_01`, docs/reference-notes/terrain.md) and the other pads used to
/// orient the campus.
/// The Kerbal rig's legs: thigh, knee and foot bones (`kerbal_m.glb` / `kerbal_f.glb`).
const KERBAL_LEGS: [(&str, &str, &str); 2] = [
    (
        "bone_kerbal_l_thigh",
        "bone_kerbal_l_knee",
        "bone_kerbal_l_foot",
    ),
    (
        "bone_kerbal_r_thigh",
        "bone_kerbal_r_knee",
        "bone_kerbal_r_foot",
    ),
];

const KSC_PADS: [(f64, f64, f64); 4] = [
    (-0.6836, -74.8198, 110.0),
    (-0.4360, -75.0270, 111.0),
    (-0.6211, -75.1853, 115.8),
    (-0.4362, -75.3480, 132.0),
];

/// Display authoritative joint motion at its physical scale. The caps only bound
/// invalid or nearly broken joint poses.
pub const FLEX_EXAGGERATION: f64 = 1.0;
const FLEX_MAX_RAD: f32 = 0.12;
const FLEX_MAX_M: f32 = 0.4;

fn cap(v: [f32; 3], max: f32) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > max {
        let k = max / len;
        [v[0] * k, v[1] * k, v[2] * k]
    } else {
        v
    }
}

/// Snapshot interval the flex interpolation spans (the server streams vessels at 10 Hz).
const SNAPSHOT_MS: f64 = 100.0;

type FlexMap = HashMap<u16, ([f32; 3], [f32; 3])>;

/// Body rotation constants from the embedded system file (the server uses the same data).
#[derive(Clone, Copy, Debug)]
pub struct Spin {
    pub period_s: f64,
    pub initial_deg: f64,
}

pub fn body_spins() -> HashMap<String, Spin> {
    let text = include_str!("../../../assets/own/kerbol-system.json");
    let mut out = HashMap::new();
    if let Ok(serde_json::Value::Array(bodies)) = serde_json::from_str::<serde_json::Value>(text) {
        for b in bodies {
            if let Some(id) = b["id"].as_str() {
                out.insert(
                    id.to_string(),
                    Spin {
                        period_s: b["rotation_period_s"].as_f64().unwrap_or(0.0),
                        initial_deg: b["initial_rotation_deg"].as_f64().unwrap_or(0.0),
                    },
                );
            }
        }
    }
    out
}

impl Spin {
    pub fn angle(&self, ut: f64) -> f64 {
        let w = if self.period_s > 0.0 {
            std::f64::consts::TAU / self.period_s
        } else {
            0.0
        };
        self.initial_deg.to_radians() + w * ut
    }

    pub fn omega(&self) -> f64 {
        if self.period_s > 0.0 {
            std::f64::consts::TAU / self.period_s
        } else {
            0.0
        }
    }
}

/// Another vessel near the flown one: where it is (star space), what stands in for it, its craft as the
/// server has it now, and its facing and roll reference (inertial) while it flies.
pub struct NearVessel<'a> {
    pub pos: DVec3,
    pub stand: Stand,
    pub craft: Option<&'a Craft>,
    pub facing: Option<(DVec3, DVec3)>,
    /// On the ground: without a readout (no centre of mass) it stands on its lowest point there. In flight the
    /// vessel point is its centre (the server places a piece that comes off at the parent's point plus the
    /// piece's offset).
    pub landed: bool,
    /// The owner's agency colours, for parts and crafts without their own.
    pub paint: Option<ose_data::craft::Paint>,
    /// A Kerbal's clip when not standing idle: on a ladder or climbing in through a hatch.
    pub clip: Option<&'static str>,
    pub id: u64,
    /// Its instruments when it is in physics: which engines fire (a stage that came off still burning).
    pub flight: Option<&'a ose_net::FlightReadout>,
}

/// The paint a part is drawn in (linear rgb base and accent): its own colours, else its craft's, else the
/// owner's agency colours (sRGB in all three).
pub(crate) fn part_paint(
    craft: &Craft,
    part: usize,
    fallback: Option<ose_data::craft::Paint>,
) -> Option<([f32; 3], [f32; 3])> {
    let (a, b) = craft
        .parts
        .get(part)
        .and_then(|p| p.colors)
        .or(craft.colors)
        .or(fallback)?;
    let lin = |c: [u8; 3]| c.map(|v| crate::render::srgb_to_linear(v as f64 / 255.0) as f32);
    Some((lin(a), lin(b)))
}

/// A model to draw: renderer name, file and scale.
type ModelRef = (&'static str, &'static str, f64);

/// A fairing shell from `bottom` up over a payload reaching `top` (heights along the craft's axis, m) at
/// `radius`: unit tube rings (fx:fairing_ring) stacked straight, then the rounded nose (fx:fairing_nose), each
/// drawn at scale `radius` from the height given.
pub fn fairing_shells(bottom: f64, top: f64, radius: f64) -> Vec<(&'static str, f64)> {
    // Straight rings up to the payload's top (less the nose's rounded shoulder), then the nose.
    let rings = ((top - bottom - 0.4 * radius) / radius).ceil().max(0.0) as usize;
    let mut shells: Vec<(&'static str, f64)> = (0..rings)
        .map(|k| ("fx:fairing_ring", bottom + k as f64 * radius))
        .collect();
    shells.push(("fx:fairing_nose", bottom + rings as f64 * radius));
    shells
}

/// The pose of an animated Kerbal model playing one of its clips (idle, walk, run, air), or of a planted flag
/// in the wind, looping in page
/// time; `None` for any other model.
/// The clip a Kerbal model exported before the full EVA set plays in place of a missing one: a low or high
/// gravity variant its normal clip, the jetpack's flying poses its float, and so on down to the idle.
fn kerbal_anim_fallback(clip: &str) -> &'static str {
    if let Some(base) = crate::kerbal_anim::gravity_base(clip) {
        return base;
    }
    match clip {
        "walk_l" | "walk_r" => "walk",
        // treading water and the stroke: the floating pose until the swim clips are exported
        "jump_start" | "swim" | "swim_idle" | "air_jp" | "jetpack_open_air"
        | "jetpack_close_air" => "air",
        "fly_f" | "fly_b" | "fly_l" | "fly_r" | "fly_u" | "fly_d" => "air_jp",
        _ => "idle",
    }
}

/// The clip of a Kerbal model that plays for `clip`: itself, or the nearest one the model has.
fn kerbal_anim_resolve(clip: &str, has: impl Fn(&str) -> bool) -> Option<(&str, bool)> {
    let mut name = clip;
    for hop in 0..4 {
        if has(name) {
            return Some((name, hop == 0));
        }
        name = kerbal_anim_fallback(name);
    }
    None
}

fn kerbal_sample(
    gpu: &Renderer,
    model: &str,
    clip: &str,
    now_ms: f64,
) -> Option<crate::animation::ClipSample> {
    // A planted flag flies in the wind (the original's flag_wind loop).
    let clip = if model == "kerbal:flag" {
        "flag_wind"
    } else if model.starts_with("kerbal:anim") {
        clip
    } else {
        return None;
    };
    let rig = &gpu.model(model)?.rig;
    let i = rig.clips.iter().position(|c| c.name == clip)?;
    let duration = rig.clips[i].duration.max(1e-3);
    Some(crate::animation::ClipSample {
        clip: i,
        time: ((now_ms / 1000.0) % duration as f64) as f32,
        looping: true,
    })
}

/// A control surface's hinge: the bone that turns and its axis in the original (Data_ControlSurface
/// CtrlSurfacePivotTransformName, CtrlTransformRotAxis; every stock surface has sign +1) where the export has it.
fn control_hinge(part_id: &str) -> Option<(&'static str, char)> {
    Some(match part_id {
        "controlsurface_1v_procedural_light"
        | "controlsurface_2v_procedural_heavy"
        | "controlsurface_3v_procedural_spaceplane" => ("bone_wing_pivot_ach", 'Y'),
        "gridfin_1v_radial" | "gridfin_2v_radial" => ("bone_rotator", 'Y'),
        _ => return None,
    })
}

/// A wing's or stabilizer's aileron: the original hinges it on a procedural-rig bone the export lacks, so the
/// flap mesh turns about its leading edge (its least-x edge, mid-span; the span runs along the mesh's Y).
fn flap_hinge(part_id: &str) -> Option<(&'static str, [f32; 3])> {
    Some(match part_id {
        "wing_1v_procedural_light" => ("mesh_wing_flap", [0.990, 0.000, 0.029]),
        "wing_2v_procedural_heavy" => ("mesh_wing_flap", [0.545, -2.887, 0.021]),
        "wing_3v_procedural_spaceplane" => ("mesh_wing_flap", [3.361, -7.382, 0.099]),
        "stabilizer_1v_procedural_light" => ("mesh_stabilizer_elevon", [0.524, -1.500, -0.001]),
        "stabilizer_2v_procedural_heavy" => ("mesh_flap", [0.630, -2.134, 0.001]),
        "stabilizer_3v_procedural_spaceplane" => ("mesh_stabilizer_flap", [0.573, -2.564, 0.000]),
        _ => return None,
    })
}

/// The turn for a hinge deflected by `rad` about its Unity axis, in the exported (X-mirrored) frame:
/// mirroring X keeps a turn about X and reverses one about Y or Z.
fn hinge_turn(axis: char, rad: f32) -> glam::Quat {
    match axis {
        'X' => glam::Quat::from_rotation_x(rad),
        'Y' => glam::Quat::from_rotation_y(-rad),
        _ => glam::Quat::from_rotation_z(-rad),
    }
}

/// A rover wheel's spin bone and rolling radius (m); the axle is the bone's X.
fn wheel_spinner(part_id: &str) -> Option<(&'static str, f64)> {
    Some(match part_id {
        "wheel_0v_rover" => ("bone_wheel", 0.157),
        "wheel_1v_rover" => ("bone_wheel_spinner", 0.474),
        "wheel_2v_rover_ruggedized" => ("bone_wheel_spinner", 0.55),
        "wheel_2v_truck" => ("bone_wheel_spinner", 0.55),
        "wheel_3v_rover" => ("bone_wheel", 0.8),
        _ => return None,
    })
}

/// Whether part `i`'s prefab shroud mesh (mesh names containing "fairing") stays hidden: always for the
/// engines and heat shields the original builds a procedural shroud for (`ose_data::engine_shroud`, drawn by
/// `fairing_mesh::shroud_model_for` once a part hangs below), else for an engine with nothing on its bottom node.
pub(crate) fn hides_prefab_shroud(craft: &Craft, i: usize) -> bool {
    craft.parts.get(i).is_some_and(|p| {
        ose_data::engine_shroud::def(&p.part_id).is_some()
            || p.part_id.starts_with("engine_")
                && !craft.parts.iter().any(|q| {
                    q.parent == Some(i)
                        && q.parent_node
                            .as_deref()
                            .is_some_and(|n| n.contains("bottom"))
                })
    })
}

/// A lamp part's light in its model frame: where the original's Light node sits and the way it shines
/// (the node's +Z), read from the exported models.
fn lamp_frame(part_id: &str) -> (DVec3, DVec3) {
    match part_id {
        "light_0v_spot" => (DVec3::new(0.268, -0.135, 0.0), DVec3::Y),
        "light_0v_broad" => (DVec3::new(0.273, -0.051, 0.0), DVec3::Y),
        "light_0v_navigation" => (DVec3::ZERO, DVec3::new(1.0, 1.0, 0.0).normalize()),
        "light_0v_bulb" => (DVec3::ZERO, DVec3::Z),
        _ => (DVec3::ZERO, DVec3::X),
    }
}

/// The sun's strength on meshes outdoors (craft, the campus) against their albedo: the original's frame is
/// brighter than plain albedo times sunlight (its pad concrete reads near white at noon in Josh's
/// screenshots, ours mid grey), from its exposure. The VAB and menu keep their own lighting.
pub(crate) const SUN_GAIN: f32 = 1.0;

/// Outdoor meshes' exposure (DrawItem::exposure): the pad's concrete (albedo about 0.24) reads near white at
/// noon as in Josh's screenshots (217 sRGB), white parts roll off instead of clipping.
pub(crate) const OUTDOOR_EXPOSURE: f32 = 4.2;

/// Craft and Kerbals: their textures are much brighter than the campus's (white tanks near 0.7), which the
/// campus's exposure blew out to flat white; this keeps their shading as KSP2's pad shots show.
pub(crate) const PART_EXPOSURE: f32 = 2.4;

/// The original's most common Kerbal skin colour (looks SKINCOLOR BADA55).
pub const DEFAULT_SKIN: [u8; 3] = [0xBA, 0xDA, 0x55];

/// What stands in for a vessel the flight view has no craft for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stand {
    Craft,
    /// `round`: the Kerbal's looks are TYPE CIRCLE, which wears the female head and eyes; `skin` is their
    /// SKINCOLOR, which tints the original's grey head texture.
    Kerbal {
        round: bool,
        skin: [u8; 3],
    },
    Flag,
}

/// How far a stand model is drawn above the vessel point, m. The original's portable flag has its origin
/// at the top of its pole (the pole runs 0.8 model units below it, 1.2 m as drawn): stood on that origin it
/// sank into the ground to its cloth. Its tip goes 10 cm into the ground, planted.
fn model_lift_m(model: &str) -> f64 {
    if model == "kerbal:flag" {
        0.8 * 1.5 - 0.1
    } else {
        0.0
    }
}

impl Stand {
    /// A Kerbal on EVA reads `eva` in its flight readout; a planted flag is named "<agency> flag".
    pub fn of(v: &ose_net::VesselState) -> Stand {
        if v.flight.as_ref().is_some_and(|f| f.eva) {
            Stand::Kerbal {
                round: false,
                skin: DEFAULT_SKIN,
            }
        } else if v.name.ends_with(" flag") {
            Stand::Flag
        } else {
            Stand::Craft
        }
    }

    /// The colour a model of this stand is drawn in: a Kerbal's head takes their skin colour (linear light).
    fn tint(self, model: &str) -> Option<[f32; 4]> {
        match self {
            Stand::Kerbal { skin, .. } if model.starts_with("kerbal:head") => {
                let c = |v: u8| crate::render::srgb_to_linear(v as f64 / 255.0) as f32;
                Some([c(skin[0]), c(skin[1]), c(skin[2]), 1.0])
            }
            _ => None,
        }
    }

    /// The models to draw (name, file, scale), requested from the renderer: the original's Kerbal (suit, head,
    /// eyes, helmet, tools/export_kerbal.py) and planted flag, with the procedural stand-ins while they load
    /// or when a server has no game assets.
    fn models(self, gpu: &mut Renderer) -> Vec<ModelRef> {
        // The animated Kerbal (tools/export_kerbal_anim.py): one skinned model with the head, eyes and helmet
        // on its bones and the original's EVA clips; the rigid pieces stand in while it loads.
        if let Stand::Kerbal { round, .. } = self {
            let anim: ModelRef = if round {
                (
                    "kerbal:anim_f",
                    "assets/kerbal/kerbal_f.glb?clips=eva2",
                    1.0,
                )
            } else {
                (
                    "kerbal:anim_m",
                    "assets/kerbal/kerbal_m.glb?clips=eva2",
                    1.0,
                )
            };
            gpu.request_model(anim.0, anim.1);
            if gpu.has_model(anim.0) {
                return vec![anim];
            }
        }
        let (real, stand_in): (&[ModelRef], ModelRef) = match self {
            Stand::Kerbal { round: false, .. } => (
                &[
                    ("kerbal:body", "assets/kerbal/body_spacesuit_01.glb", 1.0),
                    ("kerbal:head", "assets/kerbal/head_m_01.glb", 1.0),
                    ("kerbal:eyes", "assets/kerbal/eyes_m_01.glb", 1.0),
                    ("kerbal:helmet", "assets/kerbal/helm_spacesuit_01.glb", 1.0),
                ],
                ("fx:kerbal", "assets/fx/kerbal.glb", 1.0),
            ),
            Stand::Kerbal { round: true, .. } => (
                &[
                    ("kerbal:body", "assets/kerbal/body_spacesuit_01.glb", 1.0),
                    ("kerbal:head_f", "assets/kerbal/head_f_01.glb", 1.0),
                    ("kerbal:eyes_f", "assets/kerbal/eyes_f_01.glb", 1.0),
                    ("kerbal:helmet", "assets/kerbal/helm_spacesuit_01.glb", 1.0),
                ],
                ("fx:kerbal", "assets/fx/kerbal.glb", 1.0),
            ),
            Stand::Flag => (
                &[("kerbal:flag", "assets/kerbal/flag_portable.glb", 1.5)],
                ("fx:flag", "assets/fx/flag.glb", 1.0),
            ),
            Stand::Craft => (
                &[],
                (
                    "part:probe_0v_octagonal_electricity_1x1",
                    "assets/parts/probe_0v_octagonal_electricity_1x1.glb",
                    1.0,
                ),
            ),
        };
        for (name, file, _) in real {
            gpu.request_model(name, file);
        }
        if !real.is_empty() && real.iter().all(|(name, _, _)| gpu.has_model(name)) {
            return real.to_vec();
        }
        gpu.request_model(stand_in.0, stand_in.1);
        if gpu.has_model(stand_in.0) {
            vec![stand_in]
        } else {
            Vec::new()
        }
    }
}

/// Open canopy diameter for a chute part, m: the Mk16-XL main, the radial Mk16-R and the drogue.
/// How a parachute canopy hangs from its part (`Module_Parachute.OnModuleFixedUpdate`/`OnLateUpdate`): the
/// direction it trails in, turned towards the airflow at `rotationSpeedDPS`, and the phase of its
/// turbulence layer (`fTurbulenceSpeedMul`).
#[derive(Clone, Copy, Debug)]
pub struct ChuteLook {
    dir: DVec3,
    phase: f32,
    last_ms: f64,
}

/// The canopy turns at most this fast towards the airflow, degrees per second (`rotationSpeedDPS`).
const CHUTE_TURN_DPS: f64 = 90.0;
/// `oscillationAnimationVelocityThreshold` (m/s) and `oscillationAnimationFrequencyMultiplier`.
const CHUTE_OSCILLATION_SPEED: f64 = 2.0;
const CHUTE_OSCILLATION_FREQUENCY: f64 = 0.02;
/// `spreadAngle` per symmetric sibling, degrees, at most 45 (a third while partly open).
const CHUTE_SPREAD_DEG: f64 = 7.0;

/// The part's own canopy clip for its state (the original's animator: `isDeployed` opens it partly with
/// `*_deploy_partial` played over `1 / semiDeploymentSpeed`, `canOpen` the rest of the way with
/// `*_trans_partial_to_full` over `1 / deploymentSpeed`, then the deployed loop holds). `open` is the
/// server's 0..1 progress through the current stage; packed and armed chutes show `*_closed`.
fn chute_clip(
    rig: &crate::animation::Rig,
    state: ose_net::ChuteState,
    open: f32,
    now_s: f64,
) -> Option<crate::animation::ClipSample> {
    use ose_net::ChuteState as S;
    let find = |suffix: &str| rig.clips.iter().position(|c| c.name.ends_with(suffix));
    let (clip, time, looping) = match state {
        S::Stowed | S::Armed => (find("_closed")?, 0.0, false),
        S::SemiDeployed if open < 1.0 => {
            let c = find("_deploy_partial")?;
            (c, open * rig.clips[c].duration, false)
        }
        S::SemiDeployed => (find("_deployed_partial")?, now_s as f32, true),
        S::Deployed if open < 1.0 => {
            let c = find("_trans_partial_to_full")?;
            (c, open * rig.clips[c].duration, false)
        }
        // Cut keeps the open pose with its canopy hidden (`PlayCutTransition`).
        S::Deployed | S::Cut => (find("_deployed_full")?, now_s as f32, true),
    };
    Some(crate::animation::ClipSample {
        clip,
        time,
        looping,
    })
}

/// Turns on the canopy bones that make an opened chute sway: its turbulence clip blended over the open pose
/// with weight `speed / 2 m/s` (rotation only).
fn chute_turbulence(
    rig: &crate::animation::Rig,
    base: Option<crate::animation::ClipSample>,
    partial: bool,
    phase: f32,
    weight: f32,
) -> Vec<(usize, glam::Quat)> {
    let suffix = if partial {
        "turbulence_partial"
    } else {
        "turbulence_full"
    };
    let Some(clip) = rig.clips.iter().position(|c| c.name.ends_with(suffix)) else {
        return Vec::new();
    };
    if weight <= 0.0 {
        return Vec::new();
    }
    let open = rig.pose(base);
    let sway = rig.pose(Some(crate::animation::ClipSample {
        clip,
        time: phase,
        looping: true,
    }));
    open.iter()
        .zip(&sway)
        .enumerate()
        .filter(|(_, (a, b))| a.rotation.dot(b.rotation).abs() < 0.999_999)
        .map(|(i, (a, b))| {
            let target = a.rotation.slerp(b.rotation, weight);
            (i, (a.rotation.inverse() * target).normalize())
        })
        .collect()
}

/// The turn on `bone_parachute_parent` that lays the canopy along `trail` (model space): the bone's local
/// rotation is followed by `Rb^-1 * Q * Rb`, with `Q` the model-space turn from where the canopy points now
/// (towards `bone_canopy_parent`) to the trail.
fn chute_aim(
    rig: &crate::animation::Rig,
    sample: Option<crate::animation::ClipSample>,
    extra: &[(usize, glam::Quat)],
    trail_model: glam::Vec3,
) -> Option<(usize, glam::Quat)> {
    let bone = rig
        .nodes
        .iter()
        .position(|n| n.name == "bone_parachute_parent")?;
    let canopy = rig
        .nodes
        .iter()
        .position(|n| n.name == "bone_canopy_parent")?;
    let mut pose = rig.pose(sample);
    for (i, turn) in extra {
        pose[*i].rotation = (pose[*i].rotation * *turn).normalize();
    }
    let world = rig.world_matrices(&pose);
    let (_, rb, at) = world[bone].to_scale_rotation_translation();
    let towards = (world[canopy].w_axis.truncate() - at).normalize_or_zero();
    let trail = trail_model.normalize_or_zero();
    if towards == glam::Vec3::ZERO || trail == glam::Vec3::ZERO {
        return None;
    }
    let q = glam::Quat::from_rotation_arc(towards, trail);
    Some((bone, (rb.inverse() * q * rb).normalize()))
}

fn canopy_diameter(part_id: &str) -> f64 {
    match part_id {
        "parachute_1v" => 12.0,
        "parachute_1v_radial" => 8.0,
        "parachute_0v_radial_drogue" => 5.0,
        _ => 8.0,
    }
}

/// Model-frame point for body-fixed latitude, longitude (degrees) and radius (m).
pub fn model_point(lat_deg: f64, lon_deg: f64, radius: f64) -> DVec3 {
    let lat = lat_deg.to_radians();
    let az = (180.0 + lon_deg).to_radians();
    radius * DVec3::new(lat.cos() * az.cos(), lat.sin(), -lat.cos() * az.sin())
}

/// How far over the ground a colony's marker stands (m).
const SITE_MARKER_ABOVE_M: f64 = 10.0;

/// Model-frame point of a body-centred inertial (server, Z-up) position at `ut`.
pub fn to_model(r: DVec3, spin: Spin, ut: f64) -> DVec3 {
    let m = r.length().max(1e-9);
    let lat = (r.z / m).clamp(-1.0, 1.0).asin().to_degrees();
    let lon = (r.y.atan2(r.x) - spin.angle(ut)).to_degrees();
    model_point(lat, lon, m)
}

/// Model-frame direction of an inertial direction `d` at inertial position `r` (through the point map, so a
/// mirrored mapping stays consistent).
pub fn dir_to_model(r: DVec3, d: DVec3, spin: Spin, ut: f64) -> DVec3 {
    let eps = (r.length() * 1e-6).max(1.0);
    (to_model(r + d.normalize_or_zero() * eps, spin, ut) - to_model(r, spin, ut))
        .normalize_or_zero()
}

/// Pointing direction (inertial, server frame) for an attitude hold.
pub fn attitude_dir(att: &AttitudeMode, r: DVec3, v_rel: DVec3, spin: Spin) -> DVec3 {
    let up = r.normalize_or_zero();
    let v_surf = v_rel - DVec3::new(0.0, 0.0, spin.omega()).cross(r);
    let or_up = |d: DVec3| if d.length() > 1e-3 { d.normalize() } else { up };
    match att {
        AttitudeMode::Up => up,
        AttitudeMode::SurfacePrograde => or_up(v_surf),
        AttitudeMode::SurfaceRetrograde => or_up(-v_surf),
        AttitudeMode::OrbitPrograde => or_up(v_rel),
        AttitudeMode::OrbitRetrograde => or_up(-v_rel),
        AttitudeMode::Normal => or_up(r.cross(v_rel)),
        AttitudeMode::AntiNormal => or_up(-r.cross(v_rel)),
        // square to the velocity in the orbit plane (KSP2's orbit-movement frame)
        AttitudeMode::RadialOut => or_up(v_rel.cross(r.cross(v_rel))),
        AttitudeMode::RadialIn => or_up(-v_rel.cross(r.cross(v_rel))),
        AttitudeMode::SurfaceNormal | AttitudeMode::SurfaceAntiNormal => {
            let east = DVec3::Z.cross(up).normalize_or_zero();
            let north = up.cross(east);
            if matches!(att, AttitudeMode::SurfaceNormal) {
                north
            } else {
                -north
            }
        }
        AttitudeMode::SurfaceRadialOut => up,
        AttitudeMode::SurfaceRadialIn => -up,
        AttitudeMode::PitchHeading {
            pitch_deg,
            heading_deg,
        } => {
            let east = DVec3::Z.cross(up).normalize_or_zero();
            let north = up.cross(east);
            let (p, h) = (pitch_deg.to_radians(), heading_deg.to_radians());
            (p.cos() * (h.cos() * north + h.sin() * east) + p.sin() * up).normalize_or_zero()
        }
        AttitudeMode::Fixed(d) => or_up(DVec3::new(d.x, d.y, d.z)),
        // the server turns toward the burn; the readout's facing shows it
        AttitudeMode::Maneuver => or_up(v_rel),
        // SAS off holds nothing; the readout's facing shows where it points
        AttitudeMode::Free | AttitudeMode::Target | AttitudeMode::AntiTarget => or_up(v_rel),
    }
}

/// Parts gone after `fired` stages: decouplers in the fired stages and everything hanging below them.
/// Stages fire from the highest stage id down (`ose_data::staging`).
pub fn jettisoned(craft: &Craft, fired: usize, is_decoupler: &dyn Fn(&str) -> bool) -> Vec<bool> {
    let n = craft.parts.len();
    let mut gone = vec![false; n];
    let mut order: Vec<usize> = (0..craft.stages.len()).collect();
    order.sort_by(|a, b| b.cmp(a));
    order.retain(|&s| !craft.stages[s].is_empty());
    let mut roots = Vec::new();
    for &s in order.iter().take(fired) {
        for &pi in &craft.stages[s] {
            if pi < n && is_decoupler(&craft.parts[pi].part_id) {
                roots.push(pi);
            }
        }
    }
    // Mark each decoupler and its descendants.
    for root in roots {
        gone[root] = true;
        loop {
            let mut changed = false;
            for i in 0..n {
                if !gone[i] {
                    if let Some(p) = craft.parts[i].parent {
                        if p < n && gone[p] {
                            gone[i] = true;
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }
    gone
}

pub use crate::camera_modes::{is_stable_orbit, CameraMode};

/// The camera starts south-south-east of the craft looking north (yaw from north toward east): on the pad
/// that is the side a rocket's top faces (it stands top to the south), so as in the original D turns it to
/// the right on screen (east) and W tips it away from the camera.
pub const DEFAULT_YAW: f64 = std::f64::consts::PI - 0.4;

use crate::orientation::fit_distance;

pub struct FlightView {
    pub mode: CameraMode,
    /// The flown vessel's distance from the KSC campus (m) while on Kerbin and low, else infinity: the pad's
    /// ambience fades with it.
    pub ksc_distance: f64,
    pub yaw: f64,
    pub pitch: f64,
    /// The mode the camera was framed in last frame and the camera's direction from the vessel then: when
    /// Auto switches frames (into orbital above the air) the view carries on from where it was.
    cam_frame: Option<(CameraMode, DVec3)>,
    /// Chase's lagging vessel frame and the game time it was last moved, s.
    chase: Option<(DQuat, f64)>,
    pub distance: f64,
    /// The vessel the camera distance was last fitted to, how many of its part models were loaded then and
    /// whether the server's part list had arrived: a new vessel (a launch, a switch) or Home fits the camera
    /// to the craft's size again, refined while its models and part list arrive, until the player zooms.
    framed: Option<(u64, usize, bool)>,
    auto_fit: bool,
    /// The camera context's zoom and pitch limits (`camera_modes::flight_camera_limits`).
    limits: crate::camera_modes::CameraLimits,
    spins: HashMap<String, Spin>,
    ksc: Option<(DVec3, DQuat)>,
    ksc_scene_req: bool,
    ksc_scene: std::rc::Rc<std::cell::RefCell<Option<crate::ksc3d::KscScene>>>,
    /// Part flex of the last two distinct snapshots and when the newer one arrived (ms), for interpolation.
    flex_prev: FlexMap,
    flex_cur: FlexMap,
    flex_since_ms: f64,
    /// A walking Kerbal: last model-frame position and time (ms), smoothed speed (m/s) and stride phase.
    walk_last: Option<(DVec3, f64)>,
    walk_speed: f64,
    /// A Kerbal's smoothed speed along its up (m/s, + climbing): picks the ladder clip.
    climb_speed: f64,
    walk_phase: f64,
    /// The flown Kerbal's animator (KSP2's EVA states and cross-fades), whether it stood on something last
    /// frame, and when a flag plant was asked for (ms).
    kerbal_anim: Option<crate::kerbal_anim::Machine>,
    kerbal_was_landed: bool,
    flag_planted_ms: std::cell::Cell<Option<f64>>,
    /// The player asked the flown Kerbal to jump (KSP2's tJump trigger), taken by the animator's next frame.
    jump_asked: std::cell::Cell<bool>,
    /// The flown Kerbal as last drawn, for the e2e hook `data-ose-kerbal`: animator state, heading (degrees from
    /// north) and lean from upright (degrees).
    kerbal_pose: Option<(crate::kerbal_anim::State, f64, f64)>,
    /// How far the flown vessel's wheels have rolled (m, signed by the drive direction) and when last updated.
    wheel_travel: f64,
    wheel_last_ms: f64,
    deployments: HashMap<(u64, usize), crate::animation::Deployment>,
    deployment_cursors: HashMap<(u64, usize), (usize, f32)>,
    pub audio_events: Vec<String>,
    /// Each open parachute's canopy direction and sway, by (vessel, part).
    chute_looks: HashMap<(u64, usize), ChuteLook>,
    gimbals: HashMap<(u64, usize), crate::gimbal::Driver>,
    /// Craft axes and local horizon of the last frame, for the navball.
    /// Height above the ground under the vessel (the altimeter's terrain mode), once the body's map is loaded.
    pub agl_m: Option<f64>,
    /// The compass heading the camera looks along (degrees, clockwise from north), from the last frame: a
    /// Kerbal on the ground walks relative to it, as the original's.
    pub look_heading_deg: Option<f64>,
    /// The camera's forward and up from the last frame in the vessel's own axes (right, facing, roll
    /// reference): a Kerbal's jetpack pushes along the camera and turns to face it (protocol 82).
    pub look_local: Option<(DVec3, DVec3)>,
    /// Part boxes relative to the camera (craft part index, min, max) and the camera's forward and up from
    /// the last frame, for picking a part under the pointer (the part window on right click).
    pick_boxes: Vec<(usize, DVec3, DVec3)>,
    /// Per part: model name and pose relative to the camera, for rays against its drawn shape.
    pick_poses: Vec<(usize, String, DVec3, DQuat)>,
    /// The part under the pointer and the part whose window is open: both drawn lit, as the original's
    /// highlights.
    pub hovered: Option<usize>,
    pub selected: Option<usize>,
    pick_cam: (DVec3, DVec3),
    /// The vessel's centre and a point 5 m along its nose on screen (device pixels), last frame: lets a test
    /// see which way a key turns the craft as the player sees it.
    pub nose_screen: Option<((f64, f64), (f64, f64))>,
    pub guidance_screen: Option<(f64, f64)>,
    pub port_screen: Option<(f64, f64)>,
    /// Each of `FlightInput::sites` on screen (x, y, device px) with its distance from the vessel (m), or
    /// `None` behind the body or the camera.
    pub site_screens: Vec<Option<(f64, f64, f64)>>,
    /// Terrain, ocean, sky and clouds of the body (planet.rs), created with the first frame.
    planet: Option<crate::planet::PlanetRenderer>,
    fx_nozzles: std::rc::Rc<std::cell::RefCell<HashMap<String, Vec<Nozzle>>>>,
    fx_requested: bool,
    fx_context: Option<(u64, String)>,
    ground_radius: f64,
    launch_origin: Option<DVec3>,
    /// The aero overlay (F12): lift and drag arrows on screen this frame, device pixels (tail, tip, lift).
    pub aero_segments: Vec<([f64; 2], [f64; 2], bool)>,
    crash_fx: crate::particles::CrashFx,
    effect_edges: crate::particles::EffectEdges,
    /// When each shaped fairing's panels came off (part index -> ms), to send them away.
    fairing_off_ms: HashMap<usize, f64>,
    bursts: crate::particles::Bursts,
    last_surface_speed: f64,
    last_footstep: f64,
}

impl Default for FlightView {
    fn default() -> Self {
        Self::new()
    }
}

/// What the flight view needs from the app for one frame.
pub struct FlightInput<'a> {
    /// Smoothed inertial nose/top for presentation; the vessel readout remains authoritative.
    pub attitude: Option<(DVec3, DVec3)>,
    pub vessel: &'a VesselState,
    /// Vessel and body star-space positions, body star-space velocity, at `ut`.
    pub vessel_pos: DVec3,
    /// Other vessels near this one, drawn in full when their craft is known.
    pub nearby_vessels: &'a [NearVessel<'a>],
    /// What the flown vessel is when it has no craft: a Kerbal on EVA, a flag, or an unknown craft.
    pub stand: Stand,
    pub vessel_vel: DVec3,
    pub body_pos: DVec3,
    pub body_vel: DVec3,
    pub star_pos: DVec3,
    pub body_id: &'a str,
    pub body_radius: f64,
    /// The body's gravitational parameter, m^3/s^2 (the EVA animator's fGravity).
    pub body_mu: f64,
    pub atmosphere_m: f64,
    /// The body's sphere of influence radius, m (infinite for the star).
    pub soi_m: f64,
    pub ut: f64,
    pub craft: Option<&'a Craft>,
    /// The guids of the parts the server says the vessel still has (its current craft); parts of `craft`
    /// not among them have been staged away or broken off. `None` before it arrives: stage counting then.
    pub present: Option<&'a std::collections::HashSet<String>>,
    /// The owner's agency colours, for parts and crafts without their own.
    pub paint: Option<ose_data::craft::Paint>,
    pub is_decoupler: &'a dyn Fn(&str) -> bool,
    /// Planned maneuver for this vessel: prograde, normal and radial delta-v, m/s.
    pub maneuver: Option<(f64, f64, f64)>,
    /// Direction to the target vessel in the body's inertial frame, for the navball's target markers.
    pub target: Option<DVec3>,
    /// Advisory star-space staging / encounter point and selected port, independent of maneuvers.
    pub guidance_point: Option<DVec3>,
    pub port_point: Option<DVec3>,
    /// Body spin from the server's `BodyRotation` (protocol 9); the embedded system file otherwise.
    pub spin: Option<Spin>,
    /// Wall clock, ms (flex interpolation).
    pub now_ms: f64,
    /// Every other body that can hide the sun: star-space position and radius (m), and the star's radius.
    pub others: &'a [(DVec3, f64)],
    pub star_radius: f64,
    /// Aero overlay forces from the readout (protocol 39): part, lift and drag, kN, body-inertial.
    pub aero: &'a [(u16, ose_math::DVec3, ose_math::DVec3)],
    /// Colony sites on this body (latitude, longitude, degrees), for their markers in the view.
    pub sites: &'a [(f64, f64)],
}

fn quat_from_basis(x: DVec3, y: DVec3, z: DVec3) -> DQuat {
    DQuat::from_mat3(&DMat3::from_cols(x, y, z)).normalize()
}

impl FlightView {
    /// The flown Kerbal plants a flag (KSP2's tPlantFlag): its animator plays the plant.
    pub fn plant_flag(&self, now_ms: f64) {
        self.flag_planted_ms.set(Some(now_ms));
    }

    /// The flown Kerbal jumps from the ground: its animator takes off (KSP2's tJump, set with the jump input
    /// rather than read from the Kerbal's climb, which the push reaches only once it is in the air).
    pub fn jump(&self) {
        self.jump_asked.set(true);
    }

    /// The flown Kerbal as last drawn: `state=<animator state>;heading=<deg>;lean=<deg>`, or `None`.
    pub fn kerbal_pose(&self) -> Option<String> {
        self.kerbal_pose
            .map(|(s, h, l)| format!("state={s:?};heading={h:.1};lean={l:.1}"))
    }

    /// The planet renderer (made on first use), shared with the map view so the focused body looks the same
    /// there as in flight.
    pub fn planet_renderer(&mut self, gpu: &Renderer) -> &mut crate::planet::PlanetRenderer {
        self.planet
            .get_or_insert_with(|| crate::planet::PlanetRenderer::new(gpu))
    }

    pub fn new() -> FlightView {
        FlightView {
            aero_segments: Vec::new(),
            mode: CameraMode::Auto,
            ksc_distance: f64::INFINITY,
            yaw: DEFAULT_YAW,
            pitch: 0.25,
            cam_frame: None,
            chase: None,
            distance: 35.0,
            framed: None,
            auto_fit: true,
            limits: crate::camera_modes::flight_camera_limits(false, false),
            spins: body_spins(),
            ksc: None,
            ksc_scene_req: false,
            ksc_scene: Default::default(),
            flex_prev: HashMap::new(),
            flex_cur: HashMap::new(),
            flex_since_ms: 0.0,
            walk_last: None,
            walk_speed: 0.0,
            climb_speed: 0.0,
            walk_phase: 0.0,
            kerbal_anim: None,
            kerbal_was_landed: true,
            flag_planted_ms: std::cell::Cell::new(None),
            jump_asked: std::cell::Cell::new(false),
            kerbal_pose: None,
            wheel_travel: 0.0,
            wheel_last_ms: 0.0,
            deployments: HashMap::new(),
            deployment_cursors: HashMap::new(),
            audio_events: Vec::new(),
            chute_looks: HashMap::new(),
            gimbals: HashMap::new(),
            agl_m: None,
            look_heading_deg: None,
            look_local: None,
            pick_boxes: Vec::new(),
            pick_poses: Vec::new(),
            hovered: None,
            selected: None,
            pick_cam: (DVec3::NEG_Z, DVec3::Y),
            nose_screen: None,
            guidance_screen: None,
            port_screen: None,
            site_screens: Vec::new(),
            planet: None,
            fx_nozzles: Default::default(),
            fx_requested: false,
            fx_context: None,
            ground_radius: 0.0,
            launch_origin: None,
            crash_fx: Default::default(),
            effect_edges: Default::default(),
            fairing_off_ms: HashMap::new(),
            bursts: Default::default(),
            last_surface_speed: 0.0,
            last_footstep: 0.0,
        }
    }

    /// Take a new flex snapshot when it differs from the last one, and return each part's interpolated
    /// (rotation vector, offset) in the craft's Unity frame, exaggerated for display.
    fn flex_now(&mut self, flex: &[ose_net::PartFlex], now_ms: f64) -> FlexMap {
        let incoming: FlexMap = flex
            .iter()
            .map(|f| (f.part, (f.rotation, f.offset_m)))
            .collect();
        if incoming != self.flex_cur {
            self.flex_prev = std::mem::replace(&mut self.flex_cur, incoming);
            self.flex_since_ms = now_ms;
        }
        // Render one snapshot behind: blend from the previous to the current over one interval.
        let t = ((now_ms - self.flex_since_ms) / SNAPSHOT_MS).clamp(0.0, 1.0) as f32;
        let k = FLEX_EXAGGERATION as f32;
        let mut out = FlexMap::new();
        let zero = ([0.0f32; 3], [0.0f32; 3]);
        let keys: std::collections::HashSet<u16> = self
            .flex_prev
            .keys()
            .chain(self.flex_cur.keys())
            .copied()
            .collect();
        for part in keys {
            let a = self.flex_prev.get(&part).copied().unwrap_or(zero);
            let b = self.flex_cur.get(&part).copied().unwrap_or(zero);
            let lerp = |x: [f32; 3], y: [f32; 3]| {
                [
                    (x[0] + (y[0] - x[0]) * t) * k,
                    (x[1] + (y[1] - x[1]) * t) * k,
                    (x[2] + (y[2] - x[2]) * t) * k,
                ]
            };
            out.insert(
                part,
                (
                    cap(lerp(a.0, b.0), FLEX_MAX_RAD),
                    cap(lerp(a.1, b.1), FLEX_MAX_M),
                ),
            );
        }
        out
    }

    /// Turn the camera round the vessel by `dyaw` and `dpitch` radians (`interaction::flight_orbit_degrees`).
    pub fn orbit(&mut self, dyaw: f64, dpitch: f64) {
        self.yaw -= dyaw;
        let p = self.limits.max_pitch_rad;
        self.pitch = (self.pitch + dpitch).clamp(-p, p);
    }

    /// The craft part under a pixel of the last frame (nearest box along the camera ray).
    pub fn pick(&self, gpu: &Renderer, x_px: f64, y_px: f64) -> Option<usize> {
        let (forward, up) = self.pick_cam;
        let right = forward.cross(up).normalize_or_zero();
        let cam_up = right.cross(forward).normalize_or_zero();
        let aspect = gpu.width as f64 / gpu.height.max(1) as f64;
        let ndc_x = x_px / gpu.width.max(1) as f64 * 2.0 - 1.0;
        let ndc_y = 1.0 - y_px / gpu.height.max(1) as f64 * 2.0;
        let t = (60f64.to_radians() * 0.5).tan();
        let dir = (forward + right * (ndc_x * t * aspect) + cam_up * (ndc_y * t)).normalize();
        crate::vab3d::pick_part(gpu, DVec3::ZERO, dir, &self.pick_boxes, &self.pick_poses)
    }

    pub fn zoom(&mut self, f: f64) {
        self.distance =
            (self.distance * f).clamp(self.limits.min_distance_m, self.limits.max_distance_m);
        self.auto_fit = false;
    }

    /// Home: the starting angles, and the distance fitted to the craft again on the next frame.
    pub fn reset_view(&mut self) {
        let d = FlightView::new();
        (self.yaw, self.pitch) = (d.yaw, d.pitch);
        if let Some((_, loaded, known)) = self.framed.as_mut() {
            (*loaded, *known) = (0, false);
        } else {
            self.distance = d.distance;
        }
        self.auto_fit = true;
    }

    /// Campus placement in the Kerbin model frame: launch pad 1's flame trench top on the pad site, turned
    /// so the other pads line up best.
    fn ksc_pose(&mut self, radius: f64) -> Option<(DVec3, DQuat)> {
        if let Some(p) = self.ksc {
            return Some(p);
        }
        if !self.ksc_scene_req {
            self.ksc_scene_req = true;
            let slot = self.ksc_scene.clone();
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(bytes) = crate::render::fetch_bytes("assets/ksc/scene.json").await {
                    if let Ok(s) = serde_json::from_slice::<crate::ksc3d::KscScene>(&bytes) {
                        *slot.borrow_mut() = Some(s);
                    }
                }
            });
        }
        let scene = self.ksc_scene.borrow().clone()?;
        let pad = |name: &str| {
            scene
                .buildings
                .iter()
                .find(|b| b.facility == name)
                .map(|b| {
                    DVec3::new(
                        (b.min[0] + b.max[0]) * 0.5,
                        b.max[1],
                        (b.min[2] + b.max[2]) * 0.5,
                    )
                })
        };
        // The spawn points are where the original stands a craft on each pad; the facility boxes are the
        // fallback for older exports.
        let local: Vec<Option<DVec3>> = (1..=4)
            .map(|k| {
                scene
                    .spawns
                    .get(&format!("LaunchPad_spawn_0{k}"))
                    .map(|p| DVec3::new(p[0], p[1], p[2]))
                    .or_else(|| pad(&format!("Launchpad_{k}")))
            })
            .collect();
        let l1 = local[0]?;
        let (lat, lon, alt) = KSC_PADS[0];
        let p1 = model_point(lat, lon, radius + alt);
        let up = p1.normalize();
        // Tangent basis at the pad: east-ish reference from the model's north pole.
        let north = (DVec3::Y - up * up.dot(DVec3::Y)).normalize_or_zero();
        let east = north.cross(up);
        // Best yaw: average the angle between local (campus x, z) and world (east, north) offsets between
        // pads 2-4. Their install sites keep the campus layout exactly (pad 2 to pad 4 is 3361 m east in
        // both), while pad 1's site sits about 850 m off that layout, so offsets from pad 1 skewed the yaw
        // by about 4.7 degrees and swung the far pads hundreds of metres.
        let (mut s, mut c) = (0.0, 0.0);
        let world = |k: usize| {
            let (la, lo, al) = KSC_PADS[k];
            model_point(la, lo, radius + al)
        };
        for (k, kl) in [(1usize, 2usize), (1, 3), (2, 3)] {
            let (Some(lk), Some(ll)) = (local[k], local[kl]) else {
                continue;
            };
            let w = world(kl) - world(k);
            let (we, wn) = (w.dot(east), w.dot(north));
            let d = ll - lk;
            // Campus horizontal plane: x and -z (glTF, Y up) as a right-handed (e, n) pair.
            let (le, ln) = (d.x, -d.z);
            let a_w = wn.atan2(we);
            let a_l = ln.atan2(le);
            s += (a_w - a_l).sin();
            c += (a_w - a_l).cos();
        }
        let yaw = s.atan2(c);
        // Local axes: x -> rotate(east, yaw), -z -> rotate(north, yaw), y -> up.
        let ex = east * yaw.cos() + north * yaw.sin();
        let en = -east * yaw.sin() + north * yaw.cos();
        let rot = quat_from_basis(ex, up, -en);
        let pos = p1 - rot * l1;
        self.ksc = Some((pos, rot));
        self.ksc
    }

    /// The campus in the model frame for the planet renderer: the footprint (all facility boxes, 300 m wider),
    /// which sinks the terrain under the campus model and keeps grass, trees and rocks off it, then each
    /// facility 100 m wider.
    /// Launch pad 1's floodlights for the frame: four lamps high on the pad's corners aimed at the craft's
    /// stand, `night` (0..1) bright, relative to the camera. The campus is at `kpos` turned by `krot`.
    fn pad_floods(
        &self,
        kpos: DVec3,
        krot: DQuat,
        cam: DVec3,
        night: f32,
    ) -> Vec<crate::render::LocalLight> {
        let scene = self.ksc_scene.borrow();
        let Some(stand) = scene
            .as_ref()
            .and_then(|s| s.spawns.get("LaunchPad_spawn_01"))
            .map(|p| DVec3::new(p[0], p[1], p[2]))
        else {
            return Vec::new();
        };
        let aim = stand + DVec3::new(0.0, 4.0, 0.0);
        [(-30.0, -30.0), (30.0, -30.0), (-30.0, 30.0), (30.0, 30.0)]
            .iter()
            .map(|&(x, z)| {
                let at = stand + DVec3::new(x, 24.0, z);
                crate::render::LocalLight {
                    pos: kpos + krot * at - cam,
                    range: 120.0,
                    dir: krot * (aim - at).normalize(),
                    cone_cos: 0.55,
                    color: [0.75 * night, 0.73 * night, 0.66 * night],
                }
            })
            .collect()
    }

    fn ksc_exclusions(&self, pos: DVec3, rot: DQuat) -> Vec<crate::planet_scatter::Exclusion> {
        let Some(foot) = self.ksc_exclusion(pos, rot) else {
            return Vec::new();
        };
        let scene = self.ksc_scene.borrow();
        let Some(scene) = scene.as_ref() else {
            return Vec::new();
        };
        let mut out = vec![foot];
        let m = 100.0;
        for b in &scene.buildings {
            out.push(crate::planet_scatter::Exclusion {
                origin: pos.to_array(),
                ax: (rot * DVec3::X).to_array(),
                az: (rot * DVec3::Z).to_array(),
                x: [b.min[0] - m, b.max[0] + m],
                z: [b.min[2] - m, b.max[2] + m],
                props: true,
            });
        }
        out
    }

    /// The campus footprint (all facility boxes, 300 m wider) in the model frame.
    fn ksc_exclusion(&self, pos: DVec3, rot: DQuat) -> Option<crate::planet_scatter::Exclusion> {
        let scene = self.ksc_scene.borrow();
        let scene = scene.as_ref()?;
        let (mut x0, mut x1, mut z0, mut z1) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
        for b in &scene.buildings {
            x0 = x0.min(b.min[0]);
            x1 = x1.max(b.max[0]);
            z0 = z0.min(b.min[2]);
            z1 = z1.max(b.max[2]);
        }
        if x0 > x1 {
            return None;
        }
        let m = 300.0;
        let ax = rot * DVec3::X;
        let az = rot * DVec3::Z;
        Some(crate::planet_scatter::Exclusion {
            origin: pos.to_array(),
            ax: ax.to_array(),
            az: az.to_array(),
            x: [x0 - m, x1 + m],
            z: [z0 - m, z1 + m],
            props: false,
        })
    }

    /// Kerbin to the sun. `None` until the campus placement is known.
    pub fn ksc_sun(
        &mut self,
        body_radius: f64,
        to_sun: DVec3,
        spin: Option<Spin>,
        ut: f64,
    ) -> Option<DVec3> {
        let spin = spin.or_else(|| self.spins.get("Kerbin").copied())?;
        let (_, krot) = self.ksc_pose(body_radius)?;
        // An inertial point on the pad: body-fixed latitude and longitude turned back by the spin.
        let (lat, lon, alt) = KSC_PADS[0];
        let ang = (lon.to_radians()) + spin.angle(ut);
        let (la, rr) = (lat.to_radians(), body_radius + alt);
        let r = DVec3::new(la.cos() * ang.cos(), la.cos() * ang.sin(), la.sin()) * rr;
        let d = dir_to_model(r, to_sun.normalize_or_zero(), spin, ut);
        Some((krot.inverse() * d).normalize_or_zero())
    }

    /// Kerbin behind the KSC screen: the planet renderer prepared for a camera at `cam_local` in the campus
    /// frame (metres, glTF axes) with the sun along `sun_local`. Returns the campus's rotation into the planet's
    /// model frame and the vegetation and rocks around, once the planet is ready to draw; the planet itself
    /// is `ksc_planet_pass`.
    pub fn ksc_planet(
        &mut self,
        gpu: &mut Renderer,
        body_radius: f64,
        cam_local: DVec3,
        sun_local: DVec3,
        now_ms: f64,
    ) -> Option<(DQuat, Vec<DrawItem>)> {
        let (kpos, krot) = self.ksc_pose(body_radius)?;
        let cam = kpos + krot * cam_local;
        let sun = (krot * sun_local).normalize_or_zero();
        // The terrain under the campus is sunk only once its model is there to cover it (see `frame`).
        let ex = if gpu.has_model("ksc") {
            self.ksc_exclusions(kpos, krot)
        } else {
            Vec::new()
        };
        let planet = self
            .planet
            .get_or_insert_with(|| crate::planet::PlanetRenderer::new(gpu));
        planet.set_exclusions(ex);
        let view = crate::planet::PlanetView {
            body_id: "Kerbin",
            radius_m: body_radius,
            cam,
            sun,
            time_s: now_ms / 1000.0,
            occluders: &[],
            sun_radius_rad: 0.0047,
        };
        // Not until the atmosphere tables are in as well: before they arrive the sky draws black with stars
        // over the campus (the scripted pilot's KSC shot right after loading).
        if !planet.prepare(gpu, &view) || planet.atmosphere_pending("Kerbin") {
            return None;
        }
        let items = planet.scatter_items(gpu, &view);
        Some((krot, items))
    }

    /// The planet pass for the KSC screen, after `ksc_planet` returned it ready.
    pub fn ksc_planet_pass(&self) -> Option<&dyn crate::render::ExtraPass> {
        self.planet
            .as_ref()
            .map(|p| p as &dyn crate::render::ExtraPass)
    }

    /// Draw the flight scene; returns the vessel's altitude above the sphere for the HUD.
    pub fn frame(&mut self, gpu: &mut Renderer, inp: &FlightInput) -> bool {
        self.kerbal_pose = None;
        let spin = inp.spin.unwrap_or_else(|| {
            self.spins.get(inp.body_id).copied().unwrap_or(Spin {
                period_s: 0.0,
                initial_deg: 0.0,
            })
        });
        let r = inp.vessel_pos - inp.body_pos;
        let v_rel = inp.vessel_vel - inp.body_vel;
        let pos = to_model(r, spin, inp.ut);
        let up = pos.normalize_or_zero();
        self.agl_m = self
            .planet
            .as_ref()
            .and_then(|p| p.ground_m(inp.body_id, up))
            .map(|g| r.length() - inp.body_radius - g);
        let att = inp
            .vessel
            .flight
            .as_ref()
            .map(|f| f.attitude)
            .unwrap_or(AttitudeMode::Up);
        let landed = inp
            .vessel
            .flight
            .as_ref()
            .map(|f| matches!(f.situation, ose_net::FlightSituation::Landed))
            .unwrap_or(false);
        let dir_i = if landed {
            r.normalize_or_zero()
        } else {
            attitude_dir(&att, r, v_rel, spin)
        };
        // The server's actual facing and roll reference (protocol 9) when present; the hold otherwise.
        let g = |d: ose_math::DVec3| DVec3::new(d.x, d.y, d.z);
        let (facing, roll) = inp.attitude.unwrap_or_else(|| match &inp.vessel.flight {
            Some(f) if g(f.facing).length() > 0.5 => (g(f.facing), g(f.roll_ref)),
            _ => (dir_i, DVec3::ZERO),
        });
        let dir = dir_to_model(r, facing, spin, inp.ut);
        let dir = if dir.length() > 0.5 { dir } else { up };
        let roll_m = if roll.length() > 0.5 {
            dir_to_model(r, roll, spin, inp.ut)
        } else {
            DVec3::ZERO
        };
        // Craft +Y along the facing, craft +Z (a pod's windows) along the roll reference.
        let z = (roll_m - dir * roll_m.dot(dir)).normalize_or_zero();
        let vessel_rot = if z.length() > 0.5 {
            quat_from_basis(dir.cross(z), dir, z)
        } else {
            DQuat::from_rotation_arc(DVec3::Y, dir)
        };

        // Chase camera in the local horizon frame.
        let north = (DVec3::Y - up * up.dot(DVec3::Y)).normalize_or_zero();
        let east = north.cross(up);

        // The camera's frame for the mode: (forward-ish, right-ish, up) axes the yaw and pitch turn around.
        let o = &inp.vessel.orbit;
        let stable = is_stable_orbit(
            o.semi_major_axis_m,
            o.eccentricity,
            inp.body_radius,
            inp.atmosphere_m,
            inp.soi_m,
        );
        // the camera context's limits, held every frame as KSP2's `ClampGimbalState` holds them
        self.limits = crate::camera_modes::flight_camera_limits(
            stable,
            inp.vessel.flight.as_ref().is_some_and(|f| f.eva),
        );
        self.distance = self
            .distance
            .clamp(self.limits.min_distance_m, self.limits.max_distance_m);
        self.pitch = self
            .pitch
            .clamp(-self.limits.max_pitch_rad, self.limits.max_pitch_rad);
        let mode = match self.mode {
            CameraMode::Auto if stable => CameraMode::Celestial,
            CameraMode::Auto => CameraMode::Horizon,
            m => m,
        };
        // Chase follows the vessel's frame by `Slerp(prev, now, 3 x dt)` in game time (it keeps up at warp)
        let chase_rot = match self.chase {
            Some((prev, t)) if mode == CameraMode::Chase => prev
                .slerp(vessel_rot, (3.0 * (inp.ut - t).max(0.0)).min(1.0))
                .normalize(),
            _ => vessel_rot,
        };
        self.chase = Some((chase_rot, inp.ut));
        let frame = |b_up: DVec3, hint: DVec3| {
            let b_n = (hint - b_up * b_up.dot(hint)).normalize_or_zero();
            (b_up.length() > 0.5 && b_n.length() > 0.5).then(|| (b_n, b_up.cross(b_n), b_up))
        };
        let (b_n, b_e, b_u) = match mode {
            // the body's own axes, its north pole up (the model frame turns with the body)
            CameraMode::Celestial | CameraMode::Capture => frame(DVec3::Y, DVec3::Z),
            CameraMode::Chase => frame(chase_rot * DVec3::Y, chase_rot * DVec3::Z),
            CameraMode::Body => frame(vessel_rot * DVec3::Y, vessel_rot * DVec3::Z),
            // Horizon: straight out from the body up, north ahead
            _ => None,
        }
        .unwrap_or((north, east, up));
        // A new frame (Auto entering or leaving orbital, a mode key): keep the camera where it was by
        // re-expressing its direction in the new frame, instead of jumping to the same angles in it.
        if let Some((m, prev)) = self.cam_frame {
            if m != mode && prev.length() > 0.5 {
                self.pitch = prev.dot(b_u).clamp(-1.0, 1.0).asin();
                self.yaw = prev.dot(b_e).atan2(prev.dot(b_n));
            }
        }
        let cam_up = b_u;
        let offs = self.pitch.cos() * (self.yaw.cos() * b_n + self.yaw.sin() * b_e)
            + self.pitch.sin() * b_u;
        self.cam_frame = Some((mode, offs));
        let look = -offs - up * (-offs).dot(up);
        self.look_local = (z.length() > 0.5).then(|| {
            let right = dir.cross(z);
            let local = |v: DVec3| DVec3::new(v.dot(right), v.dot(dir), v.dot(z));
            (local(-offs), local(cam_up))
        });
        self.look_heading_deg = (look.length() > 1e-3).then(|| {
            look.dot(east)
                .atan2(look.dot(north))
                .to_degrees()
                .rem_euclid(360.0)
        });
        // After a crash the vessel point is the impact: look at the wreck scattered round it instead, from
        // far enough out to take it all in, and never from under the ground.
        let crashed = inp
            .vessel
            .flight
            .as_ref()
            .is_some_and(|f| f.situation == ose_net::FlightSituation::Crashed);
        let (mut focus, mut distance) = (pos, self.distance);
        if crashed {
            // the crash site with its fire and smoke, not a close-up of the grass at the impact
            distance = distance.max(90.0);
            let pieces: Vec<DVec3> = inp
                .nearby_vessels
                .iter()
                .map(|n| to_model(n.pos - inp.body_pos, spin, inp.ut))
                .filter(|p| (*p - pos).length() < 1_500.0)
                .collect();
            if !pieces.is_empty() {
                focus = pieces.iter().copied().sum::<DVec3>() / pieces.len() as f64;
                let spread = pieces
                    .iter()
                    .map(|p| (*p - focus).length())
                    .fold(0.0, f64::max);
                distance = distance.max((spread * 2.5 + 25.0).min(800.0));
            }
        }
        let mut cam = focus + offs * distance;
        if crashed && self.ground_radius > 0.0 && cam.length() < self.ground_radius + 3.0 {
            cam = cam.normalize_or_zero() * (self.ground_radius + 3.0);
        }
        let look = (focus - cam).normalize_or_zero();
        let alt = r.length() - inp.body_radius;
        let near = (distance * 0.02).clamp(0.3, 5_000.0);
        let far = (distance * 50.0).clamp(4.0e6, 5.0e8);
        gpu.set_camera(look, cam_up, 60f64.to_radians(), near, far);
        self.pick_cam = (look, cam_up);
        self.nose_screen = gpu
            .project(pos - cam)
            .zip(gpu.project(pos - cam + dir * 5.0));
        self.guidance_screen = inp
            .guidance_point
            .and_then(|p| gpu.project(to_model(p - inp.body_pos, spin, inp.ut) - cam));
        self.port_screen = inp
            .port_point
            .and_then(|p| gpu.project(to_model(p - inp.body_pos, spin, inp.ut) - cam));
        self.site_screens = inp
            .sites
            .iter()
            .map(|&(lat, lon)| {
                let dir = model_point(lat, lon, 1.0);
                let ground = self
                    .planet
                    .as_ref()
                    .and_then(|p| p.ground_m(inp.body_id, dir))
                    .unwrap_or(0.0);
                let at = dir * (inp.body_radius + ground + SITE_MARKER_ABOVE_M);
                crate::colonies_ui::site_on_screen(at.to_array(), cam.to_array())?;
                let (x, y) = gpu.project(at - cam)?;
                Some((x, y, (at - pos).length()))
            })
            .collect();
        self.pick_boxes.clear();
        self.pick_poses.clear();

        let sun = dir_to_model(
            r,
            (inp.star_pos - inp.body_pos).normalize_or_zero(),
            spin,
            inp.ut,
        );
        // Soft occlusion in creases and at the feet of things (SBS-V4).
        gpu.set_ao(0.55);
        // Sun shadows around what the camera looks at: the craft on itself, on the pad and the ground.
        gpu.set_shadow(
            focus - cam,
            (distance * 1.5 + 20.0).clamp(25.0, 4_000.0),
            2_000.0,
            sun,
        );
        let mut items: Vec<DrawItem> = Vec::new();
        // Fuel lines and struts: the span between each pair of anchors.
        let mut link_lines: Vec<crate::render::LineItem> = Vec::new();
        let context = (inp.vessel.id, inp.body_id.to_string());
        if self.fx_context.as_ref() != Some(&context) {
            self.fx_context = Some(context);
            self.ground_radius = inp.body_radius;
            self.launch_origin = None;
            self.crash_fx = Default::default();
            self.effect_edges = Default::default();
            self.bursts = Default::default();
            self.last_surface_speed = 0.0;
            self.last_footstep = inp.ut;
        }
        if landed {
            self.ground_radius = pos.length();
            self.launch_origin = Some(pos);
        }
        if !self.fx_requested {
            self.fx_requested = true;
            let slot = self.fx_nozzles.clone();
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(bytes) = crate::render::fetch_bytes("assets/fx/engines.json").await {
                    if let Ok(nozzles) = serde_json::from_slice(&bytes) {
                        *slot.borrow_mut() = nozzles;
                    }
                }
            });
        }
        let mut engine_draws = Vec::new();
        if let Some(f) = &inp.vessel.flight {
            let crashed = f.situation == ose_net::FlightSituation::Crashed;
            // The source's surface-impact event is separate from its fuel explosion.
            if self.effect_edges.rising(0, 0, landed || crashed) && self.last_surface_speed > 1.0 {
                let environment = if f.atmosphere_density > 0.01 {
                    "atmosphere"
                } else {
                    "vacuum"
                };
                let surface =
                    if matches!(inp.body_id, "Kerbin" | "Laythe" | "Eve") && f.altitude_m < 1.0 {
                        "liquid"
                    } else {
                        "solid"
                    };
                self.bursts.queue(
                    format!("fx_surfaceImpact_{surface}_noFuel_{environment}"),
                    glam::DMat4::from_rotation_translation(
                        DQuat::from_rotation_arc(DVec3::Y, up),
                        pos + up,
                    ),
                    inp.ut,
                    self.last_surface_speed,
                );
            }
            if let Some(hit) = self.crash_fx.update_fuel(
                crashed,
                crate::particles::fuel_type(&f.resources, f.propellant_t),
                inp.ut,
                pos.to_array(),
            ) {
                let impact = DVec3::from_array(hit.position);
                engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                    gimbal_poses: Vec::new(),
                    gimbal: DQuat::IDENTITY,
                    instance: 0x2000000000000000 | inp.vessel.id,
                    part: if f.eva {
                        "fx_kerbal_poof_default".into()
                    } else {
                        format!(
                            "fx_explosion_{}_{}",
                            hit.fuel,
                            if f.atmosphere_density > 0.01 {
                                "atmosphere"
                            } else {
                                "vacuum"
                            }
                        )
                    },
                    model: glam::DMat4::from_rotation_translation(
                        DQuat::from_rotation_arc(DVec3::Y, impact.normalize_or_zero()),
                        impact + impact.normalize_or_zero() - cam,
                    ),
                    throttle: 1.0,
                    commanded: 1.0,
                    pressure: crate::particles::pressure_multiplier(f.static_pressure_kpa),
                    atmosphere_density: f.atmosphere_density,
                    gravity_mps2: f.gravity_mps2,
                    relative_velocity: f.surface_speed_mps,
                    mode: 0,
                    time: inp.now_ms * 0.001,
                    simulation_time: inp.ut,
                    vapor: None,
                    reentry: None,
                    thrust_kn: 0.0,
                    distance_from_spawn: 0.0,
                    vertical_deviation: 1.0,
                });
            }
        }

        // The body: the planet renderer's terrain, ocean, sky and clouds once its assets are in; until then the
        // scaled sphere, sunk by 1.5 km so its facets stay under the campus ground near the KSC.
        // Bodies that can hide the sun from here, in the model frame, biggest in the sky first.
        let mut occluders: Vec<(DVec3, f64)> = inp
            .others
            .iter()
            .map(|(p, rad)| (to_model(*p - inp.body_pos, spin, inp.ut), *rad))
            .collect();
        occluders.sort_by(|a, b| {
            let sa = b.1 / (b.0 - cam).length().max(1.0);
            let sb = a.1 / (a.0 - cam).length().max(1.0);
            sa.partial_cmp(&sb).unwrap_or(std::cmp::Ordering::Equal)
        });
        occluders.truncate(4);
        let sun_radius_rad = (inp.star_radius / (inp.star_pos - inp.vessel_pos).length().max(1.0))
            .clamp(0.0, 1.0)
            .asin();
        let planet = self
            .planet
            .get_or_insert_with(|| crate::planet::PlanetRenderer::new(gpu));
        let planet_ready = planet.prepare(
            gpu,
            &crate::planet::PlanetView {
                body_id: inp.body_id,
                radius_m: inp.body_radius,
                cam,
                sun,
                time_s: inp.now_ms / 1000.0,
                occluders: &occluders,
                sun_radius_rad,
            },
        );
        let body_model = format!("body:{}", inp.body_id);
        if !planet_ready {
            gpu.request_model(&body_model, &format!("assets/bodies/{}.glb", inp.body_id));
        }
        if let Some(m) = gpu.model(&body_model).filter(|_| !planet_ready) {
            let sunk = if alt < 40_000.0 { 1500.0 } else { 0.0 };
            let scale = (inp.body_radius - sunk) / m.mesh_radius.max(1e-9);
            let mut it = DrawItem::lit(body_model.clone(), -cam, DQuat::IDENTITY, scale, sun);
            it.ambient = 0.12;
            it.mirror_z = true;
            items.push(it);
        }
        // The KSC campus on Kerbin while low enough to matter.
        self.ksc_distance = f64::INFINITY;
        // The pad's floodlights at night (lit into the local lamps with the craft's own).
        let mut pad_floods: Vec<crate::render::LocalLight> = Vec::new();
        // It stays drawn for as long as the terrain is sunk under it (up to 30 km on the way up): between the two
        // the sunken footprint showed as a pale hole where the campus had been.
        let sunk = self.planet.as_ref().is_some_and(|p| p.has_exclusions());
        if inp.body_id == "Kerbin" && (alt < 25_000.0 || (sunk && alt <= 30_000.0)) {
            if let Some((kpos, krot)) = self.ksc_pose(inp.body_radius) {
                self.ksc_distance = (kpos - pos).length();
                // No grass on the campus and no trees or rocks on its facilities, runways and pads (the original
                // draws the campus over its own ground); see ksc_exclusions.
                // Only once the campus model can be drawn over it: the footprint's terrain is sunk 20 m, and
                // while the model was still loading that hole lay under the sea, a pale sheet of shallow water
                // over the land round the KSC.
                gpu.request_model("ksc", "assets/ksc/ksc.glb");
                let ex = if gpu.has_model("ksc") {
                    self.ksc_exclusions(kpos, krot)
                } else {
                    Vec::new()
                };
                if let Some(p) = self.planet.as_mut() {
                    p.set_exclusions(ex);
                }
                if gpu.has_model("ksc") {
                    let mut it = DrawItem::lit("ksc".into(), kpos - cam, krot, 1.0, sun);
                    it.ambient = 0.38;
                    it.sun = SUN_GAIN;
                    // At night the campus's windows and lamps come on as on the KSC screen, and the pad's
                    // floodlights light the pad and the craft standing on it, as KSP2's do.
                    let elev = sun.normalize_or_zero().dot(kpos.normalize_or_zero());
                    let night = ((0.05 - elev) / 0.15).clamp(0.0, 1.0);
                    it.glow = night as f32;
                    if night > 0.0 && (kpos - pos).length() < 20_000.0 {
                        pad_floods = self.pad_floods(kpos, krot, cam, night as f32);
                    }
                    items.push(it);
                }
            }
        } else if inp.body_id != "Kerbin" || alt > 30_000.0 {
            // Without the campus drawn, the terrain is no longer sunk under it (that left a sunken rectangle
            // seen from orbit); 30 km rather than 25 so the two do not flap about one altitude.
            if let Some(p) = self.planet.as_mut() {
                p.set_exclusions(Vec::new());
            }
        }
        // Parts in space get more ambient: with only the sun, a craft between it and the camera (or in the
        // planet's shadow) went black against black, and players could not find their probes in orbit.
        let part_ambient = if alt > inp.atmosphere_m.max(20_000.0) {
            0.45
        } else {
            0.25
        };
        // How much of the star the craft sees: a moon or planet in front of it dims its parts as it does the
        // ground (planet.rs, the planet thread's eclipse test).
        let sun_share =
            crate::planet::eclipse_visible(pos, sun, &occluders, sun_radius_rad) as f32 * SUN_GAIN;
        // Air streams past opposite the surface velocity; open chutes trail into it.
        let trail = {
            let v_surf = v_rel - DVec3::new(0.0, 0.0, spin.omega()).cross(r);
            if v_surf.length() > 1.0 {
                dir_to_model(r, -v_surf, spin, inp.ut)
            } else {
                up
            }
        };
        let readout = inp.vessel.flight.as_ref();
        if let Some(f) = readout {
            let dt = ((inp.now_ms - self.wheel_last_ms) / 1000.0).clamp(0.0, 0.25);
            if f.situation == ose_net::FlightSituation::Landed {
                let sign = if f.drive_speed_mps < 0.0 { -1.0 } else { 1.0 };
                self.wheel_travel += sign * f.surface_speed_mps * dt;
            }
        }
        self.wheel_last_ms = inp.now_ms;
        // The vessel.
        if let Some(craft) = inp.craft {
            let vessel_rot = vessel_rot * crate::orientation::mesh_to_vessel();
            let fired = inp
                .vessel
                .flight
                .as_ref()
                .map(|f| f.stage as usize)
                .unwrap_or(0);
            let gone = match inp.present {
                Some(set) => craft.parts.iter().map(|p| !set.contains(&p.guid)).collect(),
                None => jettisoned(craft, fired, inp.is_decoupler),
            };
            let flex = match &inp.vessel.flight {
                Some(f) => self.flex_now(&f.flex, inp.now_ms),
                None => FlexMap::new(),
            };
            let poses = crate::thumb::poses(craft);
            // Simulation position is the wet centre of mass, including on the pad.
            let origin = readout
                .map(|f| crate::orientation::mesh_origin(f.centre_of_mass_m))
                .unwrap_or(DVec3::ZERO);
            let mut gimbal_rotations = HashMap::new();
            let mut parts = Vec::new();
            let mut shaped = std::collections::HashSet::new();
            for (i, (p, (pp, q))) in craft.parts.iter().zip(poses.iter()).enumerate() {
                if gone.get(i).copied().unwrap_or(false) {
                    continue;
                }
                let name = crate::wing_mesh::model_for(gpu, p, &mut shaped);
                let mut lp = DVec3::new(-pp.x, pp.y, pp.z);
                let mut lq = DQuat::from_xyzw(q.x, -q.y, -q.z, q.w).normalize();
                // Wobble: rotate about the part's own origin, then shift, both given in the craft's Unity
                // frame; mirroring X turns a rotation vector (x, y, z) into (x, -y, -z).
                if let Some((rv, off)) = flex.get(&(i as u16)) {
                    let w = DVec3::new(rv[0] as f64, -(rv[1] as f64), -(rv[2] as f64));
                    if w.length() > 1e-9 {
                        lq = (DQuat::from_scaled_axis(w) * lq).normalize();
                    }
                    lp += DVec3::new(-(off[0] as f64), off[1] as f64, off[2] as f64);
                }
                let mut animation = None;
                if let Some(model) = gpu.model(&name) {
                    if let Some((clip, _)) = model.rig.deployment.filter(|_| {
                        // Legs, wheels and panels have a commanded rest pose; antennas unfold from
                        // the readout's extended state (protocol 41).
                        model.rig.default_sample().is_some()
                            // Older local exports omit controller metadata. The authoritative
                            // part list still identifies panels/gear without animating engine rigs.
                            || readout.is_some_and(|f| f.antennas.iter().chain(&f.panels).chain(&f.gear).any(|a| a.0 as usize == i))
                    }) {
                        let deployed = inp
                            .vessel
                            .flight
                            .as_ref()
                            .and_then(|f| {
                                f.gear
                                    .iter()
                                    .chain(&f.panels)
                                    .chain(&f.antennas)
                                    .find(|(p, _)| *p as usize == i)
                                    .map(|(_, out)| *out)
                            })
                            .unwrap_or(false);
                        let driver = self
                            .deployments
                            .entry((inp.vessel.id, i))
                            .or_insert_with(|| crate::animation::Deployment::new(deployed, inp.ut));
                        let fraction =
                            driver.update(deployed, inp.ut, model.rig.clips[clip].duration);
                        let duration = model.rig.clips[clip].duration;
                        animation = if !deployed {
                            model.rig.deployment_close.map(|close| crate::animation::ClipSample {
                                clip: close, time: model.rig.clips[close].duration * (1.0 - fraction), looping: false,
                            }).or_else(|| model.rig.deployment_sample(fraction))
                        } else { model.rig.deployment_sample(fraction) };
                        if let Some(sample) = animation {
                            if let Some((old_clip, old_time)) = self.deployment_cursors.insert((inp.vessel.id, i), (sample.clip, sample.time)) {
                                let from = if old_clip == sample.clip { old_time } else {
                                    (1.0 - old_time / model.rig.clips[old_clip].duration.max(0.001)) * duration
                                };
                                if sample.time >= from {
                                    for cue in &model.rig.clips[sample.clip].audio_events {
                                        if cue.time > from && cue.time <= sample.time { self.audio_events.push(cue.sound.clone()); }
                                    }
                                }
                            }
                        }
                    } else if p.part_id.starts_with("cargobay_") {
                        // The bays' controllers have several clips (open, close, the "min" variants);
                        // the open clip runs from shut to open.
                        let open_clip =
                            model.rig.clips.iter().position(|c| {
                                c.name.ends_with("_open") && !c.name.contains("_min")
                            });
                        if let Some(clip) = open_clip {
                            let open = readout
                                .and_then(|f| f.cargo_bays.iter().find(|b| b.0 as usize == i))
                                .is_some_and(|b| b.1);
                            let driver = self
                                .deployments
                                .entry((inp.vessel.id, i))
                                .or_insert_with(|| crate::animation::Deployment::new(open, inp.ut));
                            let duration = model.rig.clips[clip].duration;
                            let fraction = driver.update(open, inp.ut, duration);
                            animation = Some(crate::animation::ClipSample {
                                clip,
                                time: duration * fraction,
                                looping: false,
                            });
                        }
                    }
                }
                if let Some(definition) = gpu.model(&name).and_then(|m| m.rig.gimbal.as_ref()) {
                    let direction = readout
                        .and_then(|f| f.engine_gimbals.iter().find(|g| g.0 as usize == i))
                        .map(|(_, d)| DVec3::new(d.x, d.y, d.z))
                        .unwrap_or(DVec3::Y);
                    let driver = self
                        .gimbals
                        .entry((inp.vessel.id, i))
                        .or_insert_with(|| crate::gimbal::Driver::new(inp.ut));
                    gimbal_rotations.insert(
                        i,
                        driver.update(direction, inp.ut, definition.response_speed),
                    );
                }
                parts.push((i, name, lp, lq, animation));
            }
            // The aero overlay: an arrow per part for its lift (blue) and drag (red), 0.5 m per kN.
            self.aero_segments.clear();
            for (pi, lift_kn, drag_kn) in inp.aero {
                let Some((_, _, lp, _, _)) = parts.iter().find(|p| p.0 == *pi as usize) else {
                    continue;
                };
                let at = pos + vessel_rot * (*lp + origin);
                for (f, is_lift) in [(lift_kn, true), (drag_kn, false)] {
                    let fv = DVec3::new(f.x, f.y, f.z);
                    let mag = fv.length();
                    if mag < 0.05 {
                        continue;
                    }
                    let d = dir_to_model(r, fv, spin, inp.ut);
                    let len = (mag * 0.5).clamp(0.5, 25.0);
                    if let (Some(a), Some(b)) =
                        (gpu.project(at - cam), gpu.project(at + d * len - cam))
                    {
                        self.aero_segments.push(([a.0, a.1], [b.0, b.1], is_lift));
                    }
                }
            }
            if let Some(f) = readout {
                let suffix = if f.atmosphere_density > 0.01 {
                    "atm"
                } else {
                    "vacuum"
                };
                let fired_parts: Vec<_> = craft
                    .stages
                    .iter()
                    .rev()
                    .filter(|s| !s.is_empty())
                    .take(fired)
                    .flatten()
                    .copied()
                    .collect();
                for (i, p) in craft.parts.iter().enumerate() {
                    let (pp, q) = poses[i];
                    let matrix = glam::DMat4::from_rotation_translation(
                        vessel_rot * DQuat::from_xyzw(q.x, -q.y, -q.z, q.w).normalize(),
                        pos + vessel_rot * (DVec3::new(-pp.x, pp.y, pp.z) + origin),
                    );
                    // A decoupler puffs when its stage fires, whichever side keeps it (a radial decoupler
                    // stays on the core: waiting for it to leave the craft, it never puffed), once.
                    let separated =
                        gone.get(i).copied().unwrap_or(false) || fired_parts.contains(&i);
                    if self.effect_edges.rising(1, i, separated) && (inp.is_decoupler)(&p.part_id) {
                        self.bursts.queue_on_vessel(
                            format!("fx_decouple_{suffix}"),
                            matrix,
                            pos,
                            inp.ut,
                            f.surface_speed_mps,
                        );
                    }
                    let fairing = f.fairings.iter().any(|x| x.0 as usize == i && x.1);
                    if self.effect_edges.rising(2, i, fairing) {
                        self.bursts.queue_on_vessel(
                            format!("fx_decouple_{suffix}"),
                            matrix,
                            pos,
                            inp.ut,
                            f.surface_speed_mps,
                        );
                    }
                    let chute = f.parachutes.iter().any(|x| {
                        x.0 as usize == i
                            && matches!(
                                x.1,
                                ose_net::ChuteState::SemiDeployed | ose_net::ChuteState::Deployed
                            )
                    });
                    if self.effect_edges.rising(3, i, chute) {
                        self.bursts.queue_on_vessel(
                            format!("fx_parachutedeploy_{suffix}"),
                            matrix,
                            pos,
                            inp.ut,
                            f.surface_speed_mps,
                        );
                    }
                    if self.effect_edges.rising(4, i, fired_parts.contains(&i))
                        && p.part_id.contains("launchclamp")
                    {
                        self.bursts.queue_on_vessel(
                            format!("fx_launchclamp_{suffix}"),
                            matrix,
                            pos,
                            inp.ut,
                            f.surface_speed_mps,
                        );
                    }
                    let docked = f
                        .docked
                        .iter()
                        .any(|(a, b)| *a as usize == i || *b as usize == i);
                    if self.effect_edges.rising(5, i, docked) {
                        self.bursts.queue_on_vessel(
                            "fx_dock_00",
                            matrix,
                            pos,
                            inp.ut,
                            f.surface_speed_mps,
                        );
                    }
                    if self.effect_edges.rising(6, i, !docked) {
                        self.bursts.queue_on_vessel(
                            "fx_undock_00",
                            matrix,
                            pos,
                            inp.ut,
                            f.surface_speed_mps,
                        );
                    }
                }
            }
            // Use the server's attached, fuel-fed engines, not just stage membership. Nozzles share
            // the exact flexed pose used by the part mesh (including radial/multi-nozzle engines).
            if let Some(f) = &inp.vessel.flight {
                let pressure = crate::particles::pressure_multiplier(f.static_pressure_kpa);
                let nozzles = self.fx_nozzles.borrow();
                let mut launch_smoke_added = false;
                for (pi, name, lp, lq, _) in &parts {
                    let part_id = &craft.parts[*pi].part_id;
                    if let Some((_, coefficient, lift_kn)) = f
                        .lifting_surfaces
                        .iter()
                        .find(|s| s.0 as usize == *pi)
                        .filter(|_| {
                            part_id.starts_with("wing_") || part_id.starts_with("controlsurface_")
                        })
                    {
                        if let Some(model) = gpu.model(name) {
                            // OSE's current wings use their authored static shape. Anchor the ribbon
                            // at that shape's outer trailing corner and use the exact rendered pose.
                            let (lo, hi) =
                                (model.bounds_min.as_dvec3(), model.bounds_max.as_dvec3());
                            let tip = DVec3::new(
                                if lo.x.abs() > hi.x.abs() { lo.x } else { hi.x },
                                (lo.y + hi.y) * 0.5,
                                hi.z,
                            );
                            engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                                gimbal_poses: Vec::new(),
                                gimbal: DQuat::IDENTITY,
                                instance: 0x0040000000000000 | (inp.vessel.id << 16) | *pi as u64,
                                part: "fx_vapor_vortices".into(),
                                model: glam::DMat4::from_rotation_translation(
                                    vessel_rot * *lq,
                                    pos - cam + vessel_rot * (*lp + origin + *lq * tip),
                                ),
                                throttle: if f.situation == ose_net::FlightSituation::Crashed {
                                    0.0
                                } else {
                                    1.0
                                },
                                commanded: 0.0,
                                pressure,
                                atmosphere_density: f.atmosphere_density,
                                gravity_mps2: f.gravity_mps2,
                                relative_velocity: f.surface_speed_mps,
                                mode: 0,
                                time: inp.now_ms * 0.001,
                                simulation_time: inp.ut,
                                thrust_kn: 0.0,
                                distance_from_spawn: 0.0,
                                vertical_deviation: 1.0,
                                reentry: None,
                                vapor: Some(crate::vapor::State {
                                    body: crate::vapor::BODIES
                                        .iter()
                                        .position(|body| *body == inp.body_id)
                                        .unwrap_or(usize::MAX),
                                    altitude: f.altitude_m,
                                    temperature: f.atmosphere_temperature_k,
                                    density: f.atmosphere_density,
                                    pressure: f.static_pressure_kpa,
                                    dynamic_pressure: f.dynamic_pressure_kpa,
                                    lift: *lift_kn as f64,
                                    coefficient: *coefficient as f64,
                                }),
                            });
                        }
                    }
                    let air_velocity = v_rel - DVec3::new(0.0, 0.0, spin.omega()).cross(r);
                    engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                        gimbal_poses: Vec::new(),
                        gimbal: DQuat::IDENTITY,
                        instance: 0x0080000000000000 | (inp.vessel.id << 16) | *pi as u64,
                        part: format!("reentry:{part_id}"),
                        model: glam::DMat4::from_rotation_translation(
                            vessel_rot * *lq,
                            pos - cam + vessel_rot * (*lp + origin),
                        ),
                        throttle: if f.situation == ose_net::FlightSituation::Crashed
                            || f.shielded.contains(&(*pi as u16))
                        {
                            0.0
                        } else {
                            1.0
                        },
                        commanded: 0.0,
                        pressure,
                        atmosphere_density: f.atmosphere_density,
                        gravity_mps2: f.gravity_mps2,
                        relative_velocity: f.surface_speed_mps,
                        mode: 0,
                        time: inp.now_ms * 0.001,
                        simulation_time: inp.ut,
                        thrust_kn: 0.0,
                        distance_from_spawn: 0.0,
                        vertical_deviation: 1.0,
                        vapor: None,
                        reentry: Some(crate::reentry::State {
                            heading: dir_to_model(
                                r,
                                air_velocity.normalize_or_zero(),
                                spin,
                                inp.ut,
                            ),
                            density: f.atmosphere_density,
                            altitude: f.altitude_m,
                            speed: f.surface_speed_mps,
                            mach: f.mach_number,
                            gradient: match inp.body_id {
                                "Eve" => 1,
                                "Jool" => 2,
                                "Laythe" => 3,
                                _ => 0,
                            },
                        }),
                    });
                    if part_id.starts_with("wheel_") || part_id.starts_with("landinggear_") {
                        let deployed = f
                            .gear
                            .iter()
                            .find(|x| x.0 as usize == *pi)
                            .is_none_or(|x| x.1);
                        engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                            gimbal_poses: Vec::new(),
                            gimbal: DQuat::IDENTITY,
                            instance: 0x0200000000000000 | (inp.vessel.id << 16) | *pi as u64,
                            part: "fx_wheel_default".into(),
                            model: glam::DMat4::from_rotation_translation(
                                DQuat::from_rotation_arc(DVec3::Y, up),
                                pos - cam + vessel_rot * (*lp + origin),
                            ),
                            throttle: if landed
                                && deployed
                                && !f.brakes
                                && f.drive_speed_mps.abs() > 0.1
                            {
                                1.0
                            } else {
                                0.0
                            },
                            commanded: 0.0,
                            pressure,
                            atmosphere_density: f.atmosphere_density,
                            gravity_mps2: f.gravity_mps2,
                            relative_velocity: f.drive_speed_mps.abs() as f64,
                            mode: 0,
                            time: inp.now_ms * 0.001,
                            simulation_time: inp.ut,
                            vapor: None,
                            reentry: None,
                            thrust_kn: 0.0,
                            distance_from_spawn: 0.0,
                            vertical_deviation: 1.0,
                        });
                    }
                    if part_id.starts_with("rcs_") {
                        if let Some(jets) = nozzles.get(part_id) {
                            let pose = vessel_rot * *lq;
                            let translation =
                                pose.inverse() * dir_to_model(r, g(f.rcs_translate), spin, inp.ut);
                            let rotation =
                                pose.inverse() * dir_to_model(r, g(f.rcs_rotate), spin, inp.ut);
                            for nozzle in jets {
                                let fallback = crate::particles::rcs_nozzle_throttle(
                                    *lp + *lq * DVec3::from_array(nozzle.position),
                                    *lq * DVec3::from_array(nozzle.direction),
                                    *lq * translation,
                                    *lq * rotation,
                                    false,
                                    false,
                                );
                                let throttle = f
                                    .rcs_nozzles
                                    .iter()
                                    .filter(|n| n.0 as usize == *pi)
                                    .min_by(|a, b| {
                                        let distance = |p: &ose_math::DVec3| {
                                            DVec3::new(p.x, p.y, p.z).distance_squared(
                                                DVec3::from_array(nozzle.position),
                                            )
                                        };
                                        distance(&a.1).total_cmp(&distance(&b.1))
                                    })
                                    .map(|n| n.2 as f64)
                                    .unwrap_or(fallback);
                                engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                                    gimbal_poses: Vec::new(),
                                    gimbal: DQuat::IDENTITY,
                                    instance: 0x0800000000000000
                                        | (inp.vessel.id << 24)
                                        | ((*pi as u64) << 8)
                                        | nozzle.mode as u64,
                                    part: part_id.clone(),
                                    model: glam::DMat4::from_rotation_translation(
                                        pose,
                                        pos - cam + vessel_rot * (*lp + origin),
                                    ),
                                    throttle,
                                    commanded: throttle,
                                    pressure,
                                    atmosphere_density: f.atmosphere_density,
                                    gravity_mps2: f.gravity_mps2,
                                    relative_velocity: f.surface_speed_mps,
                                    mode: nozzle.mode,
                                    time: inp.now_ms * 0.001,
                                    simulation_time: inp.ut,
                                    vapor: None,
                                    reentry: None,
                                    thrust_kn: f.rcs_thrust_kn as f64 * throttle,
                                    distance_from_spawn: 0.0,
                                    vertical_deviation: 1.0,
                                });
                            }
                        }
                    }
                    if part_id.starts_with("engine_") || part_id.starts_with("booster_") {
                        engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                            gimbal_poses: f
                                .gimbal_poses
                                .iter()
                                .filter(|p| p.0 as usize == *pi)
                                .map(|(_, p, q)| (DVec3::new(p.x, p.y, p.z), DQuat::from_array(*q)))
                                .collect(),
                            gimbal: gimbal_rotations.get(pi).copied().unwrap_or(DQuat::IDENTITY),
                            instance: (inp.vessel.id << 16) | *pi as u64,
                            part: part_id.clone(),
                            model: glam::DMat4::from_rotation_translation(
                                vessel_rot * *lq,
                                pos - cam + vessel_rot * (*lp + origin),
                            ),
                            throttle: crate::particles::exhaust_throttle(
                                f.firing_engines.contains(&(*pi as u16)),
                                f.thrust_kn,
                                f.throttle,
                                part_id.starts_with("booster_"),
                                f.situation == ose_net::FlightSituation::Crashed,
                            ),
                            pressure,
                            atmosphere_density: f.atmosphere_density,
                            gravity_mps2: f.gravity_mps2,
                            relative_velocity: f.surface_speed_mps,
                            mode: 0,
                            time: inp.now_ms * 0.001,
                            simulation_time: inp.ut,
                            commanded: f.throttle,
                            vapor: None,
                            reentry: None,
                            thrust_kn: f.thrust_kn,
                            distance_from_spawn: 0.0,
                            vertical_deviation: 1.0,
                        });
                    }
                    if !f.firing_engines.contains(&(*pi as u16)) || f.thrust_kn <= 0.0 {
                        continue;
                    }
                    let Some(m) = gpu.model(name) else {
                        continue;
                    };
                    let (lo, hi) = (m.bounds_min.as_dvec3(), m.bounds_max.as_dvec3());
                    let part_id = &craft.parts[*pi].part_id;
                    let fallback = [Nozzle {
                        position: [(lo.x + hi.x) * 0.5, lo.y, (lo.z + hi.z) * 0.5],
                        direction: [0.0, -1.0, 0.0],
                        mode: 0,
                        rotate: false,
                    }];
                    let jets = nozzles.get(part_id).map(Vec::as_slice).unwrap_or(&fallback);
                    let width = ((hi.x - lo.x).min(hi.z - lo.z) * 0.55
                        / (jets.len().max(1) as f64).sqrt())
                    .clamp(0.08, 12.0);
                    let gimbal = gimbal_rotations.get(pi).copied().unwrap_or(DQuat::IDENTITY);
                    let pivot_world = m.rig.world_matrices(&m.rig.pose(None));
                    let pivots: Vec<_> = m
                        .rig
                        .gimbal
                        .as_ref()
                        .map(|definition| {
                            m.rig
                                .nodes
                                .iter()
                                .enumerate()
                                .filter(|(_, n)| definition.controls(&n.name))
                                .map(|(i, _)| pivot_world[i].w_axis.truncate().as_dvec3())
                                .collect()
                        })
                        .unwrap_or_default();
                    for (j, nozzle) in jets.iter().enumerate() {
                        let nozzle_position = DVec3::from_array(nozzle.position);
                        let authoritative = f
                            .gimbal_poses
                            .iter()
                            .filter(|p| p.0 as usize == *pi)
                            .min_by(|a, b| {
                                let distance = |p: &ose_math::DVec3| {
                                    DVec3::new(p.x, p.y, p.z).distance_squared(nozzle_position)
                                };
                                distance(&a.1).total_cmp(&distance(&b.1))
                            });
                        let pivot = pivots
                            .iter()
                            .min_by(|a, b| {
                                a.distance_squared(nozzle_position)
                                    .total_cmp(&b.distance_squared(nozzle_position))
                            })
                            .copied()
                            .unwrap_or(nozzle_position);
                        let (pivot, gimbal) = authoritative
                            .map(|(_, p, q)| (DVec3::new(p.x, p.y, p.z), DQuat::from_array(*q)))
                            .unwrap_or((pivot, gimbal));
                        let nozzle_position = crate::gimbal::about_pivot(gimbal, pivot)
                            .transform_point3(nozzle_position);
                        let at = pos + vessel_rot * (*lp + *lq * nozzle_position + origin);
                        let direction =
                            (vessel_rot * *lq * gimbal * DVec3::from_array(nozzle.direction))
                                .normalize_or_zero();
                        let down = -direction.dot(up);
                        let height = (at.length() - self.ground_radius).max(0.0);
                        if pressure > 0.01 && down > 0.3 && height / down < width * 25.0 {
                            let ground = at + direction * (height / down);
                            let rotation = DQuat::from_rotation_arc(DVec3::Y, up);
                            engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                                gimbal_poses: Vec::new(),
                                gimbal: DQuat::IDENTITY,
                                instance: 0x8000000000000000
                                    | (inp.vessel.id << 24)
                                    | ((*pi as u64) << 8)
                                    | j as u64,
                                part: "fx_groundblast_atmosphere_01".into(),
                                model: glam::DMat4::from_rotation_translation(
                                    rotation,
                                    ground - cam,
                                ),
                                throttle: if part_id.starts_with("booster_") {
                                    1.0
                                } else {
                                    f.throttle
                                },
                                commanded: f.throttle,
                                pressure,
                                atmosphere_density: f.atmosphere_density,
                                gravity_mps2: f.gravity_mps2,
                                relative_velocity: f.surface_speed_mps,
                                mode: 0,
                                time: inp.now_ms * 0.001,
                                simulation_time: inp.ut,
                                vapor: None,
                                reentry: None,
                                thrust_kn: f.thrust_kn,
                                distance_from_spawn: 0.0,
                                vertical_deviation: down,
                            });
                            let distance = self
                                .launch_origin
                                .map(|origin| origin.distance(pos))
                                .unwrap_or(f64::INFINITY);
                            if inp.body_id == "Kerbin" && distance < 40.0 && !launch_smoke_added {
                                launch_smoke_added = true;
                                engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                                    gimbal_poses: Vec::new(),
                                    gimbal: DQuat::IDENTITY,
                                    instance: 0x4000000000000000 | inp.vessel.id,
                                    part: "fx_launchsmoke_default".into(),
                                    model: glam::DMat4::from_rotation_translation(
                                        rotation,
                                        self.launch_origin.unwrap().normalize()
                                            * self.ground_radius
                                            - cam,
                                    ),
                                    throttle: if part_id.starts_with("booster_") {
                                        1.0
                                    } else {
                                        f.throttle
                                    },
                                    commanded: f.throttle,
                                    pressure,
                                    atmosphere_density: f.atmosphere_density,
                                    gravity_mps2: f.gravity_mps2,
                                    relative_velocity: f.surface_speed_mps,
                                    mode: 0,
                                    time: inp.now_ms * 0.001,
                                    simulation_time: inp.ut,
                                    vapor: None,
                                    reentry: None,
                                    thrust_kn: f.thrust_kn,
                                    distance_from_spawn: distance,
                                    vertical_deviation: down,
                                });
                            }
                        }
                    }
                }
            }
            self.deployment_cursors
                .retain(|(v, i), _| *v == inp.vessel.id && parts.iter().any(|p| p.0 == *i));
            self.deployments
                .retain(|(v, i), _| *v == inp.vessel.id && parts.iter().any(|p| p.0 == *i));
            self.chute_looks
                .retain(|(v, i), _| *v == inp.vessel.id && parts.iter().any(|p| p.0 == *i));
            // The chute parts' own canopy meshes are skinned in their open pose. A part exported with its
            // canopy clips is posed from them (below); an older export without them draws the stand-in
            // canopy instead.
            for name in [
                "part:parachute_1v",
                "part:parachute_1v_radial",
                "part:parachute_0v_radial_drogue",
            ] {
                if gpu
                    .model(name)
                    .is_some_and(|m| m.rig.clips.iter().any(|c| c.name.ends_with("_closed")))
                {
                    continue;
                }
                gpu.hide_meshes(
                    name,
                    &[
                        "mesh_parachute_1v_m2_canopy",
                        "mesh_parachute_1v_m3_radial_canopy",
                        "mesh_parachute_0v_m1_drogue_canopy",
                    ],
                );
            }
            let chutes: HashMap<u16, (ose_net::ChuteState, f32)> = readout
                .map(|f| {
                    f.parachutes
                        .iter()
                        .map(|(i, s, o)| (*i, (*s, *o)))
                        .collect()
                })
                .unwrap_or_default();
            let heat: HashMap<u16, f32> = readout
                .map(|f| {
                    f.heat
                        .iter()
                        .map(|(i, t, max, _)| (*i, if *max > 0.0 { t / max } else { 0.0 }))
                        .collect()
                })
                .unwrap_or_default();
            for (fi, fname, flp, flq, _) in &parts {
                if !craft.parts[*fi].part_id.starts_with("fairing_") {
                    continue;
                }
                let jettisoned = readout
                    .and_then(|f| f.fairings.iter().find(|x| x.0 as usize == *fi))
                    .is_some_and(|x| x.1);
                // A wall of its own: its panels at the part's pose; once jettisoned they leave at the ejection
                // speed (one physics step of `EjectionForce`), clamshells outward, a shroud along the axis,
                // tumbling, for a few seconds.
                if let Some(shape) = craft.parts[*fi].fairing.as_ref() {
                    if !jettisoned {
                        self.fairing_off_ms.remove(fi);
                    }
                    let since = if jettisoned {
                        let t0 = *self.fairing_off_ms.entry(*fi).or_insert(inp.now_ms);
                        (inp.now_ms - t0) / 1000.0
                    } else {
                        0.0
                    };
                    if since > 4.0 {
                        continue;
                    }
                    let Some(names) = crate::fairing_mesh::models_for(gpu, &craft.parts[*fi])
                    else {
                        continue;
                    };
                    let speed = shape.ejection_speed_mps().max(0.5);
                    for (k, name) in names.into_iter().enumerate() {
                        let dir = crate::fairing_mesh::piece_direction(shape, k).as_dvec3();
                        let local_dir = *flq * dir;
                        let drift = local_dir * (speed * since);
                        let tumble = DQuat::from_axis_angle(
                            DVec3::Y.cross(dir).try_normalize().unwrap_or(DVec3::X),
                            (since * 0.6).min(1.2),
                        );
                        let wpos = pos + vessel_rot * (*flp + drift + origin);
                        let mut it =
                            DrawItem::lit(name, wpos - cam, vessel_rot * *flq * tumble, 1.0, sun);
                        crate::fairing_mesh::tint_base(
                            &mut it.color,
                            part_paint(craft, *fi, inp.paint),
                        );
                        it.ambient = part_ambient;
                        it.fill_dir = up;
                        it.fill = 0.25;
                        it.sun = sun_share;
                        items.push(it);
                    }
                    continue;
                }
                let Some(base) = gpu.model(fname) else {
                    continue;
                };
                if jettisoned {
                    continue;
                }
                let ext = (base.bounds_max - base.bounds_min).as_dvec3();
                let mut radius = ext.max_element() * 0.5;
                let bottom = flp.y + 0.05;
                // What it covers: the server's shielded parts above the base, else whatever stands on the
                // base within its width.
                let shielded = readout.map(|f| f.shielded.as_slice()).unwrap_or(&[]);
                let base_radius = radius;
                let covers = |j: usize, at: DVec3| {
                    if !shielded.is_empty() {
                        return shielded.contains(&(j as u16));
                    }
                    DVec3::new(at.x - flp.x, 0.0, at.z - flp.z).length() < base_radius * 1.2
                };
                let mut top = bottom;
                for (j, jname, jlp, jlq, _) in &parts {
                    if *j == *fi || !covers(*j, *jlp) || jlp.y < bottom - 0.05 {
                        continue;
                    }
                    let Some(m) = gpu.model(jname) else {
                        continue;
                    };
                    let (lo, hi) = (m.bounds_min.as_dvec3(), m.bounds_max.as_dvec3());
                    for c in 0..8 {
                        let corner = DVec3::new(
                            if c & 1 == 0 { lo.x } else { hi.x },
                            if c & 2 == 0 { lo.y } else { hi.y },
                            if c & 4 == 0 { lo.z } else { hi.z },
                        );
                        let w = *jlp + *jlq * corner;
                        top = top.max(w.y);
                        let side = DVec3::new(w.x - flp.x, 0.0, w.z - flp.z).length();
                        radius = radius.max(side + 0.05);
                    }
                }
                if top - bottom < 0.1 {
                    continue;
                }
                gpu.request_model("fx:fairing_ring", "assets/fx/fairing_ring.glb");
                gpu.request_model("fx:fairing_nose", "assets/fx/fairing_nose.glb");
                if !gpu.has_model("fx:fairing_ring") || !gpu.has_model("fx:fairing_nose") {
                    continue;
                }
                for (model, y) in fairing_shells(bottom, top, radius) {
                    let at = DVec3::new(flp.x, y, flp.z);
                    let wpos = pos + vessel_rot * (at + origin);
                    let mut it = DrawItem::lit(model.into(), wpos - cam, vessel_rot, radius, sun);

                    it.ambient = part_ambient;
                    it.fill_dir = up;
                    it.fill = 0.25;
                    it.sun = sun_share;
                    items.push(it);
                }
            }
            // Lamps on the craft light what is near them while the Lights group is on.
            let mut lamps: Vec<crate::render::LocalLight> = std::mem::take(&mut pad_floods);
            if readout.is_some_and(|f| f.lights) {
                lamps.extend(
                    parts
                        .iter()
                        .filter(|(i, ..)| {
                            readout.is_some_and(|f| {
                                f.part_lights
                                    .iter()
                                    .any(|(part, on)| *part as usize == *i && *on)
                            })
                        })
                        .map(|(i, _, lp, lq, _)| {
                            let pid = craft.parts[*i].part_id.as_str();
                            let spot = pid.contains("spot") || pid.contains("broad");
                            // Where the part's Light sits and which way it shines (its +Z), from the models.
                            let (off, axis) = lamp_frame(pid);
                            let at = pos + vessel_rot * (*lp + origin + *lq * off);
                            crate::render::LocalLight {
                                pos: at - cam,
                                range: if spot { 60.0 } else { 18.0 },
                                dir: vessel_rot * (*lq * axis),
                                cone_cos: if pid.contains("narrow") {
                                    0.94
                                } else if spot {
                                    0.8
                                } else {
                                    -1.0
                                },
                                color: if pid.contains("navigation") {
                                    [0.1, 0.6, 0.15]
                                } else {
                                    [1.4, 1.25, 1.0]
                                },
                            }
                        }),
                );
            }
            if !lamps.is_empty() {
                lamps.sort_by(|a, b| a.pos.length().total_cmp(&b.pos.length()));
                gpu.set_lights(&lamps);
            }
            // The craft's box in its own frame, for fitting the camera distance to it.
            let (mut craft_lo, mut craft_hi, mut loaded) = (
                DVec3::splat(f64::INFINITY),
                DVec3::splat(f64::NEG_INFINITY),
                0usize,
            );
            for (model, meshes) in crate::vab::LINKER_MESHES {
                gpu.hide_meshes(&format!("part:{model}"), meshes);
            }
            for (f, _, _) in crate::vab::link_spans(craft) {
                let at = |k: usize| {
                    parts
                        .iter()
                        .find(|(i, ..)| *i == k)
                        .map(|(_, _, lp, _, _)| pos + vessel_rot * (*lp + origin) - cam)
                };
                let (Some(a), Some(b)) = (at(f), craft.parts[f].fuel_line_target.and_then(at))
                else {
                    continue;
                };
                let d = b - a;
                let strut = craft.parts[f].part_id.starts_with("strut");
                link_lines.push(crate::render::LineItem::new(
                    format!("flight-link:{}:{f}", inp.vessel.id),
                    vec![DVec3::ZERO, d],
                    a,
                    if strut {
                        [0.62, 0.64, 0.66, 1.0]
                    } else {
                        [0.18, 0.19, 0.2, 1.0]
                    },
                    5.0,
                ));
            }
            for (i, name, lp, lq, animation) in parts {
                if !gpu.has_model(&name) {
                    continue;
                }
                let wpos = pos + vessel_rot * (lp + origin);
                if let Some(m) = gpu.model(&name) {
                    let (bmin, bmax) = (m.bounds_min.as_dvec3(), m.bounds_max.as_dvec3());
                    let rot = vessel_rot * lq;
                    let mut lo = DVec3::splat(f64::INFINITY);
                    let mut hi = DVec3::splat(f64::NEG_INFINITY);
                    loaded += 1;
                    for c in 0..8 {
                        let corner = DVec3::new(
                            if c & 1 == 0 { bmin.x } else { bmax.x },
                            if c & 2 == 0 { bmin.y } else { bmax.y },
                            if c & 4 == 0 { bmin.z } else { bmax.z },
                        );
                        let w = wpos - cam + rot * corner;
                        lo = lo.min(w);
                        hi = hi.max(w);
                        let local = lp + lq * corner;
                        craft_lo = craft_lo.min(local);
                        craft_hi = craft_hi.max(local);
                    }
                    self.pick_boxes.push((i, lo, hi));
                    self.pick_poses.push((i, name.clone(), wpos - cam, rot));
                }
                let pid = craft.parts[i].part_id.as_str();
                let mut it = DrawItem::lit(name, wpos - cam, vessel_rot * lq, 1.0, sun);
                it.animation = animation;
                it.paint = part_paint(craft, i, inp.paint);
                if self.selected == Some(i) {
                    it.color = [0.65, 1.0, 0.7, 1.0];
                    it.ambient = it.ambient.max(0.6);
                } else if self.hovered == Some(i) {
                    it.color = [0.75, 0.9, 1.2, 1.0];
                    it.ambient = it.ambient.max(0.6);
                }
                if hides_prefab_shroud(craft, i) {
                    it.hide_containing = Some("fairing");
                }
                let poses: Vec<_> = readout
                    .map(|f| {
                        f.gimbal_poses
                            .iter()
                            .filter(|p| p.0 as usize == i)
                            .map(|(_, p, q)| (DVec3::new(p.x, p.y, p.z), DQuat::from_array(*q)))
                            .collect()
                    })
                    .unwrap_or_default();
                if !poses.is_empty() {
                    if let Some(model) = gpu.model(&it.model) {
                        it.node_rotations = model.rig.gimbal_pose_turns(&poses);
                    }
                } else if let Some(rotation) = gimbal_rotations.get(&i) {
                    if let Some(model) = gpu.model(&it.model) {
                        it.node_rotations = model.rig.gimbal_turns(*rotation);
                    }
                }
                // Wheels roll with the ground speed.
                if let Some(panel) =
                    readout.and_then(|f| f.solar_panels.iter().find(|p| p.part as usize == i))
                {
                    if let (Some(pivot), Some(model)) =
                        (panel.pivot_node.as_deref(), gpu.model(&it.model))
                    {
                        if let Some(turn) = model.rig.solar_turn(pivot, panel.angle_deg) {
                            it.node_rotations.push(turn);
                        }
                    }
                }
                if let Some((bone, radius)) = wheel_spinner(pid) {
                    let turn = (self.wheel_travel / radius) as f32;
                    it.node_turns
                        .push((bone, glam::Quat::from_rotation_x(turn), glam::Vec3::ZERO));
                }
                // Lights on (the Lights action group): lamps and cabin windows show their emissive maps.
                if readout.is_some_and(|f| {
                    f.lights
                        && (!pid.starts_with("light_")
                            || f.part_lights
                                .iter()
                                .any(|(part, on)| *part as usize == i && *on))
                }) && (pid.starts_with("light_")
                    || pid.starts_with("pod_")
                    || pid.starts_with("cockpit_"))
                {
                    it.glow = 1.0;
                }
                if let Some(d) =
                    readout.and_then(|f| f.control_surfaces.iter().find(|c| c.0 as usize == i))
                {
                    let shaped_flap = it
                        .model
                        .starts_with("wing:")
                        .then(|| {
                            let part = &craft.parts[i];
                            let shape = crate::wing_mesh::shape_of(part)?;
                            let mirrored = part.flight.as_ref().is_some_and(|f| f.mirrored);
                            ose_data::procedural::evaluate_cached(pid, &shape, mirrored)
                        })
                        .flatten();
                    if let Some(r) = shaped_flap {
                        // A shaped wing's flap turns about its hinge bone's X (`CtrlTransformRotAxis`).
                        it.node_turns.push((
                            crate::wing_mesh::FLAP_NODE,
                            glam::Quat::from_axis_angle(crate::wing_mesh::hinge_axis(&r), d.1),
                            glam::Vec3::ZERO,
                        ));
                    } else if let Some((node, axis)) = control_hinge(pid) {
                        it.node_turns
                            .push((node, hinge_turn(axis, d.1), glam::Vec3::ZERO));
                    } else if let Some((mesh, pivot)) = flap_hinge(pid) {
                        it.node_turns.push((
                            mesh,
                            glam::Quat::from_rotation_y(d.1),
                            glam::Vec3::from_array(pivot),
                        ));
                    }
                }
                if pid.starts_with("gridfin_") {
                    if let Some(angle) = readout
                        .and_then(|f| f.surface_deployments.iter().find(|d| d.0 as usize == i))
                    {
                        if let Some(model) = gpu.model(&it.model) {
                            if let Some((node, definition)) = model
                                .rig
                                .nodes
                                .iter()
                                .enumerate()
                                .find(|(_, n)| n.name == "bone_pitcher_animated")
                            {
                                let rest = definition.rest.rotation;
                                it.node_rotations
                                    .push((node, rest.inverse() * hinge_turn('Z', angle.1) * rest));
                            }
                        }
                    }
                }
                it.ambient = part_ambient;
                it.fill_dir = up;
                it.fill = 0.25;
                it.sun = sun_share;
                // Re-entry heat: a part past half its limit glows from dull red to orange-white.
                if let Some(frac) = heat.get(&(i as u16)) {
                    let g = ((frac - 0.5) / 0.5).clamp(0.0, 1.0);
                    if g > 0.0 {
                        it.color = [1.0, 1.0 - 0.55 * g, 1.0 - 0.85 * g, 1.0];
                        it.emissive = 0.6 * g;
                    }
                }
                // The chute's own animated canopy, trailing the airflow (`Module_Parachute`).
                let mut animated_chute = false;
                if let (Some((state, open)), Some(model)) =
                    (chutes.get(&(i as u16)), gpu.model(&it.model))
                {
                    let now_s = inp.now_ms / 1000.0;
                    let sample = chute_clip(&model.rig, *state, *open, now_s);
                    if sample.is_some() {
                        animated_chute = true;
                        it.animation = sample;
                        let opened = matches!(
                            state,
                            ose_net::ChuteState::SemiDeployed | ose_net::ChuteState::Deployed
                        );
                        if *state == ose_net::ChuteState::Cut {
                            // `PlayCutTransition`: the canopy is gone, the open cap stays
                            it.hide_containing = Some("canopy");
                        }
                        let speed = readout.map(|f| f.surface_speed_mps).unwrap_or(0.0);
                        let key = (inp.vessel.id, i);
                        let previous = self.chute_looks.get(&key).copied();
                        let dt = previous
                            .map(|l| ((inp.now_ms - l.last_ms) / 1000.0).clamp(0.0, 0.25))
                            .unwrap_or(0.0);
                        // symmetric chutes lean apart, a third as much while partly open
                        let siblings = craft
                            .parts
                            .iter()
                            .enumerate()
                            .filter(|(j, q)| {
                                *j != i
                                    && q.part_id == craft.parts[i].part_id
                                    && !gone.get(*j).copied().unwrap_or(false)
                            })
                            .count();
                        let mut want = trail;
                        if siblings > 0 {
                            let mut spread = (CHUTE_SPREAD_DEG * siblings as f64).min(45.0);
                            if *state == ose_net::ChuteState::SemiDeployed {
                                spread /= 3.0;
                            }
                            let out = (wpos - pos) - trail * (wpos - pos).dot(trail);
                            if out.length() > 1e-3 {
                                let axis = trail.cross(out.normalize()).normalize();
                                want = DQuat::from_axis_angle(axis, spread.to_radians()) * trail;
                            }
                        }
                        // packed, the canopy follows the airflow at once; open, it swings round at most
                        // `rotationSpeedDPS`
                        let dir = match previous.filter(|_| opened) {
                            Some(l) => {
                                let angle = l.dir.angle_between(want);
                                let step = (CHUTE_TURN_DPS * dt).to_radians();
                                if angle <= step || angle < 1e-6 {
                                    want
                                } else {
                                    let axis = l.dir.cross(want);
                                    if axis.length() < 1e-9 {
                                        want
                                    } else {
                                        DQuat::from_axis_angle(axis.normalize(), step) * l.dir
                                    }
                                }
                            }
                            None => want,
                        };
                        let phase = previous.map(|l| l.phase).unwrap_or(0.0)
                            + (dt * CHUTE_OSCILLATION_FREQUENCY * speed) as f32;
                        self.chute_looks.insert(
                            key,
                            ChuteLook {
                                dir,
                                phase,
                                last_ms: inp.now_ms,
                            },
                        );
                        if opened && *open >= 1.0 {
                            let weight = (speed / CHUTE_OSCILLATION_SPEED).clamp(0.0, 1.0) as f32;
                            let sway = chute_turbulence(
                                &model.rig,
                                sample,
                                *state == ose_net::ChuteState::SemiDeployed,
                                phase,
                                weight,
                            );
                            it.node_rotations.extend(sway);
                        }
                        if opened || *state == ose_net::ChuteState::Cut {
                            let trail_model = (it.rotation.inverse() * dir).as_vec3();
                            if let Some(aim) =
                                chute_aim(&model.rig, sample, &it.node_rotations, trail_model)
                            {
                                it.node_rotations.push(aim);
                            }
                        }
                    }
                }
                if let Some(shroud) = crate::fairing_mesh::shroud_model_for(gpu, craft, i) {
                    items.push(crate::fairing_mesh::shroud_item(&it, shroud));
                }
                items.push(it);
                if let Some((state, open)) = chutes.get(&(i as u16)).filter(|_| !animated_chute) {
                    let open = match state {
                        ose_net::ChuteState::SemiDeployed => open.clamp(0.05, 1.0) * 0.35,
                        ose_net::ChuteState::Deployed => open.clamp(0.05, 1.0),
                        _ => 0.0,
                    };
                    if open > 0.0 {
                        gpu.request_model("fx:canopy", "assets/fx/canopy.glb");
                        if gpu.has_model("fx:canopy") {
                            let size = canopy_diameter(pid) * open as f64;
                            let at = wpos
                                + trail * (canopy_diameter(pid) * 0.8 * (0.4 + 0.6 * open as f64));
                            let rot = DQuat::from_rotation_arc(DVec3::Y, trail);
                            let mut c = DrawItem::lit("fx:canopy".into(), at - cam, rot, size, sun);
                            c.ambient = part_ambient.max(0.35);
                            c.sun = sun_share;
                            items.push(c);
                        }
                    }
                }
            }
            // A new vessel starts the camera a few craft lengths out; the distance follows the part models as
            // they load, and stays put once the player zooms. EVA Kerbals and flags have no craft and keep
            // the distance they had.
            if self.framed.map(|f| f.0) != Some(inp.vessel.id) {
                self.framed = Some((inp.vessel.id, 0, false));
                self.auto_fit = true;
            }
            let known = inp.present.is_some();
            if let Some((_, fitted, fitted_known)) = self.framed.as_mut() {
                if self.auto_fit && loaded > 0 && (loaded > *fitted || (known && !*fitted_known)) {
                    (*fitted, *fitted_known) = (loaded, known);
                    self.distance = fit_distance(craft_hi - craft_lo);
                }
            }
        } else {
            // No craft document: a Kerbal on EVA, a flag, or a craft launched elsewhere (a probe core).
            // Kerbals and flags stand up from the ground (a Kerbal faces where it walks); a stand-in probe
            // keeps the vessel's attitude.
            let rot = match inp.stand {
                Stand::Craft => vessel_rot,
                Stand::Kerbal { .. } => {
                    // The server turns the Kerbal as KSP2 turns its rigidbody: upright on the ground and through a
                    // jump, facing the way it last walked (its heading turns toward the walk at 800 degrees a
                    // second), and with the jetpack wherever the pack points it. On a ladder it faces the craft
                    // it climbs.
                    let holder = inp
                        .vessel
                        .flight
                        .as_ref()
                        .and_then(|f| f.on_ladder)
                        .and_then(|(id, _)| inp.nearby_vessels.iter().find(|n| n.id == id))
                        .map(|n| to_model(n.pos - inp.body_pos, spin, inp.ut) - pos);
                    match holder
                        .map(|to_craft| (to_craft - up * to_craft.dot(up)).normalize_or_zero())
                    {
                        Some(level) if level.length() > 0.5 => {
                            quat_from_basis(up.cross(level), up, level)
                        }
                        _ => vessel_rot,
                    }
                }
                Stand::Flag => DQuat::from_rotation_arc(DVec3::Y, up),
            };
            // A walking Kerbal bobs and sways with its stride (the original animates a walk cycle; this
            // rigid model moves as a whole).
            let (mut at, mut rot) = (pos, rot);
            let mut kerbal_clip: Option<&str> = None;
            let mut kerbal_blend: Vec<(&'static str, f32, bool, f32)> = Vec::new();
            if matches!(inp.stand, Stand::Kerbal { .. }) {
                let landed = inp
                    .vessel
                    .flight
                    .as_ref()
                    .is_some_and(|f| f.situation == ose_net::FlightSituation::Landed);
                if let Some((p0, t0)) = self.walk_last {
                    let dt = ((inp.now_ms - t0) / 1000.0).max(1e-3);
                    let v = ((pos - p0).length() / dt).min(10.0);
                    self.walk_speed += (v - self.walk_speed) * (dt * 6.0).min(1.0);
                    let vy = ((pos - p0).dot(up) / dt).clamp(-10.0, 10.0);
                    self.climb_speed += (vy - self.climb_speed) * (dt * 6.0).min(1.0);
                    self.walk_phase += self.walk_speed * dt * 5.0;
                }
                self.walk_last = Some((pos, inp.now_ms));
                let flight = inp.vessel.flight.as_ref();
                let on_ladder = flight.is_some_and(|f| f.on_ladder.is_some());
                let boarding = flight.is_some_and(|f| f.boarding);
                let swimming = flight.is_some_and(|f| {
                    f.situation == ose_net::FlightSituation::Splashed && f.on_ladder.is_none()
                });
                // KSP2's EVA animator (animtree_kerbal_eva): the states and cross-fades of `kerbal_anim`
                let falling = !landed && !on_ladder && !boarding;
                let now_s = inp.now_ms / 1000.0;
                let fb = if self.walk_speed > 0.2 { 1.0 } else { 0.0 };
                // the jetpack's push in the Kerbal's own frame (x its left, y up, z ahead)
                let push = flight
                    .filter(|f| f.rcs)
                    .map(|f| rot.inverse() * dir_to_model(r, g(f.rcs_translate), spin, inp.ut))
                    .unwrap_or(DVec3::ZERO);
                let anim_in = crate::kerbal_anim::Inputs {
                    move_fb: fb,
                    move_lr: 0.0,
                    // the walk at 0.65 m/s to the run at 2.05 m/s (KSP2 run 14)
                    sprint: ((self.walk_speed - 0.65) / (2.05 - 0.65)).clamp(0.0, 1.0) as f32,
                    climb: if boarding {
                        1.0
                    } else {
                        (self.climb_speed / 0.3).clamp(-1.0, 1.0) as f32
                    },
                    on_ladder: on_ladder || boarding,
                    falling,
                    // leaving the ground going up is a jump; otherwise it walked or let go off something
                    jump: self.jump_asked.take()
                        || (falling && self.kerbal_was_landed && self.climb_speed > 0.8),
                    plant_flag: self
                        .flag_planted_ms
                        .get()
                        .is_some_and(|t| inp.now_ms - t < 500.0),
                    swimming,
                    // fGravity: the gravity where the Kerbal is over 9.80665
                    gravity: (inp.body_mu / r.length().max(1.0).powi(2) / 9.80665) as f32,
                    jetpack: flight.is_some_and(|f| f.rcs),
                    fly: [-push.x as f32, push.y as f32, push.z as f32],
                };
                self.kerbal_was_landed = landed;
                let machine = self
                    .kerbal_anim
                    .get_or_insert_with(|| crate::kerbal_anim::Machine::new(now_s));
                let lengths: Vec<(String, f32)> = {
                    let name = inp
                        .stand
                        .models(gpu)
                        .iter()
                        .map(|(n, _, _)| n.to_string())
                        .find(|n| n.starts_with("kerbal:anim"));
                    name.and_then(|n| gpu.model(&n))
                        .map(|m| {
                            m.rig
                                .clips
                                .iter()
                                .map(|c| (c.name.clone(), c.duration))
                                .collect()
                        })
                        .unwrap_or_default()
                };
                // a clip the model lacks lasts as long as the one that plays for it
                let dur = |clip: &str| -> f32 {
                    let length = |n: &str| lengths.iter().find(|(c, _)| c == n).map(|c| c.1);
                    kerbal_anim_resolve(clip, |n| length(n).is_some())
                        .and_then(|(n, _)| length(n))
                        .unwrap_or(1.0)
                };
                machine.update(now_s, &anim_in, &dur);
                kerbal_blend = machine.clips(now_s, &anim_in, &dur);
                kerbal_clip = kerbal_blend
                    .iter()
                    .max_by(|a, b| a.3.total_cmp(&b.3))
                    .map(|c| c.0);
                {
                    let north = (DVec3::Y - up * up.y).normalize_or_zero();
                    let east = north.cross(up);
                    let f = rot * DVec3::Z;
                    let heading = f
                        .dot(east)
                        .atan2(f.dot(north))
                        .to_degrees()
                        .rem_euclid(360.0);
                    let lean = (rot * DVec3::Y)
                        .dot(up)
                        .clamp(-1.0, 1.0)
                        .acos()
                        .to_degrees();
                    self.kerbal_pose = Some((machine.state(), heading, lean));
                }
                // The rigid stand-in bobs with its stride; the animated Kerbal walks.
                let animated = gpu.has_model("kerbal:anim_m") || gpu.has_model("kerbal:anim_f");
                if landed && self.walk_speed > 0.2 && !animated {
                    let s = self.walk_phase.sin();
                    at += up * (0.035 * s.abs());
                    rot = (rot * DQuat::from_rotation_z(0.07 * s)).normalize();
                }
            }
            // Standing on sloped terrain the Kerbal's feet follow the ground (IK); on a pad deck or the campus,
            // surfaces of their own and level, the clip's feet already stand on it.
            let mut foot_ik: Vec<(usize, glam::Quat)> = Vec::new();
            if matches!(kerbal_clip, Some("idle" | "walk" | "run")) {
                let normal = self.planet.as_ref().and_then(|planet| {
                    let ground = |d: DVec3| planet.ground_m(inp.body_id, d.normalize_or_zero());
                    let here = ground(pos)?;
                    // the server stands a Kerbal this far above the ground (`crew::go_eva`)
                    if (r.length() - inp.body_radius - 0.55 - here).abs() > 0.5 {
                        return None;
                    }
                    let north = (DVec3::Y - up * up.y).normalize_or_zero();
                    let east = north.cross(up);
                    let d = 0.75;
                    let de = (ground(pos + east * d)? - ground(pos - east * d)?) / (2.0 * d);
                    let dn = (ground(pos + north * d)? - ground(pos - north * d)?) / (2.0 * d);
                    Some((up - east * de - north * dn).normalize_or_zero())
                });
                if let Some(n) = normal {
                    for (name, _, _) in inp.stand.models(gpu) {
                        if !name.starts_with("kerbal:anim") {
                            continue;
                        }
                        let sample =
                            kerbal_sample(gpu, name, kerbal_clip.unwrap_or("idle"), inp.now_ms);
                        let Some(model) = gpu.model(name) else {
                            continue;
                        };
                        if let Some((drop, turns)) = model.rig.plant_feet(
                            sample,
                            (rot.inverse() * n).as_vec3(),
                            &KERBAL_LEGS,
                        ) {
                            at += up * drop as f64;
                            foot_ik = turns;
                        }
                        break;
                    }
                }
            }
            for (name, _, scale) in inp.stand.models(gpu) {
                let at = at + up * model_lift_m(name);
                let mut it = DrawItem::lit(name.to_string(), at - cam, rot, scale, sun);

                it.ambient = part_ambient;
                it.sun = sun_share;
                it.animation = kerbal_sample(gpu, name, kerbal_clip.unwrap_or("idle"), inp.now_ms);
                if name.starts_with("kerbal:anim") {
                    if let Some(model) = gpu.model(name) {
                        it.blend = kerbal_blend
                            .iter()
                            .filter_map(|&(clip, time, looping, w)| {
                                let find =
                                    |n: &str| model.rig.clips.iter().position(|c| c.name == n);
                                // a model exported before the clip was: the nearest one it has
                                let (name, own) = kerbal_anim_resolve(clip, |n| find(n).is_some())?;
                                let (i, looping) = (find(name)?, looping || !own);
                                Some((
                                    crate::animation::ClipSample {
                                        clip: i,
                                        time,
                                        looping,
                                    },
                                    w,
                                ))
                            })
                            .collect();
                    }
                    it.node_rotations.extend(foot_ik.iter().copied());
                }
                if let Some(c) = inp.stand.tint(name) {
                    it.color = c;
                }
                items.push(it);
            }
            if let Some(f) = readout.filter(|f| f.eva) {
                let nozzles = self.fx_nozzles.borrow();
                let translation = rot.inverse() * dir_to_model(r, g(f.rcs_translate), spin, inp.ut);
                let rotation = rot.inverse() * dir_to_model(r, g(f.rcs_rotate), spin, inp.ut);
                if let Some(jets) = nozzles.get("eva_kerbal") {
                    for nozzle in jets {
                        let throttle = if landed {
                            0.0
                        } else {
                            crate::particles::rcs_nozzle_throttle(
                                DVec3::from_array(nozzle.position),
                                DVec3::from_array(nozzle.direction),
                                translation,
                                rotation,
                                nozzle.rotate,
                                true,
                            )
                        };
                        engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                            gimbal_poses: Vec::new(),
                            gimbal: DQuat::IDENTITY,
                            instance: 0x0400000000000000
                                | (inp.vessel.id << 8)
                                | nozzle.mode as u64,
                            part: "eva_kerbal".into(),
                            model: glam::DMat4::from_rotation_translation(rot, at - cam),
                            throttle,
                            commanded: throttle,
                            pressure: crate::particles::pressure_multiplier(f.static_pressure_kpa),
                            atmosphere_density: f.atmosphere_density,
                            gravity_mps2: f.gravity_mps2,
                            relative_velocity: f.surface_speed_mps,
                            mode: nozzle.mode,
                            time: inp.now_ms * 0.001,
                            simulation_time: inp.ut,
                            vapor: None,
                            reentry: None,
                            thrust_kn: 0.0,
                            distance_from_spawn: 0.0,
                            vertical_deviation: 1.0,
                        });
                    }
                }
                if landed && self.walk_speed > 0.2 && inp.ut - self.last_footstep > 0.45 {
                    self.last_footstep = inp.ut;
                    self.bursts.queue(
                        "fx_footstep_default",
                        glam::DMat4::from_rotation_translation(rot, pos),
                        inp.ut,
                        self.walk_speed,
                    );
                }
            }
        }
        // Other vessels within a few kilometres, as the original loads crafts around the active one.
        for near in inp.nearby_vessels {
            let (o, stand) = (&near.pos, &near.stand);
            let r_o = *o - inp.body_pos;
            let p = to_model(r_o, spin, inp.ut);
            if (p - pos).length() > 5_000.0 {
                continue;
            }
            let rot = DQuat::from_rotation_arc(DVec3::Y, p.normalize_or_zero());
            if let Some(craft) = near.craft.filter(|c| !c.parts.is_empty()) {
                // The craft as it stands: its nose along its facing (upright on the ground otherwise), its
                // centre of mass on the vessel's position, as the flown craft is placed.
                let up_o = p.normalize_or_zero();
                let (dir, roll) = match near.facing {
                    Some((f, r)) if f.length() > 0.5 => (
                        dir_to_model(r_o, f, spin, inp.ut),
                        if r.length() > 0.5 {
                            dir_to_model(r_o, r, spin, inp.ut)
                        } else {
                            DVec3::ZERO
                        },
                    ),
                    _ => (up_o, DVec3::ZERO),
                };
                let z = (roll - dir * roll.dot(dir)).normalize_or_zero();
                let crot = if z.length() > 0.5 {
                    quat_from_basis(dir.cross(z), dir, z)
                } else {
                    DQuat::from_rotation_arc(DVec3::Y, dir)
                };
                let poses = crate::thumb::poses(craft);
                let mut placed = Vec::new();
                let mut lo_all = DVec3::splat(f64::INFINITY);
                let mut hi_all = DVec3::splat(f64::NEG_INFINITY);
                for (p_part, (pp, q)) in craft.parts.iter().zip(poses.iter()) {
                    let name = crate::wing_mesh::model_for(
                        gpu,
                        p_part,
                        &mut std::collections::HashSet::new(),
                    );
                    let lp = DVec3::new(-pp.x, pp.y, pp.z);
                    let lq = DQuat::from_xyzw(q.x, -q.y, -q.z, q.w).normalize();
                    if let Some(m) = gpu.model(&name) {
                        let (lo, hi) = (m.bounds_min.as_dvec3(), m.bounds_max.as_dvec3());
                        for c in 0..8 {
                            let corner = DVec3::new(
                                if c & 1 == 0 { lo.x } else { hi.x },
                                if c & 2 == 0 { lo.y } else { hi.y },
                                if c & 4 == 0 { lo.z } else { hi.z },
                            );
                            let w = lp + lq * corner;
                            lo_all = lo_all.min(w);
                            hi_all = hi_all.max(w);
                        }
                    }
                    let k = placed.len();
                    let shroud = hides_prefab_shroud(craft, k).then_some("fairing");
                    placed.push((name, lp, lq, part_paint(craft, k, near.paint), shroud));
                }
                // The vessel point is the craft's centre of mass when the server sends it (in physics, on the
                // ground too), as the flown craft is placed: standing it on its lowest point there lifted a
                // landed craft by that height, and a Kerbal on its ladder hung down by its engine.
                let anchor = if let Some(f) = near.flight {
                    -crate::orientation::mesh_origin(f.centre_of_mass_m)
                } else if !lo_all.is_finite() {
                    DVec3::ZERO
                } else if near.landed {
                    DVec3::new(0.0, lo_all.y, 0.0)
                } else {
                    (lo_all + hi_all) * 0.5
                };
                for (k, (name, lp, lq, paint, shroud)) in placed.into_iter().enumerate() {
                    if !gpu.has_model(&name) {
                        continue;
                    }
                    let at = p + crot * (lp - anchor);
                    let part_id = &craft.parts[k].part_id;
                    if let Some(f) = near.flight.filter(|f| {
                        f.firing_engines.contains(&(k as u16))
                            && (part_id.starts_with("engine_") || part_id.starts_with("booster_"))
                    }) {
                        engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                            gimbal_poses: Vec::new(),
                            gimbal: DQuat::IDENTITY,
                            instance: 0x0020000000000000 | (near.id << 16) | k as u64,
                            part: part_id.clone(),
                            model: glam::DMat4::from_rotation_translation(crot * lq, at - cam),
                            throttle: crate::particles::exhaust_throttle(
                                true,
                                f.thrust_kn,
                                f.throttle,
                                part_id.starts_with("booster_"),
                                f.situation == ose_net::FlightSituation::Crashed,
                            ),
                            pressure: crate::particles::pressure_multiplier(f.static_pressure_kpa),
                            atmosphere_density: f.atmosphere_density,
                            gravity_mps2: f.gravity_mps2,
                            relative_velocity: f.surface_speed_mps,
                            mode: 0,
                            time: inp.now_ms * 0.001,
                            simulation_time: inp.ut,
                            commanded: f.throttle,
                            vapor: None,
                            reentry: None,
                            thrust_kn: f.thrust_kn,
                            distance_from_spawn: 0.0,
                            vertical_deviation: 1.0,
                        });
                    }
                    let mut it = DrawItem::lit(name, at - cam, crot * lq, 1.0, sun);
                    it.paint = paint;
                    it.hide_containing = shroud;
                    it.ambient = part_ambient;
                    it.fill_dir = up;
                    it.fill = 0.25;
                    it.sun = sun_share;
                    if let Some(shroud) = crate::fairing_mesh::shroud_model_for(gpu, craft, k) {
                        items.push(crate::fairing_mesh::shroud_item(&it, shroud));
                    }
                    items.push(it);
                }
                continue;
            }
            // A Kerbal stands up from the ground facing where it faces (the way it walks, or its ladder).
            let rot = match (stand, near.facing) {
                (Stand::Kerbal { .. }, Some((f, _))) => {
                    let up_o = p.normalize_or_zero();
                    let ahead = dir_to_model(r_o, f, spin, inp.ut);
                    let level = (ahead - up_o * ahead.dot(up_o)).normalize_or_zero();
                    if level.length() > 0.5 {
                        quat_from_basis(up_o.cross(level), up_o, level)
                    } else {
                        rot
                    }
                }
                _ => rot,
            };
            for (name, _, scale) in stand.models(gpu) {
                let at = p + p.normalize_or_zero() * model_lift_m(name);
                let mut it = DrawItem::lit(name.to_string(), at - cam, rot, scale, sun);

                it.ambient = part_ambient;
                it.sun = sun_share;
                it.animation = kerbal_sample(gpu, name, near.clip.unwrap_or("idle"), inp.now_ms);
                if let Some(c) = stand.tint(name) {
                    it.color = c;
                }
                items.push(it);
            }
        }
        if let Some(mut fire) = engine_draws
            .iter()
            .find(|e| e.part == "fx_launchsmoke_default")
            .cloned()
        {
            fire.instance = 0x0100000000000000 | inp.vessel.id;
            fire.part = "fx_launchfire_default".into();
            engine_draws.push(fire);
        }
        self.bursts.expire(inp.ut);
        if let Some(f) = readout {
            for burst in &self.bursts.active {
                let mut model = burst.model;
                if burst.on_vessel {
                    model.w_axis += pos.extend(0.0);
                }
                model.w_axis -= cam.extend(0.0);
                engine_draws.push(crate::engine_fx_gpu::EngineDraw {
                    gimbal_poses: Vec::new(),
                    gimbal: DQuat::IDENTITY,
                    instance: burst.instance,
                    part: burst.asset.clone(),
                    model,
                    throttle: 1.0,
                    commanded: 1.0,
                    pressure: crate::particles::pressure_multiplier(f.static_pressure_kpa),
                    atmosphere_density: f.atmosphere_density,
                    gravity_mps2: f.gravity_mps2,
                    relative_velocity: burst.relative_velocity,
                    mode: 0,
                    time: inp.now_ms * 0.001,
                    simulation_time: inp.ut,
                    vapor: None,
                    reentry: None,
                    thrust_kn: 0.0,
                    distance_from_spawn: 0.0,
                    vertical_deviation: 1.0,
                });
            }
            self.last_surface_speed = f.surface_speed_mps;
        }
        // Heated parts retain their surface glow above. The legacy flame.glb cone was not a
        // reentry effect: it also appeared after burnout and during low-speed unpowered descents.
        // Sky: blue low in the atmosphere, black above it.
        let t = if inp.atmosphere_m > 0.0 {
            (alt / inp.atmosphere_m).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let k = (1.0 - t).powf(2.5);
        let clear = [0.45 * k, 0.65 * k, 0.92 * k];
        if planet_ready {
            // The planet's terrain replaces the hub scene's flat 60 km ground plane.
            // The campus's far LOD (KSCmain_LOD, a 13 km stand-in for the whole centre) would draw over the
            // detailed buildings and stand as a slab past the campus edge. The outer ground mesh is a collider
            // without a renderer in the original (the sea shows over it).
            gpu.hide_meshes(
                "ksc",
                &["ground", "KSCmain_LOD", crate::ksc3d::KSC_COLLIDER_GROUND],
            );
            if let Some(p) = self.planet.as_mut() {
                for it in items.iter_mut() {
                    let campus = it.model == "ksc";
                    it.exposure = if campus {
                        OUTDOOR_EXPOSURE
                    } else {
                        PART_EXPOSURE
                    };
                    it.true_metal = campus;
                }
                items.extend(p.scatter_items(
                    gpu,
                    &crate::planet::PlanetView {
                        body_id: inp.body_id,
                        radius_m: inp.body_radius,
                        cam,
                        sun,
                        time_s: inp.now_ms / 1000.0,
                        occluders: &occluders,
                        sun_radius_rad,
                    },
                ));
                // The terrain's air on everything drawn outdoors (the campus, its trees, craft): its aerial
                // perspective, the in-scatter brought to each item's own exposure, and its light as the sun
                // sinks (the campus stayed noon-bright over darkening land). At night the skylight is floored at
                // the terrain's own night ambient, brought to the item's ambient and exposure: a flat 0.12 left
                // the campus four times brighter than the black land round it.
                if let Some(h) = p.haze() {
                    let night = p.night_light();
                    for it in items.iter_mut().filter(|it| it.exposure > 0.0) {
                        let floor = night / (it.ambient.max(0.08) * it.exposure);
                        let sky = h.sky.map(|c| c.max(floor));
                        let k = 1.0 / it.exposure;
                        it.haze = Some([
                            [h.t[0], h.t[1], h.t[2], h.d0],
                            [h.s[0] * k, h.s[1] * k, h.s[2] * k, 1.0],
                            [h.sun[0], h.sun[1], h.sun[2], 0.0],
                            [sky[0], sky[1], sky[2], 0.0],
                        ]);
                    }
                }
            }
        }
        let extra = self
            .planet
            .as_ref()
            .filter(|_| planet_ready)
            .map(|p| p as &dyn crate::render::ExtraPass);
        for line in &link_lines {
            gpu.update_line(line);
        }
        gpu.frame_with_effects(
            "assets/parts/",
            &items,
            &link_lines,
            clear,
            crate::render::FrameEffects {
                camera: cam,
                engines: &engine_draws,
                extra,
            },
        );
        true
    }
}
