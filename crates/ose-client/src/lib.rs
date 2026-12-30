//! Browser client: rendering, input, UI and snapshot interpolation only (ADR-0002). Game logic is native.
//!
//! The page (`index.html`) is a full-window `<canvas id="map">`, a `#labels` layer with one positioned
//! element per celestial body, and a `#hud` with the universal-time readout and warp buttons. The test hooks
//! the e2e suite looks for are `data-ose="..."` attributes (`e2e/README.md`). The map is drawn with Canvas 2D
//! for now (ADR-0005); the WebGPU flight view comes later.
//!
//! Session: connect to `/ws` on the page's host, send `Hello`, keep the `BodyCatalog`, and on every
//! `TimeState` resync the clock. Each animation frame extrapolates UT from the last `TimeState` at the current
//! warp, places every body from its Keplerian elements, and redraws.

#![forbid(unsafe_code)]

pub mod analog;
pub mod animation;
#[cfg(target_arch = "wasm32")]
mod asset_cache;
#[cfg(target_arch = "wasm32")]
mod asset_queue;
pub mod audio;
pub mod authored_particles;
#[cfg(target_arch = "wasm32")]
mod authored_sprite_gpu;
pub mod authored_trails;
pub mod camera_modes;
pub mod diagnostics;
pub mod engine_fx;
#[cfg(target_arch = "wasm32")]
mod engine_fx_gpu;
pub mod fairing_mesh;
#[cfg(target_arch = "wasm32")]
pub mod flight3d;
mod frame_pacing;
pub mod ftue;
#[cfg(target_arch = "wasm32")]
mod fx_fixture;
#[cfg(target_arch = "wasm32")]
mod fx_post;
pub mod gimbal;
pub mod hud;
pub mod i18n;
pub mod input;
pub mod interaction;
pub mod kerbal_anim;
pub mod kerbin_time;
#[cfg(target_arch = "wasm32")]
pub mod ksc3d;
#[cfg(target_arch = "wasm32")]
pub mod lens_flare;
pub mod maneuver;
pub mod map_prediction;
#[cfg(target_arch = "wasm32")]
pub mod menu3d;
pub mod missions;
pub mod navball;
pub mod netstats;
pub mod ocean_fft;
pub mod orientation;
pub mod particles;
#[cfg(target_arch = "wasm32")]
pub mod planet;
pub mod planet_lod;
#[cfg(target_arch = "wasm32")]
pub mod planet_preview;
pub mod planet_scatter;
#[cfg(target_arch = "wasm32")]
mod preload;
pub mod reentry;
#[cfg(target_arch = "wasm32")]
mod reentry_gpu;
#[cfg(target_arch = "wasm32")]
pub mod render;
pub mod rendezvous;
pub use ose_guidance::plan as rendezvous_plan;
pub mod colonies_ui;
mod rendezvous_ui;
pub mod rnd;
pub mod routes_ui;
pub mod scene;
pub mod settings;
#[cfg(target_arch = "wasm32")]
mod ssao;
pub mod thumb;
pub mod tracking;
pub mod training;
pub mod trip;
pub mod tutorials;
pub mod vab;
#[cfg(target_arch = "wasm32")]
pub mod vab3d;
pub mod vapor;
pub mod wing_mesh;

use scene::{Camera, Scene, TimeSync};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{
    CanvasRenderingContext2d, Document, Element, HtmlCanvasElement, HtmlElement, MessageEvent,
    MouseEvent, WebSocket, WheelEvent,
};

use ose_net::{
    Agency, CampaignMember, ClientMessage, DepotInfo, DifficultyDefinition, DifficultyOption,
    DifficultyPreset, DifficultyValue, PatchEnd, RecordingInfo, RouteEnd, RouteInfo, ServerMessage,
    SessionInfo, SessionMode, StayedRun, PROTOCOL_VERSION, WS_PATH,
};

/// The hint shown while a Kerbal holds a ladder; taken down when it lets go or boards.
/// KSP2's time-warp notifications (`Flight/NotificationEvent/ThrottleLockedDueToTimewarp`,
/// `Notification/Alert/ActionBlockedByTimeWarpDesc`, `HUD/Tooltips/EVADisabledByTimeWarp`).
const THROTTLE_LOCKED_BY_WARP: &str = "Throttle is locked while Time Warp is over 1x.";
const WARP_BLOCKED: &str = "That action cannot be performed while you are time warping";
const EVA_BLOCKED_BY_WARP: &str = "EVA is disabled because time warp is not 1x.";
const LADDER_HINT: &str = "On the ladder: W/S climb, Space or F lets go";
const BODY_LABEL_CLASS: &str = "body";

/// The menu's screens (`screen-<name>` in index.html).
const MENU_SCREENS: [&str; 10] = [
    "login",
    "name",
    "sessions",
    "ksc",
    "launchpad",
    "vab",
    "rnd",
    "mission",
    "training",
    "paused",
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum EscAction {
    /// Open the Game Menu over what is showing.
    Pause,
    /// Close the Game Menu, back to where it was opened.
    Resume,
    /// Leave a facility for the KSC.
    ToKsc,
    /// Bring the hidden title menu back.
    ShowMenu,
    Nothing,
}

/// What Esc does, given whether the player is in a campaign and the menu screen showing (`None`: the menu is
/// hidden, in flight, the map or the tracking station). As the original: Esc closes a facility to the KSC and
/// opens the Game Menu elsewhere; it never hides the menu over nothing (that left the bare orbital view of
/// whichever body had focus).
fn esc_action(in_session: bool, screen: Option<&str>) -> EscAction {
    match (in_session, screen) {
        (false, None) => EscAction::ShowMenu,
        (false, Some(_)) => EscAction::Nothing,
        (true, Some("paused")) => EscAction::Resume,
        (true, Some("rnd" | "mission" | "training" | "launchpad")) => EscAction::ToKsc,
        (true, _) => EscAction::Pause,
    }
}

struct App {
    doc: Document,
    canvas: HtmlCanvasElement,
    ctx: CanvasRenderingContext2d,
    labels: Element,
    label_els: Vec<HtmlElement>,
    /// One label per vessel, keyed by vessel id, rebuilt when the vessel list changes.
    vessel_els: Vec<(u64, HtmlElement)>,
    /// One map marker per colony, keyed by colony id, rebuilt when the colonies change.
    colony_els: Vec<(u64, HtmlElement)>,
    /// Vessel the camera follows instead of the focus body, if any.
    follow: Option<u64>,
    /// The planned burn on the player's vessel, if any (ADR-0005).
    node: Option<Node>,
    node_el: Option<HtmlElement>,
    /// The other planned maneuver nodes (protocol 46 chains them), not the one being edited (`node`).
    nodes: Vec<Node>,
    /// Action-group bindings set in flight, by (vessel, part as launched), until the craft catches up.
    flight_actions: std::collections::HashMap<(u64, u16), Vec<(String, u32)>>,
    /// Parachute settings set in flight, by (vessel, part as launched), until the craft catches up.
    flight_chutes: std::collections::HashMap<(u64, u16), ose_data::craft::ChuteSettings>,
    /// The flight part window shows a parachute's deploy settings (`IsDeploySettingsShown`).
    flight_chute_open: bool,
    player_name: String,
    /// True once the server confirmed us as a campaign member (the map is "in session").
    in_session: bool,
    campaign: Option<(String, Vec<CampaignMember>)>,
    crafts: Vec<ose_net::CraftSummary>,
    /// Craft documents fetched for thumbnails, by library id.
    craft_docs: std::collections::HashMap<u64, ose_data::craft::Craft>,
    /// Part geometry from GET /parts.json, by part id: (size_m, center_m). Empty until it loads.
    part_sizes: std::collections::HashMap<String, (ose_math::DVec3, ose_math::DVec3)>,
    /// The full part catalog from /parts.json for the editor.
    catalog: vab::Catalog,
    editor: vab::Editor,
    vab_category: String,
    /// Picker sort (0 default, 1 name, 2 mass), size filter, and favourite parts (middle click; kept per browser).
    vab_sort: u8,
    /// The picker's order arrow: the groups and the parts in them back to front (the original's
    /// `isSortOrderAscending` off).
    vab_sort_desc: bool,
    vab_size: Option<String>,
    vab_favs: std::collections::HashSet<String>,
    /// Boxes of the last editor draw in canvas pixels, for click selection.
    vab_boxes: Vec<(usize, f64, f64, f64, f64)>,
    /// Library id of the craft being edited (set by Edit on the launch pad or after a save).
    vab_craft_id: Option<u64>,
    /// Launch as soon as the next `CraftSaved` arrives.
    launch_after_save: bool,
    difficulty_defs: Vec<DifficultyDefinition>,
    /// The live campaign lets every player fly every agency vessel (`Shared_Vessel_Control`).
    shared_control: bool,
    /// The live campaign allows reverting a flight (`AllowRevert`), and another of its players is online (the
    /// server refuses reverts then).
    allow_revert: bool,
    others_online: bool,
    /// The vessel this player last launched: the server's revert points are for that launch.
    revert_vessel: Option<u64>,
    difficulty_presets: Vec<DifficultyPreset>,
    agency_sent: bool,
    warp_holder: Option<u64>,
    /// Where the other players are in time (`ServerMessage::PlayerTimes`): warp is each player's own.
    player_times: Vec<ose_net::PlayerTime>,
    /// Catching up with this player's time (`ClientMessage::SyncTime`).
    syncing_to: Option<u64>,
    requested_warp: u32,
    /// Breadcrumb text last rendered, to rebuild the DOM only on change.
    crumbs: String,
    ut_el: Element,
    warp_el: Element,
    focus_el: Element,
    status_el: Element,
    scene: Option<Scene>,
    time: TimeSync,
    /// Stream and frame smoothness counters, published on `<body data-ose-net>` once a second.
    net: netstats::NetStats,
    diagnostics: diagnostics::Sampler,
    diagnostics_session: String,
    diagnostics_pending: Rc<std::cell::Cell<bool>>,
    /// `?netsmooth=0`: the pre-protocol-58 presentation (clock snaps, orbit-element extrapolation), for the
    /// smoothness benchmark to compare against on one build.
    legacy_netcode: bool,
    camera: Camera,
    ws: Option<WebSocket>,
    /// Campaign was requested; send Hello once the background socket opens.
    login_requested: bool,
    login_attempt: u64,
    otp_challenge: Option<(String, String)>,
    player_id: Option<u64>,
    drag: Option<(f64, f64)>,
    dpr: f64,
    /// The WebGPU renderer when the browser has an adapter; the 2D canvas is the fallback.
    #[cfg(target_arch = "wasm32")]
    gpu: Option<render::Renderer>,
    /// `?planet=<Body>`: draw only that body from a fixed viewpoint (planet_preview.rs).
    #[cfg(target_arch = "wasm32")]
    planet_preview: Option<planet_preview::Preview>,
    /// The main menu's 3D backdrop (the original's menu scene), drawn while no session is joined.
    #[cfg(target_arch = "wasm32")]
    menu3d: menu3d::MenuBackdrop,
    /// The Kerbal Space Center as a 3D scene (the original's campus), shown behind the facility panel.
    #[cfg(target_arch = "wasm32")]
    ksc3d: ksc3d::KscView,
    /// The Vehicle Assembly Building hall with the craft in 3D (the original's OAB interior).
    #[cfg(target_arch = "wasm32")]
    vab3d: vab3d::VabView,
    /// Where the last mousedown happened, to tell a click from a drag.
    press: Option<(f64, f64)>,
    /// A press on a VAB picker row (part id, where), which becomes a drag after a few pixels; and a flag
    /// that swallows the row's click after a drag.
    vab_press: Option<(String, f64, f64)>,
    /// VAB undo/redo, a placed part pressed with the left button (part index, where), and the subtree lifted
    /// off the craft while it is carried.
    vab_history: vab::History,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    vab_grab: Option<(usize, f64, f64)>,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    vab_frag: Option<vab::Fragment>,
    /// Symmetry count for surface parts (X / Shift+X) and angle snap (C), as the original's toolbar.
    vab_symmetry: u32,
    vab_snap: bool,
    /// The part the VAB camera pivots on (V or a middle click on it), to toggle back to the whole craft.
    #[cfg(target_arch = "wasm32")]
    vab_focused: Option<usize>,
    /// Ctrl+C clipboard, and whether the fragment in hand is a paste (dropped nowhere it just goes away).
    vab_clipboard: Option<vab::Fragment>,
    vab_pasting: bool,
    /// A fuel line or strut just put on: its first anchor, waiting for a click on the part it runs to.
    vab_linking: Option<usize>,
    /// The part in hand came from a picker click (not a paste).
    vab_from_picker: bool,
    /// A gizmo drag: the handle, the part, where the cursor started (device px) and the craft before it.
    vab_gizmo: Option<(usize, usize, (f64, f64), vab::Editor)>,
    /// The held part's turn and its yaw part (W/A/S/D/Q/E while holding, Space resets).
    vab_turn: ose_data::craft::Quat,
    vab_yaw: ose_data::craft::Quat,
    /// The server's staging readout of the craft in the editor (StageReport, protocol 26), and when to ask
    /// again after an edit (ms; asked 300 ms after the last change).
    vab_stages_readout: Vec<ose_net::StageReadout>,
    /// A part pressed on a stage card, to drop on another card.
    vab_stage_drag: Option<StageDrag>,
    /// The trip planner's delta-v map, once loaded.
    trip: Option<trip::TripMap>,
    /// First-time hints: the scripts, the ones already shown (kept per browser) and the messages queued.
    ftue_state: std::cell::RefCell<FtueState>,
    /// The delta-v tool's body for stage TWR (`None`: Kerbin at sea level from the server).
    vab_twr_body: Option<String>,
    /// The server's centre of mass and centre/direction of thrust, and whether their markers show.
    vab_com: Option<ose_math::DVec3>,
    vab_cot: Option<(ose_math::DVec3, ose_math::DVec3)>,
    vab_col: Option<ose_math::DVec3>,
    vab_show_col: bool,
    vab_show_com: bool,
    vab_show_cot: bool,
    /// The part whose manager window is open, and whether this opening's first change went into the history.
    vab_pam: Option<usize>,
    vab_pam_recorded: bool,
    vab_report_due: Option<f64>,
    vab_dragged: bool,
    /// The flight view (the vessel in 3D near its body).
    #[cfg(target_arch = "wasm32")]
    flight3d: flight3d::FlightView,
    navball: navball::Navball,
    /// The vessel the player is flying (launched from the pad), the craft it was built from, and whether
    /// the map is shown instead of the flight view (M).
    flying: Option<u64>,
    flight_craft: Option<ose_data::craft::Craft>,
    map_mode: bool,
    /// The menu screen the Game Menu was opened over (the KSC, the VAB), for Resume and Esc to go back to.
    paused_from: std::cell::Cell<Option<&'static str>>,
    /// Craft id of a launch waiting for `CraftLaunched`.
    pending_launch: Option<u64>,
    /// Body spin from `BodyRotation`, index-aligned with the catalog (empty until it arrives).
    body_spins: Vec<ose_net::BodySpin>,
    /// The tech tree, the original's English text (loaded from assets/loc/en.json), the researched nodes
    /// and the node shown in the R&D info panel.
    tech: Vec<rnd::TechNode>,
    loc: std::rc::Rc<std::collections::HashMap<String, String>>,
    /// The language the game's text is shown in (`i18n::LANGUAGES` code), and the catalog's own part names.
    lang: String,
    part_titles: std::collections::HashMap<String, String>,
    researched: std::collections::HashSet<String>,
    rd_selected: Option<String>,
    /// The campaign's science from `ScienceState` (protocol 13): tech tree on, points, missions in progress.
    science: Option<SciencePoints>,
    /// Missions, the Mission Control tab (primary or secondary) and the mission shown.
    missions: Vec<missions::Mission>,
    mc_primary: bool,
    /// Mission Control's Completed tab: the missions handed in.
    mc_completed: bool,
    mc_selected: Option<String>,
    /// The last Mission Control answer (accepted, turned in, or why not).
    mc_note: String,
    /// Music and sound effects, and the last stage seen in flight (vessel, stage, parts jettisoned) to play
    /// staging and decoupling sounds once.
    audio: audio::Audio,
    last_stage: Option<(u64, u32, usize)>,
    /// The flown vessel's last situation, to play the explosion once when it crashes.
    last_situation: Option<(u64, ose_net::FlightSituation)>,
    /// Timed experiments running on the flown vessel and when the server reported them (ms), for the countdown.
    running: Vec<ose_net::RunningExperiment>,
    /// The reports the flown vessel carries (Research Inventory), as the server last told.
    carried: Vec<ose_net::ReportInfo>,
    running_since_ms: f64,
    /// The live campaign's id (CampaignState), so stored per-vessel data stays with its campaign.
    campaign_id: String,
    /// Missions the player untracked in Mission Control, kept per campaign in the browser.
    untracked_missions: std::collections::HashSet<String>,
    /// What the flight sounds last saw, to play each transition once.
    flight_sound_state: Option<FlightSoundState>,
    /// The library craft the flown vessel was launched from, to fill `flight_craft` when its document arrives.
    flight_craft_id: Option<u64>,
    /// The craft a Kerbal asked to board, flown once the server accepts.
    board_target: std::cell::Cell<Option<u64>>,
    /// The crew action awaiting its CrewAck (the HUD button's id).
    crew_pending: std::cell::Cell<Option<&'static str>>,
    /// The vehicle selected on the launch pad.
    lp_selected: Option<u64>,
    /// The Tracking Station: open, the selected vessel, the "mine only" filter and the last list refresh (ms).
    tracking_open: bool,
    ts_selected: Option<u64>,
    /// The celestial body selected in the Tracking Station (its information panel).
    ts_body: Option<usize>,
    /// Object kinds the station's filters hide.
    ts_hidden: Vec<&'static str>,
    /// The resource manager's transfer picks: (resource, out tanks, in tanks), craft part indices.
    xfer_pick: Vec<hud::XferPick>,
    /// The Kerbal picked in the Kerbal Manager to move.
    km_selected: Option<String>,
    /// The VAB Colors tool paints the selected part rather than the whole vehicle.
    paint_part: bool,
    ts_mine_only: bool,
    /// The station's Favorites tab, and the favorites kept in this browser (`tracking::favorite_key`).
    ts_favorites_only: bool,
    ts_favorites: Vec<String>,
    /// The Colonies tab (protocol 75), the colony picked there, and when the colonies were last asked for.
    ts_colonies: bool,
    ts_colony: Option<u64>,
    colonies_asked_ms: f64,
    /// Delivery routes (protocol 71+): the Routes tab, what is picked there, and the campaign's routes, proving
    /// flights and depots as the server last sent them.
    ts_routes: bool,
    ts_route_pick: Option<routes_ui::Pick>,
    routes_asked_ms: f64,
    routes_known: bool,
    routes: Vec<RouteInfo>,
    route_recordings: Vec<RecordingInfo>,
    depots: Vec<DepotInfo>,
    ts_rendered_ms: f64,
    /// Whether the KSC camera is on the launch pad (glides there while the pad dialog is open).
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    ksc_on_pad: bool,
    /// Controls as last sent.
    throttle: f64,
    attitude: ose_net::AttitudeMode,
    /// Keys held down (by physical code) for the flight keys that act while held, when the held keys last
    /// moved the controls and were last sent, and the wheel input last sent (throttle, steer, brakes).
    keys: input::Held,
    /// The player's key rebinds (Settings > Input), and the action waiting for its new key.
    remap: input::Remap,
    rebinding: Option<String>,
    keys_tick_ms: f64,
    control_cadence: input::ControlCadence,
    controls_dirty: bool,
    drive_sent: (f32, f32, bool),
    /// Frames counted since `fps_since_ms`, for the FPS counter (Settings > Graphics).
    fps_frames: u32,
    fps_since_ms: f64,
    /// Text readouts refresh at 20 Hz; camera, navball and controls run every frame.
    hud_since_ms: f64,
    frame_pacer: frame_pacing::FramePacer,
    render_timings: frame_pacing::FrameTimings,
    state_timings: frame_pacing::FrameTimings,
    /// Flight HUD: speed readout in orbit (true) or surface mode, brakes latched from the action bar.
    speed_orbit: bool,
    brakes_latched: bool,
    /// The target vessel (right click its label on the map), the target speed mode, and SAS pointing at the
    /// target (true) or away from it (false), held by resending a fixed direction.
    target: Option<ose_net::TargetId>,
    speed_target: bool,
    /// Altimeter in terrain mode (height above the ground below) instead of sea level.
    alt_terrain: bool,
    /// Warp to a moment (UT) with a name for the toast, stepping the warp down on the way; the UT of the
    /// apoapsis and periapsis markers from the last map frame, for clicks on them.
    warp_to: Option<(f64, String)>,
    warp_to_sent_ms: f64,
    /// When the last "blocked by time warp" toast showed, so a held key does not stack them.
    warp_note_ms: std::cell::Cell<f64>,
    /// When the player last raised the warp, until the server's rate answers it: if the rate stays below the
    /// request for longer than a round trip, say why once.
    warp_raise_ms: Option<f64>,
    apsis_ut: [f64; 2],
    toasts: hud::Toasts,
    /// The flown vessel as last seen, for event toasts (signal, charge, sphere of influence, orbit, landing).
    flight_watch: std::cell::RefCell<Option<hud::FlightWatch>>,
    /// Your other vessels' reference bodies as last seen (the original's inactive-vessel SOI notices).
    soi_seen: std::cell::RefCell<std::collections::HashMap<u64, u16>>,
    /// Inactive vessels already announced as on a crash course (cleared once their orbit clears the ground).
    crash_course_seen: std::cell::RefCell<std::collections::HashSet<u64>>,
    /// Why the transmission last stalled, to raise KSP2's Transmission Failed alert once per stall.
    transmit_stall_seen: std::cell::RefCell<Option<String>>,
    crash_report_due: std::cell::Cell<Option<(u64, f64)>>,
    /// When the open flight report's records were last refreshed, ms.
    report_refresh_ms: std::cell::Cell<f64>,
    /// The flown vessel's records for the flight report.
    flight_records: std::cell::RefCell<Option<hud::FlightRecords>>,
    /// The records of the other vessels flown this session (a Kerbal's EVA, the craft it left), by vessel.
    flight_records_shelf: std::cell::RefCell<std::collections::HashMap<u64, hud::FlightRecords>>,
    /// Vessels this client has staged at least once: their first stage is lit, so the next is the one after.
    staged: std::collections::HashSet<u64>,
    roll_sent: f32,
    /// Rotation input last sent with SAS off (protocol 31 SetRotation): pitch, yaw, roll.
    rotation_sent: (f32, f32, f32),
    precision_sent: Option<(u64, bool)>,
    raw_rotation_sent: Option<(u64, [f32; 3])>,
    /// Launch sites from the server (protocol 30) and the one chosen (None: launch pad 1), kept per browser.
    launch_sites: Vec<ose_net::LaunchSite>,
    /// The campaign's colonies as the server last listed them (protocol 75), and the one being founded.
    colonies: Vec<ose_net::ColonyInfo>,
    colony_founding: Option<String>,
    colonies_known: bool,
    /// A craft to roll out once the launch site has been cleared of the player's vessel on it.
    launch_after_clear: Option<u64>,
    launch_site: Option<String>,
    /// The campaign's astronauts (`KerbalRoster`), the one shown in the Training Center, and the launch
    /// dialog's crew picks with the craft they were made for.
    roster: Vec<ose_net::KerbalInfo>,
    tc_selected: Option<String>,
    /// Training Center's Lessons tab (Kerbal Space Academy): shown instead of the Kerbals, the lesson picked,
    /// and the lessons from assets/ui/tutorials.json.
    tc_lessons: bool,
    /// Flight mouselook (Tab): moving the mouse turns the camera.
    mouselook: bool,
    /// The last frame's real seconds (KSP2's flight camera orbit scales mouse pixels by it).
    frame_dt_s: f64,
    /// When the last frame started (ms).
    frame_at_ms: f64,
    /// The aero overlay (F12) and the control trim (Alt + W/A/S/D/Q/E, Alt+X clears it): pitch, yaw, roll.
    aero_overlay: bool,
    /// For each loose assembly, the undo depth when it was left on the floor (0 for ones loaded).
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    loose_stamps: Vec<usize>,
    /// A press on a loose assembly in the VAB (which, where), picked up whole once dragged.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    vab_grab_loose: Option<(usize, f64, f64)>,
    /// When the players window last asked for the campaign (what everyone flies is not pushed).
    players_asked_ms: std::cell::Cell<f64>,
    /// The vessel the server was last told this view follows (`ClientMessage::Viewing`).
    viewing_sent: Option<Option<u64>>,
    /// R&D: the science archive shows in the info panel instead of the node picked.
    rd_archive: bool,
    /// VAB offset tool (2): arrows and Q/E move the selected part.
    vab_offset: bool,
    /// VAB frame of reference (F): turn the held part about its own axes instead of the craft's.
    vab_local_frame: bool,
    lesson_selected: Option<String>,
    academy: Option<tutorials::Academy>,
    lesson_run: std::cell::RefCell<Option<LessonRun>>,
    lp_crew: Vec<String>,
    lp_crew_for: Option<u64>,
    /// Other vessels' crafts from the server (protocol 39), with the craft_rev they were asked at, and
    /// the rev last asked for each.
    vessel_crafts: std::collections::HashMap<u64, (u32, Option<ose_data::craft::Craft>)>,
    vessel_craft_asked: std::collections::HashMap<u64, u32>,
    rendezvous: rendezvous::Director,
    /// The loading screen: the place it last saw (None on the main menu) and when it went up.
    loading_place: Option<&'static str>,
    loading_since: Option<f64>,
    /// Take the attitude the server holds from the next readout (after a launch or a vessel switch), so the
    /// first key press turns from there: a plane on the runway holds level along it.
    adopt_attitude: bool,
    /// When the steering keys were last let go (ms): the hold the server kept is adopted a moment later.
    adopt_after_ms: f64,
    /// When a manual turn under the stability hold ended: once the server has settled the hold where the
    /// turn left the craft, the client takes that hold over (ms).
    adopt_hold_after_ms: Option<f64>,
    /// The flown vessel's part whose window is open (right click in flight).
    flight_pam: Option<usize>,
    analog: analog::Config,
    /// Docking mode (Delete, the original's ToggleRotLinControls): W/A/S/D and Shift/Ctrl translate instead of
    /// turning and throttling.
    lin_mode: bool,
    translate_sent: (f32, f32, f32),
    /// The camera last sent for a Kerbal's jetpack (protocol 82) and when (ms).
    eva_camera_sent: Option<EvaCamera>,
    eva_camera_at: f64,
    /// EVA: run as last sent, and a Space press not yet sent as a jump.
    eva_run_sent: bool,
    /// EVA ladders (protocol 45): F asked to grab (a refusal then boards instead), the climb sent last,
    /// and whether the Kerbal was on a ladder last frame.
    eva_grab: bool,
    eva_climb_sent: f32,
    eva_on_ladder: bool,
    /// The flown Kerbal was swimming last frame (for the hint on going in).
    eva_swimming: bool,
    /// The Kerbal's heading when the walk keys went down, walked relative to while no camera has drawn (the
    /// heading it then turns to is the walk's, so backing up from it flipped round each tick).
    eva_walk_base: Option<f64>,
    eva_jump: bool,
    /// Screen points (CSS px) along the planning vessel's current orbit with their UT, from the last map
    /// frame: a click near one adds a maneuver node there, as clicking an orbit does in the original.
    orbit_pick: Vec<(f64, f64, f64)>,
    /// The point on the orbit last clicked in the map (its UT), offered as Add maneuver / Warp to.
    orbit_popup: Option<f64>,
    /// The pointer over the 3D view (CSS px from its corner), for lighting up the path a click would put a
    /// node on.
    #[cfg(target_arch = "wasm32")]
    map_cursor: Option<(f64, f64)>,
    /// Maneuver gizmo: each handle's screen direction from the node (CSS px, unit) from the last map frame,
    /// and the handle being dragged (index, press x, y, the node's delta-v components at the press).
    mnv_dirs: [(f64, f64); 6],
    mnv_drag: Option<(usize, f64, f64, [f64; 3])>,
    /// How far (CSS px) the held maneuver handle is out along its direction from where the drag started.
    mnv_along: f64,
    mnv_sent_ms: f64,
    gpu_canvas: HtmlCanvasElement,
    /// 3D orbit camera: yaw and pitch (radians) around the focus, distance in kilometres.
    orbit_yaw: f64,
    orbit_pitch: f64,
    orbit_dist_km: f64,
    #[cfg(target_arch = "wasm32")]
    map_approach: map_prediction::Cache,
}

type Shared = Rc<RefCell<App>>;

/// First-time hint state (see `ftue.rs`).
struct FtueState {
    scripts: Option<ftue::Scripts>,
    seen: std::collections::HashSet<String>,
    queue: std::collections::VecDeque<ftue::Message>,
    enabled: bool,
    /// The queue is a Training Center lesson (End Tutorial instead of No more hints).
    lesson: bool,
}

/// A lesson being played: its stage, whether PAIGE has said her piece and the stage waits on the game, and
/// the events seen since the stage began; the VAB's last part placed and picked.
#[derive(Default)]
struct LessonRun {
    id: String,
    stage: usize,
    waiting: bool,
    events: std::collections::HashSet<String>,
    last_placed: Option<String>,
    last_selected: Option<String>,
}

/// The campaign's science as the server last sent it.
struct SciencePoints {
    tech_tree: bool,
    capacity: u32,
    allocated: u32,
    missions: Vec<ose_net::MissionInfo>,
    submitted: usize,
    /// The reports themselves, for the R&D science archive.
    reports: Vec<ose_net::ReportInfo>,
}

/// The toast a teammate's `AgencyNews` shows, and its tier: the campaign is one agency, so everyone hears
/// about an unlock, a mission or science scored by anyone.
fn agency_news_text(
    by: Option<&str>,
    event: &ose_net::AgencyEvent,
    tech: impl Fn(&str) -> String,
    mission: impl Fn(&str) -> String,
) -> (String, &'static str) {
    use ose_net::AgencyEvent as E;
    let who = by.unwrap_or("The agency");
    match event {
        E::TechResearched { node } => (format!("{who} researched {}", tech(node)), "triumph"),
        E::MissionAccepted { mission: m } => {
            (format!("{who} accepted mission: {}", mission(m)), "passive")
        }
        E::MissionCompleted { mission: m } => {
            (format!("Mission complete: {}", mission(m)), "triumph")
        }
        E::MissionTurnedIn {
            mission: m,
            science,
        } => (
            format!("{who} turned in {}: +{science:.0} science", mission(m)),
            "triumph",
        ),
        E::ScienceEarned { science, reports } => (
            format!(
                "{who} earned {science:.0} science ({reports} report{})",
                if *reports == 1 { "" } else { "s" }
            ),
            "passive",
        ),
    }
}

/// What is being dragged in the VAB staging stack: a group of icons (the parts) or a whole stage.
#[derive(Clone, Debug, PartialEq)]
enum StageDrag {
    Parts(Vec<usize>),
    Stage(usize),
}

/// A maneuver node: an impulsive burn the player is planning. `anchor_ut` is UT when the node was added;
/// the time slider sets `ut = anchor_ut + dt`.
#[derive(Clone, Copy, Debug)]
struct Node {
    vessel: u64,
    anchor_ut: f64,
    ut: f64,
    prograde_mps: f64,
    normal_mps: f64,
    radial_mps: f64,
}

/// A node's delta-v, m/s.
fn node_dv(n: &Node) -> f64 {
    (n.prograde_mps.powi(2) + n.normal_mps.powi(2) + n.radial_mps.powi(2)).sqrt()
}

/// Where vessel `vessel` will be at `t` on its planned path (the patch the time falls in, so a node after
/// another sits on the orbit the first one leaves): (body, position from the body, velocity).
fn path_state(
    scene: &Scene,
    vessel: u64,
    t: f64,
) -> Option<(usize, ose_math::DVec3, ose_math::DVec3)> {
    let v = scene.vessel(vessel)?;
    let patch = scene.trajectories.get(&vessel).and_then(|ps| {
        ps.iter()
            .find(|p| p.start_ut <= t + 1e-3 && t <= p.end_ut + 1e-3)
    });
    let (body, elements) = match patch {
        Some(p) => (p.body as usize, p.orbit),
        None => (v.reference_body as usize, v.orbit),
    };
    let mu = scene.bodies.get(body)?.mu;
    let (r, vel) = scene::orbit_from(mu, &elements).state_at(t);
    Some((body, r, vel))
}

/// The map camera's vertical field of view (as `frame_3d` sets it).
const MAP_FOV_DEG: f64 = 50.0;
/// Where the original's map camera opens when nothing better is known: 20 units from the pivot
/// (`MapMagicValues.MapCameraPivotDistance`) at a map scale of 1:100000 (`MapCamera.AssignSpaceProvider`),
/// so 2000 km from the active vessel.
const MAP_OPEN_DIST_KM: f64 = 2000.0;
/// How far the opening view leans from the trajectory's normal back along the track: the path is seen at a
/// slant (a circular orbit as a wide ellipse), with the body beside the vessel rather than under it.
const MAP_OPEN_TILT_RAD: f64 = 0.95;

/// Points (from the reference body's centre, metres) along the vessel's predicted path from `ut` while it
/// stays round `body`: the server's trajectory patches, or the vessel's own conic when none has arrived.
fn flight_map_path(
    scene: &Scene,
    v: &ose_net::VesselState,
    body: usize,
    ut: f64,
) -> Vec<ose_math::DVec3> {
    let Some(b) = scene.bodies.get(body) else {
        return Vec::new();
    };
    let soi = b.soi_radius_m.unwrap_or(f64::INFINITY);
    let own = [ose_net::TrajectoryPatch {
        body: body as u16,
        orbit: v.orbit,
        start_ut: ut,
        end_ut: f64::INFINITY,
        end: PatchEnd::Final,
    }];
    let patches = scene
        .trajectories
        .get(&v.id)
        .filter(|ps| ps.iter().any(|p| p.end_ut >= ut && p.body as usize == body))
        .map(|ps| ps.as_slice())
        .unwrap_or(&own);
    let mut pts = Vec::new();
    for p in patches.iter().filter(|p| p.end_ut >= ut) {
        if p.body as usize != body {
            break;
        }
        let orbit = scene::orbit_from(b.mu, &p.orbit);
        let start = p.start_ut.max(ut);
        let end = if p.end_ut.is_finite() {
            p.end_ut
        } else if orbit.period.is_finite() {
            start + orbit.period
        } else {
            start + 6.0 * 3600.0
        };
        let n = 120;
        for s in 0..=n {
            let rel = orbit.position_at(start + (end - start) * s as f64 / n as f64);
            if rel.length() > soi * 1.02 {
                break;
            }
            pts.push(rel);
        }
    }
    pts
}

/// The flight map's opening view of the active vessel, as the original opens it: centred on the vessel,
/// which sits at its body's limb with the body beside it and the predicted path from now (`path`, from the
/// body's centre) seen at a slant, the camera just far enough back for the whole path to fit on a screen
/// `aspect` (width / height) wide, and never so close that the body stops reading as a planet. `r` and
/// `vel` are the vessel's state relative to its body (Z up). Returns the camera distance (km), yaw and
/// pitch for `frame_3d`'s Y-up orbit camera (whose screen up is the body's north).
fn flight_map_view(
    radius_m: f64,
    r: ose_math::DVec3,
    vel: ose_math::DVec3,
    path: &[ose_math::DVec3],
    aspect: f64,
) -> (f64, f64, f64) {
    use ose_math::DVec3;
    // Look along the path's normal (from the north side), leaning back along the track: the vessel stays at
    // the limb, the path ahead runs away across the screen.
    let up = r.normalized();
    let mut normal = r.cross(vel).normalized();
    if normal.length() < 0.5 || normal.cross(up).length() < 0.2 {
        // A vertical climb has no plane yet: look from the body's north instead.
        normal = DVec3::new(0.0, 0.0, 1.0);
    }
    if normal.z < 0.0 {
        normal = -normal;
    }
    let track = normal.cross(up).normalized();
    let dir = (normal * MAP_OPEN_TILT_RAD.cos() - track * MAP_OPEN_TILT_RAD.sin()).normalized();
    // The screen's axes from there: up is north (`frame_3d` passes Y up, the body's Z).
    let north = DVec3::new(0.0, 0.0, 1.0);
    let screen_up = (north - dir * north.dot(dir)).normalized();
    let screen_right = dir.cross(screen_up);
    let tan_v = (MAP_FOV_DEG * 0.5).to_radians().tan();
    let tan_h = tan_v * aspect.max(0.5);
    let fit = path
        .iter()
        .map(|p| {
            let d = *p - r;
            let toward = d.dot(dir);
            (toward + d.dot(screen_up).abs() / tan_v)
                .max(toward + d.dot(screen_right).abs() / tan_h)
        })
        .fold(0.0, f64::max);
    let dist_m = if fit > 0.0 {
        (fit * 1.08).max(radius_m * 0.35)
    } else {
        MAP_OPEN_DIST_KM * 1000.0
    };
    // Z-up -> Y-up, as `frame_3d`'s `to_km`.
    let (x, y, z) = (dir.x, dir.z, -dir.y);
    let pitch = y.clamp(-1.0, 1.0).asin().clamp(-1.5, 1.5);
    let yaw = x.atan2(z);
    (dist_m / 1000.0, yaw, pitch)
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

fn stored(key: &str) -> Option<String> {
    local_storage()?.get_item(key).ok()?
}

fn store(key: &str, value: &str) {
    if let Some(s) = local_storage() {
        s.set_item(key, value).ok();
    }
}

/// Ask for a line of text with the browser's prompt; `None` when cancelled.
fn prompt_text(message: &str, default: &str) -> Option<String> {
    web_sys::window()?
        .prompt_with_message_and_default(message, default)
        .ok()?
}

fn input_value(doc: &Document, id: &str) -> Option<f64> {
    doc.get_element_by_id(id)?
        .dyn_into::<web_sys::HtmlInputElement>()
        .ok()?
        .value()
        .parse()
        .ok()
}

fn set_input_value(doc: &Document, id: &str, v: f64) {
    if let Some(el) = doc
        .get_element_by_id(id)
        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
    {
        el.set_value(&format!("{v}"));
    }
}

/// A camera's forward and up, unit vectors (`ClientMessage::EvaCamera`).
type EvaCamera = ose_net::CameraAxes;

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn mode_name(m: SessionMode) -> &'static str {
    match m {
        SessionMode::Sandbox => "Sandbox",
        SessionMode::Exploration => "Exploration",
    }
}

fn input_string(doc: &Document, id: &str) -> Option<String> {
    doc.get_element_by_id(id)?
        .dyn_into::<web_sys::HtmlInputElement>()
        .ok()
        .map(|i| i.value())
}

fn select_value(doc: &Document, id: &str) -> Option<String> {
    doc.get_element_by_id(id)?
        .dyn_into::<web_sys::HtmlSelectElement>()
        .ok()
        .map(|s| s.value())
}

fn checkbox(doc: &Document, id: &str) -> Option<bool> {
    doc.get_element_by_id(id)?
        .dyn_into::<web_sys::HtmlInputElement>()
        .ok()
        .map(|i| i.checked())
}

/// "#rrggbb" to bytes; anything else is grey.
fn parse_rgb(hex: &str) -> [u8; 3] {
    let h = hex.trim_start_matches('#');
    if h.len() == 6 {
        if let Ok(v) = u32::from_str_radix(h, 16) {
            return [(v >> 16) as u8, (v >> 8) as u8, v as u8];
        }
    }
    [128, 128, 128]
}

fn rgb_css(c: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

/// Replace `el`'s children with `html` only when it differs from what was last put there: a list rebuilt with
/// the same content would swap the element under a click in progress (Firefox then drops the click).
fn set_html_changed(el: &Element, html: &str) {
    let key = hud::fnv(html).to_string();
    if el.get_attribute("data-ose-html").as_deref() != Some(key.as_str()) {
        el.set_inner_html(html);
        el.set_attribute("data-ose-html", &key).ok();
    }
}

fn set_text(doc: &Document, id: &str, text: &str) {
    if let Some(el) = doc.get_element_by_id(id) {
        if el.text_content().as_deref() != Some(text) {
            el.set_text_content(Some(text));
        }
    }
}

fn now_ms() -> f64 {
    web_sys::window()
        .and_then(|w| w.performance())
        .map(|p| p.now())
        .unwrap_or(0.0)
}

fn log(msg: &str) {
    web_sys::console::log_1(&JsValue::from_str(msg));
}

#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsValue> {
    console_error_panic_hook::set_once();
    let window = web_sys::window().ok_or("no window")?;
    let doc = window.document().ok_or("no document")?;
    let get = |id: &str| {
        doc.get_element_by_id(id)
            .ok_or_else(|| JsValue::from_str(&format!("no #{id}")))
    };
    let status_el = get("status")?;
    status_el.set_text_content(Some("OpenSpaceExplorer client loaded"));

    let canvas: HtmlCanvasElement = get("map")?.dyn_into()?;
    let ctx: CanvasRenderingContext2d = canvas
        .get_context("2d")?
        .ok_or("no 2d context")?
        .dyn_into()?;
    let legacy_netcode = window
        .location()
        .search()
        .is_ok_and(|q| q.contains("netsmooth=0"));
    let app: Shared = Rc::new(RefCell::new(App {
        labels: get("labels")?,
        label_els: Vec::new(),
        vessel_els: Vec::new(),
        colony_els: Vec::new(),
        follow: None,
        node: None,
        node_el: None,
        nodes: Vec::new(),
        flight_actions: Default::default(),
        flight_chutes: Default::default(),
        flight_chute_open: false,
        player_name: String::new(),
        in_session: false,
        campaign: None,
        crafts: Vec::new(),
        craft_docs: std::collections::HashMap::new(),
        part_sizes: std::collections::HashMap::new(),
        catalog: vab::Catalog::new(),
        editor: vab::Editor::default(),
        vab_category: "Pods".into(),
        vab_sort: 0,
        vab_sort_desc: false,
        vab_size: None,
        vab_favs: stored("ose.vab.favs")
            .map(|s| {
                s.split(',')
                    .filter(|p| !p.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default(),
        vab_boxes: Vec::new(),
        vab_craft_id: None,
        launch_after_save: false,
        difficulty_defs: Vec::new(),
        shared_control: true,
        allow_revert: true,
        others_online: false,
        revert_vessel: None,
        difficulty_presets: Vec::new(),
        agency_sent: false,
        warp_holder: None,
        player_times: Vec::new(),
        syncing_to: None,
        requested_warp: 1,
        crumbs: String::new(),
        ut_el: get("ut")?,
        warp_el: get("warp")?,
        focus_el: get("focus")?,
        status_el,
        scene: None,
        time: TimeSync::new(legacy_netcode),
        net: netstats::NetStats::default(),
        diagnostics: diagnostics::Sampler::default(),
        diagnostics_session: format!(
            "{:016x}{:016x}",
            js_sys::Date::now() as u64,
            (js_sys::Math::random() * u64::MAX as f64) as u64
        ),
        diagnostics_pending: Rc::new(std::cell::Cell::new(false)),
        legacy_netcode,
        camera: Camera::new(0),
        ws: None,
        login_requested: false,
        login_attempt: 0,
        otp_challenge: None,
        player_id: None,
        drag: None,
        // Settings > Graphics: render resolution as a share of the screen's pixels.
        dpr: window.device_pixel_ratio().max(1.0)
            * settings::render_scale(stored("ose.renderScale").as_deref()),
        #[cfg(target_arch = "wasm32")]
        gpu: None,
        #[cfg(target_arch = "wasm32")]
        planet_preview: window
            .location()
            .search()
            .ok()
            .and_then(|q| planet_preview::Preview::from_query(&q)),
        #[cfg(target_arch = "wasm32")]
        menu3d: menu3d::MenuBackdrop::new(),
        #[cfg(target_arch = "wasm32")]
        ksc3d: ksc3d::KscView::new(),
        #[cfg(target_arch = "wasm32")]
        vab3d: vab3d::VabView::new().with_icon_mode(
            window
                .location()
                .search()
                .is_ok_and(|q| q.contains("particons")),
        ),
        press: None,
        vab_press: None,
        vab_history: vab::History::default(),
        vab_grab: None,
        vab_frag: None,
        vab_symmetry: 1,
        vab_snap: true,
        #[cfg(target_arch = "wasm32")]
        vab_focused: None,
        vab_clipboard: None,
        vab_pasting: false,
        vab_linking: None,
        vab_from_picker: false,
        vab_gizmo: None,
        vab_turn: vab::NO_TURN,
        vab_yaw: vab::NO_TURN,
        vab_stages_readout: Vec::new(),
        vab_stage_drag: None,
        trip: None,
        ftue_state: std::cell::RefCell::new(FtueState {
            scripts: None,
            seen: stored("ose.ftue.seen")
                .map(|s| {
                    s.split(',')
                        .filter(|x| !x.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
            queue: Default::default(),
            enabled: stored("ose.ftue").as_deref() != Some("off"),
            lesson: false,
        }),
        vab_twr_body: None,
        vab_com: None,
        vab_cot: None,
        vab_col: None,
        // The original's centre-of-mass, lift and thrust markers start hidden.
        vab_show_col: stored("ose.vab.col").as_deref() == Some("on"),
        vab_show_com: stored("ose.vab.com").as_deref() == Some("on"),
        vab_show_cot: stored("ose.vab.cot").as_deref() == Some("on"),
        vab_pam: None,
        vab_pam_recorded: false,
        vab_report_due: None,
        vab_dragged: false,
        #[cfg(target_arch = "wasm32")]
        flight3d: flight3d::FlightView::new(),
        navball: navball::Navball::new(),
        flying: None,
        flight_craft: None,
        map_mode: false,
        paused_from: std::cell::Cell::new(None),
        pending_launch: None,
        body_spins: Vec::new(),
        tech: rnd::tree(),
        loc: Default::default(),
        lang: i18n::pick(
            stored("ose.lang").as_deref(),
            web_sys::window()
                .and_then(|w| w.navigator().language())
                .as_deref(),
        )
        .to_string(),
        part_titles: std::collections::HashMap::new(),
        researched: ["tNode_1v_start".to_string()].into_iter().collect(),
        rd_selected: None,
        science: None,
        missions: missions::all(),
        mc_primary: true,
        mc_completed: false,
        mc_selected: None,
        mc_note: String::new(),
        audio: audio::Audio::new(stored("ose.sound").as_deref() == Some("off")),
        last_stage: None,
        last_situation: None,
        running: Vec::new(),
        carried: Vec::new(),
        running_since_ms: 0.0,
        lp_selected: None,
        campaign_id: String::new(),
        untracked_missions: Default::default(),
        flight_sound_state: None,
        flight_craft_id: None,
        board_target: std::cell::Cell::new(None),
        crew_pending: std::cell::Cell::new(None),
        tracking_open: false,
        ts_selected: None,
        ts_body: None,
        ts_hidden: Vec::new(),
        xfer_pick: Default::default(),
        km_selected: None,
        paint_part: false,
        ts_mine_only: false,
        ts_favorites_only: false,
        ts_favorites: Vec::new(),
        ts_colonies: false,
        ts_colony: None,
        colonies_asked_ms: 0.0,
        ts_routes: false,
        ts_route_pick: None,
        routes_asked_ms: 0.0,
        routes_known: false,
        routes: Vec::new(),
        route_recordings: Vec::new(),
        depots: Vec::new(),
        ts_rendered_ms: 0.0,
        ksc_on_pad: false,
        throttle: 0.0,
        attitude: ose_net::AttitudeMode::Up,
        keys: input::Held::default(),
        remap: input::Remap::parse(&stored("ose.keys").unwrap_or_default()),
        rebinding: None,
        keys_tick_ms: 0.0,
        control_cadence: input::ControlCadence::default(),
        controls_dirty: false,
        drive_sent: (0.0, 0.0, false),
        fps_frames: 0,
        fps_since_ms: 0.0,
        hud_since_ms: f64::NEG_INFINITY,
        frame_pacer: frame_pacing::FramePacer::new(settings::frame_limit(
            stored("ose.frameLimit").as_deref(),
        )),
        render_timings: frame_pacing::FrameTimings::default(),
        state_timings: frame_pacing::FrameTimings::default(),
        speed_orbit: false,
        brakes_latched: false,
        target: None,
        speed_target: false,
        alt_terrain: false,
        warp_to: None,
        warp_to_sent_ms: 0.0,
        warp_note_ms: std::cell::Cell::new(f64::NEG_INFINITY),
        warp_raise_ms: None,
        apsis_ut: [f64::NAN; 2],
        toasts: hud::Toasts::default(),
        flight_watch: std::cell::RefCell::new(None),
        soi_seen: Default::default(),
        crash_course_seen: Default::default(),
        transmit_stall_seen: Default::default(),
        crash_report_due: std::cell::Cell::new(None),
        report_refresh_ms: std::cell::Cell::new(0.0),
        flight_records: std::cell::RefCell::new(None),
        flight_records_shelf: Default::default(),
        staged: Default::default(),
        roll_sent: 0.0,
        rotation_sent: (0.0, 0.0, 0.0),
        precision_sent: None,
        raw_rotation_sent: None,
        launch_sites: Vec::new(),
        colonies: Vec::new(),
        colony_founding: None,
        colonies_known: false,
        launch_after_clear: None,
        launch_site: stored("ose.launchSite"),
        loading_place: None,
        vessel_crafts: Default::default(),
        vessel_craft_asked: Default::default(),
        rendezvous: rendezvous::Director {
            level: rendezvous::Level::parse(stored("ose.rdv.level").as_deref().unwrap_or("off")),
            world_cues: stored("ose.rdv.world").as_deref() != Some("off"),
            audible: stored("ose.rdv.audio").as_deref() == Some("on"),
            ..Default::default()
        },
        roster: Vec::new(),
        tc_selected: None,
        tc_lessons: false,
        vab_offset: false,
        rd_archive: false,
        players_asked_ms: std::cell::Cell::new(0.0),
        viewing_sent: None,
        vab_grab_loose: None,
        loose_stamps: Vec::new(),
        mouselook: false,
        frame_dt_s: 1.0 / 60.0,
        frame_at_ms: 0.0,
        aero_overlay: false,
        vab_local_frame: false,
        lesson_selected: None,
        academy: None,
        lesson_run: std::cell::RefCell::new(None),
        lp_crew: Vec::new(),
        lp_crew_for: None,
        loading_since: None,
        adopt_attitude: false,
        adopt_after_ms: 0.0,
        adopt_hold_after_ms: None,
        lin_mode: false,
        flight_pam: None,
        analog: stored("ose.analog")
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        translate_sent: (0.0, 0.0, 0.0),
        eva_camera_sent: None,
        eva_camera_at: 0.0,
        eva_run_sent: false,
        eva_grab: false,
        eva_climb_sent: 0.0,
        eva_on_ladder: false,
        eva_swimming: false,
        eva_walk_base: None,
        eva_jump: false,
        orbit_pick: Vec::new(),
        orbit_popup: None,
        #[cfg(target_arch = "wasm32")]
        map_cursor: None,
        mnv_dirs: [(0.0, 0.0); 6],
        mnv_drag: None,
        mnv_along: 0.0,
        mnv_sent_ms: 0.0,
        gpu_canvas: get("gpu")?.dyn_into()?,
        orbit_yaw: 0.6,
        orbit_pitch: 0.5,
        orbit_dist_km: 5.0e7,
        #[cfg(target_arch = "wasm32")]
        map_approach: map_prediction::Cache::default(),
        doc,
        canvas,
        ctx,
    }));

    app.borrow_mut().resize();
    install_input(&app)?;
    rendezvous_ui::install(&app)?;
    install_label_clicks(&app)?;
    install_menu(&app)?;
    // Establish the transport while the pilot chooses a name and the menu scenery downloads.
    // Hello still waits for Campaign so we register the name the pilot actually entered.
    if let Err(e) = connect(&app) {
        log(&format!("initial connection failed: {e:?}"));
        app.borrow().connection_status(
            "disconnected",
            &format!("Server unavailable. {} to retry.", retry_action()),
        );
    }
    // Static HTML can arrive before the client starts. Enable the first interaction only after its
    // handlers are attached, so a quick click on a remote load cannot silently disappear.
    for id in ["play", "player-name", "login"] {
        if let Some(element) = app.borrow().doc.get_element_by_id(id) {
            element.remove_attribute("disabled")?;
        }
    }
    load_part_sizes(app.clone());
    install_language(&app)?;
    load_localization(app.clone());
    load_trip_planner(app.clone());
    load_ftue(app.clone());
    load_fonts();
    load_tutorials(app.clone());
    load_sounds(app.clone());
    install_audio(&app)?;
    #[cfg(target_arch = "wasm32")]
    start_webgpu(app.clone());
    animate(app);
    Ok(())
}

/// Create the wgpu renderer on the `#gpu` canvas; on success the page switches to the 3D view.
#[cfg(target_arch = "wasm32")]
fn start_webgpu(app: Shared) {
    let has_gpu = js_sys::Reflect::get(&web_sys::window().unwrap().navigator(), &"gpu".into())
        .map(|v| !v.is_undefined() && !v.is_null())
        .unwrap_or(false);
    if !has_gpu {
        app.borrow()
            .gpu_canvas
            .set_attribute("data-ose-menu-scene", "static")
            .ok();
        log("no navigator.gpu: staying on the 2D map");
        return;
    }
    let canvas = app.borrow().gpu_canvas.clone();
    wasm_bindgen_futures::spawn_local(async move {
        match render::Renderer::new(canvas).await {
            Some(r) => {
                let mut a = app.borrow_mut();
                a.gpu = Some(r);
                if let Some(body) = a.doc.body() {
                    body.class_list().add_1("webgpu").ok();
                }
                a.gpu_canvas
                    .set_attribute("data-ose-renderer", "webgpu")
                    .ok();
                a.resize();
                log("webgpu renderer ready");
            }
            None => {
                app.borrow()
                    .gpu_canvas
                    .set_attribute("data-ose-menu-scene", "static")
                    .ok();
                log("webgpu unavailable: staying on the 2D map");
            }
        }
    });
}

/// Fetch the part catalog (GET /parts.json) in the background: sizes for thumbnails, everything for the
/// editor. A missing route leaves the default cubes in place and the VAB picker empty.
/// Fetch the original's English text (assets/loc/en.json, exported by tools/export_localization.py); screens
/// fall back to the localization term when it is missing.
/// The sound list (`audio/sounds.json`, `tools/export_audio.py`); without it the client is silent.
fn load_sounds(app: Shared) {
    wasm_bindgen_futures::spawn_local(async move {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Ok(resp) =
            wasm_bindgen_futures::JsFuture::from(window.fetch_with_str("assets/audio/sounds.json"))
                .await
        else {
            return;
        };
        let Ok(resp) = resp.dyn_into::<web_sys::Response>() else {
            return;
        };
        if !resp.ok() {
            return;
        }
        let Ok(text) = resp.text() else { return };
        let Ok(text) = wasm_bindgen_futures::JsFuture::from(text).await else {
            return;
        };
        let Some(text) = text.as_string() else { return };
        app.borrow_mut()
            .audio
            .set_manifest(audio::parse_manifest(&text));
    });
}

/// Audio starts on the first gesture; buttons click like the original's (its button-select sound), and the
/// sound toggle mutes everything.
fn install_audio(app: &Shared) -> Result<(), JsValue> {
    let window = web_sys::window().ok_or("no window")?;
    let a = app.clone();
    let unlock = Closure::<dyn FnMut()>::new(move || {
        if let Ok(mut app) = a.try_borrow_mut() {
            if !app.audio.unlocked() {
                app.audio.unlock();
            }
        }
    });
    for ev in ["pointerdown", "keydown"] {
        window.add_event_listener_with_callback_and_bool(
            ev,
            unlock.as_ref().unchecked_ref(),
            true,
        )?;
    }
    unlock.forget();
    let a = app.clone();
    let click = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        let Some(el) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        let Some(button) = el.closest("button:not([disabled])").ok().flatten() else {
            return;
        };
        let Ok(mut app) = a.try_borrow_mut() else {
            return;
        };
        let key = match button.id().as_str() {
            "rd-research" => "rd_research",
            "sound-toggle" | "main-sound" => return,
            _ => "ui_select",
        };
        app.audio.play(key);
    });
    window.add_event_listener_with_callback_and_bool(
        "click",
        click.as_ref().unchecked_ref(),
        true,
    )?;
    click.forget();
    let doc = app.borrow().doc.clone();
    for btn in ["sound-toggle", "main-sound", "settings-sound"]
        .iter()
        .filter_map(|id| doc.get_element_by_id(id))
    {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let mut app = a.borrow_mut();
            let muted = !app.audio.muted;
            app.audio.set_muted(muted);
            store("ose.sound", if muted { "off" } else { "on" });
            app.show_sound_toggle();
        });
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    app.borrow().show_sound_toggle();
    install_settings(app)?;
    // Key rebinding: a click on an action's key waits for the next key press.
    app.borrow().render_rebind();
    if let Some(el) = app.borrow().doc.get_element_by_id("settings-rebind") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            let mut app = a.borrow_mut();
            if let Some(d) = t.as_ref().and_then(|e| e.get_attribute("data-rebind")) {
                app.rebinding = Some(d);
                app.render_rebind();
            } else if t.as_ref().is_some_and(|e| e.id() == "rebind-reset") {
                app.remap = input::Remap::default();
                store("ose.keys", "");
                app.render_rebind();
            }
        });
        el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // Graphics: planet detail (low, medium, high), applied at once.
    #[cfg(target_arch = "wasm32")]
    {
        let doc = app.borrow().doc.clone();
        let q = stored("ose.planetQuality");
        crate::planet::set_quality(settings::planet_quality(q.as_deref()));
        if let Some(sel) = doc
            .get_element_by_id("settings-quality")
            .and_then(|e| e.dyn_into::<web_sys::HtmlSelectElement>().ok())
        {
            sel.set_value(q.as_deref().unwrap_or("high"));
            let s2 = sel.clone();
            let cb = Closure::<dyn FnMut()>::new(move || {
                let v = s2.value();
                store("ose.planetQuality", &v);
                crate::planet::set_quality(settings::planet_quality(Some(&v)));
            });
            sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
    }
    // Graphics: render resolution (applied at once) and the FPS counter.
    {
        let doc = app.borrow().doc.clone();
        if let Some(input) = doc
            .get_element_by_id("settings-frame-limit")
            .and_then(|e| e.dyn_into::<web_sys::HtmlSelectElement>().ok())
        {
            input
                .set_value(&settings::frame_limit(stored("ose.frameLimit").as_deref()).to_string());
            let a = app.clone();
            let i2 = input.clone();
            let cb = Closure::<dyn FnMut()>::new(move || {
                let value = i2.value();
                store("ose.frameLimit", &value);
                a.borrow_mut()
                    .frame_pacer
                    .set_limit(settings::frame_limit(Some(&value)));
            });
            input.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
        let scale = settings::render_scale(stored("ose.renderScale").as_deref());
        set_text(&doc, "settings-res-text", &format!("{:.0}%", scale * 100.0));
        if let Some(input) = doc
            .get_element_by_id("settings-res")
            .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
        {
            input.set_value(&format!("{:.0}", scale * 100.0));
            let a = app.clone();
            let i2 = input.clone();
            let cb = Closure::<dyn FnMut()>::new(move || {
                let v = i2.value();
                store("ose.renderScale", &v);
                let scale = settings::render_scale(Some(&v));
                let mut app = a.borrow_mut();
                set_text(
                    &app.doc,
                    "settings-res-text",
                    &format!("{:.0}%", scale * 100.0),
                );
                let ratio = web_sys::window()
                    .map(|w| w.device_pixel_ratio())
                    .unwrap_or(1.0)
                    .max(1.0);
                app.dpr = ratio * scale;
                app.resize();
            });
            input.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
        let fps = stored("ose.fps").as_deref() == Some("on");
        if let Some(b) = doc.body() {
            b.class_list().toggle_with_force("show-fps", fps).ok();
        }
        if let Some(input) = doc
            .get_element_by_id("settings-fps")
            .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
        {
            input.set_checked(fps);
            let d = doc.clone();
            let i2 = input.clone();
            let cb = Closure::<dyn FnMut()>::new(move || {
                let on = i2.checked();
                store("ose.fps", if on { "on" } else { "off" });
                if let Some(b) = d.body() {
                    b.class_list().toggle_with_force("show-fps", on).ok();
                }
            });
            input.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
    }
    // Volume sliders (Settings > Audio), kept per browser.
    {
        let pct = |key: &str| {
            stored(key)
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(100.0)
                .clamp(0.0, 100.0)
        };
        let (music, sfx) = (pct("ose.vol.music"), pct("ose.vol.sfx"));
        app.borrow_mut()
            .audio
            .set_volumes(music / 100.0, sfx / 100.0);
        let doc = app.borrow().doc.clone();
        for (id, key, v) in [
            ("settings-music", "ose.vol.music", music),
            ("settings-sfx", "ose.vol.sfx", sfx),
        ] {
            set_text(&doc, &format!("{id}-text"), &format!("{v:.0}%"));
            let Some(input) = doc
                .get_element_by_id(id)
                .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
            else {
                continue;
            };
            input.set_value(&format!("{v:.0}"));
            let a = app.clone();
            let i2 = input.clone();
            let cb = Closure::<dyn FnMut()>::new(move || {
                let v = i2.value_as_number().clamp(0.0, 100.0);
                store(key, &format!("{v:.0}"));
                let mut app = a.borrow_mut();
                set_text(&app.doc, &format!("{id}-text"), &format!("{v:.0}%"));
                let (m, s) = (app.audio.music_scale, app.audio.sfx_scale);
                if id == "settings-music" {
                    app.audio.set_volumes(v / 100.0, s);
                } else {
                    app.audio.set_volumes(m, v / 100.0);
                }
            });
            input.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
    }
    install_rnd_nav(&app.borrow().doc.clone())?;
    // Maneuver handles take their own presses (they sit above vessel labels, which take clicks too).
    if let Some(labels) = app.borrow().doc.get_element_by_id("labels") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let target = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            let on = |sel: &str| {
                target
                    .as_ref()
                    .and_then(|e| e.closest(sel).ok().flatten())
                    .is_some()
            };
            if ev.button() != 0 {
                return;
            }
            if on(".mnv-h") {
                ev.prevent_default();
                ev.stop_propagation();
                a.borrow_mut()
                    .mnv_press(ev.client_x() as f64, ev.client_y() as f64);
            } else if on(".node") {
                // The node itself slides along the orbit (the original's DoMove).
                ev.prevent_default();
                ev.stop_propagation();
                let mut app = a.borrow_mut();
                if let Some(n) = app.node {
                    if app.warp_to.is_some() {
                        app.stop_warp();
                    }
                    app.mnv_drag = Some((
                        6,
                        ev.client_x() as f64,
                        ev.client_y() as f64,
                        [n.prograde_mps, n.normal_mps, n.radial_mps],
                    ));
                }
            }
        });
        labels.add_event_listener_with_callback("mousedown", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // Any [data-save-action="QuickSave|QuickLoad|RevertToLaunch|RevertToEditor"] element asks the server.
    let a = app.clone();
    let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        let action = ev
            .target()
            .and_then(|t| t.dyn_into::<Element>().ok())
            .and_then(|e| e.closest("[data-save-action]").ok().flatten())
            .and_then(|e| e.get_attribute("data-save-action"));
        let action = match action.as_deref() {
            Some("QuickSave") => ose_net::SaveAction::QuickSave,
            Some("QuickLoad") => ose_net::SaveAction::QuickLoad,
            Some("RevertToLaunch") => ose_net::SaveAction::RevertToLaunch,
            Some("RevertToEditor") => ose_net::SaveAction::RevertToEditor,
            _ => return,
        };
        if let Ok(app) = a.try_borrow() {
            app.save_action(action);
        }
    });
    app.borrow()
        .doc
        .add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
    cb.forget();
    Ok(())
}

/// R&D tree navigation as the original's (`RDInputDefinition`): drag with the left button to pan, wheel to
/// zoom about the pointer, arrow keys to pan. A drag does not count as a click on a node.
fn install_rnd_nav(doc: &Document) -> Result<(), JsValue> {
    use std::cell::Cell;
    let Some(tree) = doc
        .get_element_by_id("rd-tree")
        .and_then(|e| e.dyn_into::<HtmlElement>().ok())
    else {
        return Ok(());
    };
    // (pointer x, y, scroll left, top) at the press, and whether it moved far enough to be a drag.
    let press = Rc::new(Cell::new(None::<(f64, f64, f64, f64)>));
    let dragged = Rc::new(Cell::new(false));
    let zoom = Rc::new(Cell::new(1.0f64));

    let (p, d) = (press.clone(), dragged.clone());
    let t = tree.clone();
    let down = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        if ev.button() == 0 {
            p.set(Some((
                ev.client_x() as f64,
                ev.client_y() as f64,
                t.scroll_left() as f64,
                t.scroll_top() as f64,
            )));
            d.set(false);
        }
    });
    tree.add_event_listener_with_callback("mousedown", down.as_ref().unchecked_ref())?;
    down.forget();

    let (p, d) = (press.clone(), dragged.clone());
    let t = tree.clone();
    let mv = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        let Some((x0, y0, sl, st)) = p.get() else {
            return;
        };
        let (dx, dy) = (ev.client_x() as f64 - x0, ev.client_y() as f64 - y0);
        if dx.abs() + dy.abs() > 4.0 {
            d.set(true);
            t.class_list().add_1("dragging").ok();
        }
        if d.get() {
            t.set_scroll_left((sl - dx) as i32);
            t.set_scroll_top((st - dy) as i32);
        }
    });
    if let Some(w) = web_sys::window() {
        w.add_event_listener_with_callback("mousemove", mv.as_ref().unchecked_ref())?;
    }
    mv.forget();

    let p = press.clone();
    let t = tree.clone();
    let up = Closure::<dyn FnMut(MouseEvent)>::new(move |_: MouseEvent| {
        p.set(None);
        t.class_list().remove_1("dragging").ok();
    });
    if let Some(w) = web_sys::window() {
        w.add_event_listener_with_callback("mouseup", up.as_ref().unchecked_ref())?;
    }
    up.forget();

    // A click that ends a drag is swallowed before it reaches the node handler.
    let d = dragged.clone();
    let swallow = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        if d.get() {
            ev.stop_propagation();
            ev.prevent_default();
            d.set(false);
        }
    });
    tree.add_event_listener_with_callback_and_bool(
        "click",
        swallow.as_ref().unchecked_ref(),
        true,
    )?;
    swallow.forget();

    let t = tree.clone();
    let z = zoom.clone();
    let wheel = Closure::<dyn FnMut(WheelEvent)>::new(move |ev: WheelEvent| {
        ev.prevent_default();
        let old = z.get();
        let new = (old * if ev.delta_y() > 0.0 { 0.9 } else { 1.1 }).clamp(0.4, 1.6);
        z.set(new);
        // Keep the point under the pointer where it is.
        let rect = t.get_bounding_client_rect();
        let (cx, cy) = (
            ev.client_x() as f64 - rect.left(),
            ev.client_y() as f64 - rect.top(),
        );
        let k = new / old;
        let (sl, st) = (t.scroll_left() as f64, t.scroll_top() as f64);
        t.style()
            .set_property("--rd-zoom", &format!("{new:.3}"))
            .ok();
        t.set_scroll_left(((sl + cx) * k - cx) as i32);
        t.set_scroll_top(((st + cy) * k - cy) as i32);
    });
    tree.add_event_listener_with_callback("wheel", wheel.as_ref().unchecked_ref())?;
    wheel.forget();

    let t = tree.clone();
    let d2 = doc.clone();
    let keys =
        Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
            let open = d2
                .query_selector("#menu:not(.hidden) #screen-rnd.open")
                .ok()
                .flatten()
                .is_some();
            if !open {
                return;
            }
            let (dx, dy) = match event_code(&ev).as_str() {
                "ArrowLeft" => (-80, 0),
                "ArrowRight" => (80, 0),
                "ArrowUp" => (0, -80),
                "ArrowDown" => (0, 80),
                _ => return,
            };
            ev.prevent_default();
            t.set_scroll_left(t.scroll_left() + dx);
            t.set_scroll_top(t.scroll_top() + dy);
        });
    if let Some(w) = web_sys::window() {
        w.add_event_listener_with_callback("keydown", keys.as_ref().unchecked_ref())?;
    }
    keys.forget();
    Ok(())
}

/// The settings overlay: any `[data-open-settings]` element opens it; tabs, UI scale and key hints, all kept
/// in localStorage and applied at start.
fn install_settings(app: &Shared) -> Result<(), JsValue> {
    let doc = app.borrow().doc.clone();
    if let Some(button) = doc.get_element_by_id("settings-report-performance") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            a.borrow_mut()
                .report_diagnostics(ose_net::diagnostics::Reason::Manual)
        });
        button.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(el) = doc.get_element_by_id("settings-input") {
        el.set_inner_html(&format!(
            "<div id=\"settings-rebind\" data-ose=\"settings-rebind\"></div>{}",
            settings::input_html()
        ));
    }
    if let Some(panel) = doc.get_element_by_id("settings-input") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            let Some(input) = ev
                .target()
                .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
            else {
                return;
            };
            let Some(key) = input.get_attribute("data-analog") else {
                return;
            };
            let mut app = a.borrow_mut();
            let config = &mut app.analog;
            match key.as_str() {
                "enabled" => config.enabled = input.checked(),
                "dead" => config.dead_zone = input.value_as_number().clamp(0.0, 0.5),
                "curve" => config.exponent = input.value_as_number().clamp(0.25, 4.0),
                "throttle" => config.throttle_axis = input.value().parse::<usize>().ok(),
                _ => {
                    if let Some(i) = key
                        .strip_prefix("axis-")
                        .and_then(|s| s.parse::<usize>().ok())
                        .filter(|i| *i < 3)
                    {
                        config.axes[i] = input.value().parse().unwrap_or(i);
                    } else if let Some(i) = key
                        .strip_prefix("invert-")
                        .and_then(|s| s.parse::<usize>().ok())
                        .filter(|i| *i < 3)
                    {
                        config.invert[i] = input.checked();
                    }
                }
            }
            if let Ok(value) = serde_json::to_string(config) {
                store("ose.analog", &value);
            }
        });
        panel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        cb.forget();
        let config = &app.borrow().analog;
        for (key, value) in [
            ("dead", config.dead_zone),
            ("curve", config.exponent),
            ("axis-0", config.axes[0] as f64),
            ("axis-1", config.axes[1] as f64),
            ("axis-2", config.axes[2] as f64),
        ] {
            if let Some(input) = doc
                .query_selector(&format!("[data-analog='{key}']"))
                .ok()
                .flatten()
                .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
            {
                input.set_value_as_number(value);
            }
        }
        if let Some(input) = doc
            .query_selector("[data-analog='throttle']")
            .ok()
            .flatten()
            .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
        {
            input.set_value(
                &config
                    .throttle_axis
                    .map(|i| i.to_string())
                    .unwrap_or_default(),
            );
        }
        for (key, on) in [
            ("enabled", config.enabled),
            ("invert-0", config.invert[0]),
            ("invert-1", config.invert[1]),
            ("invert-2", config.invert[2]),
        ] {
            if let Some(input) = doc
                .query_selector(&format!("[data-analog='{key}']"))
                .ok()
                .flatten()
                .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
            {
                input.set_checked(on);
            }
        }
    }
    let apply_scale = |doc: &Document, pct: f64| {
        if let Some(root) = doc
            .document_element()
            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
        {
            root.style()
                .set_property(
                    "--u",
                    &format!(
                        "calc(min(calc(100vh / 1080), calc(100vw / 1920)) * {:.2})",
                        pct / 100.0
                    ),
                )
                .ok();
        }
        set_text(doc, "settings-scale-text", &format!("{pct:.0}%"));
    };
    let scale = settings::ui_scale(stored("ose.uiScale").as_deref());
    apply_scale(&doc, scale);
    if let Some(input) = doc
        .get_element_by_id("settings-scale")
        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
    {
        input.set_value(&format!("{scale:.0}"));
        let d = doc.clone();
        let i2 = input.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let pct = settings::ui_scale(Some(&i2.value()));
            store("ose.uiScale", &format!("{pct:.0}"));
            apply_scale(&d, pct);
        });
        input.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    let hints = stored("ose.hints").as_deref() != Some("off");
    if let Some(b) = doc.body() {
        b.class_list().toggle_with_force("no-hints", !hints).ok();
    }
    if let Some(input) = doc
        .get_element_by_id("settings-hints")
        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
    {
        input.set_checked(hints);
        let d = doc.clone();
        let i2 = input.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let on = i2.checked();
            store("ose.hints", if on { "on" } else { "off" });
            if let Some(b) = d.body() {
                b.class_list().toggle_with_force("no-hints", !on).ok();
            }
        });
        input.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // Open from any [data-open-settings], close with the X; tabs switch sections.
    let d = doc.clone();
    let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        let Some(el) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        if el.closest("[data-open-settings]").ok().flatten().is_some() {
            show_settings(&d, true);
        } else if el.closest("#settings-close").ok().flatten().is_some() {
            show_settings(&d, false);
        } else if let Some(tab) = el
            .closest("#settings-tabs [data-tab]")
            .ok()
            .flatten()
            .and_then(|t| t.get_attribute("data-tab"))
        {
            if let Ok(all) = d.query_selector_all("#settings [data-tab]") {
                for k in 0..all.length() {
                    if let Some(e) = all.item(k).and_then(|n| n.dyn_into::<Element>().ok()) {
                        let on = e.get_attribute("data-tab").as_deref() == Some(tab.as_str());
                        e.class_list().toggle_with_force("on", on).ok();
                    }
                }
            }
        }
    });
    doc.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
    cb.forget();
    Ok(())
}

fn show_settings(doc: &Document, open: bool) {
    if let Some(el) = doc.get_element_by_id("settings") {
        el.class_list().toggle_with_force("open", open).ok();
    }
}

fn settings_open(doc: &Document) -> bool {
    doc.get_element_by_id("settings")
        .map(|e| e.class_list().contains("open"))
        .unwrap_or(false)
}

/// What a vessel without a craft looks like; a Kerbal on EVA wears the head their roster looks give.
#[cfg(target_arch = "wasm32")]
fn stand_of(roster: &[ose_net::KerbalInfo], v: &ose_net::VesselState) -> flight3d::Stand {
    match flight3d::Stand::of(v) {
        flight3d::Stand::Kerbal { .. } => {
            let k = roster
                .iter()
                .find(|k| k.status == ose_net::KerbalStatus::Eva { vessel: v.id });
            let look = |key: &str| {
                k.and_then(|k| k.looks.iter().find(|(a, _)| a == key))
                    .map(|(_, b)| b.as_str())
            };
            let skin = look("SKINCOLOR")
                .filter(|h| h.len() == 6)
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .map(|c| [(c >> 16) as u8, (c >> 8) as u8, c as u8])
                .unwrap_or(flight3d::DEFAULT_SKIN);
            flight3d::Stand::Kerbal {
                round: look("TYPE") == Some("CIRCLE"),
                skin,
            }
        }
        s => s,
    }
}

/// The flown vessel's state the flight sounds react to.
struct FlightSoundState {
    vessel: u64,
    supersonic: bool,
    lights: bool,
    hot: Vec<u16>,
    chutes: Vec<(u16, ose_net::ChuteState)>,
    /// Parachute canopies burned away.
    chutes_lost: Vec<u16>,
    bays: Vec<(u16, bool)>,
    fairings_gone: usize,
    /// When the last footstep played (page ms).
    step_at: f64,
}

/// An experiment id as a readable name: "TemperatureScan" reads "Temperature Scan".
fn experiment_name(id: &str) -> String {
    let mut out = String::new();
    for (i, c) in id.trim_start_matches("Experiment_").chars().enumerate() {
        if c == '_' {
            out.push(' ');
        } else {
            if i > 0 && c.is_uppercase() && !out.ends_with(' ') {
                out.push(' ');
            }
            out.push(c);
        }
    }
    out
}

/// The Kerbal Space Academy lessons (assets/ui/tutorials.json); the Lessons tab stays empty without it.
fn load_tutorials(app: Shared) {
    wasm_bindgen_futures::spawn_local(async move {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Ok(resp) =
            wasm_bindgen_futures::JsFuture::from(window.fetch_with_str("assets/ui/tutorials.json"))
                .await
        else {
            return;
        };
        let Ok(resp) = resp.dyn_into::<web_sys::Response>() else {
            return;
        };
        if !resp.ok() {
            return;
        }
        let Ok(text) = resp.text() else { return };
        let Ok(text) = wasm_bindgen_futures::JsFuture::from(text).await else {
            return;
        };
        let Some(text) = text.as_string() else { return };
        if let Some(a) = tutorials::parse(&text) {
            app.borrow_mut().academy = Some(a);
        }
    });
}

/// KSP2's UI font, Realtime Rounded, when the server has it (taken from the install, never in git): added to
/// the page's fonts only after checking it is one, so a server without it logs nothing and the monospace
/// fallbacks stand.
fn load_fonts() {
    wasm_bindgen_futures::spawn_local(async move {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Some(doc) = window.document() else { return };
        for (file, weight) in [
            ("realtimerounded-regular.otf", "400"),
            ("realtimerounded-bold.otf", "700"),
        ] {
            let url = format!("assets/ui/fonts/{file}");
            let Ok(resp) = wasm_bindgen_futures::JsFuture::from(window.fetch_with_str(&url)).await
            else {
                return;
            };
            let Ok(resp) = resp.dyn_into::<web_sys::Response>() else {
                return;
            };
            if !resp.ok() {
                return;
            }
            let Ok(buf) = resp.array_buffer() else { return };
            let Ok(buf) = wasm_bindgen_futures::JsFuture::from(buf).await else {
                return;
            };
            let Ok(buf) = buf.dyn_into::<js_sys::ArrayBuffer>() else {
                return;
            };
            let head = js_sys::Uint8Array::new_with_byte_offset_and_length(
                &buf,
                0,
                4.min(buf.byte_length()),
            )
            .to_vec();
            if head != b"OTTO" && head != [0, 1, 0, 0] {
                return;
            }
            let desc = web_sys::FontFaceDescriptors::new();
            desc.set_weight(weight);
            let Ok(face) = web_sys::FontFace::new_with_array_buffer_and_descriptors(
                "Realtime Rounded",
                &buf,
                &desc,
            ) else {
                return;
            };
            doc.fonts().add(&face).ok();
        }
    });
}

/// The first-time hints (assets/ui/ftue.json); none show without it.
fn load_ftue(app: Shared) {
    wasm_bindgen_futures::spawn_local(async move {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Ok(resp) =
            wasm_bindgen_futures::JsFuture::from(window.fetch_with_str("assets/ui/ftue.json"))
                .await
        else {
            return;
        };
        let Ok(resp) = resp.dyn_into::<web_sys::Response>() else {
            return;
        };
        if !resp.ok() {
            return;
        }
        let Ok(text) = resp.text() else { return };
        let Ok(text) = wasm_bindgen_futures::JsFuture::from(text).await else {
            return;
        };
        let Some(text) = text.as_string() else { return };
        if let Some(scripts) = ftue::parse(&text) {
            app.borrow().ftue_state.borrow_mut().scripts = Some(scripts);
        }
    });
}

/// The trip planner's delta-v map (assets/ui/trip_planner.json); the Trip button stays hidden without it.
fn load_trip_planner(app: Shared) {
    wasm_bindgen_futures::spawn_local(async move {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Ok(resp) = wasm_bindgen_futures::JsFuture::from(
            window.fetch_with_str("assets/ui/trip_planner.json"),
        )
        .await
        else {
            return;
        };
        let Ok(resp) = resp.dyn_into::<web_sys::Response>() else {
            return;
        };
        if !resp.ok() {
            return;
        }
        let Ok(text) = resp.text() else { return };
        let Ok(text) = wasm_bindgen_futures::JsFuture::from(text).await else {
            return;
        };
        let Some(text) = text.as_string() else { return };
        if let Some(map) = trip::TripMap::parse(&text) {
            let mut a = app.borrow_mut();
            a.trip = Some(map);
            a.render_trip_options();
        }
    });
}

/// Fetch one of the exported string tables (`assets/loc/<code>.json`).
async fn fetch_table(code: &str) -> Option<std::collections::HashMap<String, String>> {
    let window = web_sys::window()?;
    let resp = wasm_bindgen_futures::JsFuture::from(
        window.fetch_with_str(&format!("assets/loc/{code}.json")),
    )
    .await
    .ok()?
    .dyn_into::<web_sys::Response>()
    .ok()?;
    if !resp.ok() {
        return None;
    }
    let text = wasm_bindgen_futures::JsFuture::from(resp.text().ok()?)
        .await
        .ok()?;
    serde_json::from_str(&text.as_string()?).ok()
}

/// Load the game's text in the chosen language over English (`i18n`), then show it: the page's own
/// KSP2-worded text, part names, and the R&D and Mission Control screens if open.
fn load_localization(app: Shared) {
    wasm_bindgen_futures::spawn_local(async move {
        let lang = app.borrow().lang.clone();
        let Some(en) = fetch_table("en").await else {
            return;
        };
        let table = if lang == "en" {
            None
        } else {
            fetch_table(&lang).await
        };
        let mut a = app.borrow_mut();
        if a.lang != lang {
            // the player picked another language meanwhile; its own load shows it
            return;
        }
        a.loc = std::rc::Rc::new(i18n::merge(en, table));
        i18n::set_active((lang != "en").then(|| a.loc.clone()));
        a.localize_parts();
        #[cfg(target_arch = "wasm32")]
        i18n::apply(&a.doc, &a.loc, lang == "en");
        if let Some(root) = a.doc.document_element() {
            root.set_attribute("lang", &lang).ok();
        }
        if a.rd_selected.is_some() {
            a.render_rnd();
        }
        if a.mc_selected.is_some() {
            a.render_missions();
        }
        a.render_vab_picker();
    });
}

/// The language picker (Settings > Interface): the game's languages, each in its own name.
fn install_language(app: &Shared) -> Result<(), JsValue> {
    let doc = app.borrow().doc.clone();
    let Some(sel) = doc
        .get_element_by_id("settings-lang")
        .and_then(|e| e.dyn_into::<web_sys::HtmlSelectElement>().ok())
    else {
        return Ok(());
    };
    let lang = app.borrow().lang.clone();
    let html: String = i18n::LANGUAGES
        .iter()
        .map(|(code, name)| {
            format!(
                "<option value=\"{code}\"{}>{name}</option>",
                if *code == lang { " selected" } else { "" }
            )
        })
        .collect();
    sel.set_inner_html(&html);
    let a = app.clone();
    let s2 = sel.clone();
    let cb = Closure::<dyn FnMut()>::new(move || {
        let code = i18n::pick(Some(&s2.value()), None).to_string();
        store("ose.lang", &code);
        a.borrow_mut().lang = code;
        load_localization(a.clone());
    });
    sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
    cb.forget();
    Ok(())
}

fn load_part_sizes(app: Shared) {
    wasm_bindgen_futures::spawn_local(async move {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Ok(resp) =
            wasm_bindgen_futures::JsFuture::from(window.fetch_with_str("parts.json")).await
        else {
            return;
        };
        let Ok(resp) = resp.dyn_into::<web_sys::Response>() else {
            return;
        };
        // Until the server has the route, the static fallback answers with the index page.
        let is_json = resp
            .headers()
            .get("content-type")
            .ok()
            .flatten()
            .map(|t| t.contains("json"))
            .unwrap_or(false);
        if !resp.ok() || !is_json {
            return;
        }
        let Ok(text) = resp.text() else {
            return;
        };
        let Ok(text) = wasm_bindgen_futures::JsFuture::from(text).await else {
            return;
        };
        let Some(text) = text.as_string() else {
            return;
        };
        match serde_json::from_str::<Vec<vab::PartSpec>>(&text) {
            Ok(parts) => {
                let mut a = app.borrow_mut();
                for p in parts {
                    if let Some(size) = p.size_m {
                        a.part_sizes.insert(
                            p.id.clone(),
                            (size, p.center_m.unwrap_or(ose_math::DVec3::ZERO)),
                        );
                    }
                    a.catalog.insert(p.id.clone(), p);
                }
                a.localize_parts();
                log(&format!(
                    "part catalog loaded for {} parts",
                    a.catalog.len()
                ));
                a.draw_thumbnails();
                a.render_vab_picker();
            }
            Err(e) => log(&format!("parts.json: {e}")),
        }
    });
}

/// `KeyboardEvent.code`, or "" when the browser leaves it out. Chrome's autofill (seen on macOS when it
/// fills the sign-in email) dispatches keydown events with no `code` or `key`; web-sys's getters then
/// throw inside the handler while the app is borrowed, and every later handler panics on that borrow.
fn event_code(ev: &web_sys::KeyboardEvent) -> String {
    js_sys::Reflect::get(ev, &JsValue::from_str("code"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default()
}

/// `KeyboardEvent.key`, or "" when the browser leaves it out (see [`event_code`]).
fn event_key(ev: &web_sys::KeyboardEvent) -> String {
    js_sys::Reflect::get(ev, &JsValue::from_str("key"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default()
}

/// Reload the page to pick up a newer client, unless this tab already did so in the last minute.
/// Returns whether a reload was started.
fn reload_for_update() -> bool {
    let Some(w) = web_sys::window() else {
        return false;
    };
    let now = js_sys::Date::now();
    let storage = w.session_storage().ok().flatten();
    let last = storage
        .as_ref()
        .and_then(|s| s.get_item("ose.reloaded-for-update").ok().flatten())
        .and_then(|v| v.parse::<f64>().ok());
    if last.is_some_and(|t| now - t < 60_000.0) {
        return false;
    }
    if let Some(s) = &storage {
        s.set_item("ose.reloaded-for-update", &now.to_string()).ok();
    }
    w.location().reload().is_ok()
}

/// What the pilot selects to (re)connect: Campaign on the main menu once signed in on this machine, the
/// sign-in button on the sign-in screen otherwise.
fn retry_action() -> &'static str {
    if stored("ose.token").is_some() {
        "Select Campaign"
    } else {
        "Sign in"
    }
}

/// Connect if needed and sign in: a stored session on Campaign, an email code (or, on a test server
/// that allows them, a guest account) on the sign-in screen.
fn request_sign_in(a: &Shared) {
    if a.borrow().login_requested {
        return;
    }
    let name = a
        .borrow()
        .doc
        .get_element_by_id("player-name")
        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
        .map(|i| i.value().trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Pilot".into());
    store("ose.name", &name);
    {
        let mut app = a.borrow_mut();
        set_text(&app.doc, "pilot-chip", &name);
        app.player_name = name;
        app.login_requested = true;
        app.login_attempt = app.login_attempt.wrapping_add(1);
        app.login_status("Connecting to server…", false);
    }
    if let Err(e) = connect(a) {
        log(&format!("connection failed: {e:?}"));
        a.borrow_mut().login_requested = false;
        a.borrow().connection_status(
            "disconnected",
            &format!("Could not connect. {} to retry.", retry_action()),
        );
    } else {
        let app = a.borrow();
        if let Some(ws) = app
            .ws
            .as_ref()
            .filter(|ws| ws.ready_state() == WebSocket::OPEN)
        {
            app.sign_in(ws);
        }
    }
    // An open socket can also stop receiving replies without closing (for example after a network
    // change). Never leave the active button ignoring every later click indefinitely.
    let attempt = a.borrow().login_attempt;
    let app = a.clone();
    let timeout = Closure::once_into_js(move || {
        let mut a = app.borrow_mut();
        if a.login_requested && a.login_attempt == attempt && a.player_id.is_none() {
            a.login_requested = false;
            if let Some(ws) = a.ws.take() {
                ws.set_onopen(None);
                ws.set_onclose(None);
                ws.set_onerror(None);
                ws.set_onmessage(None);
                ws.close().ok();
            }
            a.connection_status(
                "disconnected",
                "The server did not respond. Sign in to try again.",
            );
        }
    });
    if let Some(window) = web_sys::window() {
        window
            .set_timeout_with_callback_and_timeout_and_arguments_0(timeout.unchecked_ref(), 20_000)
            .ok();
    }
}

/// The front of the game: a sign-in screen first, then the main menu (Campaign, Settings, Extras).
/// A pilot already signed in on this machine starts on the main menu; Campaign resumes that session.
fn install_menu(app: &Shared) -> Result<(), JsValue> {
    let doc = app.borrow().doc.clone();
    if let Some(name) = stored("ose.name") {
        if let Some(input) = doc
            .get_element_by_id("player-name")
            .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
        {
            input.set_value(&name);
        }
        set_text(&doc, "pilot-chip", &name);
    }
    if let Some(input) = doc
        .get_element_by_id("login-email")
        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
    {
        if input.value().is_empty() {
            input.set_value(&stored("ose.email").unwrap_or_default());
        }
    }
    app.borrow().menu_screen(if stored("ose.token").is_some() {
        "name"
    } else {
        "login"
    });
    if let Some(btn) = doc.get_element_by_id("play") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            if a.borrow().player_id.is_some() {
                a.borrow_mut().open_sessions_screen();
            } else if stored("ose.token").is_none() {
                a.borrow().menu_screen("login");
            } else {
                request_sign_in(&a);
            }
        });
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // A submit button: Enter in any of the sign-in fields presses it too.
    if let Some(btn) = doc.get_element_by_id("login") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || request_sign_in(&a));
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    let wire = |id: &str, f: Box<dyn Fn(&Shared)>| -> Result<(), JsValue> {
        if let Some(el) = doc.get_element_by_id(id) {
            let a = app.clone();
            let cb = Closure::<dyn FnMut()>::new(move || f(&a));
            el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
        Ok(())
    };
    wire(
        "sessions-refresh",
        Box::new(|a| a.borrow_mut().open_sessions_screen()),
    )?;
    wire(
        "sessions-back",
        Box::new(|a| a.borrow().menu_screen("name")),
    )?;
    wire("to-sessions", Box::new(|a| a.borrow_mut().leave_session()))?;
    wire("resume", Box::new(|a| a.borrow().resume()))?;
    wire("ksc-sessions", Box::new(|a| a.borrow_mut().leave_session()))?;
    wire(
        "to-ksc",
        Box::new(|a| {
            a.borrow_mut().end_flight();
            a.borrow().open_ksc()
        }),
    )?;
    wire(
        "to-tracking",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.end_flight();
            app.open_tracking();
        }),
    )?;
    wire("fh-stage-btn", Box::new(|a| a.borrow_mut().flight_stage()))?;
    wire(
        "fh-full",
        Box::new(|a| a.borrow_mut().throttle_preset_input(true)),
    )?;
    wire(
        "fh-cut",
        Box::new(|a| a.borrow_mut().throttle_preset_input(false)),
    )?;
    wire("fh-map", Box::new(|a| a.borrow_mut().toggle_flight_map()))?;
    wire(
        "fh-ksc",
        Box::new(|a| {
            a.borrow_mut().end_flight();
            a.borrow().open_ksc()
        }),
    )?;
    // SAS modes and the action bar: one listener per container, the button id says which.
    hud::install(&doc);
    for container in ["fh-sas", "fh-actions"] {
        if let Some(el) = doc.get_element_by_id(container) {
            let a = app.clone();
            let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
                let id = ev
                    .target()
                    .and_then(|t| t.dyn_into::<Element>().ok())
                    .and_then(|e| e.closest("button").ok().flatten())
                    .map(|b| b.id());
                if let Some(id) = id {
                    a.borrow_mut().hud_button(&id);
                }
            });
            el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
    }
    wire(
        "fh-alt-mode",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.alt_terrain = !app.alt_terrain;
        }),
    )?;
    wire(
        "fh-missions-btn",
        Box::new(|a| {
            let doc = a.borrow().doc.clone();
            if let Some(el) = doc.get_element_by_id("fh-missions") {
                let open = el.class_list().toggle("open").unwrap_or(false);
                store("ose.tracker", if open { "open" } else { "closed" });
                if open {
                    for id in [
                        "fh-parts",
                        "fh-res",
                        "fh-ag",
                        "fh-inv",
                        "fh-players",
                        "fh-km",
                    ] {
                        if let Some(e) = doc.get_element_by_id(id) {
                            e.class_list().remove_1("open").ok();
                        }
                    }
                    for id in [
                        "fh-parts-btn",
                        "fh-res-btn",
                        "fh-ag-btn",
                        "fh-inv-btn",
                        "fh-players-btn",
                        "fh-crew-btn",
                    ] {
                        if let Some(e) = doc.get_element_by_id(id) {
                            e.class_list().remove_1("on").ok();
                        }
                    }
                }
                if let Some(b) = doc.get_element_by_id("fh-missions-btn") {
                    b.class_list().toggle_with_force("on", open).ok();
                }
            }
        }),
    )?;
    if stored("ose.tracker").as_deref() == Some("open") {
        for id in ["fh-missions", "fh-missions-btn"] {
            if let Some(el) = doc.get_element_by_id(id) {
                el.class_list()
                    .add_1(if id == "fh-missions" { "open" } else { "on" })
                    .ok();
            }
        }
    }
    wire(
        "fh-report-btn",
        Box::new(|a| {
            let app = a.borrow();
            let open = app
                .doc
                .get_element_by_id("flight-report")
                .is_some_and(|e| e.class_list().contains("open"));
            if open {
                if let Some(e) = app.doc.get_element_by_id("flight-report") {
                    e.class_list().remove_1("open").ok();
                }
            } else {
                app.show_flight_report(hud::FlightOutcome::InFlight, None, None);
            }
        }),
    )?;
    // Kerbal portraits: shown unless hidden from the app bar (kept per browser).
    let crew_off = stored("ose.crewPortraits").as_deref() == Some("off");
    if let Some(el) = doc.get_element_by_id("fh-crewbox") {
        el.class_list().toggle_with_force("off", crew_off).ok();
    }

    const APP_WINDOWS: [(&str, &str); 7] = [
        ("fh-crew-btn", "fh-km"),
        ("fh-missions-btn", "fh-missions"),
        ("fh-parts-btn", "fh-parts"),
        ("fh-res-btn", "fh-res"),
        ("fh-ag-btn", "fh-ag"),
        ("fh-inv-btn", "fh-inv"),
        ("fh-players-btn", "fh-players"),
    ];
    for (btn, win) in [
        ("fh-crew-btn", "fh-km"),
        ("fh-parts-btn", "fh-parts"),
        ("fh-res-btn", "fh-res"),
        ("fh-ag-btn", "fh-ag"),
        ("fh-inv-btn", "fh-inv"),
        ("fh-players-btn", "fh-players"),
    ] {
        wire(
            btn,
            Box::new(move |a| {
                let app = a.borrow();
                if let Some(el) = app.doc.get_element_by_id(win) {
                    let open = el.class_list().toggle("open").unwrap_or(false);
                    if let Some(b) = app.doc.get_element_by_id(btn) {
                        b.class_list().toggle_with_force("on", open).ok();
                    }
                    // The app windows share a place: opening one closes the others.
                    if open {
                        for (b2, w2) in APP_WINDOWS.iter().filter(|(_, w)| *w != win) {
                            for (id, class) in [(*w2, "open"), (*b2, "on")] {
                                if let Some(e) = app.doc.get_element_by_id(id) {
                                    e.class_list().remove_1(class).ok();
                                }
                            }
                        }
                        store("ose.tracker", "closed");
                    }
                }
                app.render_parts_manager();
                app.render_resource_manager();
                app.render_action_groups();
                app.render_inventory();
                app.render_players();
                app.render_kerbal_manager();
            }),
        )?;
    }
    // Sync in the players window: catch up with a player ahead in time.
    if let Some(el) = doc.get_element_by_id("fh-players-list") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let Some(t) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                return;
            };
            let Some(player) = t
                .get_attribute("data-ose-sync")
                .and_then(|p| p.parse::<u64>().ok())
            else {
                return;
            };
            let mut app = a.borrow_mut();
            if let Some(ws) = &app.ws {
                send(ws, &ClientMessage::SyncTime { player });
            }
            app.syncing_to = Some(player);
            app.update_warp_holder();
            app.render_players();
        });
        el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // Clicks in the resource manager's transfer section and in the Kerbal Manager.
    for list in ["fh-res-list", "fh-km-list"] {
        let Some(el) = doc.get_element_by_id(list) else {
            continue;
        };
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let Some(t) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                return;
            };
            let attr = |k: &str| t.get_attribute(k);
            let mut app = a.borrow_mut();
            let Some(vessel) = app.flying else { return };
            let msg = if let (Some(part), Some(res)) =
                (attr("data-xfer-bal"), attr("data-xfer-res"))
            {
                // Balance: the part in both lists; again takes it out of both
                let Ok(part) = part.parse::<u16>() else {
                    return;
                };
                let pick = xfer_pick_for(&mut app.xfer_pick, res);
                let was = pick.1.contains(&part) && pick.2.contains(&part);
                pick.1.retain(|p| *p != part);
                pick.2.retain(|p| *p != part);
                if !was {
                    pick.1.push(part);
                    pick.2.push(part);
                }
                app.render_resource_manager();
                return;
            } else if let (Some(part), Some(res)) = (
                attr("data-xfer-out").or_else(|| attr("data-xfer-in")),
                attr("data-xfer-res"),
            ) {
                let Ok(part) = part.parse::<u16>() else {
                    return;
                };
                let out = t.has_attribute("data-xfer-out");
                let pick = xfer_pick_for(&mut app.xfer_pick, res);
                // In or Out replaces a Balance
                if pick.1.contains(&part) && pick.2.contains(&part) {
                    pick.1.retain(|p| *p != part);
                    pick.2.retain(|p| *p != part);
                }
                let (mine, other) = if out {
                    (&mut pick.1, &mut pick.2)
                } else {
                    (&mut pick.2, &mut pick.1)
                };
                other.retain(|p| *p != part);
                if let Some(k) = mine.iter().position(|p| *p == part) {
                    mine.remove(k);
                } else {
                    mine.push(part);
                }
                app.render_resource_manager();
                return;
            } else if attr("data-xfer-go").is_some() {
                // every resource set up moves at once, as the original's Start
                let mut msgs: Vec<ClientMessage> = std::mem::take(&mut app.xfer_pick)
                    .into_iter()
                    .filter(hud::xfer_pick_valid)
                    .map(|(resource, from, to)| ClientMessage::TransferResource {
                        vessel,
                        resource,
                        from,
                        to,
                    })
                    .collect();
                let Some(last) = msgs.pop() else { return };
                if let Some(ws) = &app.ws {
                    for m in &msgs {
                        send(ws, m);
                    }
                }
                last
            } else if t.has_attribute("data-xfer-stop") {
                let resource = app
                    .scene
                    .as_ref()
                    .and_then(|s| s.vessel(vessel))
                    .and_then(|v| v.flight.as_ref())
                    .and_then(|f| f.transfer.as_ref())
                    .map(|x| x.0.clone())
                    .unwrap_or_default();
                ClientMessage::TransferResource {
                    vessel,
                    resource,
                    from: Vec::new(),
                    to: Vec::new(),
                }
            } else if let Some(k) = attr("data-km-kerbal") {
                app.km_selected = if app.km_selected.as_deref() == Some(k.as_str()) {
                    None
                } else {
                    Some(k)
                };
                app.render_kerbal_manager();
                return;
            } else if let Some(part) = attr("data-km-move").and_then(|p| p.parse::<u16>().ok()) {
                let Some(kerbal) = app.km_selected.take() else {
                    return;
                };
                ClientMessage::MoveCrew {
                    vessel,
                    kerbal,
                    to_part: part,
                }
            } else if t.has_attribute("data-km-portraits") {
                let on = t
                    .dyn_ref::<web_sys::HtmlInputElement>()
                    .is_some_and(|i| i.checked());
                if let Some(el) = app.doc.get_element_by_id("fh-crewbox") {
                    el.class_list().toggle_with_force("off", !on).ok();
                }
                store("ose.crewPortraits", if on { "on" } else { "off" });
                return;
            } else {
                return;
            };
            if let Some(ws) = &app.ws {
                send(ws, &msg);
            }
        });
        el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(list) = doc.get_element_by_id("fh-inv-list") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let hit = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("#inv-transmit").ok().flatten())
                .is_some();
            if hit {
                a.borrow().flight_science(1);
            }
        });
        list.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // An action group button toggles that group, as its key does.
    if let Some(list) = doc.get_element_by_id("fh-ag-list") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let g = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-ag]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ag"));
            let group = match g.as_deref() {
                Some("lights") => ose_net::ActionGroup::Lights,
                Some("rcs") => ose_net::ActionGroup::Rcs,
                Some("abort") => ose_net::ActionGroup::Abort,
                Some(n) => match n.parse::<u8>() {
                    Ok(n) => ose_net::ActionGroup::Custom(n),
                    Err(_) => return,
                },
                None => return,
            };
            a.borrow().action_group(group);
        });
        list.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // A parts manager row opens that part's window beside the list.
    if let Some(list) = doc.get_element_by_id("fh-parts-list") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let row = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-part]").ok().flatten());
            let Some(i) = row
                .and_then(|r| r.get_attribute("data-part"))
                .and_then(|v| v.parse::<usize>().ok())
            else {
                return;
            };
            let x = (ev.client_x() as f64 - 620.0).max(10.0);
            a.borrow_mut()
                .flight_open_pam(Some(i), x, ev.client_y() as f64);
        });
        list.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire(
        "fh-speed-mode",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            // Surface, orbit, then target when one is set, as the original's speed mode button.
            match (app.speed_orbit, app.speed_target) {
                (false, false) => app.speed_orbit = true,
                (true, false) if app.target.is_some() => {
                    app.speed_orbit = false;
                    app.speed_target = true;
                }
                _ => {
                    app.speed_orbit = false;
                    app.speed_target = false;
                }
            }
        }),
    )?;
    wire("ksc-button", Box::new(|a| a.borrow().open_ksc()))?;
    wire("ksc-tracking", Box::new(|a| a.borrow_mut().open_tracking()))?;
    wire(
        "ts-back",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.tracking_open = false;
            app.open_ksc();
        }),
    )?;
    for (id, mine) in [("ts-tab-all", false), ("ts-tab-mine", true)] {
        wire(
            id,
            Box::new(move |a| {
                let mut app = a.borrow_mut();
                app.ts_mine_only = mine;
                app.ts_favorites_only = false;
                app.ts_colonies = false;
                app.ts_routes = false;
                app.render_tracking();
            }),
        )?;
    }
    wire(
        "ts-tab-favorites",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.ts_favorites_only = true;
            app.ts_mine_only = false;
            app.ts_colonies = false;
            app.ts_routes = false;
            app.render_tracking();
        }),
    )?;
    // A middle click marks a vessel or a body a favorite, or unmarks it (KSP2's object picker).
    if let Some(panel) = doc.get_element_by_id("ts-list") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            if ev.button() != 1 {
                return;
            }
            let Some(el) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                return;
            };
            let Some(li) = el.closest("[data-ose-id],[data-ose-body]").ok().flatten() else {
                return;
            };
            ev.prevent_default();
            let mut app = a.borrow_mut();
            let vessel = li
                .get_attribute("data-ose-id")
                .and_then(|s| s.parse::<u64>().ok());
            let body = li
                .get_attribute("data-ose-body")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|i| app.scene.as_ref()?.bodies.get(i).map(|b| b.id.clone()));
            let Some(key) = tracking::favorite_key(vessel, body.as_deref()) else {
                return;
            };
            match app.ts_favorites.iter().position(|k| *k == key) {
                Some(at) => {
                    app.ts_favorites.remove(at);
                }
                None => app.ts_favorites.push(key),
            }
            store(
                &format!("ose.favorites.{}", app.campaign_id),
                &app.ts_favorites.join("\n"),
            );
            app.render_tracking();
        });
        panel.add_event_listener_with_callback("auxclick", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire(
        "ts-tab-colonies",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.ts_colonies = true;
            app.ts_routes = false;
            app.ask_colonies(now_ms());
            app.render_tracking();
        }),
    )?;
    wire(
        "ts-tab-routes",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.ts_routes = true;
            app.ts_colonies = false;
            app.routes_asked_ms = 0.0;
            app.ask_routes(now_ms());
            app.render_tracking();
        }),
    )?;
    if let Some(panel) = doc.get_element_by_id("tracking") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let Some(el) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                return;
            };
            let num = |attr: &str| {
                el.closest(&format!("[{attr}]"))
                    .ok()
                    .flatten()
                    .and_then(|e| e.get_attribute(attr))
                    .and_then(|s| s.parse::<u64>().ok())
            };
            let mut app = a.borrow_mut();
            if let Some(kind) = el
                .closest("[data-ose-kind]")
                .ok()
                .flatten()
                .and_then(|e| e.get_attribute("data-ose-kind"))
            {
                if let Some((k, _)) = tracking::FILTERS.iter().find(|(k, _)| *k == kind) {
                    if let Some(at) = app.ts_hidden.iter().position(|h| h == k) {
                        app.ts_hidden.remove(at);
                    } else {
                        app.ts_hidden.push(k);
                    }
                    app.render_tracking();
                }
                return;
            }
            if let Some(id) = num("data-ose-colony-abandon") {
                let name = app
                    .colonies
                    .iter()
                    .find(|c| c.id == id)
                    .map(|c| c.name.clone())
                    .unwrap_or_default();
                let sure = web_sys::window()
                    .and_then(|w| {
                        w.confirm_with_message(&format!(
                            "Abandon {name}? Its vessels stay where they are, but its launch pad goes."
                        ))
                        .ok()
                    })
                    .unwrap_or(false);
                if sure {
                    if let Some(ws) = &app.ws {
                        send(ws, &ClientMessage::AbandonColony { id });
                    }
                    app.ts_colony = None;
                }
                return;
            }
            if app.route_click(&el) {
                return;
            }
            if let Some(id) = num("data-ose-colony") {
                app.ts_colony = Some(id);
                app.render_tracking();
                return;
            }
            if let Some(id) = num("data-ose-ts-focus") {
                app.track_focus(id);
            } else if let Some(i) = num("data-ose-ts-body-focus") {
                app.set_focus(i as usize);
            } else if let Some(i) = num("data-ose-body") {
                app.ts_body = Some(i as usize);
                app.ts_selected = None;
                app.set_focus(i as usize);
                app.render_tracking();
            } else if let Some(id) = num("data-ose-ts-fly") {
                app.tracking_open = false;
                let craft = stored(&app.craft_link_key(id)).and_then(|s| s.parse::<u64>().ok());
                app.start_flight(id, craft);
            } else if let Some(id) = num("data-ose-ts-destroy") {
                // KSP2's Destroy Object (`Menu/TrackingStation/ConfirmationDialog/ConfirmObjectDestroy`).
                let name = app
                    .scene
                    .as_ref()
                    .and_then(|s| s.vessel(id))
                    .map(|v| v.name.clone())
                    .unwrap_or_else(|| "this vessel".into());
                let sure = web_sys::window()
                    .and_then(|w| {
                        w.confirm_with_message(&format!("Do you really wish to destroy {name}?"))
                            .ok()
                    })
                    .unwrap_or(false);
                if let (true, Some(ws)) = (sure, &app.ws) {
                    send(ws, &ClientMessage::DestroyVessel { vessel: id });
                    app.ts_selected = None;
                }
            } else if let Some(id) = num("data-ose-ts-recover") {
                // KSP2's `MapUISelectableEntry.PopRecoverConfirmationDialog`
                // (`Menu/TrackingStation/ConfirmationDialog/ConfirmObjectRecover`).
                let name = app
                    .scene
                    .as_ref()
                    .and_then(|s| s.vessel(id))
                    .map(|v| v.name.clone())
                    .unwrap_or_else(|| "this vessel".into());
                let sure = web_sys::window()
                    .and_then(|w| {
                        w.confirm_with_message(&format!("Do you really wish to recover {name}?"))
                            .ok()
                    })
                    .unwrap_or(true);
                if let (true, Some(ws)) = (sure, &app.ws) {
                    send(ws, &ClientMessage::RecoverVessel { vessel: id });
                }
            } else if let Some(id) = el
                .closest("li[data-ose=\"ts-vessel\"]")
                .ok()
                .flatten()
                .and_then(|e| e.get_attribute("data-ose-id"))
                .and_then(|s| s.parse::<u64>().ok())
            {
                app.ts_selected = Some(id);
                app.ts_body = None;
                app.track_focus(id);
                app.render_tracking();
            }
        });
        panel.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
        // Double click a vessel in the list to fly it.
        let a = app.clone();
        let dbl = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let id = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("li[data-ose=\"ts-vessel\"]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-id"))
                .and_then(|s| s.parse::<u64>().ok());
            if let Some(id) = id {
                a.borrow_mut().control_vessel(id);
            }
        });
        panel.add_event_listener_with_callback("dblclick", dbl.as_ref().unchecked_ref())?;
        dbl.forget();
    }
    wire(
        "ksc-launchpad",
        Box::new(|a| a.borrow_mut().open_launchpad()),
    )?;
    wire(
        "launchpad-refresh",
        Box::new(|a| a.borrow_mut().open_launchpad()),
    )?;
    wire("launchpad-back", Box::new(|a| a.borrow().open_ksc()))?;
    wire("ksc-vab", Box::new(|a| a.borrow_mut().open_vab(None)))?;
    wire("ksc-rnd", Box::new(|a| a.borrow_mut().open_rnd()))?;
    // The research button lives in the info panel, which is re-rendered; listen on the panel.
    if let Some(info) = doc.get_element_by_id("rd-info") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let id = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .filter(|e| e.id() == "rd-research")
                .and_then(|e| e.get_attribute("data-ose-node"));
            if let Some(id) = id {
                let app = a.borrow();
                set_text(&app.doc, "rd-note", "researching...");
                if let Some(ws) = &app.ws {
                    send(ws, &ClientMessage::UnlockTechNode { id });
                }
            }
        });
        info.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire("fh-science", Box::new(|a| a.borrow().flight_science(0)))?;
    for id in [
        "fh-eva",
        "fh-board",
        "fh-flag",
        "fh-takeflag",
        "fh-undock",
        "fh-grab",
    ] {
        wire(id, Box::new(move |a| a.borrow().crew_action(id)))?;
    }
    // A crew portrait's EVA button sends that Kerbal out.
    if let Some(box_el) = doc.get_element_by_id("fh-crewbox") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let name = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.get_attribute("data-eva"));
            if let Some(name) = name {
                a.borrow().crew_eva(Some(name));
            }
        });
        box_el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire("fh-transmit", Box::new(|a| a.borrow().flight_science(1)))?;
    wire("fh-recover", Box::new(|a| a.borrow().flight_science(2)))?;
    // The pause menu's Recover Vessel, as the flight HUD's.
    wire("to-recover", Box::new(|a| a.borrow().flight_science(2)))?;
    wire("rnd-back", Box::new(|a| a.borrow().open_ksc()))?;
    wire(
        "rnd-archive",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.rd_archive = !app.rd_archive;
            app.render_rnd();
        }),
    )?;
    wire("ksc-mission", Box::new(|a| a.borrow_mut().open_missions()))?;
    wire("ksc-training", Box::new(|a| a.borrow_mut().open_training()))?;
    wire("tc-back", Box::new(|a| a.borrow().open_ksc()))?;
    for (id, lessons) in [("tc-tab-kerbals", false), ("tc-tab-lessons", true)] {
        wire(
            id,
            Box::new(move |a| {
                let mut app = a.borrow_mut();
                app.tc_lessons = lessons;
                app.render_training();
            }),
        )?;
    }
    if let Some(list) = doc.get_element_by_id("tl-list") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let id = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-lesson]").ok().flatten())
                .and_then(|e| e.get_attribute("data-lesson"));
            if let Some(id) = id {
                let mut app = a.borrow_mut();
                app.lesson_selected = Some(id);
                app.render_training();
            }
        });
        list.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(info) = doc.get_element_by_id("tc-info") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let id = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("#tl-start").ok().flatten())
                .and_then(|e| e.get_attribute("data-lesson"));
            if let Some(id) = id {
                a.borrow_mut().play_lesson(&id);
            }
        });
        info.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(list) = doc.get_element_by_id("tc-list") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let name = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-ose-kerbal]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-kerbal"));
            if let Some(name) = name {
                let mut app = a.borrow_mut();
                app.tc_selected = Some(name);
                app.render_training();
            }
        });
        list.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(info) = doc.get_element_by_id("lp-info") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let mut app = a.borrow_mut();
            let mut crew = Vec::new();
            if let Ok(seats) = app.doc.query_selector_all("#lp-info [data-ose-seat]") {
                for i in 0..seats.length() {
                    if let Some(sel) = seats
                        .get(i)
                        .and_then(|n| n.dyn_into::<web_sys::HtmlSelectElement>().ok())
                    {
                        crew.push(sel.value());
                    }
                }
            }
            app.lp_crew = crew;
            app.lp_crew_for = app.lp_selected;
            app.render_launchpad_info();
        });
        info.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire("mc-back", Box::new(|a| a.borrow().open_ksc()))?;
    wire(
        "mc-tab-primary",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.mc_primary = true;
            app.mc_completed = false;
            app.render_missions();
        }),
    )?;
    wire(
        "mc-tab-secondary",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.mc_primary = false;
            app.mc_completed = false;
            app.render_missions();
        }),
    )?;
    wire(
        "mc-tab-completed",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.mc_completed = true;
            app.render_missions();
        }),
    )?;
    if let Some(panel) = doc.get_element_by_id("mc-briefing") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let Some(el) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                return;
            };
            if let Some(id) = el.get_attribute("data-ose-mission-track") {
                let mut app = a.borrow_mut();
                if !app.untracked_missions.remove(&id) {
                    app.untracked_missions.insert(id);
                }
                let mut list: Vec<&str> =
                    app.untracked_missions.iter().map(|s| s.as_str()).collect();
                list.sort_unstable();
                store(
                    &format!("ose.untracked.{}", app.campaign_id),
                    &list.join("\n"),
                );
                app.render_missions();
                app.update_mission_tracker();
                return;
            }
            let app = a.borrow();
            let Some(ws) = &app.ws else { return };
            if let Some(id) = el.get_attribute("data-ose-mission-accept") {
                send(ws, &ClientMessage::AcceptMission { id });
            } else if let Some(id) = el.get_attribute("data-ose-mission-turnin") {
                send(ws, &ClientMessage::TurnInMission { id });
            }
        });
        panel.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(list) = doc.get_element_by_id("mc-list") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let mut t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            while let Some(el) = t.clone() {
                if let Some(id) = el.get_attribute("data-ose-mission") {
                    let mut app = a.borrow_mut();
                    app.mc_selected = Some(id);
                    app.render_missions();
                    break;
                }
                t = el.parent_element();
            }
        });
        list.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(tree) = doc.get_element_by_id("rd-tree") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let mut t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            while let Some(el) = t.clone() {
                if let Some(id) = el.get_attribute("data-ose-node") {
                    let mut app = a.borrow_mut();
                    app.rd_selected = Some(id);
                    app.rd_archive = false;
                    app.render_rnd();
                    break;
                }
                t = el.parent_element();
            }
        });
        tree.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire("vab-back", Box::new(|a| a.borrow().open_ksc()))?;
    wire("vab-remove", Box::new(|a| a.borrow_mut().vab_remove()))?;
    wire("vab-clear", Box::new(|a| a.borrow_mut().vab_clear()))?;
    wire(
        "vab-stage-up",
        Box::new(|a| a.borrow_mut().vab_shift_stage(1)),
    )?;
    wire(
        "vab-stage-down",
        Box::new(|a| a.borrow_mut().vab_shift_stage(-1)),
    )?;
    wire("vab-save", Box::new(|a| a.borrow_mut().vab_save(false)))?;
    wire("vab-undo", Box::new(|a| a.borrow_mut().vab_undo(false)))?;
    if let Some(box_el) = doc.get_element_by_id("ftue") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let id = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .map(|e| e.id())
                .unwrap_or_default();
            let app = a.borrow();
            match id.as_str() {
                "ftue-next" if app.ftue_state.borrow().lesson => {
                    let last = app.ftue_state.borrow().queue.len() <= 1;
                    if last {
                        app.lesson_continue();
                    } else {
                        app.ftue_state.borrow_mut().queue.pop_front();
                        app.ftue_show();
                    }
                }
                "ftue-next" => {
                    {
                        let mut st = app.ftue_state.borrow_mut();
                        st.queue.pop_front();
                    }
                    app.ftue_show();
                }
                "ftue-off" if app.ftue_state.borrow().lesson => {
                    *app.lesson_run.borrow_mut() = None;
                    {
                        let mut st = app.ftue_state.borrow_mut();
                        st.queue.clear();
                        st.lesson = false;
                    }
                    app.ftue_show();
                }
                "ftue-off" => {
                    {
                        let mut st = app.ftue_state.borrow_mut();
                        st.enabled = false;
                        st.queue.clear();
                    }
                    store("ose.ftue", "off");
                    if let Some(i) = app
                        .doc
                        .get_element_by_id("settings-ftue")
                        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
                    {
                        i.set_checked(false);
                    }
                    app.ftue_show();
                }
                _ => {}
            }
        });
        box_el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(input) = doc
        .get_element_by_id("settings-ftue")
        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
    {
        input.set_checked(app.borrow().ftue_state.borrow().enabled);
        let a = app.clone();
        let i2 = input.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let on = i2.checked();
            store("ose.ftue", if on { "on" } else { "off" });
            let app = a.borrow();
            let mut st = app.ftue_state.borrow_mut();
            st.enabled = on;
            if on {
                // Turning hints back on shows them all again, as a new player would see them.
                st.seen.clear();
                store("ose.ftue.seen", "");
            }
        });
        input.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(sel) = doc.get_element_by_id("vab-twr-body") {
        let a = app.clone();
        let s2 = sel.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let v = s2
                .dyn_ref::<web_sys::HtmlSelectElement>()
                .map(|s| s.value())
                .unwrap_or_default();
            let mut app = a.borrow_mut();
            app.vab_twr_body = (!v.is_empty()).then_some(v);
            app.render_vab_view();
        });
        sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire(
        "vab-trip",
        Box::new(|a| {
            let app = a.borrow();
            if let Some(el) = app.doc.get_element_by_id("vab-trip-pop") {
                el.class_list().toggle("open").ok();
            }
            app.render_trip();
        }),
    )?;
    for id in ["trip-from", "trip-to", "trip-round"] {
        if let Some(el) = doc.get_element_by_id(id) {
            let a = app.clone();
            let cb = Closure::<dyn FnMut()>::new(move || a.borrow().render_trip());
            el.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
    }
    if let Some(fr) = doc.get_element_by_id("flight-report") {
        let f2 = fr.clone();
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let id = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("button").ok().flatten())
                .filter(|b| !b.has_attribute("disabled"))
                .map(|b| b.id());
            match id.as_deref() {
                Some("fr-close") => {
                    f2.class_list().remove_1("open").ok();
                }
                // the reverts are asked for by the document's [data-save-action] listener; the report
                // closes when the server accepts
                Some("fr-ksc") => {
                    f2.class_list().remove_1("open").ok();
                    let mut app = a.borrow_mut();
                    app.tracking_open = false;
                    app.end_flight();
                    app.open_ksc();
                }
                Some("fr-tracking") => {
                    f2.class_list().remove_1("open").ok();
                    let mut app = a.borrow_mut();
                    app.end_flight();
                    app.open_tracking();
                }
                _ => {}
            }
        });
        fr.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(pam) = doc.get_element_by_id("fh-pam") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            let act = t
                .as_ref()
                .and_then(|e| e.closest("[data-act]").ok().flatten())
                .and_then(|e| e.get_attribute("data-act"));
            let close = t
                .as_ref()
                .and_then(|e| e.closest("#fpam-close").ok().flatten())
                .is_some();
            let mut app = a.borrow_mut();
            let chip = t.as_ref().and_then(|e| {
                Some((
                    e.get_attribute("data-agkind")?,
                    e.get_attribute("data-agbit")?.parse::<u32>().ok()?,
                ))
            });
            let mode = t
                .as_ref()
                .and_then(|e| e.get_attribute("data-chute-mode"))
                .and_then(|m| vab::chute_mode(&m));
            if close {
                app.flight_open_pam(None, 0.0, 0.0);
            } else if let Some(mode) = mode {
                app.flight_chute_changed(|s| s.mode = mode);
            } else if t
                .as_ref()
                .is_some_and(|e| e.closest("[data-chute-toggle]").ok().flatten().is_some())
            {
                app.flight_chute_open = !app.flight_chute_open;
                app.flight_pam_refresh();
            } else if let Some((kind, bit)) = chip {
                app.flight_toggle_action(&kind, bit);
            } else if let Some(act) = act {
                app.hud_button(&act);
            }
        });
        pam.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
        let a = app.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                return;
            };
            let mut app = a.borrow_mut();
            let (Some(vessel), Some(part)) = (app.flying, app.flight_pam) else {
                return;
            };
            let Some(ws) = app.ws.clone() else { return };
            if target.has_attribute("data-control-from") {
                send(
                    &ws,
                    &ClientMessage::ControlFrom {
                        vessel,
                        part: part as u16,
                    },
                );
                return;
            }
            // A chute slider's label follows it while dragged; the setting goes on release.
            if let (Some(which), "input") =
                (target.get_attribute("data-chute"), ev.type_().as_str())
            {
                let v = target
                    .dyn_ref::<web_sys::HtmlInputElement>()
                    .map(|i| i.value_as_number())
                    .unwrap_or(0.0);
                if let Some(b) = target.next_element_sibling() {
                    b.set_text_content(Some(&if which == "pressure" {
                        format!("{v:.2} atm")
                    } else {
                        format!("{v:.0} m")
                    }));
                }
                return;
            }
            if ev.type_() != "change" {
                return;
            }
            if let Some(which) = target.get_attribute("data-chute") {
                let v = target
                    .dyn_ref::<web_sys::HtmlInputElement>()
                    .map(|i| i.value_as_number() as f32)
                    .unwrap_or(0.0);
                app.flight_chute_changed(|s| match which.as_str() {
                    "pressure" => s.min_pressure_atm = v,
                    _ => s.deploy_altitude_m = v,
                });
                return;
            }
            let Some(key) = target.get_attribute("data-part-control") else {
                return;
            };
            let mut settings = app
                .scene
                .as_ref()
                .and_then(|s| s.vessel(vessel))
                .and_then(|v| v.flight.as_ref())
                .and_then(|f| {
                    f.part_controls
                        .iter()
                        .find(|(i, _)| *i as usize == part)
                        .map(|(_, c)| *c)
                })
                .unwrap_or_default();
            let input = target.dyn_ref::<web_sys::HtmlInputElement>();
            let checked = input.is_some_and(|i| i.checked());
            let value = input
                .map(|i| i.value_as_number() / 100.)
                .unwrap_or(0.)
                .clamp(0., 1.);
            match key.as_str() {
                "wheel_enabled" => settings.wheel_enabled = checked,
                "wheel_authority" => settings.wheel_authority = value,
                "wheel_mode" => {
                    settings.wheel_mode = target
                        .dyn_ref::<web_sys::HtmlSelectElement>()
                        .and_then(|e| e.value().parse().ok())
                        .unwrap_or(0)
                }
                "gimbal_enabled" => settings.gimbal_enabled = checked,
                "gimbal_limiter" => settings.gimbal_limiter = value,
                "pitch" => settings.pitch = checked,
                "yaw" => settings.yaw = checked,
                "roll" => settings.roll = checked,
                "rcs_enabled" => settings.rcs_enabled = checked,
                "rcs_limiter" => settings.rcs_limiter = value,
                "surface_authority" => settings.surface_authority = value,
                "surface_deploy" => settings.surface_deploy = checked,
                "surface_deploy_fraction" => settings.surface_deploy_fraction = value,
                "thrust_limiter" => settings.thrust_limiter = value,
                "surface_invert" => settings.surface_invert = checked,
                _ => {
                    if let Some(i) = key
                        .strip_prefix("surface_axis-")
                        .and_then(|s| s.parse::<usize>().ok())
                        .filter(|i| *i < 3)
                    {
                        settings.surface_axes[i] = checked;
                    } else if let Some(i) = key
                        .strip_prefix("rcs_axis-")
                        .and_then(|s| s.parse::<usize>().ok())
                        .filter(|i| *i < 6)
                    {
                        settings.rcs_axes[i] = checked;
                    } else {
                        return;
                    }
                }
            }
            if settings.valid() {
                if let Some(f) = app
                    .scene
                    .as_mut()
                    .and_then(|s| s.vessels.iter_mut().find(|v| v.id == vessel))
                    .and_then(|v| v.flight.as_mut())
                {
                    f.part_controls.retain(|(i, _)| *i as usize != part);
                    f.part_controls.push((part as u16, settings));
                }
                send(
                    &ws,
                    &ClientMessage::ConfigurePart {
                        vessel,
                        part: part as u16,
                        settings,
                    },
                );
            }
        });
        pam.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        pam.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        pam.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // The signal indicator: with no signal and antennas folded, a click extends them.
    wire(
        "fh-comm",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            let folded = app
                .flying
                .and_then(|id| app.scene.as_ref()?.vessel(id))
                .and_then(|v| v.flight.as_ref())
                .is_some_and(|f| !f.comm_connected && f.antennas.iter().any(|(_, out)| !out));
            if folded {
                app.hud_button("fh-act-antenna");
            }
        }),
    )?;
    wire(
        "fh-map-info-toggle",
        Box::new(|a| {
            let app = a.borrow();
            if let Some(el) = app.doc.get_element_by_id("fh-map-info") {
                el.class_list().toggle("closed").ok();
            }
        }),
    )?;
    for (id, open) in [("main-extras", true), ("credits-close", false)] {
        wire(
            id,
            Box::new(move |a| {
                if let Some(el) = a.borrow().doc.get_element_by_id("credits") {
                    el.class_list().toggle_with_force("open", open).ok();
                }
            }),
        )?;
    }
    wire(
        "vab-orient",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.vab_record();
            let plane = !app.editor.plane_new;
            app.editor.set_plane(plane);
            // Planes go to the runway, rockets to the pad, as the original's hangar and VAB do.
            let site = if plane { "Runway_1" } else { "LaunchPad_1" };
            if app.launch_sites.iter().any(|s| s.id == site) {
                app.launch_site = Some(site.to_string());
                store("ose.launchSite", site);
                app.render_launch_sites();
            }
            app.render_vab();
        }),
    )?;
    for id in ["vab-site", "lp-site"] {
        if let Some(sel) = doc.get_element_by_id(id) {
            let a = app.clone();
            let s2 = sel.clone();
            let cb = Closure::<dyn FnMut()>::new(move || {
                let v = s2
                    .dyn_ref::<web_sys::HtmlSelectElement>()
                    .map(|s| s.value())
                    .unwrap_or_default();
                let mut app = a.borrow_mut();
                store("ose.launchSite", &v);
                app.launch_site = (!v.is_empty()).then_some(v);
                app.render_launch_sites();
            });
            sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
    }
    if let Some(pam) = doc.get_element_by_id("vab-pam") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            let Some(input) = ev
                .target()
                .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
            else {
                return;
            };
            let mut app = a.borrow_mut();
            if let Some(which) = input.get_attribute("data-chute") {
                let v = input.value_as_number() as f32;
                app.vab_chute_changed(|s| match which.as_str() {
                    "pressure" => s.min_pressure_atm = v,
                    _ => s.deploy_altitude_m = v,
                });
            } else if input.id() == "pam-crossfeed" {
                app.vab_pam_changed(None, 0.0, Some(input.checked()));
            } else if input.id() == "pam-wing-ctrl" {
                app.vab_wing_changed(None, input.checked() as u8 as f64);
            } else if let Some(name) = input.get_attribute("data-wing") {
                app.vab_wing_changed(Some(&name), input.value_as_number());
            } else if input.id() == "pam-fair-cap" {
                app.vab_fairing_changed(&format!("cap:{}", input.checked() as u8));
            } else if input.id() == "pam-fair-eject" {
                app.vab_fairing_changed(&format!("eject:{}", input.value_as_number()));
            } else if let Some(k) = input.get_attribute("data-fair") {
                app.vab_fairing_changed(&format!("{k}:{}", input.value_as_number()));
            } else if let Some(k) = input.get_attribute("data-res").and_then(|v| v.parse().ok()) {
                app.vab_pam_changed(Some(k), input.value_as_number(), None);
            }
        });
        pam.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
        cb.forget();
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            let close = t
                .as_ref()
                .and_then(|e| e.closest("#pam-close").ok().flatten())
                .is_some();
            let num = |k: &str| {
                t.as_ref()
                    .and_then(|e| e.get_attribute(k))
                    .and_then(|v| v.parse::<usize>().ok())
            };
            let mut app = a.borrow_mut();
            if let Some(mode) = t
                .as_ref()
                .and_then(|e| e.get_attribute("data-chute-mode"))
                .and_then(|m| vab::chute_mode(&m))
            {
                app.vab_chute_changed(|s| s.mode = mode);
                if let (Some(el), Some(i)) = (app.doc.get_element_by_id("vab-pam"), app.vab_pam) {
                    el.set_inner_html(&vab::pam_html(&app.editor.craft, i, &app.catalog));
                }
                return;
            }
            let chip = t.as_ref().and_then(|e| {
                Some((
                    e.get_attribute("data-agkind")?,
                    e.get_attribute("data-agbit")?.parse::<u32>().ok()?,
                ))
            });
            if let Some(act) = t
                .as_ref()
                .and_then(|e| e.closest("[data-fair-act]").ok().flatten())
                .and_then(|e| e.get_attribute("data-fair-act"))
            {
                app.vab_fairing_changed(&act);
                if let (Some(i), Some(el)) = (app.vab_pam, app.doc.get_element_by_id("vab-pam")) {
                    el.set_inner_html(&vab::pam_html(&app.editor.craft, i, &app.catalog));
                }
                return;
            }
            if let (Some((kind, bit)), Some(i)) = (chip, app.vab_pam) {
                app.vab_record();
                if let Some(p) = app.editor.craft.parts.get_mut(i) {
                    vab::toggle_action(&mut p.actions, &kind, bit);
                }
                app.editor.sync_symmetry(i);
                if let Some(el) = app.doc.get_element_by_id("vab-pam") {
                    el.set_inner_html(&vab::pam_html(&app.editor.craft, i, &app.catalog));
                }
                return;
            }
            if close {
                app.vab_open_pam(None, 0.0, 0.0);
            } else if let Some(k) = num("data-loose-launch") {
                app.vab_open_pam(None, 0.0, 0.0);
                app.make_launch_assembly(k);
            } else if let Some(k) = num("data-loose-delete") {
                app.vab_open_pam(None, 0.0, 0.0);
                app.delete_loose(k);
            }
        });
        pam.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire(
        "vab-paint-btn",
        Box::new(|a| {
            let app = a.borrow();
            if let Some(el) = app.doc.get_element_by_id("vab-paint-pop") {
                el.class_list().toggle("open").ok();
            }
            app.render_paint();
        }),
    )?;
    if let Some(pop) = doc.get_element_by_id("vab-paint-pop") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            let Some(t) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                return;
            };
            let mut app = a.borrow_mut();
            if let Some(target) = t.get_attribute("data-paint-target") {
                app.paint_part = target == "part" && app.editor.selected.is_some();
                app.render_paint();
            } else if t.has_attribute("data-paint-reset") {
                app.paint(None, None, true);
            } else if let Some(c) = t
                .get_attribute("data-paint-base")
                .and_then(|s| vab::parse_hex(&s))
            {
                app.paint(Some(c), None, false);
            } else if let Some(c) = t
                .get_attribute("data-paint-accent")
                .and_then(|s| vab::parse_hex(&s))
            {
                app.paint(None, Some(c), false);
            } else if let Some(key) = t.get_attribute("data-paint-input") {
                let c = t
                    .dyn_ref::<web_sys::HtmlInputElement>()
                    .and_then(|i| vab::parse_hex(&i.value()));
                if let Some(c) = c {
                    if key == "base" {
                        app.paint(Some(c), None, false);
                    } else {
                        app.paint(None, Some(c), false);
                    }
                }
            }
        });
        // Swatches on click; the colour wells as they change ("input" while dragging, "change" at the end).
        for ev in ["click", "change"] {
            pop.add_event_listener_with_callback(ev, cb.as_ref().unchecked_ref())?;
        }
        cb.forget();
    }
    wire(
        "vab-report-btn",
        Box::new(|a| {
            if let Some(el) = a.borrow().doc.get_element_by_id("vab-report-pop") {
                el.class_list().toggle("open").ok();
            }
        }),
    )?;
    wire(
        "vab-col",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.vab_show_col = !app.vab_show_col;
            store("ose.vab.col", if app.vab_show_col { "on" } else { "off" });
            app.render_vab_view();
        }),
    )?;
    for (id, com) in [("vab-com", true), ("vab-cot", false)] {
        wire(
            id,
            Box::new(move |a| {
                let mut app = a.borrow_mut();
                let on = if com {
                    app.vab_show_com = !app.vab_show_com;
                    app.vab_show_com
                } else {
                    app.vab_show_cot = !app.vab_show_cot;
                    app.vab_show_cot
                };
                store(
                    if com { "ose.vab.com" } else { "ose.vab.cot" },
                    if on { "on" } else { "off" },
                );
                app.render_vab_view();
            }),
        )?;
    }
    wire(
        "vab-load",
        Box::new(|a| {
            let app = a.borrow();
            if let Some(el) = app.doc.get_element_by_id("vab-load-pop") {
                let open = el.class_list().toggle("open").unwrap_or(false);
                if open {
                    app.render_vab_load();
                    if let Some(ws) = &app.ws {
                        send(ws, &ClientMessage::CraftList);
                    }
                }
            }
        }),
    )?;
    if let Some(list) = doc.get_element_by_id("vab-load-list") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let id = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-ose-id]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-id"))
                .and_then(|v| v.parse::<u64>().ok());
            if let Some(id) = id {
                let mut app = a.borrow_mut();
                if let Some(el) = app.doc.get_element_by_id("vab-load-pop") {
                    el.class_list().remove_1("open").ok();
                }
                app.vab_record();
                app.open_vab(Some(id));
            }
        });
        list.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire(
        "vab-sym",
        Box::new(|a| a.borrow_mut().vab_cycle_symmetry(false)),
    )?;
    wire(
        "vab-snap",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.vab_snap = !app.vab_snap;
            app.render_vab();
        }),
    )?;
    wire("vab-redo", Box::new(|a| a.borrow_mut().vab_undo(true)))?;
    // A part dragged from one stage card to another changes stage (the original's moveStagePartGroup).
    if let Some(list) = doc.get_element_by_id("vab-stages") {
        let a = app.clone();
        let down = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            if ev.button() != 0 {
                return;
            }
            let t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            let group: Option<Vec<usize>> = t
                .as_ref()
                .and_then(|e| e.closest("[data-ose-group]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-group"))
                .map(|v| v.split(',').filter_map(|x| x.parse().ok()).collect());
            let head = t
                .as_ref()
                .and_then(|e| e.closest("[data-ose-stagehead]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-stagehead"))
                .and_then(|v| v.parse::<usize>().ok());
            let drag = match (group, head) {
                (Some(g), _) if !g.is_empty() => Some(StageDrag::Parts(g)),
                (_, Some(n)) => Some(StageDrag::Stage(n)),
                _ => None,
            };
            if let Some(d) = drag {
                ev.prevent_default();
                let app = a.borrow();
                // Leave the search box (or any field): keys like Ctrl+Z belong to the editor again.
                if let Some(f) = app
                    .doc
                    .active_element()
                    .and_then(|e| e.dyn_into::<HtmlElement>().ok())
                {
                    f.blur().ok();
                }
                if let Some(b) = app.doc.body() {
                    b.class_list().add_1("stage-dragging").ok();
                }
                drop(app);
                a.borrow_mut().vab_stage_drag = Some(d);
            }
        });
        list.add_event_listener_with_callback("mousedown", down.as_ref().unchecked_ref())?;
        down.forget();
        let a = app.clone();
        let up = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let mut app = a.borrow_mut();
            if let Some(b) = app.doc.body() {
                b.class_list().remove_1("stage-dragging").ok();
            }
            let Some(drag) = app.vab_stage_drag.take() else {
                return;
            };
            let t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            let attr = |sel: &str, name: &str| {
                t.as_ref()
                    .and_then(|e| e.closest(sel).ok().flatten())
                    .and_then(|e| e.get_attribute(name))
                    .and_then(|v| v.parse::<usize>().ok())
            };
            let gap = attr("[data-ose-gap]", "data-ose-gap");
            let stage = attr("[data-ose-stage]", "data-ose-stage");
            let parts = match &drag {
                StageDrag::Parts(p) => p.clone(),
                StageDrag::Stage(n) => app.editor.craft.stages.get(*n).cloned().unwrap_or_default(),
            };
            let current = parts
                .first()
                .and_then(|i| app.editor.craft.stages.iter().position(|s| s.contains(i)));
            let cat = std::mem::take(&mut app.catalog);
            let mut changed = false;
            if let Some(g) = gap {
                // Between cards: a stage of their own there (unless that is where they already are, alone).
                let alone = current.is_some_and(|c| {
                    app.editor.craft.stages[c].len() == parts.len() && (g == c || g == c + 1)
                });
                if !alone {
                    app.vab_record();
                    app.editor.insert_stage(&parts, g, &cat);
                    changed = true;
                }
            } else if let Some(s) = stage.filter(|s| Some(*s) != current) {
                app.vab_record();
                app.editor.move_parts_to_stage(&parts, s, &cat);
                changed = true;
            }
            app.catalog = cat;
            if changed {
                app.render_vab();
            }
        });
        list.add_event_listener_with_callback("mouseup", up.as_ref().unchecked_ref())?;
        up.forget();
    }
    // In flight the stage stack takes the same drags as the editor's, for stages that have not fired: a part
    // group onto another card, or a group or whole stage into a gap for a stage of its own (`SetStages`).
    if let Some(list) = doc.get_element_by_id("fh-stages") {
        let a = app.clone();
        let down = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            if ev.button() != 0 {
                return;
            }
            let t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            let group: Option<Vec<usize>> = t
                .as_ref()
                .and_then(|e| e.closest("[data-ose-group]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-group"))
                .map(|v| v.split(',').filter_map(|x| x.parse().ok()).collect());
            let head = t
                .as_ref()
                .and_then(|e| e.closest("[data-ose-stagehead]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-stagehead"))
                .and_then(|v| v.parse::<usize>().ok());
            let drag = match (group, head) {
                (Some(g), _) if !g.is_empty() => Some(StageDrag::Parts(g)),
                (_, Some(n)) => Some(StageDrag::Stage(n)),
                _ => None,
            };
            if let Some(d) = drag {
                ev.prevent_default();
                let app = a.borrow();
                if let Some(b) = app.doc.body() {
                    b.class_list().add_1("stage-dragging").ok();
                }
                drop(app);
                a.borrow_mut().vab_stage_drag = Some(d);
            }
        });
        list.add_event_listener_with_callback("mousedown", down.as_ref().unchecked_ref())?;
        down.forget();
        let a = app.clone();
        let up = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let mut app = a.borrow_mut();
            if let Some(b) = app.doc.body() {
                b.class_list().remove_1("stage-dragging").ok();
            }
            let Some(drag) = app.vab_stage_drag.take() else {
                return;
            };
            let (Some(vessel), Some(stages)) = (app.flying, app.flight_stages_now()) else {
                return;
            };
            let t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            let attr = |sel: &str, name: &str| {
                t.as_ref()
                    .and_then(|e| e.closest(sel).ok().flatten())
                    .and_then(|e| e.get_attribute(name))
                    .and_then(|v| v.parse::<usize>().ok())
            };
            let gap = attr("[data-ose-gap]", "data-ose-gap");
            let stage = attr("[data-ose-stage]", "data-ose-stage");
            let parts = match &drag {
                StageDrag::Parts(p) => p.clone(),
                StageDrag::Stage(n) => stages.get(*n).cloned().unwrap_or_default(),
            };
            let next = match (gap, stage) {
                (Some(g), _) => hud::stages_inserted_at(&stages, &parts, g),
                (None, Some(s)) => hud::stages_moved_to(&stages, &parts, s),
                _ => return,
            };
            if next == stages {
                return;
            }
            // The server counts parts of the craft as it flies now, not as launched.
            let Some(now) = next
                .iter()
                .map(|l| {
                    l.iter()
                        .map(|&i| app.flight_cur_part(i).map(|c| c as u16))
                        .collect::<Option<Vec<u16>>>()
                })
                .collect::<Option<Vec<Vec<u16>>>>()
            else {
                return;
            };
            if let Some(ws) = &app.ws {
                send(
                    ws,
                    &ClientMessage::SetStages {
                        vessel,
                        stages: now,
                    },
                );
            }
        });
        list.add_event_listener_with_callback("mouseup", up.as_ref().unchecked_ref())?;
        up.forget();
    }
    // The pointer over a stage card lights its parts in the hall (the original's stage highlight).
    if let Some(list) = doc.get_element_by_id("vab-stages") {
        let a = app.clone();
        let over = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let n = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-ose-stage]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-stage"))
                .and_then(|v| v.parse::<usize>().ok());
            let mut app = a.borrow_mut();
            let lit = n
                .and_then(|n| app.editor.craft.stages.get(n).cloned())
                .unwrap_or_default();
            #[cfg(target_arch = "wasm32")]
            {
                app.vab3d.stage_lit = lit;
            }
            #[cfg(not(target_arch = "wasm32"))]
            let _ = (&mut app, lit);
        });
        list.add_event_listener_with_callback("mouseover", over.as_ref().unchecked_ref())?;
        over.forget();
        let a = app.clone();
        let out = Closure::<dyn FnMut()>::new(move || {
            #[cfg(target_arch = "wasm32")]
            a.borrow_mut().vab3d.stage_lit.clear();
            #[cfg(not(target_arch = "wasm32"))]
            let _ = &a;
        });
        list.add_event_listener_with_callback("mouseleave", out.as_ref().unchecked_ref())?;
        out.forget();
    }
    // A part named on a stage card selects it.
    if let Some(list) = doc.get_element_by_id("vab-stages") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let i = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-ose-index]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-index"))
                .and_then(|v| v.parse::<usize>().ok());
            if let Some(i) = i {
                let mut app = a.borrow_mut();
                app.editor.selected = Some(i);
                app.render_vab();
            }
        });
        list.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // The same part tooltip over the R&D node's part list (expandPartInfoTooltip in the original).
    if let Some(info) = doc.get_element_by_id("rd-info") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let row = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("li[data-ose-part]").ok().flatten());
            a.borrow().vab_tooltip(row.as_ref());
        });
        info.add_event_listener_with_callback("mouseover", cb.as_ref().unchecked_ref())?;
        cb.forget();
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |_: MouseEvent| {
            a.borrow().vab_tooltip(None);
        });
        info.add_event_listener_with_callback("mouseleave", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // Sort and size filter, and middle click on a row to make it a favourite.
    if let Some(sel) = doc.get_element_by_id("vab-sort") {
        let a = app.clone();
        let s2 = sel.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let v = s2
                .dyn_ref::<web_sys::HtmlSelectElement>()
                .map(|s| s.value())
                .unwrap_or_default();
            let mut app = a.borrow_mut();
            app.vab_sort = v.parse().unwrap_or(0);
            app.render_vab_picker();
        });
        sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(btn) = doc.get_element_by_id("vab-sort-dir") {
        let a = app.clone();
        let b2 = btn.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let mut app = a.borrow_mut();
            app.vab_sort_desc = !app.vab_sort_desc;
            b2.class_list()
                .toggle_with_force("desc", app.vab_sort_desc)
                .ok();
            b2.set_attribute(
                "title",
                if app.vab_sort_desc {
                    "Descending: click for ascending"
                } else {
                    "Ascending: click for descending"
                },
            )
            .ok();
            app.render_vab_picker();
        });
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(chips) = doc.get_element_by_id("vab-sizes") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let size = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-size]").ok().flatten())
                .and_then(|e| e.get_attribute("data-size"));
            if let Some(size) = size {
                let mut app = a.borrow_mut();
                app.vab_size = (size != "All").then_some(size);
                app.render_vab_picker();
            }
        });
        chips.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(parts) = doc.get_element_by_id("vab-parts") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            if ev.button() != 1 {
                return;
            }
            let id = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("li[data-ose-part]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-part"));
            if let Some(id) = id {
                ev.prevent_default();
                let mut app = a.borrow_mut();
                if !app.vab_favs.remove(&id) {
                    app.vab_favs.insert(id);
                }
                let list: Vec<&str> = app.vab_favs.iter().map(|s| s.as_str()).collect();
                store("ose.vab.favs", &list.join(","));
                app.render_vab_picker();
            }
        });
        parts.add_event_listener_with_callback("mousedown", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    // Part tooltip (the original's part info overlay) while the pointer is over a picker row.
    if let Some(parts) = doc.get_element_by_id("vab-parts") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let row = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("li[data-ose-part]").ok().flatten());
            let app = a.borrow();
            app.vab_tooltip(row.as_ref());
        });
        parts.add_event_listener_with_callback("mouseover", cb.as_ref().unchecked_ref())?;
        cb.forget();
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |_: MouseEvent| {
            a.borrow().vab_tooltip(None);
        });
        parts.add_event_listener_with_callback("mouseleave", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire(
        "vab-frame",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.vab_local_frame = !app.vab_local_frame;
            app.render_vab();
        }),
    )?;
    wire(
        "vab-offset",
        Box::new(|a| {
            let mut app = a.borrow_mut();
            app.vab_offset = !app.vab_offset;
            app.render_vab();
        }),
    )?;
    // The staging stack's Details: the per-stage numbers and the craft panel (kept per browser).
    if stored("ose.vabstack").as_deref() == Some("open") {
        if let Some(b) = doc.body() {
            b.class_list().add_1("vab-stack-open").ok();
        }
    }
    wire(
        "vab-stack-more",
        Box::new(|a| {
            if let Some(b) = a.borrow().doc.body() {
                let open = b.class_list().toggle("vab-stack-open").unwrap_or(false);
                store("ose.vabstack", if open { "open" } else { "closed" });
            }
        }),
    )?;
    wire(
        "vab-launch",
        Box::new(|a| {
            a.borrow().lesson_event("VABLaunchButtonPressedMessage");
            // KSP2's `IsClearedForLaunch`: a vehicle with no command part launches only once the player
            // confirms `Menu/VAB/NoCommandModuleWarning`.
            let commandless = {
                let app = a.borrow();
                !app.editor.craft.parts.is_empty()
                    && !app.editor.craft.parts.iter().any(|p| {
                        app.catalog
                            .get(&p.part_id)
                            .is_some_and(|s| s.category == "Pods")
                    })
            };
            if commandless {
                let sure = web_sys::window()
                    .and_then(|w| {
                        w.confirm_with_message(
                            "Your vehicle will not be controllable without a command module. Do you want to launch anyway?",
                        )
                        .ok()
                    })
                    .unwrap_or(true);
                if !sure {
                    return;
                }
            }
            a.borrow_mut().vab_save(true)
        }),
    )?;
    if let Some(cats) = doc.get_element_by_id("vab-cats") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let cat = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-ose-category]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-category"));
            if let Some(cat) = cat {
                let mut app = a.borrow_mut();
                app.vab_category = cat;
                app.render_vab_picker();
            }
        });
        cats.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(search) = doc.get_element_by_id("ts-search") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || a.borrow_mut().render_tracking());
        search.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(search) = doc.get_element_by_id("vab-search") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || a.borrow().render_vab_picker());
        search.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(parts) = doc.get_element_by_id("vab-parts") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let mut t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            // Clicks land on the <small> inside the row as often as on the row itself.
            while let Some(el) = t.clone() {
                if let Some(id) = el.get_attribute("data-ose-part") {
                    // A drag that ended in the hall already placed the part (or dropped it).
                    let dragged = std::mem::take(&mut a.borrow_mut().vab_dragged);
                    if !dragged {
                        a.borrow_mut().vab_hold_new(&id);
                    }
                    break;
                }
                t = el.parent_element();
            }
        });
        parts.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
        // A double click adds the part at once, on the selected part (a shortcut of ours).
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let id = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-ose-part]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-part"));
            if let Some(id) = id {
                let mut app = a.borrow_mut();
                app.vab_cancel_paste();
                app.vab_add(&id);
            }
        });
        parts.add_event_listener_with_callback("dblclick", cb.as_ref().unchecked_ref())?;
        cb.forget();
        // Press on a row: the start of a possible drag into the hall.
        let a = app.clone();
        let down = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            if ev.button() != 0 {
                return;
            }
            let mut t = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
            while let Some(el) = t.clone() {
                if let Some(id) = el.get_attribute("data-ose-part") {
                    ev.prevent_default();
                    // The search box lets go, so W/A/S/D/Q/E turn the part in hand instead of typing.
                    if let Some(active) = web_sys::window()
                        .and_then(|w| w.document())
                        .and_then(|d| d.active_element())
                        .and_then(|e| e.dyn_into::<HtmlElement>().ok())
                    {
                        active.blur().ok();
                    }
                    a.borrow_mut().vab_press =
                        Some((id, ev.client_x() as f64, ev.client_y() as f64));
                    break;
                }
                t = el.parent_element();
            }
        });
        parts.add_event_listener_with_callback("mousedown", down.as_ref().unchecked_ref())?;
        down.forget();
    }
    if let Some(canvas) = doc.get_element_by_id("vab-canvas") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            a.borrow_mut()
                .vab_click(ev.offset_x() as f64, ev.offset_y() as f64);
        });
        canvas.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(name) = doc.get_element_by_id("vab-name") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let mut app = a.borrow_mut();
            if let Some(n) = input_string(&app.doc, "vab-name") {
                app.editor.craft.name = n;
            }
        });
        name.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(desc) = doc.get_element_by_id("vab-desc") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let mut app = a.borrow_mut();
            if let Some(t) = app
                .doc
                .get_element_by_id("vab-desc")
                .and_then(|e| e.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
            {
                app.editor.craft.description = t.value();
            }
        });
        desc.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(cb_el) = doc.get_element_by_id("launch-stock") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || a.borrow().render_crafts());
        cb_el.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    for list in ["crafts", "lp-info"]
        .iter()
        .filter_map(|id| doc.get_element_by_id(id))
    {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let id = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-ose-craft-launch]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-craft-launch"))
                .and_then(|s| s.parse::<u64>().ok());
            if let Some(id) = id {
                a.borrow_mut().launch_craft(id);
                return;
            }
            let attr = |name: &str| {
                ev.target()
                    .and_then(|t| t.dyn_into::<Element>().ok())
                    .and_then(|e| e.closest(&format!("[{name}]")).ok().flatten())
                    .and_then(|e| e.get_attribute(name))
                    .and_then(|s| s.parse::<u64>().ok())
            };
            if let Some(vessel) = attr("data-ose-lp-fly") {
                a.borrow_mut().fly_vessel_on_site(vessel);
                return;
            }
            if let Some(vessel) = attr("data-ose-lp-recover") {
                // `Menu/Launchpad/ConfirmRecoverMessage`
                let sure = web_sys::window()
                    .and_then(|w| {
                        w.confirm_with_message("Do you want to recover your vehicle?")
                            .ok()
                    })
                    .unwrap_or(true);
                let app = a.borrow();
                if let (true, Some(ws)) = (sure, &app.ws) {
                    send(ws, &ClientMessage::RecoverVessel { vessel });
                }
                return;
            }
            let orbit = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-ose-craft-orbit]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-craft-orbit"))
                .and_then(|s| s.parse::<u64>().ok());
            if let Some(id) = orbit {
                a.borrow_mut().launch_craft_to_orbit(id);
                return;
            }
            let edit = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("[data-ose-craft-edit]").ok().flatten())
                .and_then(|e| e.get_attribute("data-ose-craft-edit"))
                .and_then(|s| s.parse::<u64>().ok());
            if let Some(id) = edit {
                a.borrow_mut().open_vab(Some(id));
                return;
            }
            let picked = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("li[data-ose=\"craft\"]").ok().flatten())
                .and_then(|li| li.get_attribute("data-ose-id"))
                .and_then(|s| s.parse::<u64>().ok());
            if let Some(id) = picked {
                let mut app = a.borrow_mut();
                app.lp_selected = Some(id);
                app.render_crafts();
            }
        });
        list.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    wire(
        "join-code-submit",
        Box::new(|a| {
            let app = a.borrow();
            let code = app
                .doc
                .get_element_by_id("join-code")
                .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
                .map(|i| i.value().trim().to_string())
                .unwrap_or_default();
            if code.is_empty() {
                set_text(&app.doc, "menu-note", "Enter a game share code first.");
                return;
            }
            if let Some(ws) = &app.ws {
                send(ws, &ClientMessage::JoinSessionCode { code });
            }
        }),
    )?;
    wire(
        "share-current",
        Box::new(|a| {
            let app = a.borrow();
            if let Some(ws) = &app.ws {
                send(
                    ws,
                    &ClientMessage::ShareSession {
                        id: app.campaign_id.clone(),
                    },
                );
            }
        }),
    )?;
    wire(
        "otp-resend",
        Box::new(|a| {
            let app = a.borrow();
            if let Some(input) = app
                .doc
                .get_element_by_id("login-otp")
                .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
            {
                input.set_value("");
            }
            if let Some(login) = app
                .doc
                .get_element_by_id("login")
                .and_then(|e| e.dyn_into::<HtmlElement>().ok())
            {
                drop(app);
                login.click();
            }
        }),
    )?;
    wire(
        "account-send-otp",
        Box::new(|a| {
            let app = a.borrow();
            let email = app.input_value("account-email");
            if let Some(ws) = &app.ws {
                send(ws, &ClientMessage::RequestEmailOtp { email });
            }
        }),
    )?;
    wire(
        "account-verify-otp",
        Box::new(|a| {
            let app = a.borrow();
            let Some((email, challenge)) = &app.otp_challenge else {
                set_text(&app.doc, "menu-note", "Request an email code first.");
                return;
            };
            if let Some(ws) = &app.ws {
                send(
                    ws,
                    &ClientMessage::EmailSignIn {
                        protocol: PROTOCOL_VERSION,
                        email: email.clone(),
                        challenge: challenge.clone(),
                        code: app.input_value("account-otp"),
                        display_name: app.player_name.clone(),
                    },
                );
            }
        }),
    )?;
    wire(
        "sign-out",
        Box::new(|_a| {
            if let Some(w) = web_sys::window() {
                if let Ok(Some(storage)) = w.local_storage() {
                    storage.remove_item("ose.token").ok();
                }
                w.location().reload().ok();
            }
        }),
    )?;
    wire(
        "account-logout",
        Box::new(|_a| {
            if let Some(w) = web_sys::window() {
                if let Ok(Some(storage)) = w.local_storage() {
                    storage.remove_item("ose.token").ok();
                }
                w.location().reload().ok();
            }
        }),
    )?;
    wire("create", Box::new(|a| a.borrow_mut().create_session()))?;
    wire("agency-apply", Box::new(|a| a.borrow_mut().send_agency()))?;
    wire(
        "leave",
        Box::new(|_a| {
            // Leaving is a reload: the socket closes and the name screen comes back.
            if let Some(w) = web_sys::window() {
                w.location().reload().ok();
            }
        }),
    )?;
    // Resolve the action button even when its icon or label receives the click.
    if let Some(list) = doc.get_element_by_id("sessions") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let button = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| {
                    e.closest("button[data-ose-session]:not([disabled])")
                        .ok()
                        .flatten()
                });
            let Some(button) = button else { return };
            let Some(id) = button.get_attribute("data-ose-session") else {
                return;
            };
            let action = button.get_attribute("data-ose").unwrap_or_default();
            if action == "session-join" {
                a.borrow_mut().join_session(&id);
            } else if action == "session-share" {
                if let Some(ws) = &a.borrow().ws {
                    send(ws, &ClientMessage::ShareSession { id });
                }
            } else {
                if action == "session-delete"
                    && !web_sys::window().is_some_and(|w| {
                        w.confirm_with_message(
                            "Delete this session and all its progress? This cannot be undone.",
                        )
                        .unwrap_or(false)
                    })
                {
                    return;
                }
                let app = a.borrow();
                if let Some(ws) = &app.ws {
                    let msg = if action == "session-delete" {
                        ClientMessage::DeleteSession { id }
                    } else {
                        ClientMessage::ClaimSession { id }
                    };
                    send(ws, &msg);
                }
            }
        });
        list.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(sel) = doc.get_element_by_id("create-preset") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || a.borrow().apply_preset());
        sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(sel) = doc.get_element_by_id("create-mode") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || a.borrow().render_difficulty_form());
        sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(grid) = doc.get_element_by_id("difficulty") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || a.borrow().refresh_difficulty_outputs());
        grid.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    for (id, key) in [
        ("agency-flag", "ose.flag"),
        ("agency-primary", "ose.primary"),
        ("agency-secondary", "ose.secondary"),
    ] {
        if let (Some(v), Some(input)) = (
            stored(key),
            doc.get_element_by_id(id)
                .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok()),
        ) {
            input.set_value(&v);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Networking

fn ws_url() -> Result<String, JsValue> {
    let loc = web_sys::window().ok_or("no window")?.location();
    let scheme = if loc.protocol()? == "https:" {
        "wss"
    } else {
        "ws"
    };
    Ok(format!("{scheme}://{}{WS_PATH}", loc.host()?))
}

fn send(ws: &WebSocket, msg: &ClientMessage) {
    match ose_net::encode(msg) {
        Ok(bytes) => {
            if let Err(e) = ws.send_with_u8_array(&bytes) {
                log(&format!("ws send failed: {e:?}"));
            }
        }
        Err(e) => log(&format!("encode failed: {e}")),
    }
}

fn connect(app: &Shared) -> Result<(), JsValue> {
    if app
        .borrow()
        .ws
        .as_ref()
        .is_some_and(|ws| matches!(ws.ready_state(), WebSocket::CONNECTING | WebSocket::OPEN))
    {
        return Ok(());
    }
    // A close event may still be queued when the pilot retries. Its old handlers must not clear
    // the new connection, or leave the sign-in request waiting on a closed socket.
    if let Some(ws) = app.borrow_mut().ws.take() {
        ws.set_onopen(None);
        ws.set_onclose(None);
        ws.set_onerror(None);
        ws.set_onmessage(None);
    }
    let url = ws_url()?;
    let ws = WebSocket::new(&url)?;
    ws.set_binary_type(web_sys::BinaryType::Arraybuffer);
    app.borrow().set_status(&format!("connecting to {url}"));
    app.borrow()
        .connection_status("connecting", "Connecting to server…");

    {
        let app = app.clone();
        let ws2 = ws.clone();
        let on_open = Closure::<dyn FnMut()>::new(move || {
            let a = app.borrow();
            if a.login_requested {
                a.sign_in(&ws2);
            } else {
                a.connection_status("open", "");
                a.set_status("connected to server");
            }
        });
        ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        on_open.forget();
    }
    {
        let app = app.clone();
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
            let diagnostic_start = now_ms();
            if let Ok(buf) = ev.data().dyn_into::<js_sys::ArrayBuffer>() {
                let bytes = js_sys::Uint8Array::new(&buf).to_vec();
                match ose_net::decode::<ServerMessage>(&bytes) {
                    Ok(msg) => {
                        let streamed = matches!(
                            msg,
                            ServerMessage::TimeState { .. }
                                | ServerMessage::Snapshot { .. }
                                | ServerMessage::Vessels { .. }
                                | ServerMessage::Trajectory { .. }
                        );
                        let started = now_ms();
                        let mut a = app.borrow_mut();
                        if streamed {
                            a.net.arrival(started, bytes.len());
                        }
                        a.on_server(msg);
                        if streamed {
                            a.net.handled(now_ms() - started);
                        }
                        a.diagnostics
                            .message(now_ms() - diagnostic_start, bytes.len());
                    }
                    Err(e) => log(&format!("bad server message: {e}")),
                }
            }
        });
        ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        on_message.forget();
    }
    {
        let app = app.clone();
        let on_close = Closure::<dyn FnMut()>::new(move || {
            let mut a = app.borrow_mut();
            let rejected_login = a.player_id.is_none()
                && a.doc
                    .get_element_by_id("menu-note")
                    .and_then(|e| e.text_content())
                    .is_some_and(|s| s.starts_with("rejected:"));
            a.ws = None;
            a.login_requested = false;
            a.player_id = None;
            // Clear the previous campaign/flight before a retry receives fresh server state.
            a.leave_session();
            a.set_status("disconnected; select Campaign to reconnect");
            if !rejected_login {
                a.connection_status(
                    "disconnected",
                    &format!("Connection lost. {} to reconnect.", retry_action()),
                );
            }
            if let Some(m) = a.doc.get_element_by_id("menu") {
                m.class_list().remove_1("hidden").ok();
            }
            a.menu_screen(if stored("ose.token").is_some() {
                "name"
            } else {
                "login"
            });
        });
        ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        on_close.forget();
    }
    {
        let app = app.clone();
        let on_error = Closure::<dyn FnMut()>::new(move || {
            app.borrow().connection_status(
                "disconnected",
                "Could not connect to the server. Sign in to try again.",
            );
        });
        ws.set_onerror(Some(on_error.as_ref().unchecked_ref()));
        on_error.forget();
    }
    // Browsers can leave a failed handshake CONNECTING for minutes. A close during the handshake
    // need not deliver on_close promptly, so release the pending request here as well.
    {
        let ws = ws.clone();
        let app = app.clone();
        let timeout = Closure::once_into_js(move || {
            if ws.ready_state() == WebSocket::CONNECTING {
                ws.set_onopen(None);
                ws.set_onclose(None);
                ws.set_onerror(None);
                ws.set_onmessage(None);
                ws.close().ok();
                let mut a = app.borrow_mut();
                if a.ws.as_ref() == Some(&ws) {
                    a.ws = None;
                    a.login_requested = false;
                    a.connection_status(
                        "disconnected",
                        "Connection timed out. Sign in to reconnect.",
                    );
                }
            }
        });
        web_sys::window()
            .ok_or("no window")?
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                timeout.unchecked_ref(),
                15_000,
            )?;
    }
    app.borrow_mut().ws = Some(ws);
    app.borrow_mut().viewing_sent = None;
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Input

fn install_input(app: &Shared) -> Result<(), JsValue> {
    let window = web_sys::window().ok_or("no window")?;
    let canvas = app.borrow().canvas.clone();

    let a = app.clone();
    let on_resize = Closure::<dyn FnMut()>::new(move || a.borrow_mut().resize());
    window.add_event_listener_with_callback("resize", on_resize.as_ref().unchecked_ref())?;
    on_resize.forget();

    let gpu_canvas = app.borrow().gpu_canvas.clone();
    for target in [&canvas, &gpu_canvas] {
        let a = app.clone();
        let on_wheel = Closure::<dyn FnMut(WheelEvent)>::new(move |ev: WheelEvent| {
            ev.prevent_default();
            let mut factor: f64 = if ev.delta_y() > 0.0 { 1.25 } else { 0.8 };
            // Shift zooms faster, as in the original's VAB (fastScrollModifier).
            if ev.shift_key() {
                factor = factor.powi(3);
            }
            // KSP2's zoom inputs: wheel notches through each action map's scroll scale (interaction.rs).
            let notches = interaction::wheel_notches(ev.delta_y(), ev.delta_mode());
            #[cfg_attr(not(target_arch = "wasm32"), allow(unused_variables))]
            let fine = ev.alt_key();
            let mut app = a.borrow_mut();
            #[cfg(target_arch = "wasm32")]
            if app.in_session && app.ksc_active() {
                app.ksc3d.zoom(factor);
                return;
            }
            #[cfg(target_arch = "wasm32")]
            if app.in_session && app.vab_active() {
                app.vab3d.zoom(notches, ev.shift_key(), fine);
                app.lesson_event("CameraZoomedMessage");
                return;
            }
            #[cfg(target_arch = "wasm32")]
            if app.flight_active() && app.gpu.is_some() {
                let f = interaction::flight_zoom(
                    1.0,
                    notches * interaction::FLIGHT_ZOOM_PER_NOTCH,
                    fine,
                );
                app.flight3d.zoom(f);
                app.lesson_event("CameraZoomedMessage");
                return;
            }
            if app.is_3d() {
                // The map: one exponential step a notch, by its sign (a trackpad's fractions scale it).
                let f = interaction::map_zoom(1.0, notches.signum()).powf(notches.abs().max(0.0));
                let (dist, clear) = (app.orbit_dist_km, app.map_camera_clear());
                app.orbit_dist_km = (app.orbit_dist_km * f).clamp(1.0e-2, 1.0e10);
                if clear && !app.map_camera_clear() {
                    app.orbit_dist_km = dist;
                }
            } else {
                app.camera
                    .zoom_at(factor, ev.offset_x() as f64, ev.offset_y() as f64);
            }
        });
        target.add_event_listener_with_callback("wheel", on_wheel.as_ref().unchecked_ref())?;
        on_wheel.forget();

        let a = app.clone();
        // Left or right button drags the camera; the original drags with the right button everywhere and
        // keeps the left for picking, so the right one must work too.
        let on_down = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            // The middle button turns the camera too (the original's free camera), without the
            // browser's autoscroll.
            if ev.button() == 1 {
                ev.prevent_default();
            }
            if ev.button() <= 2 {
                let mut app = a.borrow_mut();
                if ev.button() == 0 && app.mnv_press(ev.client_x() as f64, ev.client_y() as f64) {
                    return;
                }
                if ev.button() == 0 && app.vab_pasting {
                    return;
                }
                // A press on a gizmo handle starts moving or turning the selected part.
                #[cfg(target_arch = "wasm32")]
                if ev.button() == 0
                    && app.in_session
                    && app.vab_active()
                    && app.vab3d.gizmo.is_some()
                {
                    let rect = app.gpu_canvas.get_bounding_client_rect();
                    let (x, y) = (ev.client_x() as f64, ev.client_y() as f64);
                    app.vab3d.cursor = ((x - rect.left()) * app.dpr, (y - rect.top()) * app.dpr);
                    let hit = app.gpu.as_ref().and_then(|g| app.vab3d.gizmo_hit(g));
                    if let (Some(h), Some(i)) = (hit, app.editor.selected) {
                        app.vab_record();
                        let base = app.editor.clone();
                        let cursor = app.vab3d.cursor;
                        app.vab_gizmo = Some((h, i, cursor, base));
                        app.vab3d.gizmo_hot = Some(h);
                        ev.prevent_default();
                        return;
                    }
                }
                #[cfg(target_arch = "wasm32")]
                if ev.button() == 0 && app.in_session && app.vab_active() {
                    let rect = app.gpu_canvas.get_bounding_client_rect();
                    let (x, y) = (ev.client_x() as f64, ev.client_y() as f64);
                    let (px, py) = ((x - rect.left()) * app.dpr, (y - rect.top()) * app.dpr);
                    if app.vab_linking.is_some() {
                        // a click picks where the fuel line or strut runs to; a drag still turns the view
                        app.drag = Some((x, y));
                        app.press = Some((x, y));
                        return;
                    }
                    if let Some(i) = app.gpu.as_ref().and_then(|g| app.vab3d.pick(g, px, py)) {
                        app.vab_grab = Some((i, x, y));
                        app.press = Some((x, y));
                        return;
                    }
                    // A loose assembly on the floor: dragging it picks it up whole.
                    if let Some(k) = app
                        .gpu
                        .as_ref()
                        .and_then(|g| app.vab3d.pick_loose(g, px, py))
                    {
                        app.vab_grab_loose = Some((k, x, y));
                        app.press = Some((x, y));
                        return;
                    }
                }
                app.drag = Some((ev.client_x() as f64, ev.client_y() as f64));
                app.press = app.drag;
                app.canvas.class_list().add_1("dragging").ok();
                app.gpu_canvas.class_list().add_1("dragging").ok();
            }
        });
        target.add_event_listener_with_callback("mousedown", on_down.as_ref().unchecked_ref())?;
        on_down.forget();
        let no_menu = Closure::<dyn FnMut(MouseEvent)>::new(|ev: MouseEvent| ev.prevent_default());
        target.add_event_listener_with_callback("contextmenu", no_menu.as_ref().unchecked_ref())?;
        no_menu.forget();
    }

    let a = app.clone();
    let on_move = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        let mut app = a.borrow_mut();
        // A button let go where the page never heard it (outside the window, over another program, after
        // Alt+Tab) sends no mouseup: with no button held now, the camera drag is over. It kept turning the
        // camera with the bare mouse until the next click.
        if interaction::drag_orphaned(ev.buttons(), app.drag.is_some() || app.mnv_drag.is_some()) {
            app.end_camera_drag();
        }
        // Mouselook (Tab): the flight camera follows the mouse without a button held.
        #[cfg(target_arch = "wasm32")]
        if app.mouselook && app.flying.is_some() && !app.map_mode && ev.buttons() == 0 {
            let (dt, fine) = (app.frame_dt_s, ev.alt_key());
            app.flight3d.orbit(
                interaction::flight_orbit_degrees(ev.movement_x() as f64, dt, fine).to_radians(),
                interaction::flight_orbit_degrees(ev.movement_y() as f64, dt, fine).to_radians(),
            );
        }
        if app.mnv_drag.is_some() {
            app.mnv_drag_to(ev.client_x() as f64, ev.client_y() as f64);
            return;
        }
        #[cfg(target_arch = "wasm32")]
        {
            let rect = app.gpu_canvas.get_bounding_client_rect();
            let over = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .is_some_and(|e| e.id() == "gpu" || e.id() == "labels");
            app.map_cursor = over.then(|| {
                (
                    ev.client_x() as f64 - rect.left(),
                    ev.client_y() as f64 - rect.top(),
                )
            });
        }
        #[cfg(target_arch = "wasm32")]
        if app.vab_pasting {
            let rect = app.gpu_canvas.get_bounding_client_rect();
            app.vab3d.cursor = (
                (ev.client_x() as f64 - rect.left()) * app.dpr,
                (ev.client_y() as f64 - rect.top()) * app.dpr,
            );
            return;
        }
        #[cfg(target_arch = "wasm32")]
        if app.vab_gizmo.is_some() {
            let rect = app.gpu_canvas.get_bounding_client_rect();
            app.vab3d.cursor = (
                (ev.client_x() as f64 - rect.left()) * app.dpr,
                (ev.client_y() as f64 - rect.top()) * app.dpr,
            );
            app.vab_gizmo_drag(ev.shift_key());
            return;
        }
        // A loose assembly dragged off the floor is held whole, to put on the craft or elsewhere.
        #[cfg(target_arch = "wasm32")]
        if let Some((k, x0, y0)) = app.vab_grab_loose {
            let (nx, ny) = (ev.client_x() as f64, ev.client_y() as f64);
            if app.vab_frag.is_none() && ((nx - x0).abs() > 6.0 || (ny - y0).abs() > 6.0) {
                if k < app.vab3d.loose.len() {
                    app.vab_record();
                    let (parts, _) = app.vab3d.loose.remove(k);
                    if k < app.loose_stamps.len() {
                        app.loose_stamps.remove(k);
                    }
                    app.save_loose();
                    let frag = vab::Fragment { parts, symmetry: 1 };
                    let nodes = vab_nodes(&app.catalog, frag.root_id());
                    app.vab3d.held = Some((frag.root_id().to_string(), nodes));
                    app.vab_frag = Some(frag);
                    if let Some(b) = app.doc.body() {
                        b.class_list().add_1("vab-holding").ok();
                    }
                }
                app.render_vab();
            }
            if app.vab_frag.is_some() {
                let rect = app.gpu_canvas.get_bounding_client_rect();
                app.vab3d.cursor = ((nx - rect.left()) * app.dpr, (ny - rect.top()) * app.dpr);
            }
            return;
        }
        // A placed part dragged with the left button comes off the craft with everything under it.
        #[cfg(target_arch = "wasm32")]
        if let Some((i, x0, y0)) = app.vab_grab {
            let (nx, ny) = (ev.client_x() as f64, ev.client_y() as f64);
            if app.vab_frag.is_none() && ((nx - x0).abs() > 6.0 || (ny - y0).abs() > 6.0) {
                app.vab_record();
                let cat = std::mem::take(&mut app.catalog);
                let frag = app.editor.detach(i, &cat);
                if let Some(frag) = frag {
                    // The hall's symmetry shows the set in hand, so X changes it from there.
                    if vab::SYMMETRY.contains(&frag.symmetry) {
                        app.vab_symmetry = frag.symmetry;
                    }
                    let nodes = vab_nodes(&cat, frag.root_id());
                    app.vab3d.held = Some((frag.root_id().to_string(), nodes));
                    app.vab_frag = Some(frag);
                    if let Some(b) = app.doc.body() {
                        b.class_list().add_1("vab-holding").ok();
                    }
                }
                app.catalog = cat;
                app.render_vab();
            }
            if app.vab_frag.is_some() {
                let rect = app.gpu_canvas.get_bounding_client_rect();
                app.vab3d.cursor = ((nx - rect.left()) * app.dpr, (ny - rect.top()) * app.dpr);
            }
            return;
        }
        // A picker press that moves becomes a part held over the hall.
        #[cfg(target_arch = "wasm32")]
        if let Some((id, x0, y0)) = app.vab_press.clone() {
            let (nx, ny) = (ev.client_x() as f64, ev.client_y() as f64);
            if app.vab3d.held.is_none() && ((nx - x0).abs() > 6.0 || (ny - y0).abs() > 6.0) {
                let nodes = app
                    .catalog
                    .get(&id)
                    .map(|s| {
                        s.attach_nodes
                            .iter()
                            .map(|n| {
                                (
                                    glam::DVec3::new(n.position.x, n.position.y, n.position.z),
                                    glam::DVec3::new(
                                        n.orientation.x,
                                        n.orientation.y,
                                        n.orientation.z,
                                    ),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                app.lesson_part(&id, false);
                app.vab3d.held = Some((id, nodes));
                app.vab_turn = vab::NO_TURN;
                app.vab_yaw = vab::NO_TURN;
                app.vab_sync_turn();
                if let Some(b) = app.doc.body() {
                    b.class_list().add_1("vab-holding").ok();
                }
            }
            if app.vab3d.held.is_some() {
                let rect = app.gpu_canvas.get_bounding_client_rect();
                app.vab3d.cursor = ((nx - rect.left()) * app.dpr, (ny - rect.top()) * app.dpr);
                return;
            }
        }
        #[cfg(target_arch = "wasm32")]
        if app.in_session && app.vab_active() {
            if let Some((x, y)) = app.drag {
                let (nx, ny) = (ev.client_x() as f64, ev.client_y() as f64);
                let fine = ev.alt_key();
                app.vab3d.orbit(
                    interaction::vab_orbit_radians(nx - x, fine),
                    interaction::vab_orbit_radians(ny - y, fine),
                );
                app.lesson_event("CameraRotatedMessage");
                app.drag = Some((nx, ny));
            } else {
                // The part under the pointer lights up, as the original's hover highlight.
                let rect = app.gpu_canvas.get_bounding_client_rect();
                let (px, py) = (
                    (ev.client_x() as f64 - rect.left()) * app.dpr,
                    (ev.client_y() as f64 - rect.top()) * app.dpr,
                );
                let over_hall = ev
                    .target()
                    .and_then(|t| t.dyn_into::<Element>().ok())
                    .is_some_and(|e| e.id() == "gpu");
                let hit = if over_hall {
                    app.gpu.as_ref().and_then(|g| app.vab3d.pick(g, px, py))
                } else {
                    None
                };
                app.vab3d.hovered = hit;
                app.gpu_canvas
                    .set_attribute(
                        "data-ose-vab-hovered",
                        &hit.map(|i| i.to_string()).unwrap_or_default(),
                    )
                    .ok();
                // A gizmo handle under the pointer lights up.
                app.vab3d.cursor = (px, py);
                let hot = if over_hall {
                    app.gpu.as_ref().and_then(|g| app.vab3d.gizmo_hit(g))
                } else {
                    None
                };
                app.vab3d.gizmo_hover = hot;
            }
            return;
        }
        #[cfg(target_arch = "wasm32")]
        if app.flight_active() && app.gpu.is_some() {
            if let Some((x, y)) = app.drag {
                let (nx, ny) = (ev.client_x() as f64, ev.client_y() as f64);
                let (dt, fine) = (app.frame_dt_s, ev.alt_key());
                app.flight3d.orbit(
                    interaction::flight_orbit_degrees(nx - x, dt, fine).to_radians(),
                    interaction::flight_orbit_degrees(ny - y, dt, fine).to_radians(),
                );
                app.lesson_event("CameraRotatedMessage");
                app.drag = Some((nx, ny));
            } else {
                // The part under the pointer lights up, as the original's hover highlight in flight.
                let rect = app.gpu_canvas.get_bounding_client_rect();
                let (px, py) = (
                    (ev.client_x() as f64 - rect.left()) * app.dpr,
                    (ev.client_y() as f64 - rect.top()) * app.dpr,
                );
                let over = ev
                    .target()
                    .and_then(|t| t.dyn_into::<Element>().ok())
                    .is_some_and(|e| e.id() == "gpu");
                app.flight3d.hovered = if over {
                    app.gpu.as_ref().and_then(|g| app.flight3d.pick(g, px, py))
                } else {
                    None
                };
            }
            return;
        }
        #[cfg(target_arch = "wasm32")]
        if app.in_session && app.ksc_active() {
            if let Some((x, y)) = app.drag {
                let (nx, ny) = (ev.client_x() as f64, ev.client_y() as f64);
                app.ksc3d.orbit(nx - x, ny - y);
                app.drag = Some((nx, ny));
            } else {
                let rect = app.gpu_canvas.get_bounding_client_rect();
                let (px, py) = (
                    (ev.client_x() as f64 - rect.left()) * app.dpr,
                    (ev.client_y() as f64 - rect.top()) * app.dpr,
                );
                let hit = app.gpu.as_ref().and_then(|g| app.ksc3d.pick(g, px, py));
                app.ksc3d.hovered = hit;
                app.gpu_canvas
                    .style()
                    .set_property("cursor", if hit.is_some() { "pointer" } else { "grab" })
                    .ok();
            }
            return;
        }
        if let Some((x, y)) = app.drag {
            let (nx, ny) = (ev.client_x() as f64, ev.client_y() as f64);
            if app.is_3d() {
                let (pitch, fine) = (app.orbit_pitch.to_degrees(), ev.alt_key());
                let (yaw0, pitch0, clear) =
                    (app.orbit_yaw, app.orbit_pitch, app.map_camera_clear());
                app.orbit_yaw -= interaction::map_orbit_degrees(nx - x, pitch, fine).to_radians();
                app.orbit_pitch = (app.orbit_pitch
                    - interaction::map_orbit_degrees(ny - y, pitch, fine).to_radians())
                .clamp(-1.5, 1.5);
                if clear && !app.map_camera_clear() {
                    (app.orbit_yaw, app.orbit_pitch) = (yaw0, pitch0);
                }
            } else {
                app.camera.pan_px(nx - x, ny - y);
            }
            app.drag = Some((nx, ny));
        }
    });
    window.add_event_listener_with_callback("mousemove", on_move.as_ref().unchecked_ref())?;
    on_move.forget();

    let a = app.clone();
    let on_up = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        let mut app = a.borrow_mut();
        // A stage-card drag released anywhere else is dropped (the card list handles its own mouseup first).
        app.vab_stage_drag = None;
        if app.vab_gizmo.take().is_some() {
            #[cfg(target_arch = "wasm32")]
            {
                app.vab3d.gizmo_hot = None;
            }
            app.press = None;
            app.drag = None;
            app.render_vab();
            return;
        }
        if let Some(b) = app.doc.body() {
            b.class_list().remove_1("stage-dragging").ok();
        }
        if app.mnv_drag.take().is_some() {
            app.send_node();
            app.press = None;
            app.drag = None;
            return;
        }
        // Drop a held part: on its snapped node, or as the root of an empty craft; over the panels it is put
        // back.
        #[cfg(target_arch = "wasm32")]
        {
            let held = app.vab3d.held.take();
            let pressed = app.vab_press.take();
            app.vab_grab = None;
            app.vab_grab_loose = None;
            let pasting = std::mem::take(&mut app.vab_pasting);
            if let (Some(mut frag), Some(_)) = (app.vab_frag.take(), held.as_ref()) {
                if pasting {
                    app.vab_record();
                }
                let from_picker = std::mem::take(&mut app.vab_from_picker);
                if frag.symmetry == 0 {
                    frag.symmetry = app.vab_symmetry;
                }
                if let Some(b) = app.doc.body() {
                    b.class_list().remove_1("vab-holding").ok();
                }
                // Dropped on the trash bin: the part (and what hangs on it) is gone; Ctrl+Z brings it back.
                let over_trash = app.doc.get_element_by_id("vab-trash").is_some_and(|t| {
                    let r = t.get_bounding_client_rect();
                    let (x, y) = (ev.client_x() as f64, ev.client_y() as f64);
                    x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom()
                });
                // A part in hand let go over the picker goes back, as on the original's part list.
                let over_picker = ev
                    .target()
                    .and_then(|t| t.dyn_into::<Element>().ok())
                    .is_some_and(|e| e.closest("#vab-picker").ok().flatten().is_some());
                if over_trash || (pasting && over_picker) {
                    if pasting {
                        // A paste dropped in the bin never reached the craft: nothing to undo.
                        let mut history = std::mem::take(&mut app.vab_history);
                        history.undo(&mut app.editor);
                        app.vab_history = history;
                    }
                    if !over_trash {
                        app.press = None;
                        app.drag = None;
                        app.render_vab();
                        return;
                    }
                    set_text(&app.doc, "vab-report", "deleted (Ctrl+Z to bring it back)");
                    app.press = None;
                    app.drag = None;
                    app.render_vab();
                    return;
                }
                let free = app.editor.free_nodes(&app.catalog);
                let rect = app.gpu_canvas.get_bounding_client_rect();
                app.vab3d.cursor = (
                    (ev.client_x() as f64 - rect.left()) * app.dpr,
                    (ev.client_y() as f64 - rect.top()) * app.dpr,
                );
                let snap = app
                    .gpu
                    .as_ref()
                    .and_then(|g| app.vab3d.snap_now(g, &free))
                    .or_else(|| app.vab3d.snap.take());
                let surface = if snap.is_none() {
                    app.vab_surface(frag.root_id())
                } else {
                    None
                };
                let cat = std::mem::take(&mut app.catalog);
                let result = match surface {
                    Some((spot, _)) => app.editor.attach_surface(&frag, &cat, spot),
                    None => {
                        app.editor
                            .attach(&frag, &cat, snap.as_ref().map(|(t, n)| (*t, n.as_str())))
                    }
                };
                app.catalog = cat;
                if let Err(e) = result {
                    // Nowhere to hang it: it stays on the floor of the workspace as a loose assembly (the
                    // original's other assemblies), to drag onto the craft later; Launch takes the craft.
                    match app.vab3d.held_at {
                        Some(at) if !app.editor.is_empty() => {
                            app.vab3d.loose.push((frag.parts.clone(), at));
                            let depth = app.vab_history.depth();
                            app.loose_stamps.push(depth);
                            app.save_loose();
                            set_text(
                                &app.doc,
                                "vab-report",
                                "left on the floor as a loose assembly: drag it onto a green attach point to add it",
                            );
                        }
                        _ => {
                            let mut history = std::mem::take(&mut app.vab_history);
                            history.undo(&mut app.editor);
                            app.vab_history = history;
                            set_text(&app.doc, "vab-report", &e);
                        }
                    }
                } else {
                    set_text(&app.doc, "vab-report", "");
                    if from_picker {
                        app.lesson_part(frag.root_id(), true);
                    }
                    app.vab_start_link();
                }
                app.press = None;
                app.render_vab();
            } else if let Some((id, _)) = held {
                app.vab_dragged = pressed.is_some();
                if let Some(b) = app.doc.body() {
                    b.class_list().remove_1("vab-holding").ok();
                }
                let over_panel = ev
                    .target()
                    .and_then(|t| t.dyn_into::<Element>().ok())
                    .map(|e| e.closest("#vab-picker, #vab-side").ok().flatten().is_some())
                    .unwrap_or(false);
                // Where the cursor is now decides, not the last frame (frames may lag behind the mouse).
                let free = app.snap_nodes(Some(&id));
                let rect = app.gpu_canvas.get_bounding_client_rect();
                app.vab3d.cursor = (
                    (ev.client_x() as f64 - rect.left()) * app.dpr,
                    (ev.client_y() as f64 - rect.top()) * app.dpr,
                );
                let snap = app
                    .gpu
                    .as_ref()
                    .and_then(|g| app.vab3d.snap_now(g, &free))
                    .or_else(|| app.vab3d.snap.take())
                    .filter(|_| !free.is_empty());
                if !over_panel {
                    let surface = if snap.is_none() {
                        app.vab_surface(&id)
                    } else {
                        None
                    };
                    app.vab_record();
                    let cat = std::mem::take(&mut app.catalog);
                    let result = match (cat.get(&id), snap) {
                        (Some(spec), Some((target, node))) => {
                            let yaw = app.vab_yaw;
                            app.editor.add_part_on(spec, &cat, target, &node).map(|i| {
                                if yaw != vab::NO_TURN {
                                    app.editor.turn_on_own_node(i, yaw, &cat);
                                }
                                app.editor.replicate(i, &cat);
                                app.editor.selected = Some(i);
                            })
                        }
                        (Some(spec), None) if surface.is_some() => {
                            let (spot, sym) = surface.unwrap();
                            app.editor.add_surface(spec, &cat, spot, sym).map(|_| ())
                        }
                        (Some(spec), None) if app.editor.is_empty() => {
                            app.editor.add_part(spec, &cat).map(|_| ())
                        }
                        (Some(_), None) => Err("drop the part on a green attach point".into()),
                        (None, _) => Err(format!("unknown part {id}")),
                    };
                    app.catalog = cat;
                    match result {
                        Ok(()) => {
                            app.lesson_part(&id, true);
                            app.vab_start_link();
                        }
                        Err(e) => set_text(&app.doc, "vab-report", &e),
                    }
                    app.render_vab();
                }
            }
        }
        app.drag = None;
        app.canvas.class_list().remove_1("dragging").ok();
        app.gpu_canvas.class_list().remove_1("dragging").ok();
        // A press and release within a few pixels on the map near the planning vessel's orbit adds a node.
        if let Some((x, y)) = app.press {
            let (nx, ny) = (ev.client_x() as f64, ev.client_y() as f64);
            let menu_open = app
                .doc
                .get_element_by_id("menu")
                .map(|m| !m.class_list().contains("hidden"))
                .unwrap_or(false);
            if ev.button() == 0
                && (nx - x).abs() < 4.0
                && (ny - y).abs() < 4.0
                && app.in_session
                && !menu_open
                && !app.flight_active()
            {
                let rect = app.gpu_canvas.get_bounding_client_rect();
                if app.map_click(nx - rect.left(), ny - rect.top()) {
                    app.press = None;
                }
            }
        }
        // A press and release within a few pixels on the KSC scene is a click on a facility.
        #[cfg(target_arch = "wasm32")]
        if let Some((x, y)) = app.press.take() {
            let (nx, ny) = (ev.client_x() as f64, ev.client_y() as f64);
            if ev.button() == 0
                && (nx - x).abs() < 4.0
                && (ny - y).abs() < 4.0
                && app.in_session
                && app.ksc_active()
            {
                let rect = app.gpu_canvas.get_bounding_client_rect();
                let (px, py) = ((nx - rect.left()) * app.dpr, (ny - rect.top()) * app.dpr);
                let hit = app.gpu.as_ref().and_then(|g| app.ksc3d.pick(g, px, py));
                if let Some(i) = hit {
                    let facility = app.ksc3d.buildings()[i].facility.clone();
                    app.open_facility(&facility);
                }
            } else if ev.button() == 0
                && (nx - x).abs() < 4.0
                && (ny - y).abs() < 4.0
                && app.in_session
                && app.vab_active()
            {
                let rect = app.gpu_canvas.get_bounding_client_rect();
                let (px, py) = ((nx - rect.left()) * app.dpr, (ny - rect.top()) * app.dpr);
                if app.vab_linking.is_some() {
                    app.vab_finish_link(px, py);
                } else {
                    let hit = app.gpu.as_ref().and_then(|g| app.vab3d.pick(g, px, py));
                    if let Some(i) = hit {
                        app.editor.selected = Some(i);
                        app.render_vab();
                    }
                    app.vab_open_pam(None, 0.0, 0.0);
                }
            } else if ev.button() == 2
                && (nx - x).abs() < 4.0
                && (ny - y).abs() < 4.0
                && app.flight_active()
            {
                // A right click on a part in flight opens its window.
                let rect = app.gpu_canvas.get_bounding_client_rect();
                let (px, py) = ((nx - rect.left()) * app.dpr, (ny - rect.top()) * app.dpr);
                let hit = app.gpu.as_ref().and_then(|g| app.flight3d.pick(g, px, py));
                app.flight_open_pam(hit, nx, ny);
            } else if ev.button() == 1
                && (nx - x).abs() < 4.0
                && (ny - y).abs() < 4.0
                && app.in_session
                && app.vab_active()
            {
                // A middle click (not a drag) pivots the camera on the part, or on the whole craft off it.
                let rect = app.gpu_canvas.get_bounding_client_rect();
                let (px, py) = ((nx - rect.left()) * app.dpr, (ny - rect.top()) * app.dpr);
                let hit = app.gpu.as_ref().and_then(|g| app.vab3d.pick(g, px, py));
                app.vab_focus(hit);
            } else if ev.button() == 2
                && (nx - x).abs() < 4.0
                && (ny - y).abs() < 4.0
                && app.in_session
                && app.vab_active()
            {
                // A right click (not a drag) on a part opens its manager window.
                let rect = app.gpu_canvas.get_bounding_client_rect();
                let (px, py) = ((nx - rect.left()) * app.dpr, (ny - rect.top()) * app.dpr);
                let hit = app.gpu.as_ref().and_then(|g| app.vab3d.pick(g, px, py));
                if let Some(i) = hit {
                    app.editor.selected = Some(i);
                    app.render_vab();
                }
                app.vab_open_pam(hit, nx, ny);
                // On a loose assembly: its own window (make it the launch assembly, or delete it).
                if hit.is_none() {
                    if let Some(k) = app
                        .gpu
                        .as_ref()
                        .and_then(|g| app.vab3d.pick_loose(g, px, py))
                    {
                        app.vab_open_loose(k, nx, ny);
                    }
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = &ev;
            app.press = None;
        }
    });
    window.add_event_listener_with_callback("mouseup", on_up.as_ref().unchecked_ref())?;
    on_up.forget();

    let a = app.clone();
    let on_key =
        Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
            let mut app = a.borrow_mut();
            app.diagnostics.input(now_ms() - ev.time_stamp());
            let typing = ev
                .target()
                .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                .is_some();
            let typing = typing
                || ev
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::HtmlSelectElement>().ok())
                    .is_some()
                || ev
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
                    .is_some();
            let menu_open = app
                .doc
                .get_element_by_id("menu")
                .map(|m| !m.class_list().contains("hidden"))
                .unwrap_or(false);
            // Settings > Input waits for a key: this one is the new binding (Esc keeps the old one).
            if let Some(default) = app.rebinding.take() {
                ev.prevent_default();
                let raw = event_code(&ev);
                if raw != "Escape" {
                    app.remap.bind(&default, &raw);
                    store("ose.keys", &app.remap.to_stored());
                }
                app.render_rebind();
                return;
            }
            // The client acts on the original's default keys; a rebound key stands in for its action's.
            let code = app.remap.translate(&event_code(&ev)).unwrap_or_default();
            if let Some(x) = app
                .doc
                .get_element_by_id("credits")
                .filter(|x| x.class_list().contains("open"))
            {
                if code == "Escape" {
                    x.class_list().remove_1("open").ok();
                }
                return;
            }
            if code == "Escape" && settings_open(&app.doc) {
                show_settings(&app.doc, false);
                return;
            }
            if code == "Escape" && app.flight_pam.is_some() {
                app.flight_open_pam(None, 0.0, 0.0);
                return;
            }
            // A focused range is still a flight control surface: the stop shortcut must work there.
            let on_range = ev
                .target()
                .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                .is_some_and(|i| i.type_() == "range");
            if code == "Slash" && app.in_session && (!typing || on_range) {
                ev.prevent_default();
                app.stop_warp();
                return;
            }
            if typing {
                app.keys.clear();
                return;
            }
            app.keys.down(&code);
            if code == "CapsLock" {
                app.keys.precision = ev.get_modifier_state("CapsLock");
            }
            if app.in_session && app.vab_active() {
                let ctrl = ev.ctrl_key() || ev.meta_key();
                let handled = match code.as_str() {
                    "Delete" | "Backspace" => {
                        app.vab_remove();
                        true
                    }
                    "KeyZ" if ctrl && ev.shift_key() => {
                        app.vab_undo(true);
                        true
                    }
                    "KeyZ" if ctrl => {
                        app.vab_undo(false);
                        true
                    }
                    "KeyY" if ctrl => {
                        app.vab_undo(true);
                        true
                    }
                    "KeyF" if ctrl => {
                        if let Some(el) = app
                            .doc
                            .get_element_by_id("vab-search")
                            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
                        {
                            el.focus().ok();
                        }
                        true
                    }
                    "KeyN" if ctrl => {
                        app.vab_clear();
                        true
                    }
                    "KeyC" if ctrl => {
                        let cat = std::mem::take(&mut app.catalog);
                        let frag = app.editor.selected.and_then(|i| app.editor.copy(i, &cat));
                        app.catalog = cat;
                        if frag.is_some() {
                            app.vab_clipboard = frag;
                            hud::push(&app.doc, "Copied", "passive");
                        }
                        true
                    }
                    "KeyV" if ctrl => {
                        app.vab_paste();
                        true
                    }
                    "Escape" if app.vab_pam.is_some() => {
                        app.vab_open_pam(None, 0.0, 0.0);
                        true
                    }
                    "Escape" if app.vab_pasting => {
                        app.vab_cancel_paste();
                        true
                    }
                    "Escape" if app.vab_linking.is_some() => {
                        app.vab_cancel_link();
                        true
                    }
                    "KeyX" if !ctrl => {
                        app.vab_cycle_symmetry(ev.shift_key());
                        true
                    }
                    "KeyW" | "KeyS" | "KeyA" | "KeyD" | "KeyQ" | "KeyE" | "Space"
                        if !ctrl && app.vab_holding() =>
                    {
                        app.vab_turn_held(&code, ev.shift_key());
                        true
                    }
                    "KeyC" if !ctrl => {
                        app.vab_snap = !app.vab_snap;
                        app.render_vab();
                        true
                    }
                    // V: the camera pivots on the part under the pointer (or the selected one); again, or over
                    // nothing, frames the whole craft.
                    "KeyV" if !ctrl => {
                        #[cfg(target_arch = "wasm32")]
                        {
                            let part = app.vab3d.hovered.or(app.editor.selected);
                            app.vab_focus(part);
                        }
                        true
                    }
                    "KeyF" if !ctrl => {
                        app.vab_local_frame = !app.vab_local_frame;
                        app.render_vab();
                        true
                    }
                    // The original's tool numbers: 1 places parts, 2 is the offset tool.
                    "Digit1" | "Digit2" if !ctrl => {
                        app.vab_offset = code == "Digit2";
                        app.render_vab();
                        true
                    }
                    "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" | "KeyQ" | "KeyE"
                        if app.vab_offset && app.editor.selected.is_some() && !ctrl =>
                    {
                        let step = if ev.shift_key() { 0.25 } else { 0.05 };
                        let d = match code.as_str() {
                            "ArrowUp" => ose_math::DVec3::new(0.0, step, 0.0),
                            "ArrowDown" => ose_math::DVec3::new(0.0, -step, 0.0),
                            "ArrowLeft" => ose_math::DVec3::new(-step, 0.0, 0.0),
                            "ArrowRight" => ose_math::DVec3::new(step, 0.0, 0.0),
                            "KeyQ" => ose_math::DVec3::new(0.0, 0.0, -step),
                            _ => ose_math::DVec3::new(0.0, 0.0, step),
                        };
                        if let Some(i) = app.editor.selected {
                            app.vab_record();
                            if app.editor.offset(i, d) {
                                app.render_vab();
                            } else {
                                set_text(&app.doc, "vab-report", "the root part stays put");
                            }
                        }
                        true
                    }
                    "ArrowUp" | "ArrowDown" => {
                        #[cfg(target_arch = "wasm32")]
                        app.vab3d.pan(if code == "ArrowUp" { 60.0 } else { -60.0 });
                        true
                    }
                    "KeyS" if ctrl => {
                        app.vab_save(false);
                        true
                    }
                    _ => false,
                };
                if handled {
                    ev.prevent_default();
                    return;
                }
            }
            if app.flying.is_some() && !menu_open {
                // The original's flight bindings (KSP.Input/GameInput.cs). Rotation, throttle steps and wheels
                // act while held and are read every frame (flight_keys_tick); these act once.
                let eva_key = app
                    .flying
                    .and_then(|id| app.scene.as_ref()?.vessel(id))
                    .and_then(|v| v.flight.as_ref())
                    .is_some_and(|f| {
                        input::eva_key(f.situation, f.crew.len(), f.eva, ev.ctrl_key())
                    });
                let handled = match code.as_str() {
                    // out of the hatch: Ctrl+E (`input::eva_key`); plain E rolls, as the original's
                    "KeyE" if !ev.repeat() && !ev.alt_key() && eva_key => {
                        ev.prevent_default();
                        app.crew_eva(None);
                        true
                    }
                    "F12" => {
                        ev.prevent_default();
                        app.aero_overlay = !app.aero_overlay;
                        if let (Some(vessel), Some(ws)) = (app.flying, &app.ws) {
                            send(
                                ws,
                                &ClientMessage::AeroOverlay {
                                    vessel,
                                    on: app.aero_overlay,
                                },
                            );
                        }
                        hud::push(
                            &app.doc,
                            if app.aero_overlay {
                                "Aero forces: lift blue, drag red (F12)"
                            } else {
                                "Aero forces off"
                            },
                            "passive",
                        );
                        true
                    }
                    // Held::flight_rotation integrates trim while Alt is held.
                    "KeyW" | "KeyS" | "KeyA" | "KeyD" | "KeyQ" | "KeyE" if ev.alt_key() => {
                        ev.prevent_default();
                        true
                    }
                    // Alt+Tab is the system's window switch, not mouselook: toggled by it, the camera
                    // followed the bare mouse on coming back.
                    "Tab" if !ev.repeat() && !app.map_mode && !ev.alt_key() => {
                        app.mouselook = !app.mouselook;
                        hud::push(
                            &app.doc,
                            if app.mouselook {
                                "Mouselook on (Tab)"
                            } else {
                                "Mouselook off"
                            },
                            "passive",
                        );
                        true
                    }
                    // The original's cameraPan: the arrow keys turn the flight camera round the vessel.
                    "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" if !app.map_mode => {
                        #[cfg(target_arch = "wasm32")]
                        {
                            let (dx, dy) = match code.as_str() {
                                "ArrowLeft" => (-0.15, 0.0),
                                "ArrowRight" => (0.15, 0.0),
                                "ArrowUp" => (0.0, -0.15),
                                _ => (0.0, 0.15),
                            };
                            app.flight3d.orbit(dx, dy);
                            app.lesson_event("CameraRotatedMessage");
                        }
                        true
                    }
                    "KeyZ" => {
                        app.throttle_preset_input(true);
                        true
                    }
                    // `OnThrottleCutoff`: X cuts the throttle, and with left Alt (the trim modifier) held also
                    // zeroes the trim
                    "KeyX" if app.rails_warping() => {
                        app.throttle_preset_input(false);
                        true
                    }
                    "KeyX" => {
                        app.keys.throttle_cutoff_pressed();
                        app.set_throttle(0.0);
                        if ev.alt_key() {
                            ev.prevent_default();
                        }
                        true
                    }
                    "Space" => {
                        // On EVA Space jumps or fires the jetpack (flight_keys_tick); a Kerbal has nothing to stage.
                        if !ev.repeat() {
                            if app.flying_eva() {
                                app.eva_jump = true;
                            } else {
                                app.flight_stage();
                            }
                        }
                        true
                    }
                    "KeyT" if !ev.repeat() => {
                        app.toggle_sas();
                        true
                    }
                    "KeyG" => {
                        if !ev.repeat() {
                            app.toggle_gear();
                        }
                        true
                    }
                    "KeyM" => {
                        app.toggle_flight_map();
                        true
                    }
                    "BracketRight" | "BracketLeft" if !app.map_mode => {
                        app.switch_vessel(code == "BracketLeft");
                        true
                    }
                    "KeyV" if !ev.repeat() => {
                        #[cfg(target_arch = "wasm32")]
                        {
                            // on EVA near the ground the original steps through fewer modes
                            let list: &[camera_modes::CameraMode] = if app.surface_eva() {
                                &camera_modes::SURFACE_EVA_CAMERA_MODES
                            } else {
                                &camera_modes::ALL_CAMERA_MODES
                            };
                            app.flight3d.mode = app.flight3d.mode.next_in(list);
                            let name = app.flight3d.mode.name();
                            hud::push(&app.doc, &format!("Camera: {name}"), "passive");
                        }
                        true
                    }
                    // Interact on EVA (the original's F): take or let go of the ladder within reach; with no
                    // ladder there, board the craft within reach.
                    "KeyF" if !ev.repeat() && app.flying_eva() => {
                        app.eva_grab = true;
                        true
                    }
                    "KeyB" if !ev.repeat() && app.flying_eva() => {
                        app.crew_action("fh-board");
                        true
                    }
                    "KeyU" | "KeyR" if !ev.repeat() => {
                        app.hud_button(if code == "KeyU" {
                            "fh-act-lights"
                        } else {
                            "fh-act-rcs"
                        });
                        true
                    }
                    c if c.starts_with("Digit") && !ev.repeat() && !ev.ctrl_key() => {
                        // 1..9 are custom groups 1..9 and 0 is group 10, as the original binds them.
                        let n: u8 = c[5..].parse().unwrap_or(0);
                        app.action_group(ose_net::ActionGroup::Custom(if n == 0 { 10 } else { n }));
                        true
                    }
                    "KeyI" | "KeyJ" | "KeyK" | "KeyL" | "KeyH" | "KeyN" => true,
                    "Delete" if !ev.repeat() => {
                        app.lin_mode = !app.lin_mode;
                        hud::push(
                            &app.doc,
                            if app.lin_mode {
                                // `NotificationEvents.FlightControlsDockingMessage` / `...NormalMessage`
                                "Flight Controls now in Docking Mode"
                            } else {
                                "Flight Controls now in Normal Mode"
                            },
                            "passive",
                        );
                        true
                    }
                    "KeyW" | "KeyA" | "KeyS" | "KeyD" | "KeyQ" | "KeyE" | "KeyB" | "ShiftLeft"
                    | "ShiftRight" | "ControlLeft" | "ControlRight" => true,
                    _ => false,
                };
                if handled {
                    ev.prevent_default();
                    return;
                }
            }
            match code.as_str() {
                "F2" => {
                    ev.prevent_default();
                    if let Some(b) = app.doc.body() {
                        b.class_list().toggle("ui-hidden").ok();
                    }
                }
                "F4" => {
                    ev.prevent_default();
                    if let Some(b) = app.doc.body() {
                        b.class_list().toggle("labels-hidden").ok();
                    }
                }
                "Home" => app.reset_camera(),
                // The original's audio keys: Numpad 1 mutes the game, Numpad 2 the music.
                "Numpad1" => {
                    let muted = !app.audio.muted;
                    app.audio.set_muted(muted);
                    store("ose.sound", if muted { "off" } else { "on" });
                    app.show_sound_toggle();
                    hud::push(
                        &app.doc,
                        // `Application/Flow/MuteSound` / `UnmuteSound`
                        if muted {
                            "Sound Muted"
                        } else {
                            "Sound Unmuted"
                        },
                        "passive",
                    );
                }
                "Numpad2" => {
                    let sfx = app.audio.sfx_scale;
                    let on = app.audio.music_scale > 0.0;
                    let level = if on {
                        0.0
                    } else {
                        stored("ose.vol.music")
                            .and_then(|v| v.parse::<f64>().ok())
                            .filter(|v| *v > 0.0)
                            .unwrap_or(100.0)
                            / 100.0
                    };
                    app.audio.set_volumes(level, sfx);
                    hud::push(
                        &app.doc,
                        if on { "Music Muted" } else { "Music Unmuted" },
                        "passive",
                    );
                }
                "F5" | "F9" if app.in_session => {
                    ev.prevent_default();
                    app.save_action(if code == "F5" {
                        ose_net::SaveAction::QuickSave
                    } else {
                        ose_net::SaveAction::QuickLoad
                    });
                }
                "BracketRight" | "BracketLeft" if app.in_session && !app.flight_active() => {
                    app.cycle_vessel(code == "BracketLeft");
                }
                "KeyM" if app.in_session && !app.flying.is_some() && app.ksc_active() => {
                    app.open_facility("TrackingCenter");
                }
                _ => {}
            }
            match event_key(&ev).as_str() {
                "f" | "F" => app.frame_focus(),
                "Escape" => match esc_action(app.in_session, app.open_menu_screen()) {
                    EscAction::Pause => {
                        app.show_menu(true);
                        app.audio.play("ui_esc_open");
                    }
                    EscAction::Resume => app.resume(),
                    EscAction::ToKsc => app.open_ksc(),
                    EscAction::ShowMenu => app.show_menu(true),
                    EscAction::Nothing => {}
                },
                "." | ">" => {
                    app.warp_to = None;
                    let w = kerbin_time::next_warp(app.requested_warp);
                    app.request_warp(w);
                }
                "," | "<" => {
                    app.warp_to = None;
                    let w = kerbin_time::prev_warp(app.requested_warp);
                    app.request_warp(w);
                }
                _ => {}
            }
        });
    window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref())?;
    on_key.forget();

    let a = app.clone();
    let on_key_up =
        Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
            let mut app = a.borrow_mut();
            let code = app.remap.translate(&event_code(&ev)).unwrap_or_default();
            app.keys.up(&code);
        });
    window.add_event_listener_with_callback("keyup", on_key_up.as_ref().unchecked_ref())?;
    on_key_up.forget();
    // A key released while the tab is in the background never sends keyup: forget all held keys.
    let a = app.clone();
    let on_blur = Closure::<dyn FnMut()>::new(move || {
        let mut app = a.borrow_mut();
        app.keys.clear();
        // and a camera drag held while the window lost focus never gets its mouseup either
        app.end_camera_drag();
    });
    window.add_event_listener_with_callback("blur", on_blur.as_ref().unchecked_ref())?;
    on_blur.forget();

    let a = app.clone();
    let on_warp = Closure::<dyn FnMut()>::new(move || {
        let mut app = a.borrow_mut();
        app.warp_to = None;
        let w = kerbin_time::next_warp(app.requested_warp);
        app.request_warp(w);
    });
    app.borrow()
        .warp_el
        .add_event_listener_with_callback("click", on_warp.as_ref().unchecked_ref())?;
    on_warp.forget();

    if let Some(pips) = app.borrow().doc.get_element_by_id("warp-pips") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
            let w = ev
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.get_attribute("data-warp"))
                .and_then(|w| w.parse::<u32>().ok());
            if let Some(w) = w {
                let mut app = a.borrow_mut();
                app.warp_to = None;
                app.request_warp(w);
            }
        });
        pips.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(down) = app.borrow().doc.get_element_by_id("warp-down") {
        let a = app.clone();
        let on_down = Closure::<dyn FnMut()>::new(move || {
            let mut app = a.borrow_mut();
            app.warp_to = None;
            let w = kerbin_time::prev_warp(app.requested_warp);
            app.request_warp(w);
        });
        down.add_event_listener_with_callback("click", on_down.as_ref().unchecked_ref())?;
        on_down.forget();
    }

    let doc = app.borrow().doc.clone();
    if let Some(btn) = doc.get_element_by_id("warp-stop") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || a.borrow_mut().stop_warp());
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(btn) = doc.get_element_by_id("add-node") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || a.borrow_mut().add_node());
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(btn) = doc.get_element_by_id("node-warp") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let mut app = a.borrow_mut();
            if app.warp_to.is_some() {
                app.stop_warp();
                return;
            }
            // To a little before the burn should start (half its length before the node), as the original.
            let Some(n) = app.node else { return };
            let burn = app
                .scene
                .as_ref()
                .and_then(|s| s.vessel(n.vessel))
                .and_then(|v| v.flight.as_ref())
                .filter(|f| f.throttle > 0.01 && f.thrust_kn > 1e-6)
                .map(|f| {
                    let dv = (n.prograde_mps.powi(2) + n.normal_mps.powi(2) + n.radial_mps.powi(2))
                        .sqrt();
                    dv * f.mass_t / (f.thrust_kn / f.throttle).max(1e-6)
                })
                .unwrap_or(0.0);
            app.start_warp_to_for_vessel(n.ut - burn * 0.5 - 15.0, "the maneuver", Some(n.vessel));
        });
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    for (id, add) in [("orbit-add-node", true), ("orbit-warp", false)] {
        if let Some(btn) = doc.get_element_by_id(id) {
            let a = app.clone();
            let cb = Closure::<dyn FnMut()>::new(move || {
                let mut a = a.borrow_mut();
                if add {
                    a.orbit_popup_add_node();
                } else {
                    a.orbit_popup_warp();
                }
            });
            btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
    }
    if let Some(btn) = doc.get_element_by_id("add-next-node") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || a.borrow_mut().add_node());
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(btn) = doc.get_element_by_id("fh-burn-delete") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            ev.stop_propagation();
            a.borrow_mut().delete_all_maneuvers();
        });
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    if let Some(btn) = doc.get_element_by_id("clear-node") {
        let a = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || a.borrow_mut().delete_node());
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    for id in ["node-dt", "node-prograde", "node-normal", "node-radial"] {
        if let Some(input) = doc.get_element_by_id(id) {
            let a = app.clone();
            let cb = Closure::<dyn FnMut()>::new(move || a.borrow_mut().node_inputs_changed(id));
            input.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
            cb.forget();
            let a = app.clone();
            let cb = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(
                move |ev: web_sys::KeyboardEvent| {
                    let sign = match ev.key().as_str() {
                        "ArrowLeft" | "ArrowDown" => -1.0,
                        "ArrowRight" | "ArrowUp" => 1.0,
                        _ => return,
                    };
                    let Some(input) = ev
                        .target()
                        .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                    else {
                        return;
                    };
                    ev.prevent_default();
                    ev.stop_propagation();
                    let step = maneuver::slider_increment(ev.shift_key(), ev.ctrl_key());
                    let mut app = a.borrow_mut();
                    let value = if id == "node-dt" {
                        let Some(node) = app.node else { return };
                        hud::node_dt_to_slider(
                            (node.ut - node.anchor_ut + sign * step).clamp(0.0, hud::NODE_DT_MAX_S),
                        )
                    } else {
                        input.value_as_number() + sign * step
                    };
                    input.set_value(&format!("{value}"));
                    app.keys.clear();
                    app.node_inputs_changed(id);
                },
            );
            input.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Frame loop

type FrameCallback = Rc<RefCell<Option<Closure<dyn FnMut()>>>>;

fn animate(app: Shared) {
    let f: FrameCallback = Rc::new(RefCell::new(None));
    let g = f.clone();
    *g.borrow_mut() = Some(Closure::new(move || {
        let started = now_ms();
        {
            let mut app = app.borrow_mut();
            let now = now_ms();
            app.flight_keys_tick(now);
            if app.doc.hidden() {
                app.render_timings.pause();
                app.state_timings.pause();
            } else if app.frame_pacer.should_render(now) {
                app.frame();
            }
            let visible = !app.doc.hidden();
            app.diagnostics.callback(now_ms() - started, visible);
            if visible && app.in_session {
                if let Some(reason) = app.diagnostics.due(now_ms()) {
                    app.report_diagnostics(reason);
                }
            }
        }
        request_frame(f.borrow().as_ref().unwrap());
    }));
    request_frame(g.borrow().as_ref().unwrap());
}

fn request_frame(f: &Closure<dyn FnMut()>) {
    if let Some(w) = web_sys::window() {
        w.request_animation_frame(f.as_ref().unchecked_ref()).ok();
    }
}

impl App {
    fn report_diagnostics(&mut self, reason: ose_net::diagnostics::Reason) {
        use ose_net::diagnostics::{Report, Scene};
        let Some(token) = stored("ose.token").filter(|_| self.player_id.is_some()) else {
            set_text(
                &self.doc,
                "performance-report-status",
                "Sign in to send a report.",
            );
            return;
        };
        if self.diagnostics_pending.get() {
            return;
        }
        let scene = if self.map_mode {
            Scene::Map
        } else if self.vab_active() {
            Scene::Editor
        } else if self.flying.is_some() {
            Scene::Flight
        } else if self.in_session {
            Scene::Ksc
        } else {
            Scene::Menu
        };
        let metrics = self.diagnostics.take(now_ms());
        #[cfg(target_arch = "wasm32")]
        let webgpu = self.gpu.is_some();
        #[cfg(not(target_arch = "wasm32"))]
        let webgpu = false;
        let heap_bytes = web_sys::window()
            .and_then(|w| w.performance())
            .and_then(|p| {
                let memory = js_sys::Reflect::get(&p, &JsValue::from_str("memory")).ok()?;
                js_sys::Reflect::get(&memory, &JsValue::from_str("usedJSHeapSize"))
                    .ok()?
                    .as_f64()
            });
        let report = Report {
            session: self.diagnostics_session.clone(),
            sequence: self.diagnostics.sequence,
            build: ose_net::BUILD_REVISION.into(),
            protocol: ose_net::PROTOCOL_VERSION,
            reason,
            scene,
            unix_ms: js_sys::Date::now(),
            vessel: self.flying,
            vessels: self.scene.as_ref().map_or(0, |s| s.vessels.len()) as u32,
            warp: self.time.warp,
            webgpu,
            width: self.gpu_canvas.width(),
            height: self.gpu_canvas.height(),
            heap_bytes,
            websocket_buffered_bytes: self.ws.as_ref().map_or(0, |ws| ws.buffered_amount()),
            metrics,
        };
        diagnostics::send(
            report,
            token,
            self.doc.clone(),
            self.diagnostics_pending.clone(),
        );
    }
}

// ---------------------------------------------------------------------------------------------------------------
// App

impl App {
    fn connection_status(&self, state: &str, note: &str) {
        if let Some(menu) = self.doc.get_element_by_id("menu") {
            menu.set_attribute("data-ose-connection", state).ok();
        }
        set_text(&self.doc, "menu-note", note);
        if self.screen_open("login") {
            self.login_status(note, state == "disconnected");
        }
    }

    fn input_value(&self, id: &str) -> String {
        self.doc
            .get_element_by_id(id)
            .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
            .map(|i| i.value().trim().to_string())
            .unwrap_or_default()
    }
    /// The sign-in form's own line under its buttons: progress, or why a step failed.
    fn login_status(&self, text: &str, error: bool) {
        if let Some(el) = self.doc.get_element_by_id("login-status") {
            el.set_text_content(Some(text));
            let classes = el.class_list();
            if error {
                classes.add_1("error").ok();
            } else {
                classes.remove_1("error").ok();
            }
        }
    }

    /// Move the sign-in screen to its code step: the code field, Resend, and Sign in.
    fn show_code_step(&self) {
        set_text(&self.doc, "login", "Sign in");
        if let Some(login) = self.doc.get_element_by_id("screen-login") {
            login.class_list().add_1("code-sent").ok();
        }
    }

    fn sign_in(&self, ws: &WebSocket) {
        self.connection_status("authenticating", "Signing in...");
        let msg = if let Some(token) = stored("ose.token") {
            ClientMessage::Hello {
                protocol: PROTOCOL_VERSION,
                token: Some(token),
                display_name: self.player_name.clone(),
            }
        } else {
            let email = self.input_value("login-email").to_ascii_lowercase();
            let code = self.input_value("login-otp");
            match &self.otp_challenge {
                // No email: a guest account where the server allows them (test fixtures); a public server asks for one.
                _ if email.is_empty() => ClientMessage::Hello {
                    protocol: PROTOCOL_VERSION,
                    token: None,
                    display_name: self.player_name.clone(),
                },
                Some((sent_to, challenge)) if *sent_to == email && !code.is_empty() => {
                    ClientMessage::EmailSignIn {
                        protocol: PROTOCOL_VERSION,
                        email,
                        challenge: challenge.clone(),
                        code,
                        display_name: self.player_name.clone(),
                    }
                }
                _ => {
                    // Show the code step at once, so the pilot sees where the code goes and any error.
                    self.show_code_step();
                    self.login_status(&format!("Sending a code to {email}…"), false);
                    ClientMessage::RequestEmailOtp { email }
                }
            }
        };
        if matches!(msg, ClientMessage::EmailSignIn { .. }) {
            self.login_status("Checking the code…", false);
        }
        send(ws, &msg);
    }

    fn set_status(&self, s: &str) {
        self.status_el
            .set_text_content(Some(&format!("OpenSpaceExplorer client loaded; {s}")));
    }

    fn resize(&mut self) {
        let rect = self.canvas.get_bounding_client_rect();
        let (w, h) = (rect.width().max(1.0), rect.height().max(1.0));
        self.canvas.set_width((w * self.dpr) as u32);
        self.canvas.set_height((h * self.dpr) as u32);
        self.camera.width = w;
        self.camera.height = h;
        let grect = self.gpu_canvas.get_bounding_client_rect();
        let (gw, gh) = (grect.width().max(w), grect.height().max(h));
        self.gpu_canvas.set_width((gw * self.dpr) as u32);
        self.gpu_canvas.set_height((gh * self.dpr) as u32);
        #[cfg(target_arch = "wasm32")]
        if let Some(gpu) = &mut self.gpu {
            gpu.dpr = self.dpr as f32;
            gpu.resize((gw * self.dpr) as u32, (gh * self.dpr) as u32);
        }
    }

    fn request_warp(&mut self, factor: u32) {
        self.warp_raise_ms = (factor > self.time.warp).then(now_ms);
        self.requested_warp = factor;
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::RequestWarp { factor });
        }
        // Only the server changes the clock rate; keep the request separate from a physics cap.
        self.update_hud(self.time.ut_at(now_ms()));
    }

    fn frame_focus(&mut self) {
        if let Some(scene) = &self.scene {
            let extent = scene.system_extent(self.camera.focus);
            self.camera.frame(extent);
            self.orbit_dist_km = (extent / 1000.0) * 2.4;
        }
    }

    /// True while the VAB screen is the open menu screen.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn vab_active(&self) -> bool {
        self.doc
            .query_selector("#menu:not(.hidden) #screen-vab.open")
            .ok()
            .flatten()
            .is_some()
    }

    /// True while the menu shows the named screen (`screen-<name>`).
    fn screen_open(&self, name: &str) -> bool {
        self.doc
            .query_selector(&format!("#menu:not(.hidden) #screen-{name}.open"))
            .ok()
            .flatten()
            .is_some()
    }

    /// True while the launch pad dialog is open (the KSC stays in 3D behind it).
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn launchpad_active(&self) -> bool {
        self.doc
            .query_selector("#menu:not(.hidden) #screen-launchpad.open")
            .ok()
            .flatten()
            .is_some()
    }

    /// True while the KSC hub screen is the open menu screen.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn ksc_active(&self) -> bool {
        self.doc
            .query_selector("#menu:not(.hidden) #screen-ksc.open")
            .ok()
            .flatten()
            .is_some()
    }

    /// Move the facility tooltip over the hovered building, or hide it.
    #[cfg(target_arch = "wasm32")]
    fn place_ksc_tooltip(&self) {
        let Some(tip) = self
            .doc
            .get_element_by_id("ksc-tooltip")
            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
        else {
            return;
        };
        let (Some(gpu), Some(i)) = (&self.gpu, self.ksc3d.hovered) else {
            tip.style().set_property("display", "none").ok();
            return;
        };
        let Some(b) = self.ksc3d.buildings().get(i) else {
            tip.style().set_property("display", "none").ok();
            return;
        };
        match self.ksc3d.label_anchor(gpu, i) {
            Some((x, y)) => {
                let (x, y) = (x / self.dpr, y / self.dpr);
                let text = if b.is_open() {
                    b.label().to_string()
                } else {
                    format!("{} (not yet)", b.label())
                };
                tip.set_text_content(Some(&text));
                tip.set_attribute("data-ose-facility", &b.facility).ok();
                tip.style().set_property("display", "block").ok();
                tip.style().set_property("left", &format!("{x:.0}px")).ok();
                tip.style()
                    .set_property("top", &format!("{:.0}px", y - 12.0))
                    .ok();
            }
            None => {
                tip.style().set_property("display", "none").ok();
            }
        }
    }

    /// A facility was clicked in the KSC scene: open its screen.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn open_facility(&mut self, facility: &str) {
        match facility {
            "VAB" => self.open_vab(None),
            "ResearchCenter" => self.open_rnd(),
            "AstronautComplex" => self.open_missions(),
            "TrainingCenter" => self.open_training(),
            "TrackingCenter" => self.open_tracking(),
            f if f.starts_with("Launchpad") => self.open_launchpad(),
            _ => {}
        }
    }

    fn is_3d(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            self.gpu.is_some()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            false
        }
    }

    fn set_focus(&mut self, i: usize) {
        self.follow = None;
        self.camera.focus = i;
        self.frame_focus();
        if let Some(scene) = &self.scene {
            self.focus_el
                .set_text_content(Some(&format!("focus: {}", scene.bodies[i].id)));
        }
    }

    fn on_server(&mut self, msg: ServerMessage) {
        match msg {
            ServerMessage::Welcome {
                player_id,
                tick,
                token,
            } => {
                self.player_id = Some(player_id);
                self.login_requested = false;
                store("ose.token", &token);

                self.time.update(tick.seconds(), 1, now_ms());
                self.set_status(&format!("player {player_id}"));
                set_text(
                    &self.doc,
                    "player",
                    &format!("{} (#{player_id})", self.player_name),
                );
                self.connection_status("ready", "");
                if self.screen_open("login") {
                    // Signed in from the sign-in screen: on to the main menu.
                    if let Some(login) = self.doc.get_element_by_id("screen-login") {
                        login.class_list().remove_1("code-sent").ok();
                    }
                    set_text(&self.doc, "login", "Email me a code");
                    self.menu_screen("name");
                } else {
                    self.open_sessions_screen();
                }
            }
            ServerMessage::Rejected { reason } => {
                // A page loaded before a deploy speaks an older protocol: load the new client, at most
                // once a minute so a stale cache cannot loop.
                if reason.contains("reload the page") && reload_for_update() {
                    return;
                }
                if self.player_id.is_none() {
                    // On the sign-in screen the form's own line is where the pilot is looking.
                    self.login_status(&reason, true);
                    if let Some(w) = web_sys::window() {
                        if let Ok(Some(storage)) = w.local_storage() {
                            storage.remove_item("ose.token").ok();
                        }
                    }
                    self.menu_screen("login");
                }
                self.set_status(&format!("rejected: {reason}"));
                set_text(&self.doc, "menu-note", &format!("rejected: {reason}"));
                if let Some(m) = self.doc.get_element_by_id("menu") {
                    m.class_list().remove_1("hidden").ok();
                }
            }
            ServerMessage::SessionPresence {
                sessions,
                campaign_id,
                members,
            } => {
                self.render_sessions(&sessions);
                if self.in_session && self.campaign_id == campaign_id {
                    if let Some((name, current)) = &mut self.campaign {
                        let names: Vec<_> = members
                            .iter()
                            .filter(|m| m.online)
                            .map(|m| m.display_name.as_str())
                            .collect();
                        set_text(
                            &self.doc,
                            "campaign",
                            &format!("{name}: {} online ({})", names.len(), names.join(", ")),
                        );
                        *current = members;
                    }
                    self.update_warp_holder();
                }
            }
            ServerMessage::EmailOtpSent {
                email, challenge, ..
            } => {
                self.login_requested = false;
                self.otp_challenge = Some((email.clone(), challenge));
                store("ose.email", &email);
                let code_id = if self.player_id.is_some() {
                    "account-otp"
                } else {
                    "login-otp"
                };
                if self.player_id.is_none() {
                    self.show_code_step();
                    self.login_status(
                        &format!("Code sent to {email}. Check your inbox (and spam) and enter the 6 digits."),
                        false,
                    );
                }
                if let Some(input) = self
                    .doc
                    .get_element_by_id(code_id)
                    .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
                {
                    input.set_value("");
                    input.focus().ok();
                }
                set_text(&self.doc, "menu-note", &format!("Code sent to {email}. Enter the 6-digit code within 10 minutes. You can resend after 60 seconds."));
                set_text(
                    &self.doc,
                    "account-status",
                    "Check your inbox for a 6-digit code.",
                );
            }
            ServerMessage::AuthError { reason } => {
                self.login_requested = false;
                if self.player_id.is_none() {
                    self.login_status(&reason, true);
                }
                set_text(&self.doc, "menu-note", &reason);
                set_text(&self.doc, "account-status", &reason);
            }
            ServerMessage::AccountState { email } => {
                if let Some(email) = email {
                    store("ose.email", &email);
                    if let Some(input) = self
                        .doc
                        .get_element_by_id("account-email")
                        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
                    {
                        input.set_value(&email);
                    }
                    set_text(
                        &self.doc,
                        "account-status",
                        &format!("Verified: {email}. Use email codes to sign in on any machine."),
                    );
                } else {
                    if let Some(details) = self.doc.get_element_by_id("account-details") {
                        details.set_attribute("open", "").ok();
                    }
                    set_text(
                        &self.doc,
                        "account-status",
                        "Verify your email to keep these games and sign in on any machine.",
                    );
                }
            }
            ServerMessage::SessionShareCode { code, .. } => {
                for id in ["session-share-code", "paused-share-code"] {
                    if let Some(input) = self
                        .doc
                        .get_element_by_id(id)
                        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
                    {
                        input.set_value(&code);
                    }
                }
                set_text(&self.doc, "menu-note", "Share this game code with a friend. They can enter it under Join with a share code.");
            }
            ServerMessage::SessionJoined { name, .. } => {
                set_text(
                    &self.doc,
                    "menu-note",
                    &format!("Joined {name}. Choose Resume to play."),
                );
            }
            ServerMessage::SessionList { sessions } => {
                self.render_sessions(&sessions);
            }
            ServerMessage::CraftList { crafts } => {
                if let Some(ws) = &self.ws {
                    for c in &crafts {
                        if !self.craft_docs.contains_key(&c.id) {
                            send(ws, &ClientMessage::GetCraft { id: c.id });
                        }
                    }
                }
                self.crafts = crafts;
                self.render_crafts();
                if self.tc_lessons {
                    self.render_lessons();
                }
                self.render_vab_load();
            }
            ServerMessage::CraftDocument {
                id,
                craft: Some(mut craft),
            } => {
                // as the server does on load: parts are matched by guid in flight
                craft.dedupe_guids();
                if self.flying.is_some() && self.flight_craft_id == Some(id) {
                    self.flight_craft = Some(
                        ose_data::craft::level_layout(&craft).unwrap_or_else(|| craft.clone()),
                    );
                }
                self.craft_docs.insert(id, craft);
                self.draw_thumbnail(id);
                self.mark_craft_research(id);
                if self.vab_craft_id == Some(id) && self.editor.is_empty() {
                    self.open_vab(Some(id));
                }
            }
            ServerMessage::CraftDocument { craft: None, .. } => {}
            ServerMessage::CraftSaved {
                id,
                summary,
                reason,
            } => match (id, summary) {
                (Some(id), Some(s)) => {
                    self.vab_craft_id = Some(id);
                    // The saved craft is the editor's: keep it, so Save and launch can draw it on the pad
                    // straight away, and ask for the server's copy to replace it.
                    self.craft_docs.insert(id, self.editor.craft.clone());
                    if let Some(ws) = &self.ws {
                        send(ws, &ClientMessage::GetCraft { id });
                    }
                    set_text(
                        &self.doc,
                        "vab-dv",
                        &format!("\u{394}v {:.0} m/s", s.delta_v_vacuum_mps.max(0.0) + 0.0),
                    );
                    set_text(
                            &self.doc,
                            "vab-report",
                            &format!(
                                "Saved as #{id}: {} parts, {} stages, {:.2} t dry, {:.2} t wet, {:.0} m/s vacuum delta-v",
                                s.parts, s.stages, s.dry_mass_t, s.wet_mass_t, s.delta_v_vacuum_mps
                            ),
                        );
                    if self.launch_after_save {
                        self.launch_after_save = false;
                        set_text(&self.doc, "menu-note", "rolling out to the pad...");
                        self.launch_craft(id);
                    }
                }
                _ => {
                    self.launch_after_save = false;
                    set_text(
                        &self.doc,
                        "vab-report",
                        &format!(
                            "Not saved: {}",
                            reason.unwrap_or_else(|| "the server gave no reason".into())
                        ),
                    );
                }
            },
            ServerMessage::FlightAck {
                accepted, reason, ..
            } => {
                set_text(
                    &self.doc,
                    "fh-note",
                    if accepted {
                        ""
                    } else {
                        reason.as_deref().unwrap_or("refused")
                    },
                );
            }
            ServerMessage::CraftLaunched {
                vessel,
                name,
                parts,
                wet_mass_t,
                delta_v_vacuum_mps,
                stages,
                reason,
                ..
            } => match (vessel, reason) {
                (Some(id), _) => {
                    self.revert_vessel = Some(id);
                    // The last flight's report (a recovery's) must not stay over the new rocket on the pad.
                    if let Some(e) = self.doc.get_element_by_id("flight-report") {
                        e.class_list().remove_1("open").ok();
                    }
                    if let Some(craft_id) = self.pending_launch.take() {
                        self.start_flight(id, Some(craft_id));
                    }
                    // KSP2 starts every flight at 1x (a warp raised at the KSC would otherwise leave the craft
                    // on rails on the pad, its throttle and staging locked).
                    if self.time.warp > 1 || self.requested_warp > 1 {
                        self.stop_warp();
                    }
                    // Mission elapsed time counts from the launch (kept per vessel in this browser).
                    let ut = self.time.ut_at(now_ms());
                    store(&format!("ose.launchUt.{id}"), &format!("{ut:.1}"));
                    self.audio.play("launch_seq");
                    set_text(
                        &self.doc,
                        "menu-note",
                        &format!(
                            "launched {name}: {parts} parts, {wet_mass_t:.1} t, {delta_v_vacuum_mps:.0} m/s over {} stages",
                            stages.len()
                        ),
                    );
                    self.set_status(&format!("launched {name}"));
                    self.follow = Some(id);
                    self.show_menu(false);
                }
                (None, reason) => {
                    let msg = format!(
                        "launch refused: {}",
                        reason.unwrap_or_else(|| "unknown reason".into())
                    );
                    set_text(&self.doc, "menu-note", &msg);
                    // From the VAB the refusal belongs next to the craft, where the player is looking.
                    if self.vab_active() {
                        set_text(&self.doc, "vab-report", &msg);
                    }
                }
            },
            ServerMessage::DifficultyOptions {
                definitions,
                presets,
            } => {
                self.difficulty_defs = definitions;
                self.difficulty_presets = presets;
                self.render_presets();
                self.render_difficulty_form();
                self.apply_preset();
            }
            ServerMessage::CampaignState {
                id: campaign_id,
                name,
                mode,
                members,
                you_are_member,
                created,
                difficulty,
                ..
            } => {
                self.shared_control = !difficulty.iter().any(|d| {
                    d.id == "Shared_Vessel_Control" && d.value == DifficultyValue::Bool(false)
                });
                self.allow_revert = !difficulty
                    .iter()
                    .any(|d| d.id == "AllowRevert" && d.value == DifficultyValue::Bool(false));
                self.others_online = members
                    .iter()
                    .any(|m| m.online && Some(m.player_id) != self.player_id);
                let names: Vec<&str> = members
                    .iter()
                    .filter(|m| m.online)
                    .map(|m| m.display_name.as_str())
                    .collect();
                set_text(
                    &self.doc,
                    "campaign",
                    &format!(
                        "{name} ({}): {} online ({})",
                        mode_name(mode),
                        names.len(),
                        names.join(", ")
                    ),
                );
                if let Some(me) = self
                    .player_id
                    .and_then(|id| members.iter().find(|m| m.player_id == id))
                {
                    let swatch = me
                        .agency
                        .as_ref()
                        .map(|a| {
                            format!(
                                "<span class=\"swatch\" style=\"background:{}\"></span>",
                                rgb_css(a.primary_rgb)
                            )
                        })
                        .unwrap_or_default();
                    if let Some(el) = self.doc.get_element_by_id("player") {
                        el.set_inner_html(&format!(
                            "{swatch}{} (#{})",
                            esc(&me.display_name),
                            me.player_id
                        ));
                    }
                }
                self.campaign = Some((name, members));
                self.take_control_if_free();
                if self.campaign_id != campaign_id {
                    self.requested_warp = 1;
                    self.viewing_sent = None;
                    if let Some(scene) = &mut self.scene {
                        scene.reset_attitudes();
                    }
                }
                self.untracked_missions = stored(&format!("ose.untracked.{campaign_id}"))
                    .map(|s| {
                        s.lines()
                            .filter(|l| !l.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                self.ts_favorites = stored(&format!("ose.favorites.{campaign_id}"))
                    .map(|s| {
                        s.lines()
                            .filter(|l| !l.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                self.campaign_id = campaign_id;
                self.update_warp_holder();
                if created {
                    set_text(&self.doc, "menu-note", "session created");
                }
                if you_are_member {
                    if !self.in_session {
                        self.in_session = true;
                        self.open_ksc();
                        if let Some(ws) = &self.ws {
                            send(ws, &ClientMessage::ScienceInfo);
                            // The crew portraits and the launch dialog need the roster from the start.
                            send(ws, &ClientMessage::KerbalRoster);
                        }
                    }
                    if !self.agency_sent {
                        self.send_agency();
                    }
                } else {
                    // A listing or a create answer: refresh the list so the entry shows the new name.
                    if let Some(ws) = &self.ws {
                        send(ws, &ClientMessage::ListSessions);
                    }
                }
            }
            ServerMessage::ScienceState {
                tech_tree,
                capacity,
                allocated,
                unlocked,
                submitted,
                missions,
            } => {
                self.researched = if tech_tree {
                    unlocked.into_iter().collect()
                } else {
                    self.tech.iter().map(|n| n.id.clone()).collect()
                };
                self.science = Some(SciencePoints {
                    tech_tree,
                    capacity,
                    allocated,
                    missions,
                    submitted: submitted.len(),
                    reports: submitted,
                });
                self.render_rnd();
                self.render_missions();
                self.render_vab_picker();
                let ids: Vec<u64> = self.craft_docs.keys().copied().collect();
                for id in ids {
                    self.mark_craft_research(id);
                }
            }
            ServerMessage::TechUnlock {
                id,
                accepted,
                reason,
            } => {
                let msg = if accepted {
                    format!(
                        "researched {}",
                        rnd::text(
                            &self.loc,
                            &self
                                .tech
                                .iter()
                                .find(|n| n.id == id)
                                .map(|n| n.name_key.clone())
                                .unwrap_or(id.clone())
                        )
                    )
                } else {
                    reason.unwrap_or_else(|| "refused".into())
                };
                set_text(&self.doc, "rd-note", &msg);
            }
            ServerMessage::NearManeuver { name, .. } => {
                hud::push(
                    &self.doc,
                    &format!("Inactive Near Maneuver! {name} is near maneuver node!"),
                    "warning",
                );
            }
            ServerMessage::PartsLost { vessel, ut, losses } => {
                let name = |id: &str| {
                    self.catalog
                        .get(id)
                        .map(|d| d.title.clone())
                        .unwrap_or_else(|| id.to_string())
                };
                let mut rec = self.flight_records.borrow_mut();
                let mut shelf = self.flight_records_shelf.borrow_mut();
                let r = match rec.as_mut() {
                    Some(r) if r.vessel == vessel => Some(r),
                    _ => shelf.get_mut(&vessel),
                };
                if let Some(r) = r {
                    for l in losses {
                        let other = l.other.as_deref().map(name).unwrap_or_default();
                        r.part_lost(ut, hud::part_loss_text(l.kind, &name(&l.part), &other));
                    }
                }
            }
            ServerMessage::Colonies { colonies, reason } => {
                let founding = self.colony_founding.take();
                match (reason, founding) {
                    (Some(why), _) => hud::push(&self.doc, &format!("Colony: {why}"), "warning"),
                    (None, Some(name)) if colonies.iter().any(|c| c.name == name) => {
                        hud::push(
                            &self.doc,
                            &format!("{name} founded: its launch pad is in the VAB's launch sites"),
                            "passive",
                        );
                    }
                    _ if self.colonies_known => {
                        // another player's new colony
                        for c in colonies
                            .iter()
                            .filter(|c| !self.colonies.iter().any(|o| o.id == c.id))
                        {
                            hud::push(
                                &self.doc,
                                &format!("{} founded {} on the {}", c.owner_name, c.name, c.body),
                                "passive",
                            );
                        }
                    }
                    _ => {}
                }
                self.colonies_known = true;
                self.colonies = colonies;
                self.build_colony_labels();
                if self.tracking_open && self.ts_colonies {
                    self.render_tracking();
                }
            }
            ServerMessage::Routes {
                depots,
                recordings,
                routes,
                reason,
            } => {
                if let Some(why) = reason {
                    hud::push(&self.doc, &format!("Routes: {why}"), "warning");
                }
                if self.routes_known {
                    // a run of a route came home, delivered, or was lost since the last answer
                    for r in &routes {
                        let before = self
                            .routes
                            .iter()
                            .find(|o| o.id == r.id)
                            .map_or(0, |o| o.runs.len());
                        if r.runs.len() > before {
                            if let Some((text, tier)) = routes_ui::run_toast(r) {
                                hud::push(&self.doc, &text, tier);
                            }
                        }
                    }
                }
                self.routes_known = true;
                self.routes = routes;
                self.route_recordings = recordings;
                self.depots = depots;
                if self.tracking_open {
                    self.render_tracking();
                }
            }
            ServerMessage::AgencyNews { by, event } => {
                let tech = |id: &str| {
                    let key = self
                        .tech
                        .iter()
                        .find(|n| n.id == id)
                        .map(|n| n.name_key.clone())
                        .unwrap_or_else(|| id.to_string());
                    rnd::text(&self.loc, &key).into_owned()
                };
                let mission = |id: &str| {
                    let key = self
                        .science
                        .as_ref()
                        .and_then(|sp| sp.missions.iter().find(|m| m.id == id))
                        .map(|m| m.name_key.clone())
                        .unwrap_or_else(|| format!("Missions/{id}/Name"));
                    rnd::text(&self.loc, &key).into_owned()
                };
                let (text, tier) = agency_news_text(by.as_deref(), &event, tech, mission);
                hud::push(&self.doc, &text, tier);
                if matches!(
                    event,
                    ose_net::AgencyEvent::TechResearched { .. }
                        | ose_net::AgencyEvent::MissionCompleted { .. }
                ) {
                    self.audio.play("rd_research");
                }
            }
            ServerMessage::CrewAck {
                vessel,
                accepted,
                reason,
                new_vessel,
            } => {
                if !accepted {
                    set_text(
                        &self.doc,
                        "fh-note",
                        &reason.unwrap_or_else(|| "refused".into()),
                    );
                } else {
                    match (self.crew_pending.take(), new_vessel) {
                        // Out of the hatch: fly the Kerbal.
                        (Some("fh-eva"), Some(nv)) => {
                            set_text(&self.doc, "fh-note", "");
                            self.audio.play("eva_exit");
                            self.start_flight(nv, None);
                            #[cfg(target_arch = "wasm32")]
                            {
                                self.flight3d.distance = 6.0;
                            }
                        }
                        (Some("fh-flag"), _) => {
                            set_text(&self.doc, "fh-note", "flag planted");
                            self.audio.play("flag_plant");
                        }
                        (Some("fh-takeflag"), _) => {
                            set_text(&self.doc, "fh-note", "flag taken down");
                        }
                        // Boarded: fly the craft the Kerbal climbed into.
                        (Some("fh-board"), _) if self.flying == Some(vessel) => {
                            self.audio.play("eva_enter");
                            if let Some(target) = self.board_target.take() {
                                let craft = stored(&self.craft_link_key(target))
                                    .and_then(|s| s.parse::<u64>().ok());
                                self.start_flight(target, craft);
                                #[cfg(target_arch = "wasm32")]
                                {
                                    self.flight3d.distance = 35.0;
                                }
                                set_text(&self.doc, "fh-note", "boarded");
                            }
                        }
                        _ => {}
                    }
                }
            }
            ServerMessage::Docked { vessel, absorbed } => {
                let guided_delivery = self.rendezvous.enabled
                    && [Some(vessel), Some(absorbed)].contains(&self.rendezvous.destination)
                    && [Some(vessel), Some(absorbed)].contains(&self.flying);
                if self.rendezvous.destination == Some(absorbed) {
                    self.rendezvous.destination = Some(vessel);
                    self.target = Some(ose_net::TargetId::Vessel(vessel));
                    self.rendezvous.route = None;
                    self.rendezvous.signature = None;
                }
                if self.flying == Some(absorbed) {
                    let craft =
                        stored(&self.craft_link_key(vessel)).and_then(|s| s.parse::<u64>().ok());
                    self.start_flight(vessel, craft);
                }
                if self.flying == Some(vessel) {
                    set_text(&self.doc, "fh-note", "docked");
                    self.audio.play("decouple");
                }
                if guided_delivery {
                    self.rendezvous.enabled = false;
                    self.rendezvous.hold = false;
                    self.rendezvous.invalidate();
                    self.rendezvous.phase = rendezvous::Phase::Complete;
                    self.rendezvous.note =
                        "Delivery attached. Station identity and unused ports are retained.".into();
                    self.sas_hold();
                    hud::push(&self.doc, "Module attached to station", "triumph");
                }
            }
            ServerMessage::Undocked {
                new_vessel, reason, ..
            } => {
                let msg = match (new_vessel, reason) {
                    (Some(_), _) => "undocked".to_string(),
                    (None, r) => r.unwrap_or_else(|| "could not undock".into()),
                };
                set_text(&self.doc, "fh-note", &msg);
                if new_vessel.is_some() {
                    self.audio.play("decouple");
                }
            }
            ServerMessage::MissionAck {
                accepted,
                reason,
                science,
                ..
            } => {
                let msg = match (accepted, reason) {
                    (true, _) if science > 0.0 => format!("Turned in: {science:.0} science"),
                    (true, _) => "Mission accepted".to_string(),
                    (false, r) => r.unwrap_or_else(|| "refused".into()),
                };
                if accepted {
                    self.audio.play("rd_research");
                }
                // The ScienceState that follows re-renders the log; keep the note across it.
                self.mc_note = msg.clone();
                set_text(&self.doc, "mc-note", &msg);
            }
            ServerMessage::ScienceReports {
                vessel,
                new,
                skipped,
                carried,
                reason,
                running,
                ..
            } => {
                if self.flying != Some(vessel) {
                    return;
                }
                self.running = running;
                self.running_since_ms = now_ms();
                self.carried = carried.clone();
                self.render_inventory();
                let msg = match reason {
                    Some(r) => r,
                    None => format!(
                        "{} new report{}, {} carried{}",
                        new.len(),
                        if new.len() == 1 { "" } else { "s" },
                        carried.len(),
                        if skipped.is_empty() {
                            String::new()
                        } else {
                            format!(", {} experiments could not run here", skipped.len())
                        }
                    ),
                };
                set_text(&self.doc, "fh-note", &msg);
                // Each experiment that could not start says why (no crew in its part, already stored...).
                for s in skipped.iter().take(3) {
                    hud::push(
                        &self.doc,
                        &format!("{}: {}", experiment_name(&s.experiment), s.reason),
                        "alert",
                    );
                }
            }
            ServerMessage::ExperimentFinished {
                vessel,
                part,
                experiment,
                reports,
                interrupted,
                ..
            } => {
                if self.flying != Some(vessel) {
                    return;
                }
                self.running
                    .retain(|r| !(r.part == part && r.experiment == experiment));
                self.carried.extend(reports.iter().cloned());
                self.render_inventory();
                let name = experiment_name(&experiment);
                let msg = if interrupted {
                    format!("{name} stopped: the vessel left the situation it started in")
                } else {
                    format!(
                        "{name} finished: {} new report{}",
                        reports.len(),
                        if reports.len() == 1 { "" } else { "s" }
                    )
                };
                set_text(&self.doc, "fh-note", &msg);
                // KSP2's experiment alerts (`PartComponentModule_ScienceExperiment.ManageNotifications`)
                hud::push(
                    &self.doc,
                    if interrupted {
                        "Experiment Interrupted: Left valid region"
                    } else {
                        "Experiment Completed: Experiment finished successfully"
                    },
                    if interrupted { "alert" } else { "passive" },
                );
                self.audio.play(if interrupted {
                    "ui_esc_open"
                } else {
                    "rd_research"
                });
            }
            ServerMessage::ScienceSubmitted {
                reports,
                earned,
                recovered,
                reason,
                ..
            } => {
                // Transmission takes time (protocol 47): the answer to Transmit has no reports, each report
                // follows as it arrives; the readout shows the progress meanwhile.
                if reason.is_none() && reports.is_empty() && !recovered {
                    set_text(&self.doc, "fh-note", "");
                    return;
                }
                let refused = reason.clone();
                let msg = match reason {
                    Some(r) => r,
                    None => format!(
                        "{} {} report{} for {:.0} science",
                        if recovered {
                            "recovered"
                        } else {
                            "transmitted"
                        },
                        reports.len(),
                        if reports.len() == 1 { "" } else { "s" },
                        earned
                    ),
                };
                set_text(&self.doc, "fh-note", &msg);
                // KSP2's Research Report Submitted alert (`ScienceManager.TrySubmitCompletedResearchReport`),
                // one for each report scored
                if refused.is_none() {
                    for r in reports.iter().take(4) {
                        hud::push(&self.doc, &hud::report_submitted_text(r.value), "passive");
                    }
                }
                self.carried
                    .retain(|c| !reports.iter().any(|r| r.key == c.key));
                self.render_inventory();
                if recovered {
                    self.show_flight_report(hud::FlightOutcome::Recovered, Some(earned), None);
                    self.tracking_open = false;
                    self.end_flight();
                    self.open_ksc();
                }
            }
            ServerMessage::BodyRotation { bodies } => {
                self.body_spins = bodies;
                self.apply_spins();
            }
            ServerMessage::BodyCatalog { bodies } => {
                let mut scene = Scene::new(bodies);
                scene.legacy = self.legacy_netcode;
                self.build_labels(&scene);
                let focus = scene
                    .index_of("Kerbin")
                    .or_else(|| scene.root())
                    .unwrap_or(0);
                // Frame the whole system first so the player sees everything, centred on the star.
                let root = scene.root().unwrap_or(focus);
                self.scene = Some(scene);
                self.apply_spins();
                self.set_focus(root);
            }
            ServerMessage::TimeState {
                tick,
                warp,
                warp_limited_by,
            } => {
                let now = now_ms();
                let before = self.time.ut_at(now);
                let warp_before = self.time.warp;
                self.time.update(tick.seconds(), warp, now);
                self.warp_limit_notes(warp_before, warp, warp_limited_by.is_some());
                let step_ms = (self.time.ut_at(now) - before) * 1000.0 / warp.max(1) as f64;
                self.net
                    .clock(now, tick.seconds(), warp, step_ms, self.time.pending_ms());
                if warp_limited_by != self.warp_holder {
                    self.warp_holder = warp_limited_by;
                    self.update_warp_holder();
                }
            }
            ServerMessage::PlayerTimes {
                players,
                syncing_to,
            } => {
                self.player_times = players;
                self.syncing_to = syncing_to;
                self.update_warp_holder();
                self.render_players();
            }
            ServerMessage::Snapshot { bodies, .. } => {
                if let Some(scene) = &mut self.scene {
                    scene.snapshot = bodies;
                }
            }
            ServerMessage::Vessels { vessels, tick } => {
                self.state_timings.record(now_ms());
                self.diagnostics.state(now_ms(), !self.doc.hidden());
                self.rendezvous.snapshot_ms = now_ms();
                if let (Some(own), Some(old)) = (self.flying, self.rendezvous.destination) {
                    if !vessels.iter().any(|v| v.id == old) {
                        let remapped = vessels
                            .iter()
                            .find(|v| v.id == own)
                            .and_then(|v| v.target.as_ref())
                            .map(|t| t.target);
                        if let Some(ose_net::TargetId::Vessel(new)) = remapped {
                            if new != own && vessels.iter().any(|v| v.id == new) {
                                self.rdv_release();
                                self.rendezvous.invalidate();
                                self.rendezvous.destination = Some(new);
                                self.rendezvous.phase = rendezvous::Phase::Unavailable;
                                self.rendezvous.note = "Destination joined another vessel. Confirm its port and replan.".into();
                                self.target = Some(ose_net::TargetId::Vessel(new));
                                self.rdv_save();
                            }
                        }
                    }
                }
                let ids: Vec<u64> = vessels.iter().map(|v| v.id).collect();
                let known: Vec<u64> = self.vessel_els.iter().map(|(id, _)| *id).collect();
                let changed = ids != known;
                if changed {
                    self.build_vessel_labels(&vessels);
                }
                let mine = vessels
                    .iter()
                    .find(|v| v.owner.is_some() && v.owner == self.player_id)
                    .map(|v| (v.id, v.reference_body as usize));
                if let Some(scene) = &mut self.scene {
                    let now = now_ms();
                    let display_ut = self.time.ut_at(now);
                    scene.update_vessels(vessels, tick.seconds(), now, self.time.warp, display_ut);
                }
                // Follow the player's own vessel the first time it appears.
                if changed && self.follow.is_none() {
                    if let Some((id, rb)) = mine {
                        self.follow_vessel(id, rb);
                    }
                }
            }
            ServerMessage::Trajectory {
                vessel, patches, ..
            } => {
                if let Some(scene) = &mut self.scene {
                    scene.update_trajectory(vessel, patches);
                }
            }
            ServerMessage::BurnState {
                vessel,
                scheduled,
                reason,
            } => {
                if self.node.map(|n| n.vessel) == Some(vessel) {
                    let text = match (scheduled, reason) {
                        (true, _) => String::new(),
                        (false, Some(r)) => r,
                        (false, None) => "no burn scheduled".into(),
                    };
                    set_text(&self.doc, "node-reason", &text);
                }
            }
            ServerMessage::Pong { .. } => {}
            ServerMessage::StageReport {
                stages,
                delta_v_vacuum_mps,
                com_m,
                cot_m,
                thrust_dir,
                col_m,
            } => {
                // Zero without wings.
                self.vab_col = (col_m.length() > 1e-9).then_some(col_m);
                self.vab_stages_readout = stages;
                // The server sends zeros for all three when the craft has no engines.
                self.vab_com =
                    (com_m.length() > 1e-9 || thrust_dir.length() > 0.5).then_some(com_m);
                self.vab_cot = (thrust_dir.length() > 0.5).then_some((cot_m, thrust_dir));
                set_text(
                    &self.doc,
                    "vab-dv",
                    // `+ 0.0` turns -0 into 0, which `{:.0}` would print as "-0".
                    &format!("\u{394}v {:.0} m/s", delta_v_vacuum_mps.max(0.0) + 0.0),
                );
                if self.vab_active() {
                    self.render_vab_view();
                }
                self.render_trip();
            }
            ServerMessage::VesselCraft { vessel, craft } => {
                let rev = self.vessel_craft_asked.get(&vessel).copied().unwrap_or(0);
                // The library document the flown vessel was launched from may have been edited and saved
                // again since: when it lacks parts the vessel has, draw the vessel's own craft instead.
                if let (Some(c), true) = (&craft, self.flying == Some(vessel)) {
                    if !scene::craft_covers(self.flight_craft.as_ref(), c) {
                        self.flight_craft =
                            Some(ose_data::craft::level_layout(c).unwrap_or_else(|| c.clone()));
                        self.flight_craft_id = None;
                    }
                }
                self.vessel_crafts.insert(vessel, (rev, craft));
            }
            ServerMessage::KerbalRoster { kerbals } => {
                self.roster = kerbals;
                if self.screen_open("training") {
                    self.render_training();
                }
                if self.screen_open("launchpad") {
                    self.render_launchpad_info();
                }
            }
            ServerMessage::LaunchSiteCleared {
                site,
                cleared: _,
                reason,
            } => match reason {
                None => {
                    // the next snapshot lists the site free; until then it is free here too
                    if let Some(s) = self.launch_sites.iter_mut().find(|s| s.id == site) {
                        s.occupied_by = None;
                        s.occupant = None;
                        s.occupant_name = None;
                    }
                    self.render_launch_sites();
                    if let Some(id) = self.launch_after_clear.take() {
                        self.launch_craft(id);
                    }
                }
                Some(why) => {
                    self.launch_after_clear = None;
                    set_text(&self.doc, "menu-note", &format!("launch refused: {why}"));
                    if self.vab_active() {
                        set_text(&self.doc, "vab-report", &format!("launch refused: {why}"));
                    }
                }
            },
            ServerMessage::LaunchSites { sites } => {
                if self.launch_sites == sites {
                    return;
                }
                self.launch_sites = sites;
                if self
                    .launch_site
                    .as_ref()
                    .is_some_and(|s| !self.launch_sites.iter().any(|l| &l.id == s))
                {
                    self.launch_site = None;
                }
                self.render_launch_sites();
            }
            ServerMessage::SaveAck {
                action,
                accepted,
                reason,
                craft,
            } => {
                let what = match action {
                    ose_net::SaveAction::QuickSave => "Quicksave",
                    ose_net::SaveAction::QuickLoad => "Quickload",
                    ose_net::SaveAction::RevertToLaunch => "Revert to launch",
                    ose_net::SaveAction::RevertToEditor => "Revert to the VAB",
                };
                if accepted {
                    if matches!(
                        action,
                        ose_net::SaveAction::QuickLoad | ose_net::SaveAction::RevertToEditor
                    ) {
                        self.revert_vessel = None;
                    }
                    if action != ose_net::SaveAction::QuickSave {
                        self.request_science_inventory();
                        // a new start for the flight: the loss report and its records go
                        if let Some(e) = self.doc.get_element_by_id("flight-report") {
                            e.class_list().remove_1("open").ok();
                        }
                        self.flight_records.replace(None);
                        self.flight_watch.replace(None);
                        self.crash_report_due.set(None);
                        if let Some(scene) = &mut self.scene {
                            scene.reset_attitudes();
                        }
                        // The restored craft holds what it held then (on the pad, upright): drop this
                        // flight's hold and throttle and take the restored ones, or the next controls sent
                        // would steer the craft back toward where the flight before pointed.
                        self.attitude = ose_net::AttitudeMode::Up;
                        self.throttle = 0.0;
                        self.adopt_hold_after_ms = None;
                        self.adopt_attitude = true;
                        self.adopt_after_ms = now_ms() + 300.0;
                    }
                    hud::push(&self.doc, &format!("{what} done"), "triumph");
                    if let (ose_net::SaveAction::RevertToEditor, Some(c)) = (action, craft) {
                        self.end_flight();
                        self.vab_history.record(&self.editor);
                        self.editor = vab::Editor::from_craft(c);
                        let cat = std::mem::take(&mut self.catalog);
                        self.editor.rebuild_stages(&cat);
                        self.catalog = cat;
                        self.paused_from.set(None);
                        self.open_vab(None);
                        self.reset_camera();
                    } else if let (ose_net::SaveAction::RevertToLaunch, None, Some(v)) =
                        (action, self.flying, self.revert_vessel)
                    {
                        // reverted from the loss report after the wreck was gone (back at the KSC): fly the
                        // craft back on the pad
                        self.paused_from.set(None);
                        self.fly_vessel_on_site(v);
                        self.reset_camera();
                    } else if action != ose_net::SaveAction::QuickSave && self.flying.is_some() {
                        // Back on the pad (or at the loaded moment): the Game Menu closes and the flight
                        // camera starts over, out of the map.
                        self.paused_from.set(None);
                        if self.screen_open("paused") {
                            self.show_menu(false);
                        }
                        self.map_mode = false;
                        self.reset_camera();
                    }
                } else {
                    let why = reason.unwrap_or_else(|| "refused".into());
                    hud::push(&self.doc, &format!("{what}: {why}"), "alert");
                }
            }
            // Messages for features this client does not draw yet are ignored.
            #[allow(unreachable_patterns)]
            _ => {}
        }
    }

    fn build_labels(&mut self, scene: &Scene) {
        self.labels.set_inner_html("");
        self.label_els.clear();
        for (i, b) in scene.bodies.iter().enumerate() {
            let el: HtmlElement = match self
                .doc
                .create_element("div")
                .ok()
                .and_then(|e| e.dyn_into().ok())
            {
                Some(e) => e,
                None => continue,
            };
            let class = if b.is_star {
                format!("{BODY_LABEL_CLASS} star")
            } else {
                BODY_LABEL_CLASS.to_string()
            };
            el.set_class_name(&class);
            el.set_attribute("data-ose", "body").ok();
            el.set_attribute("data-ose-id", &b.id).ok();
            el.set_attribute("data-ose-index", &i.to_string()).ok();
            el.set_text_content(Some(&b.id));
            self.labels.append_child(&el).ok();
            self.label_els.push(el);
        }
        // the markers went with the labels
        self.build_colony_labels();
    }

    fn build_vessel_labels(&mut self, vessels: &[ose_net::VesselState]) {
        for (_, el) in self.vessel_els.drain(..) {
            el.remove();
        }
        for v in vessels {
            let Some(el) = self
                .doc
                .create_element("div")
                .ok()
                .and_then(|e| e.dyn_into::<HtmlElement>().ok())
            else {
                continue;
            };
            let mine = v.owner.is_some() && v.owner == self.player_id;
            // The original's map markers: a Kerbal on EVA, a flag, debris, or a vessel.
            let kind = if v.is_eva() {
                " eva"
            } else if v.name.ends_with(" flag") {
                " flag"
            } else if v.name.ends_with(" debris") {
                " debris"
            } else {
                ""
            };
            el.set_class_name(&format!(
                "vessel{}{kind}{}",
                if mine { " mine" } else { "" },
                if Some(v.id) == self.flying {
                    " flown"
                } else {
                    ""
                }
            ));
            if Some(ose_net::TargetId::Vessel(v.id)) == self.target {
                el.class_list().add_1("target").ok();
            }
            el.set_attribute("data-ose", "vessel").ok();
            el.set_attribute("data-ose-id", &v.id.to_string()).ok();
            el.set_attribute("data-ose-vessel", &v.id.to_string()).ok();
            el.set_text_content(Some(&v.name));
            // Multiplayer: another player's vessel takes their colour, and says whose it is on hover.
            let owner = v.owner.and_then(|o| {
                self.campaign
                    .as_ref()
                    .and_then(|(_, m)| m.iter().find(|m| m.player_id == o))
            });
            if let (Some(m), false) = (owner, mine) {
                let [r, g, b] = hud::player_rgb(m);
                el.style()
                    .set_property("--owner", &format!("#{r:02x}{g:02x}{b:02x}"))
                    .ok();
                el.class_list().add_1("other").ok();
            }
            // Hover: whose it is and its orbit, as the original's map tooltip.
            let orbit = self
                .scene
                .as_ref()
                .and_then(|sc| sc.bodies.get(v.reference_body as usize))
                .map(|b| {
                    let ut = self.time.ut_at(now_ms());
                    let (ap, pe) = hud::apsides(&v.orbit, b.radius_m, b.mu, ut);
                    format!(
                        "{} \u{b7} Ap {} \u{b7} Pe {}",
                        b.id,
                        ap.map(|a| hud::fmt_dist(a.0))
                            .unwrap_or_else(|| "escape".into()),
                        hud::fmt_dist(pe.0)
                    )
                });
            let who = match (owner, mine) {
                (_, true) => "yours".to_string(),
                (Some(m), _) => m.display_name.clone(),
                _ => String::new(),
            };
            el.set_attribute(
                "title",
                &[v.name.clone(), who, orbit.unwrap_or_default()]
                    .iter()
                    .filter(|t| !t.is_empty())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .ok();
            self.labels.append_child(&el).ok();
            self.vessel_els.push((v.id, el));
        }
    }

    /// The colonies' map markers (`ICO-Map-KSC` in the colony's owner's colour): the name shows on hover with
    /// whose it is and how many live there, as a vessel's does.
    fn build_colony_labels(&mut self) {
        for (_, el) in self.colony_els.drain(..) {
            el.remove();
        }
        for c in &self.colonies {
            let Some(el) = self
                .doc
                .create_element("div")
                .ok()
                .and_then(|e| e.dyn_into::<HtmlElement>().ok())
            else {
                continue;
            };
            let mine = Some(c.owner) == self.player_id;
            el.set_class_name(if mine { "colony mine" } else { "colony" });
            let owner = self
                .campaign
                .as_ref()
                .and_then(|(_, m)| m.iter().find(|m| m.player_id == c.owner));
            if let (Some(m), false) = (owner, mine) {
                let [r, g, b] = hud::player_rgb(m);
                el.style()
                    .set_property("--owner", &format!("#{r:02x}{g:02x}{b:02x}"))
                    .ok();
                el.class_list().add_1("other").ok();
            }
            el.set_attribute("data-ose", "colony").ok();
            el.set_attribute("data-ose-colony", &c.id.to_string()).ok();
            el.set_text_content(Some(&c.name));
            el.set_attribute("title", &colonies_ui::map_tooltip(c, mine))
                .ok();
            self.labels.append_child(&el).ok();
            self.colony_els.push((c.id, el));
        }
    }

    /// Local storage key for the craft a vessel was launched from: vessel ids restart in every campaign.
    /// Keep the workspace's loose assemblies in the craft (`Craft::loose`, protocol 41: saved and loaded with
    /// it, shared with the campaign, left behind by a launch), each with its parts where it stands.
    fn save_loose(&mut self) {
        #[cfg(target_arch = "wasm32")]
        {
            let mut loose = Vec::new();
            for (parts, at) in &self.vab3d.loose {
                let Some(first) = parts.first() else { continue };
                let c = self.vab3d.world_to_craft(*at);
                let shift = c - first.local_position;
                let mut parts = parts.clone();
                for p in &mut parts {
                    p.local_position = p.local_position + shift;
                }
                loose.push(ose_data::craft::Craft {
                    colors: None,
                    name: String::new(),
                    description: String::new(),
                    parts,
                    stages: Vec::new(),
                    loose: Vec::new(),
                });
            }
            self.editor.craft.loose = loose;
        }
    }

    /// Bring back the loose assemblies kept in the craft.
    fn load_loose(&mut self) {
        #[cfg(target_arch = "wasm32")]
        {
            self.vab3d.loose = self
                .editor
                .craft
                .loose
                .iter()
                .filter_map(|c| {
                    let first = c.parts.first()?;
                    Some((
                        c.parts.clone(),
                        self.vab3d.craft_to_world(first.local_position),
                    ))
                })
                .collect();
            self.loose_stamps = vec![0; self.vab3d.loose.len()];
        }
    }

    fn craft_link_key(&self, vessel: u64) -> String {
        format!("ose.flight.{}.{vessel}", self.campaign_id)
    }

    fn apply_spins(&mut self) {
        let omega: Vec<f64> = self
            .body_spins
            .iter()
            .map(|b| {
                if b.rotation_period_s > 0.0 {
                    std::f64::consts::TAU / b.rotation_period_s
                } else {
                    0.0
                }
            })
            .collect();
        if let Some(scene) = &mut self.scene {
            scene.spin_omega = omega;
        }
    }

    /// Leave the campaign for the main menu: the server keeps it on the list to resume (protocol 22).
    fn leave_session(&mut self) {
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::LeaveSession);
        }
        self.end_flight();
        self.revert_vessel = None;
        self.in_session = false;
        self.requested_warp = 1;
        self.tracking_open = false;
        self.campaign = None;
        self.science = None;
        self.lp_selected = None;
        self.last_stage = None;
        self.last_situation = None;
        if let Some(scene) = &mut self.scene {
            scene.vessels.clear();
            scene.trajectories.clear();
            scene.reset_attitudes();
        }
        let vessels: Vec<ose_net::VesselState> = Vec::new();
        self.build_vessel_labels(&vessels);
        set_text(&self.doc, "campaign", "");
        set_text(&self.doc, "menu-note", "");
        if let Some(m) = self.doc.get_element_by_id("menu") {
            m.class_list().remove_1("hidden").ok();
        }
        self.menu_screen("sessions");
    }

    /// Centre the camera on a vessel: focus its reference body (so orbits draw around it) and follow.
    /// `]` / `[` in flight: take control of the next or previous of your vessels within 2.5 km (the
    /// original's FocusNext/FocusPrev over the vessels loaded around you: stages dropped, Kerbals on EVA).
    fn switch_vessel(&mut self, back: bool) {
        let Some(cur) = self.flying else { return };
        let Some(scene) = &self.scene else { return };
        let ut = self.time.ut_at(now_ms());
        let Some(here) = scene.vessel(cur).map(|v| scene.vessel_position(v, ut)) else {
            return;
        };
        let mut ids: Vec<u64> = scene
            .vessels
            .iter()
            .filter(|v| self.can_fly(v) && v.flight.is_some())
            .filter(|v| (scene.vessel_position(v, ut) - here).length() < 2500.0)
            .map(|v| v.id)
            .collect();
        ids.sort();
        if ids.len() < 2 {
            hud::push(&self.doc, "No other vessel of yours nearby", "passive");
            return;
        }
        let i = ids.iter().position(|id| *id == cur).unwrap_or(0);
        let n = ids.len();
        let next = ids[if back { (i + n - 1) % n } else { (i + 1) % n }];
        let craft = stored(&self.craft_link_key(next)).and_then(|c| c.parse::<u64>().ok());
        self.start_flight(next, craft);
        if let Some(v) = self.scene.as_ref().and_then(|s| s.vessel(next)) {
            hud::push(&self.doc, &format!("Switched to {}", v.name), "passive");
        }
    }

    /// Double click on the map or in the station: take control of that vessel when it is yours.
    /// Whether this player may fly `v`: their own, or any agency vessel in a co-op campaign.
    fn can_fly(&self, v: &ose_net::VesselState) -> bool {
        v.owner.is_some() && (v.owner == self.player_id || self.shared_control)
    }

    fn control_vessel(&mut self, id: u64) {
        let Some(v) = self.scene.as_ref().and_then(|s| s.vessel(id)) else {
            return;
        };
        if !self.can_fly(v) {
            hud::push(&self.doc, "Not your vessel", "passive");
            return;
        }
        if self.flying == Some(id) {
            return;
        }
        let name = v.name.clone();
        let map = self.map_mode;
        self.tracking_open = false;
        let craft = stored(&self.craft_link_key(id)).and_then(|c| c.parse::<u64>().ok());
        self.start_flight(id, craft);
        // Taken from the map, stay on it (the original keeps the map view open).
        self.map_mode = map;
        hud::push(&self.doc, &format!("Switched to {name}"), "passive");
    }

    /// `]` / `[` on the map: follow the next or previous vessel (yours first), as the original's FocusNext.
    fn cycle_vessel(&mut self, back: bool) {
        let Some(scene) = &self.scene else { return };
        let mut ids: Vec<(bool, u64, usize)> = scene
            .vessels
            .iter()
            .map(|v| {
                (
                    !(v.owner.is_some() && v.owner == self.player_id),
                    v.id,
                    v.reference_body as usize,
                )
            })
            .collect();
        if ids.is_empty() {
            return;
        }
        ids.sort();
        let n = ids.len();
        let i = self
            .follow
            .and_then(|f| ids.iter().position(|(_, id, _)| *id == f));
        let j = match (i, back) {
            (None, _) => 0,
            (Some(i), false) => (i + 1) % n,
            (Some(i), true) => (i + n - 1) % n,
        };
        let (_, id, body) = ids[j];
        self.follow_vessel(id, body);
    }

    fn follow_vessel(&mut self, id: u64, reference_body: usize) {
        self.follow = Some(id);
        self.camera.focus = reference_body;
        if let Some(scene) = &self.scene {
            if let Some(v) = scene.vessel(id) {
                let body = &scene.bodies[reference_body];
                let a = scene::orbit_from(body.mu, &v.orbit)
                    .apoapsis()
                    .abs()
                    .max(body.radius_m * 1.5);
                self.camera.frame(a * 1.3);
                self.orbit_dist_km = (a / 1000.0) * 2.5;
                self.focus_el
                    .set_text_content(Some(&format!("following: {}", v.name)));
            }
        }
    }

    /// M or the map button in flight: open the map on the vessel flown (as the original, which focuses the
    /// active vessel each time the map opens from flight), or go back to the flight view.
    fn toggle_flight_map(&mut self) {
        self.map_mode = !self.map_mode;
        if self.map_mode {
            self.frame_flight_map();
            self.ftue("FTUE_Map");
            self.lesson_event("MapViewEnteredMessage");
        }
    }

    /// Frame the flight map on the vessel flown and its predicted path (see `flight_map_view`); the
    /// whole focused system when no vessel is flown.
    fn frame_flight_map(&mut self) {
        let ut = self.time.ut_at(now_ms());
        let view = self.flying.and_then(|id| {
            let scene = self.scene.as_ref()?;
            let v = scene.vessel(id)?;
            let body = v.reference_body as usize;
            let b = scene.bodies.get(body)?;
            let r = scene.vessel_position(v, ut) - scene.position(body, ut);
            let (_, vel) = scene::orbit_from(b.mu, &v.orbit).state_at(ut);
            let path = flight_map_path(scene, v, body, ut);
            let aspect = self.camera.width / self.camera.height.max(1.0);
            Some((id, body, flight_map_view(b.radius_m, r, vel, &path, aspect)))
        });
        let Some((id, body, (dist_km, yaw, pitch))) = view else {
            self.frame_focus();
            return;
        };
        self.follow = Some(id);
        self.camera.focus = body;
        (self.orbit_dist_km, self.orbit_yaw, self.orbit_pitch) = (dist_km, yaw, pitch);
        // The 2D fallback: the same half height of view round the vessel.
        self.camera
            .frame(dist_km * 1000.0 * (MAP_FOV_DEG * 0.5).to_radians().tan());
    }

    /// Whether the 3D map camera is outside the focused body (with a margin for its clouds): rotating or
    /// zooming round a vessel close to the ground must not take the camera under the surface, as in the
    /// original, where the map camera never enters a planet.
    fn map_camera_clear(&self) -> bool {
        let Some(scene) = &self.scene else {
            return true;
        };
        let Some(body) = scene.bodies.get(self.camera.focus) else {
            return true;
        };
        let ut = self.time.ut_at(now_ms());
        let body_pos = scene.position(self.camera.focus, ut);
        let centre = self
            .follow
            .and_then(|id| scene.vessel(id))
            .map(|v| scene.vessel_position(v, ut))
            .unwrap_or(body_pos);
        // `frame_3d`'s Y-up direction back in Z up: (X, Y, Z) = (x, z, -y).
        let (yaw, pitch) = (self.orbit_yaw, self.orbit_pitch);
        let dir = ose_math::DVec3::new(
            pitch.cos() * yaw.sin(),
            -pitch.cos() * yaw.cos(),
            pitch.sin(),
        );
        let cam = centre + dir * (self.orbit_dist_km * 1000.0);
        (cam - body_pos).length() > body.radius_m * 1.01 + 5_000.0
    }

    /// The menu screen showing, if the menu is open.
    fn open_menu_screen(&self) -> Option<&'static str> {
        MENU_SCREENS.into_iter().find(|s| self.screen_open(s))
    }

    /// Leave the Game Menu for where it was opened: the KSC or the VAB behind the menu, or the flight, map or
    /// tracking station when the menu was over nothing (hiding it then showed the last orbital view instead).
    fn resume(&self) {
        match self.paused_from.take() {
            Some(screen) if self.in_session => self.menu_screen(screen),
            _ if self.in_session && self.flying.is_none() && !self.tracking_open => self.open_ksc(),
            _ => self.show_menu(false),
        }
    }

    fn show_menu(&self, open: bool) {
        if open {
            self.paused_from.set(
                self.open_menu_screen()
                    .filter(|s| !matches!(*s, "paused" | "login" | "name" | "sessions")),
            );
        }
        if let Some(m) = self.doc.get_element_by_id("menu") {
            if open {
                m.class_list().remove_1("hidden").ok();
            } else {
                m.class_list().add_1("hidden").ok();
            }
        }
        if open {
            self.menu_screen(if self.in_session {
                "paused"
            } else if self.player_id.is_some() {
                "sessions"
            } else if stored("ose.token").is_some() {
                "name"
            } else {
                "login"
            });
        }
    }

    /// Show one of the menu screens: "login", "name", "sessions" or "paused".
    fn menu_screen(&self, which: &str) {
        #[cfg(target_arch = "wasm32")]
        if matches!(which, "login" | "name" | "sessions")
            && !self.screen_open("login")
            && !self.screen_open("name")
            && !self.screen_open("sessions")
        {
            self.gpu_canvas
                .remove_attribute("data-ose-menu-progress")
                .ok();
            self.gpu_canvas
                .set_attribute(
                    "data-ose-menu-scene",
                    if self.gpu.is_some() {
                        "loading"
                    } else {
                        "static"
                    },
                )
                .ok();
        }
        for id in MENU_SCREENS {
            if let Some(el) = self.doc.get_element_by_id(&format!("screen-{id}")) {
                if id == which {
                    el.class_list().add_1("open").ok();
                } else {
                    el.class_list().remove_1("open").ok();
                }
            }
        }
        if let Some(card) = self.doc.get_element_by_id("menu-card") {
            if which == "vab" {
                card.class_list().add_1("vab").ok();
            } else {
                card.class_list().remove_1("vab").ok();
            }
            if matches!(which, "sessions" | "ksc" | "launchpad") {
                card.class_list().add_1("wide").ok();
            } else {
                card.class_list().remove_1("wide").ok();
            }
        }
    }

    /// Ask the server what can be joined and show the sessions screen.
    fn open_sessions_screen(&mut self) {
        if let Some(m) = self.doc.get_element_by_id("menu") {
            m.class_list().remove_1("hidden").ok();
        }
        self.menu_screen("sessions");
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::ListSessions);
        }
    }

    fn open_ksc(&self) {
        self.ftue("FTUE_New_Game");
        if let Some(m) = self.doc.get_element_by_id("menu") {
            m.class_list().remove_1("hidden").ok();
        }
        set_text(&self.doc, "menu-note", "");
        self.menu_screen("ksc");
    }

    // ---- Mission Control

    fn open_missions(&mut self) {
        self.ftue("FTUE_Mission_Control");
        if let Some(m) = self.doc.get_element_by_id("menu") {
            m.class_list().remove_1("hidden").ok();
        }
        set_text(&self.doc, "menu-note", "");
        if self.mc_selected.is_none() {
            self.mc_selected = self
                .missions
                .iter()
                .find(|m| m.primary == self.mc_primary)
                .map(|m| m.id.clone());
        }
        self.menu_screen("mission");
        self.render_missions();
    }

    fn render_missions(&self) {
        let sel = self.mc_selected.as_deref();
        let progress = self.science.as_ref().map(|s| s.missions.as_slice());
        if let Some(el) = self.doc.get_element_by_id("mc-list") {
            el.set_inner_html(&missions::render_list(
                &self.missions,
                &self.loc,
                self.mc_primary,
                sel,
                progress,
                self.mc_completed,
            ));
        }
        for (id, on) in [
            ("mc-tab-primary", self.mc_primary && !self.mc_completed),
            ("mc-tab-secondary", !self.mc_primary && !self.mc_completed),
            ("mc-tab-completed", self.mc_completed),
        ] {
            if let Some(el) = self.doc.get_element_by_id(id) {
                el.class_list().toggle_with_force("on", on).ok();
            }
        }
        if let (Some(el), Some(m)) = (
            self.doc.get_element_by_id("mc-briefing"),
            sel.and_then(|id| self.missions.iter().find(|m| m.id == id)),
        ) {
            let info = progress.and_then(|p| p.iter().find(|i| i.id == m.id));
            el.set_inner_html(&missions::render_briefing(
                m,
                &self.loc,
                info,
                &self.untracked_missions,
            ));
            set_text(&self.doc, "mc-note", &self.mc_note);
        }
    }

    // ---- Research and Development

    fn open_rnd(&mut self) {
        self.ftue("FTUE_RND");
        if let Some(m) = self.doc.get_element_by_id("menu") {
            m.class_list().remove_1("hidden").ok();
        }
        set_text(&self.doc, "menu-note", "");
        if self.rd_selected.is_none() {
            self.rd_selected = self
                .tech
                .iter()
                .find(|n| n.requires.is_empty())
                .map(|n| n.id.clone());
        }
        self.menu_screen("rnd");
        self.render_rnd();
        if let Ok(Some(el)) = self.doc.query_selector("#rd-tree .rd-node.selected") {
            el.scroll_into_view_with_bool(false);
        }
    }

    fn render_rnd(&self) {
        if let Some(b) = self.doc.get_element_by_id("rnd-archive") {
            b.class_list().toggle_with_force("on", self.rd_archive).ok();
        }
        if self.rd_archive {
            if let Some(el) = self.doc.get_element_by_id("rd-info") {
                let loc = &self.loc;
                let name = |id: &str| {
                    let exp = id.trim_start_matches("Experiment_");
                    loc.get(&format!("Science/Experiments/{exp}"))
                        .cloned()
                        .unwrap_or_else(|| experiment_name(id))
                };
                let reports = self
                    .science
                    .as_ref()
                    .map(|s| s.reports.as_slice())
                    .unwrap_or(&[]);
                el.set_inner_html(&hud::archive_html(reports, &name));
            }
        }
        let sel = self.rd_selected.as_deref().filter(|_| !self.rd_archive);
        if let Some(el) = self.doc.get_element_by_id("rd-tree") {
            el.set_inner_html(&rnd::render_tree(
                &self.tech,
                &self.loc,
                &self.researched,
                sel,
            ));
        }
        if let (Some(el), Some(node)) = (
            self.doc.get_element_by_id("rd-info"),
            sel.and_then(|id| self.tech.iter().find(|n| n.id == id)),
        ) {
            let title = |pid: &str| {
                self.catalog
                    .get(pid)
                    .map(|p| p.display_title().to_string())
                    .unwrap_or_else(|| pid.to_string())
            };
            let free = self
                .science
                .as_ref()
                .filter(|s| s.tech_tree)
                .map(|s| s.capacity.saturating_sub(s.allocated));
            el.set_inner_html(&rnd::render_info(
                node,
                &self.loc,
                &self.researched,
                &title,
                free,
            ));
        }
        let total: f64 = self
            .tech
            .iter()
            .filter(|n| self.researched.contains(&n.id))
            .map(|n| n.required_science)
            .sum();
        let points = match &self.science {
            Some(s) if !s.tech_tree => " \u{b7} sandbox: everything is unlocked".to_string(),
            Some(s) => format!(
                " \u{b7} {} science points free of {} \u{b7} {} reports submitted",
                s.capacity.saturating_sub(s.allocated),
                s.capacity,
                s.submitted
            ),
            None => String::new(),
        };
        set_text(
            &self.doc,
            "rd-summary",
            &format!(
                "{} of {} technologies researched \u{b7} {:.0} science spent{points}",
                self.researched.len(),
                self.tech.len(),
                total
            ),
        );
    }

    // ---- Vehicle Assembly Building

    /// Open the editor, empty or on a library craft (its document is fetched if not cached).
    fn open_vab(&mut self, craft_id: Option<u64>) {
        self.ftue("FTUE_VAB");
        if let Some(m) = self.doc.get_element_by_id("menu") {
            m.class_list().remove_1("hidden").ok();
        }
        self.menu_screen("vab");
        self.launch_after_save = false;
        match craft_id {
            Some(id) => {
                self.vab_craft_id = Some(id);
                if let Some(c) = self.craft_docs.get(&id) {
                    self.editor = vab::Editor::from_craft(c.clone());
                    let cat = std::mem::take(&mut self.catalog);
                    self.editor.rebuild_stages(&cat);
                    self.catalog = cat;
                } else if let Some(ws) = &self.ws {
                    send(ws, &ClientMessage::GetCraft { id });
                }
            }
            None => {
                if self.editor.is_empty() {
                    self.vab_craft_id = None;
                }
            }
        }
        set_text(&self.doc, "vab-report", "");
        // Each visit starts from the original's camera reset.
        #[cfg(target_arch = "wasm32")]
        {
            let plane = self.editor.is_plane();
            self.vab3d.reset_view(plane);
        }
        self.load_loose();
        self.render_vab_picker();
        self.render_vab();
    }

    fn render_vab_picker(&self) {
        let Some(cats) = self.doc.get_element_by_id("vab-cats") else {
            return;
        };
        let mut html = String::new();
        // Favourites first, as the original's picker has them (middle click a part to add it).
        let mut all = vec!["Favorites".to_string()];
        all.extend(vab::categories(&self.catalog));
        for c in all {
            let on = if c == self.vab_category { " on" } else { "" };
            // The original's category icons (PartCategories-ICO-*), the name on hover.
            let icon = match c.as_str() {
                "FuelTank" => "Fuel",
                "Structural" => "Structure",
                other => other,
            };
            html.push_str(&format!(
                "<button class=\"{on}\" data-ose-category=\"{c}\" title=\"{c}\"><i style=\"--ico:url(assets/ui/hud/PartCategories-ICO-{icon}.png)\"></i><span>{c}</span></button>",
                on = on.trim(),
                c = esc(&c),
                icon = esc(icon),
            ));
        }
        set_html_changed(&cats, &html);
        let Some(list) = self.doc.get_element_by_id("vab-parts") else {
            return;
        };
        let query = input_string(&self.doc, "vab-search")
            .unwrap_or_default()
            .to_lowercase();
        let locked = self.locked_parts();
        let parts: Vec<&vab::PartSpec> = self
            .catalog
            .values()
            .filter(|p| {
                if query.is_empty() {
                    if self.vab_category == "Favorites" {
                        self.vab_favs.contains(&p.id)
                    } else {
                        p.category == self.vab_category
                    }
                } else {
                    p.display_title().to_lowercase().contains(&query)
                        || p.id.to_lowercase().contains(&query)
                }
            })
            .filter(|p| self.vab_size.as_ref().is_none_or(|s| &p.size_category == s))
            // As the original, a campaign's VAB offers only the parts it has researched.
            .filter(|p| !locked.contains(&p.id))
            .collect();
        if let Some(chips) = self.doc.get_element_by_id("vab-sizes") {
            let mut h = String::new();
            for s in ["All", "XS", "S", "M", "L", "XL"] {
                let on = match &self.vab_size {
                    None => s == "All",
                    Some(v) => v == s,
                };
                h.push_str(&format!(
                    "<button data-size=\"{s}\" class=\"{}\" title=\"{}\">{s}</button>",
                    if on { "on" } else { "" },
                    if s == "All" {
                        "every size".to_string()
                    } else {
                        format!("size {s} parts only")
                    }
                ));
            }
            set_html_changed(&chips, &h);
        }
        let mut html = String::new();
        let mut group = None;
        // The original hides the size badges when the groups already are sizes.
        list.class_list()
            .toggle_with_force("by-size", self.vab_sort == 1)
            .ok();
        for (heading, p) in vab::picker_order(&parts, self.vab_sort, self.vab_sort_desc) {
            if group.as_ref() != Some(&heading) {
                html.push_str(&format!(
                    "<li class=\"pg-head\" data-ose=\"vab-part-group\">{}</li>",
                    esc(&heading)
                ));
                group = Some(heading);
            }
            html.push_str(&format!(
                "<li data-ose=\"vab-part\" data-ose-part=\"{id}\"><img class=\"pi\" src=\"assets/ui/parts/{id}.png\" alt=\"\" loading=\"lazy\" draggable=\"false\" onerror=\"this.parentNode.classList.add('noicon');this.remove()\" /><span class=\"pb s-{size}\" title=\"size {size}\">{badge}</span><span class=\"pstar{faved}\" title=\"favourite: middle click\">\u{2605}</span><span class=\"pt\">{fav}{title}</span><small>{cat} \u{b7} size {size} \u{b7} {mass:.2} t{extra}</small></li>",
                id = esc(&p.id),
                title = esc(p.display_title()),
                fav = if self.vab_favs.contains(&p.id) {
                    "<span class=\"fav\" title=\"favourite (middle click to remove)\">\u{2605}</span> "
                } else {
                    ""
                },
                cat = esc(&p.category),
                size = esc(&p.size_category),
                // The original's size badges: XS, SM, MD, LG, XL.
                badge = match p.size_category.as_str() {
                    "S" => "SM",
                    "M" => "MD",
                    "L" => "LG",
                    other => other,
                },
                faved = if self.vab_favs.contains(&p.id) {
                    " on"
                } else {
                    ""
                },
                mass = p.mass_t,
                extra = if p.has_engine {
                    " \u{b7} engine"
                } else if p.is_decoupler {
                    " \u{b7} decoupler"
                } else if p.crew_capacity > 0 {
                    " \u{b7} crew"
                } else {
                    ""
                },
            ));
        }
        if html.is_empty() {
            html = if self.catalog.is_empty() {
                "<li>part catalog not loaded (server has no /parts.json)</li>".into()
            } else {
                "<li>no parts match</li>".into()
            };
        }
        set_html_changed(&list, &html);
    }

    fn vab_add(&mut self, part_id: &str) {
        self.vab_history.record(&self.editor);
        let cat = std::mem::take(&mut self.catalog);
        let result = match cat.get(part_id) {
            Some(spec) => self.editor.add_part(spec, &cat).map(|_| ()),
            None => Err(format!("unknown part {part_id}")),
        };
        self.catalog = cat;
        match result {
            Ok(()) => {
                self.lesson_part(part_id, true);
                self.vab_start_link();
            }
            Err(e) => set_text(&self.doc, "vab-report", &e),
        }
        self.render_vab();
    }

    fn vab_remove(&mut self) {
        if self.editor.selected.is_none() {
            return;
        }
        self.vab_history.record(&self.editor);
        let cat = std::mem::take(&mut self.catalog);
        self.editor.remove_selected(&cat);
        self.catalog = cat;
        self.render_vab();
    }

    fn vab_clear(&mut self) {
        self.vab_history.record(&self.editor);
        let name = self.editor.craft.name.clone();
        self.editor = vab::Editor::new(&name);
        self.vab_craft_id = None;
        // A new craft starts a new workspace: the loose assemblies go too.
        #[cfg(target_arch = "wasm32")]
        self.vab3d.loose.clear();
        self.save_loose();
        set_text(&self.doc, "vab-report", "");
        self.render_vab();
    }

    /// Show the part tooltip for a picker row (`None` hides it): the original's title, subtitle and
    /// manufacturer, mass, size, crew, tanks, engine thrust and specific impulse, and the description.
    fn vab_tooltip(&self, row: Option<&Element>) {
        let Some(tip) = self.doc.get_element_by_id("vab-tip") else {
            return;
        };
        let spec = row
            .and_then(|r| r.get_attribute("data-ose-part"))
            .and_then(|id| self.catalog.get(&id));
        let (Some(row), Some(spec)) = (row, spec) else {
            tip.class_list().remove_1("open").ok();
            return;
        };
        let loc = |k: &str| self.loc.get(&format!("Parts/{k}/{}", spec.id)).cloned();
        let mut rows = vec![
            ("Mass".to_string(), format!("{:.3} t", spec.mass_t)),
            ("Size".to_string(), spec.size_category.clone()),
        ];
        if spec.crew_capacity > 0 {
            rows.push(("Crew".into(), spec.crew_capacity.to_string()));
        }
        for c in &spec.resource_containers {
            let units = if c.capacity_units < 10.0 {
                format!("{:.2} units", c.capacity_units)
            } else {
                format!("{:.0} units", c.capacity_units)
            };
            rows.push((hud::resource_name(&c.resource), units));
        }
        for e in &spec.engines {
            rows.push(("Thrust".into(), format!("{:.1} kN", e.max_thrust_kn)));
            rows.push((
                "Isp".into(),
                format!(
                    "{:.0} s vac / {:.0} s ASL",
                    e.isp_vacuum_s, e.isp_sea_level_s
                ),
            ));
        }
        // The original's part info panel: maker, name, "# subtitle", description, "## Statistics".
        let stats: String = rows
            .iter()
            .map(|(k, v)| {
                format!(
                    "<div class=\"st\"><span>*{}</span><b>{}</b></div>",
                    esc(k),
                    esc(v)
                )
            })
            .collect();
        tip.set_inner_html(&format!(
            "<div class=\"mk\">{maker}</div><h4>{title}</h4><div class=\"sub\">{subtitle}</div><p>{desc}</p><div class=\"sh\">## Statistics</div>{stats}",
            maker = esc(&loc("Manufacturer").unwrap_or_default()),
            title = esc(spec.display_title()),
            subtitle = loc("Subtitle")
                .map(|s| format!("# {}", esc(&s)))
                .unwrap_or_default(),
            desc = esc(&loc("Description").unwrap_or_default()),
        ));
        // In the hall it stands beside the picker, as the original's; elsewhere next to the row.
        let docked = self.vab_active()
            && self
                .doc
                .body()
                .is_some_and(|b| b.class_list().contains("webgpu"));
        if docked {
            if let (Some(t), Some(picker)) = (
                tip.dyn_ref::<HtmlElement>(),
                self.doc.get_element_by_id("vab-picker"),
            ) {
                let p = picker.get_bounding_client_rect();
                t.style()
                    .set_property("left", &format!("{}px", p.right() + 8.0))
                    .ok();
                t.style()
                    .set_property("top", &format!("{}px", p.top()))
                    .ok();
                tip.class_list().add_1("docked").ok();
                tip.class_list().add_1("open").ok();
                return;
            }
        }
        tip.class_list().remove_1("docked").ok();
        let r = row.get_bounding_client_rect();
        if let Some(t) = tip.dyn_ref::<HtmlElement>() {
            let top = r.top().min(
                web_sys::window()
                    .and_then(|w| w.inner_height().ok())
                    .and_then(|h| h.as_f64())
                    .unwrap_or(900.0)
                    - 320.0,
            );
            // Right of the row, or left of it when that would run off the screen (the R&D panel is on the right).
            let width = web_sys::window()
                .and_then(|w| w.inner_width().ok())
                .and_then(|w| w.as_f64())
                .unwrap_or(1600.0);
            let left = if r.right() + 324.0 > width {
                r.left() - 312.0
            } else {
                r.right() + 12.0
            };
            t.style().set_property("left", &format!("{left}px")).ok();
            t.style()
                .set_property("top", &format!("{}px", top.max(8.0)))
                .ok();
        }
        tip.class_list().add_1("open").ok();
    }

    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    /// Where the held part would go on a part's side under the cursor, and how many symmetry copies (a
    /// lifted fragment goes on alone). `None` when the part has no surface node or the cursor is on no part.
    fn vab_surface(&self, id: &str) -> Option<(vab::SurfaceSpot, u32)> {
        #[cfg(target_arch = "wasm32")]
        {
            let spec = self.catalog.get(id)?;
            vab::surface_node(spec)?;
            let (target, hit, normal) = self.vab3d.surface_hit(self.gpu.as_ref()?)?;
            let spot = self.editor.surface_spot_on(
                target,
                hit,
                normal,
                &self.catalog,
                self.vab_snap.then_some(15.0),
            )?;
            let sym = if !self.editor.counterparts(target).is_empty() {
                1
            } else if let Some(f) = self.vab_frag.as_ref().filter(|f| f.symmetry > 0) {
                f.symmetry
            } else {
                self.vab_symmetry
            };
            Some((
                vab::SurfaceSpot {
                    turn: self.vab_turn,
                    ..spot
                },
                sym,
            ))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = id;
            None
        }
    }

    fn vab_holding(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            self.vab3d.held.is_some()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            false
        }
    }

    /// W/S pitch, A/D yaw, Q/E roll the held part; Space puts it back upright.
    /// The parity probe tracks the current snap-off difference from KSP2.
    fn vab_turn_held(&mut self, code: &str, fine: bool) {
        let step = interaction::rotation_step_degrees(self.vab_snap, fine);
        let (axis, sign) = match code {
            "KeyW" => (0, 1.0),
            "KeyS" => (0, -1.0),
            "KeyA" => (1, 1.0),
            "KeyD" => (1, -1.0),
            "KeyQ" => (2, 1.0),
            "KeyE" => (2, -1.0),
            _ => {
                self.vab_turn = vab::NO_TURN;
                self.vab_yaw = vab::NO_TURN;
                self.vab_sync_turn();
                return;
            }
        };
        let t = vab::axis_turn(axis, sign * step);
        // The frame of reference (F): about the craft's fixed axes, or about the part's own.
        self.vab_turn = if self.vab_local_frame {
            vab::turn_then(self.vab_turn, t)
        } else {
            vab::turn_then(t, self.vab_turn)
        };
        if axis == 1 {
            self.vab_yaw = vab::turn_then(t, self.vab_yaw);
        }
        self.vab_sync_turn();
    }

    fn vab_sync_turn(&mut self) {
        #[cfg(target_arch = "wasm32")]
        {
            self.vab3d.held_turn = self.vab_turn;
            self.vab3d.held_yaw = self.vab_yaw;
        }
    }

    /// Ctrl+V: a copy of the clipboard in hand, following the cursor until a click puts it down.
    fn vab_paste(&mut self) {
        let Some(frag) = self.vab_clipboard.clone() else {
            return;
        };
        self.vab_clipboard_hold(frag);
    }

    /// A picker click: the part goes in hand, under the cursor, and the next click in the hall puts it on
    /// (the original's way); Esc or a click back on the picker lets it go.
    fn vab_hold_new(&mut self, part_id: &str) {
        let Some(spec) = self.catalog.get(part_id) else {
            set_text(&self.doc, "vab-report", &format!("unknown part {part_id}"));
            return;
        };
        let frag = self.editor.new_part(spec);
        self.lesson_part(part_id, false);
        self.vab_clipboard_hold(frag);
        self.vab_from_picker = true;
    }

    /// Hold `frag` under the cursor until a click puts it down.
    fn vab_clipboard_hold(&mut self, frag: vab::Fragment) {
        #[cfg(target_arch = "wasm32")]
        {
            self.vab3d.held = Some((
                frag.root_id().to_string(),
                vab_nodes(&self.catalog, frag.root_id()),
            ));
            if let Some(b) = self.doc.body() {
                b.class_list().add_1("vab-holding").ok();
            }
        }
        self.vab_frag = Some(frag);
        self.vab_pasting = true;
        self.vab_turn = vab::NO_TURN;
        self.vab_yaw = vab::NO_TURN;
        self.vab_sync_turn();
    }

    fn vab_cancel_paste(&mut self) {
        self.vab_from_picker = false;
        self.vab_frag = None;
        self.vab_pasting = false;
        #[cfg(target_arch = "wasm32")]
        {
            self.vab3d.held = None;
        }
        if let Some(b) = self.doc.body() {
            b.class_list().remove_1("vab-holding").ok();
        }
    }

    /// X / Shift+X: the next or previous symmetry count.
    fn vab_cycle_symmetry(&mut self, back: bool) {
        let n = vab::SYMMETRY.len();
        let i = vab::SYMMETRY
            .iter()
            .position(|s| *s == self.vab_symmetry)
            .unwrap_or(0);
        let j = if back { (i + n - 1) % n } else { (i + 1) % n };
        self.vab_symmetry = vab::SYMMETRY[j];
        // A part in hand goes back on in the new count, as in the original.
        if let Some(f) = self.vab_frag.as_mut() {
            f.symmetry = self.vab_symmetry;
        }
        self.render_vab();
    }

    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    /// The agency's colours (the campaign member's flag colours), what an unpainted vehicle wears.
    fn agency_paint(&self) -> ose_data::craft::Paint {
        self.campaign
            .as_ref()
            .and_then(|(_, m)| m.iter().find(|m| Some(m.player_id) == self.player_id))
            .and_then(|m| m.agency.as_ref())
            .map(|a| (a.primary_rgb, a.secondary_rgb))
            .unwrap_or(([0xa7, 0xaa, 0xaf], [0x69, 0x71, 0x84]))
    }

    /// The colours in effect for what the Colors tool paints now: the selected part's, else the vehicle's.
    fn paint_now(&self) -> (ose_data::craft::Paint, bool) {
        let craft = &self.editor.craft;
        let part = self
            .editor
            .selected
            .filter(|_| self.paint_part)
            .and_then(|i| craft.parts.get(i));
        match (part.and_then(|p| p.colors), craft.colors) {
            (Some(c), _) => (c, true),
            (None, Some(c)) => (c, part.is_none()),
            (None, None) => (self.agency_paint(), false),
        }
    }

    /// Paint the vehicle or the selected part (`base`, `accent`; either left as it is when `None`),
    /// or with `reset` go back to the vehicle's (a part) or the agency's (the vehicle) colours.
    fn paint(&mut self, base: Option<[u8; 3]>, accent: Option<[u8; 3]>, reset: bool) {
        let target = self.editor.selected.filter(|_| self.paint_part);
        let ((b0, a0), _) = self.paint_now();
        self.vab_record();
        let new = if reset {
            None
        } else {
            Some((base.unwrap_or(b0), accent.unwrap_or(a0)))
        };
        match target {
            Some(i) => {
                if let Some(p) = self.editor.craft.parts.get_mut(i) {
                    p.colors = new;
                }
                self.editor.sync_symmetry(i);
            }
            None => self.editor.craft.colors = new,
        }
        self.render_vab();
        self.render_paint();
    }

    fn render_paint(&self) {
        let ((b, a), own) = self.paint_now();
        if let Some(i) = self.doc.get_element_by_id("vab-paint-ico") {
            if let Some(i) = i.dyn_ref::<HtmlElement>() {
                let st = i.style();
                st.set_property("--pb", &vab::hex(b)).ok();
                st.set_property("--pa", &vab::hex(a)).ok();
            }
        }
        let Some(el) = self.doc.get_element_by_id("vab-paint-body") else {
            return;
        };
        let open = self
            .doc
            .get_element_by_id("vab-paint-pop")
            .is_some_and(|p| p.class_list().contains("open"));
        if !open {
            return;
        }
        let part = self.editor.selected.is_some();
        let html = vab::paint_html(part, part && self.paint_part, b, a, own);
        if el.get_attribute("data-ose-key").as_deref() != Some(&hud::fnv(&html).to_string()) {
            el.set_inner_html(&html);
            el.set_attribute("data-ose-key", &hud::fnv(&html).to_string())
                .ok();
        }
    }

    /// Moving or turning the selected part with the gizmo: the whole drag from where it started (the craft
    /// as it was then), so steps do not pile up. Snap moves in 0.2 m and turns in 15 degrees (Shift: 0.05 m,
    /// 5 degrees), as the original's widget.
    #[cfg(target_arch = "wasm32")]
    fn vab_gizmo_drag(&mut self, fine: bool) {
        let Some((h, i, start, base)) = self.vab_gizmo.clone() else {
            return;
        };
        let Some((s0, s1, l, toward)) =
            self.gpu.as_ref().and_then(|g| self.vab3d.gizmo_frame(g, h))
        else {
            return;
        };
        let cur = self.vab3d.cursor;
        let mut axis = ose_math::DVec3::default();
        match h % 3 {
            0 => axis.x = 1.0,
            1 => axis.y = 1.0,
            _ => axis.z = 1.0,
        }
        let mut e = base;
        if h < 3 {
            let (dx, dy) = (s1.0 - s0.0, s1.1 - s0.1);
            let l2 = (dx * dx + dy * dy).max(1.0);
            let mut m = ((cur.0 - start.0) * dx + (cur.1 - start.1) * dy) / l2 * l;
            if self.vab_snap {
                let step = if fine { 0.05 } else { 0.2 };
                m = (m / step).round() * step;
            }
            e.offset(i, axis * m);
        } else {
            // Round the pivot on screen; seen from the axis tip, anticlockwise turns it the right-handed way
            // (the hall draws the craft mirrored in X, so the craft turns the other way round).
            let a0 = (start.1 - s0.1).atan2(start.0 - s0.0);
            let a1 = (cur.1 - s0.1).atan2(cur.0 - s0.0);
            let mut d = a1 - a0;
            if d > std::f64::consts::PI {
                d -= std::f64::consts::TAU;
            } else if d < -std::f64::consts::PI {
                d += std::f64::consts::TAU;
            }
            let world = if toward { -d } else { d };
            let mut ang = -world;
            if self.vab_snap {
                let step = (if fine { 5.0_f64 } else { 15.0 }).to_radians();
                ang = (ang / step).round() * step;
            }
            e.rotate(i, axis, ang);
        }
        self.editor = e;
    }

    fn vab_record(&mut self) {
        self.vab_history.record(&self.editor);
    }

    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    /// After a part goes on: a fuel line or strut still needs its far end, so the next click in the hall
    /// picks the part it runs to (the original's compound part tool).
    fn vab_start_link(&mut self) {
        self.vab_linking = self.editor.unlinked(&self.catalog).into_iter().next();
        if let Some(f) = self.vab_linking {
            let strut = self
                .catalog
                .get(&self.editor.craft.parts[f].part_id)
                .is_some_and(|s| s.compound == "strut");
            let what = if strut { "strut" } else { "fuel line" };
            set_text(
                &self.doc,
                "vab-report",
                &format!("Click the part the {what} runs to (Esc takes it off)"),
            );
            if let Some(b) = self.doc.body() {
                b.class_list().add_1("vab-linking").ok();
            }
        }
    }

    /// The click that finishes a fuel line or strut: its far end goes where the cursor meets a part.
    #[cfg_attr(not(target_arch = "wasm32"), allow(unused_variables, dead_code))]
    fn vab_finish_link(&mut self, px: f64, py: f64) {
        let Some(first) = self.vab_linking else {
            return;
        };
        #[cfg(target_arch = "wasm32")]
        {
            self.vab3d.cursor = (px, py);
            let Some((target, hit, normal)) =
                self.gpu.as_ref().and_then(|g| self.vab3d.surface_hit(g))
            else {
                set_text(
                    &self.doc,
                    "vab-report",
                    "Click a part to run it to (Esc takes it off)",
                );
                return;
            };
            self.vab_record();
            let cat = std::mem::take(&mut self.catalog);
            let result = self.editor.link(first, target, hit, normal, &cat);
            self.catalog = cat;
            match result {
                Ok(_) => {
                    self.vab_linking = None;
                    if let Some(b) = self.doc.body() {
                        b.class_list().remove_1("vab-linking").ok();
                    }
                    set_text(&self.doc, "vab-report", "");
                }
                Err(e) => {
                    // nothing changed: drop the undo step just recorded
                    let mut history = std::mem::take(&mut self.vab_history);
                    history.undo(&mut self.editor);
                    self.vab_history = history;
                    set_text(&self.doc, "vab-report", &e);
                }
            }
            self.render_vab();
        }
    }

    /// Esc while a fuel line or strut waits for its far end: it comes off again (Ctrl+Z puts it back).
    fn vab_cancel_link(&mut self) {
        let Some(first) = self.vab_linking.take() else {
            return;
        };
        if let Some(b) = self.doc.body() {
            b.class_list().remove_1("vab-linking").ok();
        }
        if self.editor.unlinked(&self.catalog).contains(&first) {
            self.vab_record();
            self.editor.selected = Some(first);
            let cat = std::mem::take(&mut self.catalog);
            self.editor.remove_selected(&cat);
            self.catalog = cat;
        }
        set_text(&self.doc, "vab-report", "");
        self.render_vab();
    }

    /// The flight report window (KSP2's `FlightReportUIManager`) for the flight's travel log and records, how it
    /// stands and the science recovered. A recovery or a loss logs it and picks one of KSP2's statuses.
    fn show_flight_report(
        &self,
        outcome: hud::FlightOutcome,
        science: Option<f64>,
        lost: Option<Option<&str>>,
    ) {
        let ut = self.time.ut_at(now_ms());
        let pick = |list: &[(&str, &str)]| {
            let i = ((js_sys::Math::random() * list.len() as f64) as usize).min(list.len() - 1);
            self.tr(list[i].0, list[i].1)
        };
        let status = match outcome {
            hud::FlightOutcome::InFlight => {
                self.tr("Flight/FlightReport/InFlightStatus", "Flight in progress")
            }
            hud::FlightOutcome::Recovered => pick(&hud::SUCCESS_STATUSES),
            hud::FlightOutcome::Lost => pick(&hud::FAILURE_STATUSES),
        };
        let eva = self.flown_eva();
        let r = {
            let mut rec = self.flight_records.borrow_mut();
            let Some(r) = rec.as_mut() else {
                return;
            };
            match outcome {
                hud::FlightOutcome::Recovered => r.event(ut, "Vessel recovered".into(), true),
                hud::FlightOutcome::Lost if eva => {
                    r.event(ut, format!("{} Missing In Action", r.name), false)
                }
                hud::FlightOutcome::Lost => r.event(ut, "Vessel destroyed".into(), false),
                hud::FlightOutcome::InFlight => {}
            }
            r.clone()
        };
        let Some(el) = self.doc.get_element_by_id("flight-report") else {
            return;
        };
        el.set_inner_html(&hud::flight_report_html(
            &r, outcome, &status, ut, science, lost,
        ));
        el.class_list().add_1("open").ok();
    }

    /// The vessel flown is a Kerbal on EVA.
    fn flown_eva(&self) -> bool {
        let Some(id) = self.flight_records.borrow().as_ref().map(|r| r.vessel) else {
            return false;
        };
        self.scene.as_ref().is_some_and(|sc| {
            sc.vessels
                .iter()
                .any(|v| v.id == id && v.flight.as_ref().is_some_and(|f| f.eva))
        })
    }

    /// An open flight report's records and log, as they stand now.
    fn refresh_flight_report(&self, ut: f64) {
        let Some(el) = self.doc.get_element_by_id("flight-report") else {
            return;
        };
        if !el.class_list().contains("open") {
            return;
        }
        let Some(r) = self.flight_records.borrow().clone() else {
            return;
        };
        if let Some(t) = self.doc.get_element_by_id("fr-records") {
            t.set_inner_html(&hud::flight_records_html(&r, ut));
        }
        if let Some(l) = self.doc.get_element_by_id("fr-log") {
            l.set_inner_html(&hud::flight_log_html(&r));
        }
    }

    /// Fill the delta-v tool's body list: Kerbin at sea level, then every body with a surface, in vacuum.
    fn render_twr_bodies(&self) {
        let Some(el) = self.doc.get_element_by_id("vab-twr-body") else {
            return;
        };
        let Some(scene) = &self.scene else { return };
        let sel = |v: &str| {
            if self.vab_twr_body.as_deref() == Some(v) {
                " selected"
            } else {
                ""
            }
        };
        let mut html = format!(
            "<option value=\"\">Kerbin, sea level</option><option value=\"Kerbin@vacuum\"{}>Kerbin, vacuum</option>",
            sel("Kerbin@vacuum")
        );
        for b in scene
            .bodies
            .iter()
            .filter(|b| !b.is_star && b.id != "Kerbin")
        {
            let air = vab::surface_pressure_atm(&b.id);
            html.push_str(&format!(
                "<option value=\"{id}\"{s}>{id}, {what}</option>",
                id = esc(&b.id),
                s = sel(&b.id),
                what = if air > 0.0 {
                    format!("surface ({air} atm)")
                } else {
                    "surface (vacuum)".into()
                }
            ));
        }
        el.set_inner_html(&html);
    }

    /// Fill the trip planner's from/to lists (surfaces and orbits of every body).
    fn render_trip_options(&self) {
        let Some(map) = &self.trip else { return };
        let mut html = String::new();
        for n in map.places() {
            html.push_str(&format!(
                "<option value=\"{}\">{}</option>",
                esc(&n.name),
                esc(&map.label(&n.name))
            ));
        }
        for (id, default) in [("trip-from", "kerbin-surf"), ("trip-to", "mun-surf")] {
            if let Some(el) = self
                .doc
                .get_element_by_id(id)
                .and_then(|e| e.dyn_into::<web_sys::HtmlSelectElement>().ok())
            {
                el.set_inner_html(&html);
                el.set_value(default);
            }
        }
        if let Some(b) = self
            .doc
            .get_element_by_id("vab-trip")
            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
        {
            b.style().set_property("display", "").ok();
        }
        self.render_trip();
    }

    /// The trip planner's answer for the chosen trip, against the craft's delta-v.
    fn render_trip(&self) {
        let Some(map) = &self.trip else { return };
        let value = |id: &str| {
            self.doc
                .get_element_by_id(id)
                .and_then(|e| e.dyn_into::<web_sys::HtmlSelectElement>().ok())
                .map(|s| s.value())
                .unwrap_or_default()
        };
        let round = self
            .doc
            .get_element_by_id("trip-round")
            .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
            .map(|i| i.checked())
            .unwrap_or(false);
        let (from, to) = (value("trip-from"), value("trip-to"));
        let have: f64 = self
            .vab_stages_readout
            .iter()
            .map(|r| r.delta_v_vacuum_mps.max(0.0))
            .sum();
        let text = match map.plan(&from, &to, round) {
            Some(p) => {
                let need = p.delta_v_mps + p.inclination_mps;
                let mut s = format!("<b>\u{394}v {:.0} m/s</b>", need);
                if p.aerobrake_mps > 0.0 {
                    s.push_str(&format!(
                        " <small>({:.0} m/s less with aerobraking)</small>",
                        p.aerobrake_mps
                    ));
                }
                if let Some(a) = p.phase_angle {
                    s.push_str(&format!(
                        "<br><small>Transfer window: phase angle {a:.0}\u{b0}</small>"
                    ));
                }
                if have > 0.0 {
                    let ok = have >= need - p.aerobrake_mps;
                    s.push_str(&format!(
                        "<br><span class=\"{}\">This vehicle: {:.0} m/s {}</span>",
                        if ok { "ok" } else { "short" },
                        have,
                        if ok { "\u{2714}" } else { "(not enough)" }
                    ));
                }
                s
            }
            None => "No route between these".into(),
        };
        if let Some(el) = self.doc.get_element_by_id("trip-result") {
            el.set_inner_html(&text);
        }
    }

    /// Show the first-time hints of script `id` (FTUE_VAB, FTUE_Flight, ...) once per browser, if hints are on.
    fn ftue(&self, id: &str) {
        let mut st = self.ftue_state.borrow_mut();
        if !st.enabled || st.seen.contains(id) {
            return;
        }
        let Some(script) = st.scripts.as_ref().and_then(|s| s.get(id)).cloned() else {
            return;
        };
        st.seen.insert(id.to_string());
        let list: Vec<&str> = st.seen.iter().map(|s| s.as_str()).collect();
        store("ose.ftue.seen", &list.join(","));
        let was_empty = st.queue.is_empty();
        st.queue.extend(script.messages);
        drop(st);
        if was_empty {
            self.ftue_show();
        }
    }

    /// Show the next queued hint, or hide the window when none is left.
    fn ftue_show(&self) {
        let Some(el) = self.doc.get_element_by_id("ftue") else {
            return;
        };
        let st = self.ftue_state.borrow();
        let Some(m) = st.queue.front() else {
            el.class_list().remove_1("open").ok();
            return;
        };
        // A lesson stage waiting on the game: PAIGE's last line stays up until it is done.
        let waiting = st.lesson && self.lesson_run.borrow().as_ref().is_some_and(|r| r.waiting);
        let text = self
            .loc
            .get(&m.key)
            .map(|t| ftue::rich_text(t))
            .unwrap_or_else(|| esc(&m.key));
        let image = if m.image.is_empty() {
            "PAIGE_emote_01_neutral_0001"
        } else {
            m.image.as_str()
        };
        el.set_inner_html(&format!(
            "<img src=\"assets/ui/hud/{image}.png\" alt=\"\" onerror=\"this.style.display='none'\" /><div class=\"ftue-body\"><div class=\"ftue-name\">[p.a.i.g.e]</div><div class=\"ftue-text\">{text}</div><div class=\"ftue-acts\"><button id=\"ftue-off\" class=\"secondary\">{off}</button><button id=\"ftue-next\"{dis}>{next}</button></div></div>",
            next = if waiting {
                "Waiting for you\u{2026}"
            } else if st.queue.len() > 1 || st.lesson {
                "Continue"
            } else {
                "Got it"
            },
            off = if st.lesson { "End Tutorial" } else { "No more hints" },
            dis = if waiting { " disabled" } else { "" },
        ));
        el.class_list().add_1("open").ok();
    }

    /// Settings > Input: each rebindable action with the key it is on now.
    fn render_rebind(&self) {
        let Some(el) = self.doc.get_element_by_id("settings-rebind") else {
            return;
        };
        let mut html =
            String::from("<h4>Keys (click to change, Esc keeps the old one)</h4><table>");
        for (action, default) in input::REBINDABLE {
            let waiting = self.rebinding.as_deref() == Some(*default);
            let key = self.remap.key_for(default);
            html.push_str(&format!(
                "<tr><td>{action}</td><td><button data-rebind=\"{default}\" class=\"{}\">{}</button></td></tr>",
                if waiting { "waiting" } else if key != *default { "changed" } else { "" },
                if waiting { "press a key...".to_string() } else { input::key_name(key) },
            ));
        }
        html.push_str("</table><button id=\"rebind-reset\">Reset all keys</button>");
        el.set_inner_html(&html);
    }

    /// Open the flight part window for craft part `i` at a screen point, or close it with `None`.
    fn flight_open_pam(&mut self, i: Option<usize>, x: f64, y: f64) {
        self.flight_pam = i;
        let Some(el) = self
            .doc
            .get_element_by_id("fh-pam")
            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
        else {
            return;
        };
        if i.is_none() {
            el.class_list().remove_1("open").ok();
            return;
        }
        let w = web_sys::window()
            .and_then(|w| w.inner_width().ok())
            .and_then(|w| w.as_f64())
            .unwrap_or(1600.0);
        el.style()
            .set_property("left", &format!("{}px", (x + 14.0).min(w - 300.0)))
            .ok();
        el.style()
            .set_property("top", &format!("{}px", y.max(70.0)))
            .ok();
        el.class_list().add_1("open").ok();
        self.flight_pam_refresh();
        // keep the whole window on screen: one opened from a low row of the parts list ran off the bottom
        let h = web_sys::window()
            .and_then(|w| w.inner_height().ok())
            .and_then(|h| h.as_f64())
            .unwrap_or(900.0);
        let tall = f64::from(el.offset_height());
        if y.max(70.0) + tall > h - 8.0 {
            el.style()
                .set_property("top", &format!("{}px", (h - 8.0 - tall).max(70.0)))
                .ok();
        }
    }

    /// Redraw the flight part window from the latest readout (it follows the part's state).
    fn flight_pam_refresh(&self) {
        let Some(i) = self.flight_pam else { return };
        if self
            .doc
            .active_element()
            .is_some_and(|e| e.has_attribute("data-part-control") || e.has_attribute("data-chute"))
        {
            return;
        }
        let Some(el) = self.doc.get_element_by_id("fh-pam") else {
            return;
        };
        let Some(f) = self
            .flying
            .and_then(|id| self.scene.as_ref()?.vessel(id))
            .and_then(|v| v.flight.as_ref())
        else {
            return;
        };
        let Some(part) = self.flight_craft.as_ref().and_then(|c| c.parts.get(i)) else {
            return;
        };
        let spec = self.catalog.get(&part.part_id);
        let title = spec
            .map(|s| s.display_title().to_string())
            .unwrap_or_else(|| part.part_id.clone());
        let cur = self.flight_cur_part(i);
        let pid = part.part_id.to_ascii_lowercase();
        let can_control = spec.is_some_and(|s| s.crew_capacity > 0)
            || ["probe", "pod", "cockpit", "cabin", "docking", "command"]
                .iter()
                .any(|k| pid.contains(k));
        let stage = self.flight_stages_now().and_then(|stages| {
            let s = stages.iter().position(|st| st.contains(&i))?;
            Some((s, stages.len()))
        });
        let mut html = hud::flight_pam_html(
            &title,
            i,
            f,
            spec.is_some_and(|s| s.has_engine),
            part.part_id.contains("solar"),
            hud::PamPart {
                can_control,
                controlling: cur.is_some() && f.control_part.map(usize::from) == cur,
                stage,
            },
        );
        // A decoupler, separator or docking port: switch its crossfeed (the original's ToggleCrossfeed in
        // flight; PartAction "crossfeed").
        if spec.is_some_and(|s| s.crossfeed_toggle) {
            html.push_str(&format!(
                "<div class=\"pam-acts\"><span>{}: <b>{}</b></span><button data-act=\"fh-act-crossfeed\">{}</button></div>",
                self.tr("PartModules/Resources/CrossFeedStatus", "Crossfeed"),
                if part.fuel_crossfeed { "on" } else { "off" },
                if part.fuel_crossfeed {
                    self.tr("PartModules/Resources/DisableCrossFeed", "Disable crossfeed")
                } else {
                    self.tr("PartModules/Resources/EnableCrossFeed", "Enable crossfeed")
                }
            ));
        }
        // Protocol 75: a colony trunk founds a colony where the vessel has landed (`docs/colonies-design.md`).
        if part.part_id.starts_with("transport_3v_colony_trunk") {
            html.push_str(&format!(
                "<div class=\"pam-acts\"><button data-act=\"fh-act-colony\">{}</button></div>",
                self.tr("OSE/Colony/Found", "Found colony here")
            ));
        }
        // Protocol 57: shut an engine down or start it again, and the part's action-group bindings.
        if spec.is_some_and(|s| s.has_engine) {
            let off = f.engines_off.contains(&(i as u16));
            html.push_str(&format!(
                "<div class=\"pam-acts\"><button data-act=\"fh-act-engine\">{}</button></div>",
                if off {
                    self.tr("PartModules/Engine/ActivateEngine", "Activate engine")
                } else {
                    self.tr("PartModules/Engine/DisableEngine", "Shut down engine")
                }
            ));
        }
        // Protocols 76 and 80: Data_Engine's status line, mode switch and Auto Switch for a multi-mode engine.
        if let Some(s) = spec.filter(|s| s.has_engine) {
            let part = i as u16;
            let status = vab::engine_status(
                f.engine_thrust.iter().find(|e| e.0 == part).map(|e| e.1),
                f.flameouts.contains(&part),
                f.shielded.contains(&part),
            );
            html.push_str(&vab::engine_status_html(
                &s.engines,
                f.engine_modes.iter().find(|m| m.0 == part).copied(),
                &status,
            ));
        }
        // Protocol 63: a parachute's deploy settings, folded behind their heading until opened, the mode
        // gone once the canopy is fully open and everything gone once it is cut (`UpdatePAMControlVisibility`).
        let state = f.parachutes.iter().find(|c| c.0 == i as u16).map(|c| c.1);
        if let Some(set) = self
            .flight_chute_settings(i)
            .filter(|_| state != Some(ose_net::ChuteState::Cut))
        {
            html.push_str(&vab::chute_settings_html(
                set,
                state != Some(ose_net::ChuteState::Deployed),
                self.flight_chute_open,
            ));
        }
        if let Some(s) = spec {
            html.push_str(&vab::action_groups_html(
                &self.flight_part_actions(i),
                &vab::part_action_kinds(s),
            ));
        }
        let key = format!("{}:{}", html.len(), hud::fnv(&html));
        if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
            el.set_inner_html(&html);
            el.set_attribute("data-ose-key", &key).ok();
        }
    }

    /// Part `i`'s parachute settings in flight: what this client last set, else the vessel's craft, else the
    /// part's defaults; `None` for a part that is not a parachute.
    fn flight_chute_settings(&self, i: usize) -> Option<ose_data::craft::ChuteSettings> {
        let vessel = self.flying?;
        let part = self.flight_craft.as_ref()?.parts.get(i)?;
        let spec = self.catalog.get(&part.part_id);
        spec?.parachute.as_ref()?;
        if let Some(s) = self.flight_chutes.get(&(vessel, i as u16)) {
            return Some(*s);
        }
        let now = self
            .vessel_crafts
            .get(&vessel)
            .and_then(|k| k.1.as_ref())
            .zip(self.flight_cur_part(i))
            .and_then(|(c, k)| c.parts.get(k));
        vab::chute_settings_of(now.unwrap_or(part), spec)
    }

    /// Change part `flight_pam`'s parachute settings in flight (`SetChuteSettings`); the server copies them
    /// to the rest of its symmetry set.
    fn flight_chute_changed(&mut self, f: impl FnOnce(&mut ose_data::craft::ChuteSettings)) {
        let (Some(vessel), Some(i)) = (self.flying, self.flight_pam) else {
            return;
        };
        let Some(mut set) = self.flight_chute_settings(i) else {
            return;
        };
        f(&mut set);
        let set = set.stepped();
        self.flight_chutes.insert((vessel, i as u16), set);
        if let Some(ws) = &self.ws {
            send(
                ws,
                &ClientMessage::SetChuteSettings {
                    vessel,
                    part: i as u16,
                    settings: set,
                },
            );
        }
        self.flight_pam_refresh();
    }

    /// Change the VAB part window's parachute settings (undoable; the symmetry set follows).
    fn vab_chute_changed(&mut self, f: impl FnOnce(&mut ose_data::craft::ChuteSettings)) {
        let Some(i) = self.vab_pam else { return };
        let Some(p) = self.editor.craft.parts.get(i) else {
            return;
        };
        let Some(mut set) = vab::chute_settings_of(p, self.catalog.get(&p.part_id)) else {
            return;
        };
        f(&mut set);
        let set = set.stepped();
        if !self.vab_pam_recorded {
            self.vab_pam_recorded = true;
            self.vab_record();
        }
        self.editor.craft.parts[i].chute = Some(set);
        self.editor.sync_symmetry(i);
        for (which, text) in [
            ("pressure", format!("{:.2} atm", set.min_pressure_atm)),
            ("altitude", format!("{:.0} m", set.deploy_altitude_m)),
        ] {
            if let Ok(Some(b)) = self
                .doc
                .query_selector(&format!("#vab-pam input[data-chute=\"{which}\"] + b"))
            {
                b.set_text_content(Some(&text));
            }
        }
    }

    /// Part `i`'s action-group bindings in flight: what this client last set, else the vessel's craft.
    fn flight_part_actions(&self, i: usize) -> Vec<(String, u32)> {
        let Some(vessel) = self.flying else {
            return Vec::new();
        };
        if let Some(a) = self.flight_actions.get(&(vessel, i as u16)) {
            return a.clone();
        }
        let now = self
            .vessel_crafts
            .get(&vessel)
            .and_then(|k| k.1.as_ref())
            .zip(self.flight_cur_part(i))
            .and_then(|(c, k)| c.parts.get(k));
        now.or_else(|| self.flight_craft.as_ref().and_then(|c| c.parts.get(i)))
            .map(|p| p.actions.clone())
            .unwrap_or_default()
    }

    /// Bind or unbind part `flight_pam`'s `kind` action to group `bit` in flight (`SetPartActions`).
    fn flight_toggle_action(&mut self, kind: &str, bit: u32) {
        let (Some(vessel), Some(i)) = (self.flying, self.flight_pam) else {
            return;
        };
        let mut actions = self.flight_part_actions(i);
        vab::toggle_action(&mut actions, kind, bit);
        self.flight_actions
            .insert((vessel, i as u16), actions.clone());
        if let Some(ws) = &self.ws {
            send(
                ws,
                &ClientMessage::SetPartActions {
                    vessel,
                    part: i as u16,
                    actions,
                },
            );
        }
        self.flight_pam_refresh();
    }

    /// The index in the craft as flown now (`GetVesselCraft`) of part `i` of the craft as launched.
    fn flight_cur_part(&self, i: usize) -> Option<usize> {
        let craft = self.flight_craft.as_ref()?;
        let guid = &craft.parts.get(i)?.guid;
        match self
            .flying
            .and_then(|id| self.vessel_crafts.get(&id))
            .and_then(|k| k.1.as_ref())
        {
            Some(now) => now.parts.iter().position(|p| &p.guid == guid),
            None => Some(i),
        }
    }

    /// The flown vessel's stages as the server has them now (they change with `MoveToStage`), listing
    /// parts of the craft as launched.
    /// Of the first `fired` stages to fire (the craft's last stages), how many have no part left on the craft
    /// flown now: the server's craft has dropped them from its stage list.
    fn fired_stages_gone(&self, craft: &ose_data::craft::Craft, fired: usize) -> usize {
        let Some(now) = self
            .flying
            .and_then(|id| self.vessel_crafts.get(&id))
            .and_then(|k| k.1.as_ref())
        else {
            return 0;
        };
        let here: std::collections::HashSet<&str> =
            now.parts.iter().map(|p| p.guid.as_str()).collect();
        craft
            .stages
            .iter()
            .rev()
            .take(fired)
            .filter(|st| {
                !st.iter().any(|&i| {
                    craft
                        .parts
                        .get(i)
                        .is_some_and(|p| here.contains(p.guid.as_str()))
                })
            })
            .count()
    }

    fn flight_stages_now(&self) -> Option<Vec<Vec<usize>>> {
        let craft = self.flight_craft.as_ref()?;
        let Some(now) = self
            .flying
            .and_then(|id| self.vessel_crafts.get(&id))
            .and_then(|k| k.1.as_ref())
        else {
            return Some(craft.stages.clone());
        };
        let orig: std::collections::HashMap<&str, usize> = craft
            .parts
            .iter()
            .enumerate()
            .map(|(k, p)| (p.guid.as_str(), k))
            .collect();
        Some(
            now.stages
                .iter()
                .map(|st| {
                    st.iter()
                        .filter_map(|&c| orig.get(now.parts.get(c)?.guid.as_str()).copied())
                        .collect()
                })
                .collect(),
        )
    }

    /// Open the part manager for part `i` at a screen point, or close it with `None`.
    fn vab_open_pam(&mut self, i: Option<usize>, x: f64, y: f64) {
        self.vab_pam = i;
        self.vab_pam_recorded = false;
        let Some(el) = self
            .doc
            .get_element_by_id("vab-pam")
            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
        else {
            return;
        };
        match i {
            Some(i) => {
                el.set_inner_html(&vab::pam_html(&self.editor.craft, i, &self.catalog));
                let w = web_sys::window()
                    .and_then(|w| w.inner_width().ok())
                    .and_then(|w| w.as_f64())
                    .unwrap_or(1600.0);
                el.style()
                    .set_property("left", &format!("{}px", (x + 14.0).min(w - 320.0)))
                    .ok();
                el.style()
                    .set_property("top", &format!("{}px", y.max(70.0)))
                    .ok();
                el.class_list().add_1("open").ok();
            }
            None => {
                el.class_list().remove_1("open").ok();
            }
        }
    }

    /// The window of loose assembly `k` (the original's assembly context): what it is, Make launch assembly
    /// and Delete.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn vab_open_loose(&mut self, k: usize, x: f64, y: f64) {
        #[cfg(target_arch = "wasm32")]
        {
            let Some((parts, _)) = self.vab3d.loose.get(k) else {
                return;
            };
            let Some(el) = self
                .doc
                .get_element_by_id("vab-pam")
                .and_then(|e| e.dyn_into::<HtmlElement>().ok())
            else {
                return;
            };
            let root = parts
                .first()
                .map(|p| {
                    self.catalog
                        .get(&p.part_id)
                        .map(|s| s.display_title().to_string())
                        .unwrap_or_else(|| p.part_id.clone())
                })
                .unwrap_or_default();
            el.set_inner_html(&format!(
                "<div class=\"pam-head\"><b>Loose assembly</b><button id=\"pam-close\" title=\"Close (Esc)\">&#10005;</button></div>\
                 <div class=\"pam-row\"><span>Parts</span><b>{n}</b></div><div class=\"pam-row\"><span>Root</span><b>{root}</b></div>\
                 <div class=\"pam-acts\"><button data-loose-launch=\"{k}\" data-ose=\"loose-launch\" title=\"Launch this assembly; the current vehicle goes to the floor\">Make launch assembly</button>\
                 <button data-loose-delete=\"{k}\" data-ose=\"loose-delete\">Delete assembly</button></div>",
                n = parts.len(),
                root = esc(&root),
            ));
            let w = web_sys::window()
                .and_then(|w| w.inner_width().ok())
                .and_then(|w| w.as_f64())
                .unwrap_or(1600.0);
            el.style()
                .set_property("left", &format!("{}px", (x + 14.0).min(w - 320.0)))
                .ok();
            el.style()
                .set_property("top", &format!("{}px", y.max(70.0)))
                .ok();
            el.class_list().add_1("open").ok();
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = (k, x, y);
    }

    /// Make loose assembly `k` the vehicle that launches and put the vehicle on the floor in its place, as
    /// the original's Set Launch Assembly. The undo history starts again (it holds the old vehicle).
    fn make_launch_assembly(&mut self, k: usize) {
        #[cfg(target_arch = "wasm32")]
        {
            if k >= self.vab3d.loose.len() {
                return;
            }
            // The two trade places: the new launch assembly stands where vehicles are built, the old
            // vehicle where the assembly stood.
            let (parts, at) = self.vab3d.loose.remove(k);
            if k < self.loose_stamps.len() {
                self.loose_stamps.remove(k);
            }
            let old = std::mem::replace(&mut self.editor.craft.parts, parts);
            if !old.is_empty() {
                self.vab3d.loose.push((old, at));
                self.loose_stamps.push(0);
            }
            self.editor.craft.stages.clear();
            self.editor.selected = None;
            self.vab_history = Default::default();
            let cat = std::mem::take(&mut self.catalog);
            self.editor.rebuild_stages(&cat);
            self.catalog = cat;
            self.save_loose();
            self.render_vab();
            hud::push(&self.doc, "Launch assembly set", "passive");
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = k;
    }

    fn delete_loose(&mut self, k: usize) {
        #[cfg(target_arch = "wasm32")]
        {
            if k < self.vab3d.loose.len() {
                self.vab3d.loose.remove(k);
                if k < self.loose_stamps.len() {
                    self.loose_stamps.remove(k);
                }
                self.save_loose();
                self.render_vab();
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = k;
    }

    /// A change in the part manager: a tank's fill (`res` index) or the crossfeed switch.
    fn vab_pam_changed(&mut self, res: Option<usize>, value: f64, crossfeed: Option<bool>) {
        let Some(i) = self.vab_pam else { return };
        if i >= self.editor.craft.parts.len() {
            return;
        }
        if !self.vab_pam_recorded {
            self.vab_pam_recorded = true;
            self.vab_record();
        }
        let p = &mut self.editor.craft.parts[i];
        if let Some(k) = res {
            if let Some(r) = p.resources.get_mut(k) {
                r.stored_units = value.clamp(0.0, r.capacity_units);
                let text = format!("{:.0} / {:.0}", r.stored_units, r.capacity_units);
                if let Ok(Some(b)) = self
                    .doc
                    .query_selector(&format!("#vab-pam input[data-res=\"{k}\"] + b"))
                {
                    b.set_text_content(Some(&text));
                }
            }
        }
        if let Some(cf) = crossfeed {
            p.fuel_crossfeed = cf;
        }
        self.editor.sync_symmetry(i);
        // Ask for a fresh staging readout (delta-v follows the fill) without redrawing the window.
        self.vab_report_due = Some(now_ms() + 300.0);
    }

    /// A procedural wing's slider (`name`) or, without one, its control surface switch: reshape the part and
    /// its symmetry set, refresh the readouts beside the sliders and the drawn mesh.
    fn vab_wing_changed(&mut self, name: Option<&str>, value: f64) {
        let Some(i) = self.vab_pam else { return };
        let Some(p) = self.editor.craft.parts.get(i) else {
            return;
        };
        let Some(rig) = ose_data::procedural::rig(&p.part_id) else {
            return;
        };
        if !self.vab_pam_recorded {
            self.vab_pam_recorded = true;
            self.vab_record();
        }
        let p = &mut self.editor.craft.parts[i];
        let mut shape = p.shape.clone().unwrap_or(ose_data::procedural::WingShape {
            option: rig.options.len().saturating_sub(1) as u32,
            ..Default::default()
        });
        match name {
            Some(n) => shape.set_slider(n, value),
            None => {
                let want = if value > 0.5 { "1" } else { "0" };
                if let Some(k) = rig.options.iter().position(|o| {
                    o.attributes.get("ControlSurface").map(String::as_str) == Some(want)
                }) {
                    shape.option = k as u32;
                }
            }
        }
        p.shape = Some(shape);
        self.editor.sync_symmetry(i);
        // Rewrite the window's readouts (a switch changes the slider list too).
        if let Some(el) = self.doc.get_element_by_id("vab-pam") {
            if name.is_some() {
                let html = crate::vab::wing_shape_html(&self.editor.craft.parts[i]);
                if let Ok(Some(stats)) = self.doc.query_selector("#pam-wing-stats") {
                    let fresh = html
                        .split("id=\"pam-wing-stats\">")
                        .nth(1)
                        .and_then(|t| t.split("</div>").next())
                        .unwrap_or("");
                    stats.set_inner_html(fresh);
                }
                for part in html.split("<label class=\"pam-row\">").skip(1) {
                    let (Some(n), Some(b)) = (
                        part.split("data-wing=\"")
                            .nth(1)
                            .and_then(|t| t.split('"').next()),
                        part.split("<b>")
                            .nth(1)
                            .and_then(|t| t.split("</b>").next()),
                    ) else {
                        continue;
                    };
                    if let Ok(Some(e)) = self
                        .doc
                        .query_selector(&format!("#vab-pam input[data-wing=\"{n}\"] + b"))
                    {
                        e.set_text_content(Some(b));
                    }
                }
            } else {
                el.set_inner_html(&crate::vab::pam_html(&self.editor.craft, i, &self.catalog));
            }
        }
        self.render_vab_view();
        self.vab_report_due = Some(now_ms() + 300.0);
    }

    /// A fairing wall edit from the part manager (`vab::edit_fairing`): reshape the part and its set, refresh
    /// the readouts.
    fn vab_fairing_changed(&mut self, action: &str) {
        let Some(i) = self.vab_pam else { return };
        if i >= self.editor.craft.parts.len() {
            return;
        }
        if !self.vab_pam_recorded {
            self.vab_pam_recorded = true;
            self.vab_record();
        }
        if !vab::edit_fairing(&mut self.editor.craft.parts[i], action) {
            return;
        }
        self.editor.sync_symmetry(i);
        // Slider drags update their readouts in place; the window is rebuilt for button actions.
        let html = vab::fairing_html(&self.editor.craft.parts[i]);
        for part in html.split("<label class=\"pam-row\">").skip(1) {
            let key = part
                .split("data-fair=\"")
                .nth(1)
                .map(|t| format!("input[data-fair=\"{}\"]", t.split('"').next().unwrap_or("")))
                .or_else(|| {
                    part.contains("id=\"pam-fair-eject\"")
                        .then(|| "#pam-fair-eject".to_string())
                });
            let (Some(key), Some(b)) = (
                key,
                part.split("<b>")
                    .nth(1)
                    .and_then(|t| t.split("</b>").next()),
            ) else {
                continue;
            };
            if let Ok(Some(e)) = self.doc.query_selector(&format!("#vab-pam {key} + b")) {
                e.set_text_content(Some(b));
            }
        }
        if let Ok(Some(stats)) = self.doc.query_selector("#pam-fair-stats") {
            let fresh = html
                .split("id=\"pam-fair-stats\">")
                .nth(1)
                .and_then(|t| t.split("</div>").next())
                .unwrap_or("");
            stats.set_inner_html(fresh);
        }
        self.render_vab_view();
        self.vab_report_due = Some(now_ms() + 300.0);
    }

    /// Ctrl+Z / Ctrl+Y.
    fn vab_undo(&mut self, redo: bool) {
        #[cfg_attr(not(target_arch = "wasm32"), allow(unused_variables))]
        let before = self.vab_history.depth();
        let mut h = std::mem::take(&mut self.vab_history);
        let done = if redo {
            h.redo(&mut self.editor)
        } else {
            h.undo(&mut self.editor)
        };
        self.vab_history = h;
        // Undoing the move that left an assembly on the floor puts it back on the craft: the floor copy goes.
        #[cfg(target_arch = "wasm32")]
        if done && !redo {
            let mut k = 0;
            while k < self.vab3d.loose.len() {
                if self.loose_stamps.get(k).copied().unwrap_or(0) >= before {
                    self.vab3d.loose.remove(k);
                    if k < self.loose_stamps.len() {
                        self.loose_stamps.remove(k);
                    }
                } else {
                    k += 1;
                }
            }
            self.save_loose();
        }
        if done {
            let cat = std::mem::take(&mut self.catalog);
            self.editor.rebuild_stages(&cat);
            self.catalog = cat;
            self.render_vab();
        }
    }

    fn vab_shift_stage(&mut self, delta: i32) {
        self.vab_history.record(&self.editor);
        let cat = std::mem::take(&mut self.catalog);
        self.editor.shift_stage(delta, &cat);
        self.catalog = cat;
        self.render_vab();
    }

    fn vab_save(&mut self, then_launch: bool) {
        if self.editor.is_empty() {
            set_text(
                &self.doc,
                "vab-report",
                "Nothing to save: add a part first.",
            );
            return;
        }
        if !self.editor.craft.is_tree() {
            set_text(&self.doc, "vab-report", "The craft is not a single tree.");
            return;
        }
        self.launch_after_save = then_launch;
        set_text(&self.doc, "vab-report", "saving...");
        if let Some(ws) = &self.ws {
            send(
                ws,
                &ClientMessage::SaveCraft {
                    craft: self.editor.craft.clone(),
                },
            );
        }
    }

    /// Select the part under a canvas click (topmost box wins).
    fn vab_click(&mut self, x: f64, y: f64) {
        let Some(canvas) = self
            .doc
            .get_element_by_id("vab-canvas")
            .and_then(|e| e.dyn_into::<HtmlCanvasElement>().ok())
        else {
            return;
        };
        let rect = canvas.get_bounding_client_rect();
        let sx = canvas.width() as f64 / rect.width().max(1.0);
        let sy = canvas.height() as f64 / rect.height().max(1.0);
        let (px, py) = (x * sx, y * sy);
        let hit = self
            .vab_boxes
            .iter()
            .rev()
            .find(|(_, x0, y0, x1, y1)| px >= *x0 && px <= *x1 && py >= *y0 && py <= *y1)
            .map(|(i, ..)| *i);
        if let Some(i) = hit {
            self.editor.selected = Some(i);
            self.render_vab();
        }
    }

    /// Draw the craft side view, the selection, and refresh the side panel.
    fn render_vab(&mut self) {
        self.vab_report_due = Some(now_ms() + 300.0);
        self.render_twr_bodies();
        self.render_vab_view();
    }

    /// The header's Load list (OABLoadDialog): your crafts first, then the stock ones, newest first.
    fn render_vab_load(&self) {
        let Some(list) = self.doc.get_element_by_id("vab-load-list") else {
            return;
        };
        let mut rows: Vec<&ose_net::CraftSummary> = self.crafts.iter().collect();
        rows.sort_by_key(|c| (c.stock, std::cmp::Reverse(c.id)));
        let mut html = String::new();
        for c in rows {
            html.push_str(&format!(
                "<li data-ose=\"vab-load-craft\" data-ose-id=\"{}\"><b>{}</b>{}<small>{} parts \u{b7} {} stages \u{b7} {:.1} t \u{b7} \u{394}v {:.0} m/s</small></li>",
                c.id,
                esc(&c.name),
                if c.stock { " <i>stock</i>" } else { "" },
                c.parts,
                c.stages,
                c.wet_mass_t,
                c.delta_v_vacuum_mps
            ));
        }
        if html.is_empty() {
            html = "<li class=\"empty\">No saved vehicles yet.</li>".into();
        }
        list.set_inner_html(&html);
    }

    /// Ask the server for the staging readout of the craft being built, once edits settle.
    fn vab_report_tick(&mut self, now: f64) {
        let Some(due) = self.vab_report_due else {
            return;
        };
        if now < due {
            return;
        }
        self.vab_report_due = None;
        if self.editor.is_empty() || !self.editor.craft.is_tree() {
            self.vab_stages_readout.clear();
            set_text(&self.doc, "vab-dv", "");
            return;
        }
        if let Some(ws) = &self.ws {
            send(
                ws,
                &ClientMessage::StageReport {
                    craft: self.editor.craft.clone(),
                },
            );
        }
    }

    /// Draw the craft and the side panel without asking for a new staging readout.
    fn render_vab_view(&mut self) {
        self.gpu_canvas
            .set_attribute(
                "data-ose-vab-struts",
                &crate::vab::link_spans(&self.editor.craft)
                    .iter()
                    .filter(|(i, _, _)| self.editor.craft.parts[*i].part_id.starts_with("strut_"))
                    .count()
                    .to_string(),
            )
            .ok();
        set_text(&self.doc, "vab-selected", "");
        let (parts_n, dry) = (
            self.editor.craft.parts.len(),
            self.editor.dry_mass_t(&self.catalog),
        );
        if let Some(el) = self.doc.get_element_by_id("vab-stats") {
            el.set_inner_html(&format!(
                "<b>{parts_n}</b> parts \u{b7} <b>{:.2} t</b> dry (catalog) \u{b7} <b>{}</b> stages",
                dry.max(0.0),
                self.editor.craft.stages.len()
            ));
        }
        if let Some(sel) = self
            .editor
            .selected
            .and_then(|i| self.editor.craft.parts.get(i))
        {
            let title = self
                .catalog
                .get(&sel.part_id)
                .map(|s| s.display_title().to_string())
                .unwrap_or_else(|| sel.part_id.clone());
            // Numbered as the stage cards are: 01 fires first, at the bottom of the stack.
            let stages = &self.editor.craft.stages;
            let stage = self
                .editor
                .selected
                .and_then(|i| stages.iter().position(|s| s.contains(&i)))
                .map(|n| format!(" \u{b7} stage {:02}", stages.len() - n))
                .unwrap_or_default();
            set_text(
                &self.doc,
                "vab-selected",
                &format!("selected: {title}{stage}"),
            );
        }
        if let Some(list) = self.doc.get_element_by_id("vab-stages") {
            // The delta-v tool's situation: a body's surface (its air pressure) or Kerbin's vacuum.
            let (body_id, vacuum) = match self.vab_twr_body.as_deref() {
                None => ("Kerbin", false),
                Some("Kerbin@vacuum") => ("Kerbin", true),
                Some(b) => (b, false),
            };
            let surface_g = self.scene.as_ref().and_then(|s| {
                let body = s.bodies.iter().find(|x| x.id == body_id)?;
                Some(body.mu / (body.radius_m * body.radius_m))
            });
            let p_atm = if vacuum {
                0.0
            } else {
                vab::surface_pressure_atm(body_id)
            };
            // The server's readout for each stage: delta-v, TWR at its start (Kerbin's sea level, or in
            // vacuum on the surface the delta-v tool names), burn time.
            let stats = |n: usize| {
                self.vab_stages_readout
                    .iter()
                    .find(|r| r.stage_id as usize == n)
                    .map(|r| {
                        let (dv, twr) = match surface_g {
                            Some(g) => vab::stage_in_situation(
                                r.delta_v_vacuum_mps,
                                r.thrust_kn,
                                r.thrust_asl_kn,
                                r.start_mass_t,
                                g,
                                p_atm,
                            ),
                            None => (r.delta_v_vacuum_mps, r.twr_asl),
                        };
                        format!(
                            "<span class=\"sv\" title=\"delta-v, thrust-to-weight and burn time in the delta-v tool's situation\">\u{394}v {:.0} m/s \u{b7} TWR {:.2} \u{b7} {:.0} s</span>",
                            dv.max(0.0), twr.max(0.0), r.burn_time_s.max(0.0)
                        )
                    })
                    .unwrap_or_default()
            };
            let mut html = hud::stage_cards_html(
                &self.editor.craft,
                &self.catalog,
                &hud::StageCards {
                    selected: self.editor.selected,
                    shown: &|_| true,
                    class: &|_| "",
                    stats: &stats,
                    icon: &|_, spec| hud::stage_icon(spec),
                    editable: &|_| true,
                },
            );
            if html.is_empty() {
                html = "<li class=\"empty\">No stages yet: engines, decouplers and parachutes get one each.</li>".into();
            }
            list.set_inner_html(&html);
        }
        // Engineer's report: the flaw count on the header button and the list in its pop-over.
        let readout = |f: &dyn Fn(&ose_net::StageReadout) -> f64| -> Vec<(usize, f64)> {
            self.vab_stages_readout
                .iter()
                .map(|r| (r.stage_id as usize, f(r)))
                .collect()
        };
        let flaws = vab::engineer_report(
            &self.editor.craft,
            &self.catalog,
            &readout(&|r| r.twr_asl),
            &readout(&|r| r.delta_v_vacuum_mps),
        );
        let worst = flaws.iter().map(|f| f.severity).max().unwrap_or(0);
        let count = flaws.iter().filter(|f| f.severity > 0).count();
        if let Some(b) = self.doc.get_element_by_id("vab-report-btn") {
            b.set_attribute("data-ose-flaws", &count.to_string()).ok();
            b.class_list().toggle_with_force("warn", worst == 1).ok();
            b.class_list().toggle_with_force("bad", worst == 2).ok();
        }
        set_text(
            &self.doc,
            "vab-report-count",
            &if count > 0 {
                count.to_string()
            } else {
                String::new()
            },
        );
        if let Some(t) = self.doc.get_element_by_id("vab-asm-stats") {
            let stats = vab::assembly_stats(
                &self.editor.craft,
                &self.catalog,
                self.editor.dry_mass_t(&self.catalog),
                &readout(&|r| r.twr_asl),
                &readout(&|r| r.start_mass_t),
            );
            t.set_inner_html(&vab::assembly_stats_html(&stats));
        }
        if let Some(list) = self.doc.get_element_by_id("vab-flaws") {
            let html: String = flaws
                .iter()
                .map(|f| format!("<li class=\"sev{}\">{}</li>", f.severity, esc(&f.text)))
                .collect();
            list.set_inner_html(&html);
        }
        set_text(
            &self.doc,
            "vab-orient",
            if self.editor.plane_new {
                "Plane"
            } else {
                "Rocket"
            },
        );
        // A plane's pair is a mirror image (vab.rs), which the button says.
        let sym = if self.vab_symmetry == 2 && self.editor.is_plane() {
            "Mirror".to_string()
        } else {
            format!("\u{d7}{}", self.vab_symmetry)
        };
        set_text(&self.doc, "vab-sym", &sym);
        // The tool bar shows the original's icon for the symmetry and the build orientation.
        if let Some(b) = self.doc.get_element_by_id("vab-sym") {
            let key = if sym == "Mirror" {
                "mirror".to_string()
            } else {
                self.vab_symmetry.to_string()
            };
            b.set_attribute("data-sym", &key).ok();
        }
        if let Some(b) = self.doc.get_element_by_id("vab-orient") {
            b.set_attribute("data-plane", if self.editor.plane_new { "1" } else { "0" })
                .ok();
        }
        for (id, on) in [
            ("vab-com", self.vab_show_com),
            ("vab-cot", self.vab_show_cot),
            ("vab-col", self.vab_show_col),
        ] {
            if let Some(b) = self.doc.get_element_by_id(id) {
                b.class_list().toggle_with_force("on", on).ok();
            }
        }
        set_text(
            &self.doc,
            "vab-frame",
            if self.vab_local_frame {
                "Local"
            } else {
                "Absolute"
            },
        );
        if let Some(b) = self.doc.get_element_by_id("vab-offset") {
            b.class_list().toggle_with_force("on", self.vab_offset).ok();
        }
        if let Some(b) = self.doc.get_element_by_id("vab-snap") {
            b.class_list().toggle_with_force("on", self.vab_snap).ok();
        }
        for (id, on) in [
            ("vab-undo", self.vab_history.can_undo()),
            ("vab-redo", self.vab_history.can_redo()),
        ] {
            if let Some(b) = self.doc.get_element_by_id(id) {
                if on {
                    b.remove_attribute("disabled").ok();
                } else {
                    b.set_attribute("disabled", "").ok();
                }
            }
        }
        if let Some(name) = self
            .doc
            .get_element_by_id("vab-name")
            .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
        {
            if name.value() != self.editor.craft.name {
                name.set_value(&self.editor.craft.name);
            }
        }
        if let Some(desc) = self
            .doc
            .get_element_by_id("vab-desc")
            .and_then(|e| e.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
        {
            // The stock crafts' untranslated placeholder reads as no description.
            let d = match self.editor.craft.description.as_str() {
                "This should be a localized string" => "",
                d => d,
            };
            if desc.value() != d {
                desc.set_value(d);
            }
        }
        self.render_paint();
        let Some(canvas) = self
            .doc
            .get_element_by_id("vab-canvas")
            .and_then(|e| e.dyn_into::<HtmlCanvasElement>().ok())
        else {
            return;
        };
        let Ok(Some(ctx)) = canvas.get_context("2d") else {
            return;
        };
        let Ok(ctx) = ctx.dyn_into::<CanvasRenderingContext2d>() else {
            return;
        };
        let (w, h) = (canvas.width() as f64, canvas.height() as f64);
        ctx.clear_rect(0.0, 0.0, w, h);
        self.vab_boxes.clear();
        let sizes = &self.part_sizes;
        let size_of = |pid: &str| sizes.get(pid).copied();
        let Some((boxes, bounds)) = thumb::layout(&self.editor.craft, &size_of) else {
            ctx.set_fill_style_str("#6f7f9c");
            ctx.set_font("14px system-ui");
            ctx.fill_text("Pick a part on the left to start the craft.", 20.0, 32.0)
                .ok();
            return;
        };
        // Keep a sane scale: never larger than 40 px per metre, so small crafts do not fill the canvas.
        let to_px = {
            let fitted = thumb::fit(&bounds, w, h, 24.0);
            let scale_fit =
                ((w - 48.0) / bounds.width().max(1e-6)).min((h - 48.0) / bounds.height().max(1e-6));
            if scale_fit > 40.0 {
                let cx = (bounds.min.x + bounds.max.x) * 0.5;
                let cy = (bounds.min.y + bounds.max.y) * 0.5;
                Box::new(move |x: f64, y: f64| {
                    (w * 0.5 + (x - cx) * 40.0, h * 0.5 - (y - cy) * 40.0)
                }) as Box<dyn Fn(f64, f64) -> (f64, f64)>
            } else {
                Box::new(fitted) as Box<dyn Fn(f64, f64) -> (f64, f64)>
            }
        };
        let stages = self.editor.craft.stages.len().max(1) as f64;
        let mut px_boxes = Vec::with_capacity(boxes.len());
        for b in &boxes {
            let (x0, y0) = to_px(b.min.x, b.max.y);
            let (x1, y1) = to_px(b.max.x, b.min.y);
            let t = if b.stage <= 0 {
                1.0
            } else {
                1.0 - 0.5 * (b.stage as f64 / stages).min(1.0)
            };
            let c = (120.0 + 100.0 * t) as u32;
            let selected = self.editor.selected == Some(b.part);
            ctx.set_fill_style_str(&if selected {
                "#9ef0c0".to_string()
            } else {
                format!(
                    "rgb({c},{},{})",
                    (c as f64 * 0.95) as u32,
                    (c as f64 * 1.05).min(255.0) as u32
                )
            });
            ctx.set_stroke_style_str(if selected { "#ffffff" } else { "#2c3d63" });
            ctx.set_line_width(if selected { 2.0 } else { 1.0 });
            let (bw, bh) = ((x1 - x0).max(2.0), (y1 - y0).max(2.0));
            ctx.fill_rect(x0, y0, bw, bh);
            ctx.stroke_rect(x0, y0, bw, bh);
            px_boxes.push((b.part, x0, y0, x0 + bw, y0 + bh));
        }
        self.vab_boxes = px_boxes;
        canvas
            .set_attribute("data-ose-vab-parts", &boxes.len().to_string())
            .ok();
        // Test hook: loose assemblies kept with the craft.
        canvas
            .set_attribute(
                "data-ose-vab-loose",
                &self.editor.craft.loose.len().to_string(),
            )
            .ok();
    }

    fn open_launchpad(&mut self) {
        self.menu_screen("launchpad");
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::CraftList);
            send(ws, &ClientMessage::KerbalRoster);
        }
    }

    // ---- Training Center

    fn open_training(&mut self) {
        if let Some(m) = self.doc.get_element_by_id("menu") {
            m.class_list().remove_1("hidden").ok();
        }
        set_text(&self.doc, "menu-note", "");
        self.menu_screen("training");
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::KerbalRoster);
            // The lessons' rockets are stock crafts.
            send(ws, &ClientMessage::CraftList);
        }
        self.render_training();
    }

    fn vessel_name(&self, id: u64) -> Option<String> {
        self.scene
            .as_ref()
            .and_then(|s| s.vessel(id))
            .map(|v| v.name.clone())
    }

    fn render_training(&mut self) {
        for (id, on) in [
            ("tc-tab-kerbals", !self.tc_lessons),
            ("tc-tab-lessons", self.tc_lessons),
        ] {
            if let Some(b) = self.doc.get_element_by_id(id) {
                b.class_list().toggle_with_force("on", on).ok();
            }
        }
        for (id, show) in [("tc-list", !self.tc_lessons), ("tl-list", self.tc_lessons)] {
            if let Some(el) = self.doc.get_element_by_id(id) {
                el.class_list().toggle_with_force("hidden", !show).ok();
            }
        }
        if self.tc_lessons {
            self.render_lessons();
            return;
        }
        if !self
            .roster
            .iter()
            .any(|k| Some(&k.name) == self.tc_selected.as_ref())
        {
            self.tc_selected = training::sorted(&self.roster)
                .first()
                .map(|k| k.name.clone());
        }
        let name = |id: u64| self.vessel_name(id);
        let sel = self.tc_selected.as_deref();
        if let Some(el) = self.doc.get_element_by_id("tc-list") {
            el.set_inner_html(&training::render_list(&self.roster, sel, &name));
        }
        if let Some(el) = self.doc.get_element_by_id("tc-info") {
            let k = self.roster.iter().find(|k| Some(k.name.as_str()) == sel);
            el.set_inner_html(&training::render_info(k, &name));
        }
        let free = self
            .roster
            .iter()
            .filter(|k| k.status == ose_net::KerbalStatus::Available)
            .count();
        set_text(
            &self.doc,
            "tc-count",
            &format!("{} astronauts, {free} available", self.roster.len()),
        );
    }

    /// The Lessons tab: the lessons by group, and the one picked (the first until one is).
    fn render_lessons(&mut self) {
        let Some(a) = &self.academy else {
            set_text(&self.doc, "tc-count", "lessons are loading");
            return;
        };
        if !a
            .lessons
            .iter()
            .any(|l| Some(&l.id) == self.lesson_selected.as_ref())
        {
            self.lesson_selected = a.lessons.first().map(|l| l.id.clone());
        }
        let sel = self.lesson_selected.as_deref();
        if let Some(el) = self.doc.get_element_by_id("tl-list") {
            el.set_inner_html(&tutorials::list_html(a, &self.loc, sel));
        }
        if let Some(el) = self.doc.get_element_by_id("tc-info") {
            let html = a
                .lessons
                .iter()
                .find(|l| Some(l.id.as_str()) == sel)
                .map(|l| {
                    let n = l.id.trim_start_matches("Tutorial").trim();
                    let rocket = self.crafts.iter().find(|c| {
                        c.stock
                            && (c.name == format!("Lesson {n} rocket")
                                || c.name == format!("Lesson {n} rocket 1"))
                    });
                    let mut html = tutorials::info_html(l, &self.loc);
                    if let Some(c) = rocket {
                        html.push_str(&format!(
                            "<p class=\"tl-meta\">Starts with {} on the pad.</p>",
                            esc(&c.name)
                        ));
                    }
                    html
                })
                .unwrap_or_default();
            el.set_inner_html(&html);
        }
        set_text(
            &self.doc,
            "tc-count",
            &format!("Kerbal Space Academy: {} lessons", a.lessons.len()),
        );
    }

    /// Play a lesson: PAIGE's messages, stage after stage, in the hint box (whatever the hint setting). A
    /// lesson that comes with a rocket (the stock "Lesson 1.1 rocket" ...) rolls it out first, as the
    /// original's lessons load their own save.
    fn play_lesson(&mut self, id: &str) {
        let n = id.trim_start_matches("Tutorial").trim();
        let rocket = self
            .crafts
            .iter()
            .find(|c| {
                c.stock
                    && (c.name == format!("Lesson {n} rocket")
                        || c.name == format!("Lesson {n} rocket 1"))
            })
            .map(|c| c.id);
        if let Some(c) = rocket {
            self.launch_craft(c);
        }
        let Some(l) = self
            .academy
            .as_ref()
            .and_then(|a| a.lessons.iter().find(|l| l.id == id))
        else {
            return;
        };
        let id = l.id.clone();
        *self.lesson_run.borrow_mut() = Some(LessonRun {
            id,
            ..Default::default()
        });
        self.ftue_state.borrow_mut().lesson = true;
        self.lesson_enter_stage();
    }

    /// The lesson stage now running, if a lesson is.
    fn lesson_stage(&self) -> Option<tutorials::Stage> {
        let run = self.lesson_run.borrow();
        let run = run.as_ref()?;
        self.academy
            .as_ref()?
            .lessons
            .iter()
            .find(|l| l.id == run.id)?
            .stages
            .get(run.stage)
            .cloned()
    }

    /// Show the current stage's messages; past the last stage the lesson is over.
    fn lesson_enter_stage(&self) {
        let Some(stage) = self.lesson_stage() else {
            *self.lesson_run.borrow_mut() = None;
            {
                let mut st = self.ftue_state.borrow_mut();
                st.queue.clear();
                st.lesson = false;
            }
            self.ftue_show();
            hud::push(&self.doc, "Lesson complete", "triumph");
            return;
        };
        if let Some(run) = self.lesson_run.borrow_mut().as_mut() {
            run.waiting = stage.messages.is_empty();
            run.events.clear();
        }
        // A stage with nothing to say keeps PAIGE's last line up while it waits.
        if !stage.messages.is_empty() {
            let mut st = self.ftue_state.borrow_mut();
            st.queue.clear();
            st.queue.extend(stage.messages.iter().cloned());
        }
        self.ftue_show();
    }

    /// Continue on the stage's last message: on to the next stage if its condition allows, else wait for the
    /// game (the box says so).
    fn lesson_continue(&self) {
        let Some(stage) = self.lesson_stage() else {
            return;
        };
        let world = self.lesson_world();
        if stage.done(&world, true) {
            self.lesson_next();
        } else {
            if let Some(run) = self.lesson_run.borrow_mut().as_mut() {
                run.waiting = true;
            }
            self.ftue_show();
        }
    }

    fn lesson_next(&self) {
        if let Some(run) = self.lesson_run.borrow_mut().as_mut() {
            run.stage += 1;
        }
        self.lesson_enter_stage();
    }

    /// A lesson event (the original's message name) seen in the game.
    fn lesson_event(&self, name: &str) {
        if let Some(run) = self.lesson_run.borrow_mut().as_mut() {
            run.events.insert(name.to_string());
        }
    }

    /// The VAB part picked or placed, for lessons that ask for one.
    fn lesson_part(&self, id: &str, placed: bool) {
        if let Some(run) = self.lesson_run.borrow_mut().as_mut() {
            run.last_selected = Some(id.to_string());
            if placed {
                run.last_placed = Some(id.to_string());
                run.events.insert("PartPlacedOnMainAssemblyMessage".into());
            }
        }
    }

    /// What a lesson can watch now: the flown vessel's readout and orbit, the map, the VAB and the events.
    fn lesson_world(&self) -> tutorials::World {
        let mut w = tutorials::World::default();
        if let Some(run) = self.lesson_run.borrow().as_ref() {
            w.events = run.events.clone();
            w.last_placed = run.last_placed.clone();
            w.last_selected = run.last_selected.clone();
        }
        w.map = self.map_mode;
        // Not flying: nothing is up or moving yet (so "fly above 200 m" waits for a flight).
        w.altitude_sea_m = Some(0.0);
        w.altitude_ground_m = Some(0.0);
        w.surface_speed_mps = Some(0.0);
        w.throttle = Some(0.0);
        let Some(scene) = &self.scene else {
            return w;
        };
        let Some(v) = self.flying.and_then(|id| scene.vessel(id)) else {
            return w;
        };
        if let Some(f) = &v.flight {
            w.altitude_sea_m = Some(f.altitude_m);
            w.altitude_ground_m = Some(f.altitude_m);
            w.surface_speed_mps = Some(f.surface_speed_mps);
            w.throttle = Some(f.throttle);
            w.stage_fuel_pct = Some(f.propellant_fraction * 100.0);
            w.sas_mode = Some(match f.attitude {
                ose_net::AttitudeMode::OrbitPrograde | ose_net::AttitudeMode::SurfacePrograde => 1,
                ose_net::AttitudeMode::OrbitRetrograde
                | ose_net::AttitudeMode::SurfaceRetrograde => 2,
                ose_net::AttitudeMode::Normal | ose_net::AttitudeMode::SurfaceNormal => 3,
                ose_net::AttitudeMode::AntiNormal | ose_net::AttitudeMode::SurfaceAntiNormal => 4,
                ose_net::AttitudeMode::RadialIn | ose_net::AttitudeMode::SurfaceRadialIn => 5,
                ose_net::AttitudeMode::RadialOut | ose_net::AttitudeMode::SurfaceRadialOut => 6,
                ose_net::AttitudeMode::Target => 7,
                ose_net::AttitudeMode::AntiTarget => 8,
                ose_net::AttitudeMode::Maneuver => 9,
                _ => 0,
            });
        }
        if let Some(b) = scene.bodies.get(v.reference_body as usize) {
            let ut = self.time.ut_at(now_ms());
            let (ap, pe) = hud::apsides(&v.orbit, b.radius_m, b.mu, ut);
            w.apoapsis_m = ap.map(|a| a.0);
            w.periapsis_m = Some(pe.0);
        }
        w
    }

    /// Every frame while a lesson waits on the game: move on once the stage's condition holds. Lift-off and
    /// parachutes opening are seen here from the readout.
    fn lesson_tick(&self) {
        if self.lesson_run.borrow().is_none() {
            return;
        }
        if let Some(f) = self
            .flying
            .and_then(|id| self.scene.as_ref()?.vessel(id))
            .and_then(|v| v.flight.as_ref())
        {
            if f.situation != ose_net::FlightSituation::Landed {
                self.lesson_event("VesselLaunchedMessage");
            }
            for (_, st, _) in &f.parachutes {
                match st {
                    ose_net::ChuteState::Deployed => self.lesson_event("ParachuteDeployedMessage"),
                    ose_net::ChuteState::SemiDeployed => {
                        self.lesson_event("ParachuteSemiDeployedMessage")
                    }
                    _ => {}
                }
            }
        }
        let waiting = self.lesson_run.borrow().as_ref().is_some_and(|r| r.waiting);
        if !waiting {
            return;
        }
        if let Some(stage) = self.lesson_stage() {
            if stage.done(&self.lesson_world(), false) {
                self.lesson_next();
            }
        }
    }

    /// Seats on a saved craft: the crew capacity of its parts (0 until its document arrives).
    fn craft_seats(&self, id: u64) -> usize {
        self.craft_docs
            .get(&id)
            .map(|d| {
                d.parts
                    .iter()
                    .filter_map(|p| self.catalog.get(&p.part_id))
                    .map(|cp| cp.crew_capacity as usize)
                    .sum()
            })
            .unwrap_or(0)
    }

    /// Who flies craft `id`: the launch dialog's picks for it, else the roster's first available Kerbals.
    fn launch_crew(&self, id: u64) -> Vec<String> {
        let picks: &[String] = if self.lp_crew_for == Some(id) {
            &self.lp_crew
        } else {
            &[]
        };
        training::fill_crew(
            picks,
            self.craft_seats(id),
            self.craft_auto_seat(id),
            &self.roster,
        )
    }

    /// The seat KSP2's launch fills when nobody chose a crew (`VesselComponent.AutoPopulateCrewPartIfNeeded`,
    /// as the server's `crew_vessel`): the first seat of the craft's first command part, when that part has
    /// seats (a probe core first means nobody).
    fn craft_auto_seat(&self, id: u64) -> Option<usize> {
        let doc = self.craft_docs.get(&id)?;
        let mut seat = 0;
        for p in &doc.parts {
            let Some(cp) = self.catalog.get(&p.part_id) else {
                continue;
            };
            if cp.modules.iter().any(|m| m == "Command") {
                return (cp.crew_capacity > 0).then_some(seat);
            }
            seat += cp.crew_capacity as usize;
        }
        None
    }

    fn render_crafts(&self) {
        let Some(list) = self.doc.get_element_by_id("crafts") else {
            return;
        };
        let show_stock = checkbox(&self.doc, "launch-stock").unwrap_or(true);
        let mut crafts: Vec<&ose_net::CraftSummary> = self
            .crafts
            .iter()
            .filter(|c| show_stock || !c.stock)
            .collect();
        crafts.sort_by(|a, b| (a.stock, &a.name).cmp(&(b.stock, &b.name)));
        let mut html = String::new();
        for c in crafts {
            let badge = if c.stock {
                "<span class=\"badge\">stock</span>"
            } else if c.owner == self.player_id {
                "<span class=\"badge\">yours</span>"
            } else {
                ""
            };
            let sel = if self.lp_selected == Some(c.id) {
                " class=\"selected\""
            } else {
                ""
            };
            html.push_str(&format!(
                "<li{sel} data-ose=\"craft\" data-ose-id=\"{id}\" data-ose-dv=\"{dv:.0}\" data-ose-stock=\"{stock}\"><canvas class=\"thumb\" width=\"128\" height=\"168\" data-ose-thumb=\"{id}\"></canvas><div><div class=\"name\">{name}{badge}</div>\
                 <div class=\"meta\">{parts} parts \u{b7} {stages} {st} \u{b7} {wet:.1} t \u{b7} {dv:.0} m/s vacuum</div>\
                 {desc}</div><span><button class=\"secondary\" data-ose=\"craft-edit\" data-ose-craft-edit=\"{id}\">Edit</button> \
                 <button class=\"secondary\" data-ose=\"craft-orbit\" data-ose-craft-orbit=\"{id}\" title=\"skip the ascent: put it straight into orbit\">Orbit</button> \
                 <button data-ose=\"craft-launch\" data-ose-craft-launch=\"{id}\">Launch</button></span></li>",
                id = c.id,
                name = esc(&c.name),
                parts = c.parts,
                stages = c.stages,
                st = if c.stages == 1 { "stage" } else { "stages" },
                wet = c.wet_mass_t,
                dv = c.delta_v_vacuum_mps.max(0.0) + 0.0, // never "-0"
                stock = if c.stock { 1 } else { 0 },
                desc = if c.description.is_empty() {
                    String::new()
                } else {
                    format!("<div class=\"desc\">{}</div>", esc(&c.description))
                },
            ));
        }
        if html.is_empty() {
            html = "<li class=\"empty\">no crafts in the library</li>".into();
        }
        list.set_inner_html(&html);
        self.render_launchpad_info();
        self.draw_thumbnails();
        for c in &self.crafts {
            self.mark_craft_research(c.id);
        }
    }

    /// The selected vehicle on the launch pad: blueprint, name, description and engineering report, with Edit,
    /// Orbit and Launch.
    fn render_launchpad_info(&self) {
        let Some(el) = self.doc.get_element_by_id("lp-info") else {
            return;
        };
        if let Some(window) = self.doc.get_element_by_id("lp-window") {
            window
                .class_list()
                .toggle_with_force("occupied", self.vessel_on_chosen_site().is_some())
                .ok();
        }
        // A vessel of ours on the pad: the original shows it in place of the vehicle list, with Recover and
        // Launch (which flies it).
        if let Some((vessel, name)) = self.vessel_on_chosen_site() {
            el.set_inner_html(&format!(
                "<div class=\"lp-occupant\" data-ose=\"lp-occupant\" data-ose-vessel=\"{vessel}\">                 <div class=\"lp-at\">Vessel at {site}</div><h3>{name}</h3>                 <p>Launch to take control of it again, or recover it to clear the pad.</p>                 <div class=\"lp-actions\"><button data-ose=\"lp-recover\" data-ose-lp-recover=\"{vessel}\">Recover</button>                 <button class=\"go\" data-ose=\"lp-fly\" data-ose-lp-fly=\"{vessel}\">Launch</button></div></div>",
                site = esc(&self.launch_site_name()),
                name = esc(&name),
            ));
            return;
        }
        if let Some(owner) = self.chosen_site().and_then(|s| s.occupied_by.clone()) {
            el.set_inner_html(&format!(
                "<div class=\"lp-occupant\" data-ose=\"lp-occupied\"><div class=\"lp-at\">{site}</div>                 <h3>In use by {owner}</h3><p>Choose another launch site.</p></div>",
                site = esc(&self.launch_site_name()),
                owner = esc(&owner),
            ));
            return;
        }
        let Some(c) = self
            .lp_selected
            .and_then(|id| self.crafts.iter().find(|c| c.id == id))
        else {
            el.set_inner_html("<div class=\"lp-empty\">Select a vehicle</div>");
            return;
        };
        let locked = self.locked_parts();
        let missing = self
            .craft_docs
            .get(&c.id)
            .map(|d| {
                d.parts
                    .iter()
                    .filter(|p| locked.contains(p.part_id.as_str()))
                    .count()
            })
            .unwrap_or(0);
        let control = self
            .craft_docs
            .get(&c.id)
            .map(|d| {
                d.parts.iter().any(|p| {
                    self.catalog
                        .get(&p.part_id)
                        .map(|cp| cp.crew_capacity > 0 || cp.category == "Pods")
                        .unwrap_or(false)
                })
            })
            .unwrap_or(true);
        let mut warn = String::new();
        if !control {
            warn.push_str(
                "<div class=\"warn\">Warning: no control. This vessel has no command module.</div>",
            );
        }
        if missing > 0 {
            warn.push_str(&format!(
                "<div class=\"warn\">Not researched yet: {missing} part{}.</div>",
                if missing == 1 { "" } else { "s" }
            ));
        }
        el.set_inner_html(&format!(
            "<div class=\"lp-blueprint\"><canvas width=\"388\" height=\"220\" data-ose-thumb=\"{id}\"></canvas></div>\
             <h3>{name}</h3><div class=\"lp-at\">At {site}</div>{desc}\
             <div class=\"lp-report\"><b>Engineering Report</b><dl>\
             <dt>Parts</dt><dd>{parts}</dd><dt>Stages</dt><dd>{stages}</dd><dt>Mass</dt><dd>{wet:.1} t</dd>\
             <dt>Delta-v (vacuum)</dt><dd>{dv:.0} m/s</dd></dl>{warn}</div>{crew}\
             <div class=\"lp-actions\"><button data-ose=\"lp-edit\" data-ose-craft-edit=\"{id}\">Edit Vehicle</button>\
             <button data-ose=\"lp-orbit\" data-ose-craft-orbit=\"{id}\" title=\"skip the ascent: put it straight into orbit\">Orbit</button>\
             <button class=\"go\" data-ose=\"lp-launch\" data-ose-craft-launch=\"{id}\">Launch</button></div>",
            id = c.id,
            site = esc(&self.launch_site_name()),
                name = esc(&c.name),
            // Some stock crafts carry the original's untranslated placeholder.
            desc = if c.description.is_empty()
                || c.description == "This should be a localized string"
            {
                String::new()
            } else {
                format!("<p>{}</p>", esc(&c.description))
            },
            crew = training::render_crew(&self.launch_crew(c.id), &self.roster),
            parts = c.parts,
            stages = c.stages,
            wet = c.wet_mass_t,
            dv = c.delta_v_vacuum_mps.max(0.0),
        ));
    }

    // ---- Tracking Station

    fn open_tracking(&mut self) {
        self.ftue("FTUE_Tracking_Station");
        self.tracking_open = true;
        self.show_menu(false);
        self.render_tracking();
    }

    fn track_focus(&mut self, id: u64) {
        let rb = self
            .scene
            .as_ref()
            .and_then(|s| s.vessel(id))
            .map(|v| v.reference_body as usize);
        if let Some(rb) = rb {
            self.follow_vessel(id, rb);
        }
    }

    /// The map's information panel: the vessel followed, or the body in focus.
    fn render_map_info(&self) {
        let Some(el) = self.doc.get_element_by_id("fh-map-info-body") else {
            return;
        };
        let html = match self.follow {
            Some(id) => self.vessel_map_info(id).unwrap_or_default(),
            None => self
                .body_card(self.camera.focus)
                .map(|c| tracking::render_body_info(&c, self.camera.focus))
                .unwrap_or_default(),
        };
        let key = format!("{}:{}", html.len(), hud::fnv(&html));
        if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
            el.set_inner_html(&html);
            el.set_attribute("data-ose-key", &key).ok();
        }
    }

    fn vessel_map_info(&self, id: u64) -> Option<String> {
        let rows = self.tracking_rows();
        let r = rows.iter().find(|r| r.id == id)?;
        let scene = self.scene.as_ref()?;
        let v = scene.vessel(id)?;
        let body = scene.bodies.get(v.reference_body as usize)?;
        let a = v.orbit.semi_major_axis_m;
        let ut = self.time.ut_at(now_ms());
        let f = v.flight.as_ref();
        // In the air or on the ground the speed over the surface, as the HUD gives it; in space the
        // orbital speed (vis-viva).
        let low = f.is_some_and(|f| {
            matches!(
                f.situation,
                ose_net::FlightSituation::Landed
                    | ose_net::FlightSituation::Splashed
                    | ose_net::FlightSituation::Flying
            )
        });
        let speed = match f {
            Some(f) if low => f.surface_speed_mps,
            _ => {
                let rad = (scene.vessel_position(v, ut)
                    - scene.position(v.reference_body as usize, ut))
                .length();
                (body.mu * (2.0 / rad - 1.0 / a)).max(0.0).sqrt()
            }
        };
        let extra = tracking::VesselExtra {
            speed_mps: speed,
            inclination_deg: v.orbit.inclination_deg,
            period_s: if a > 0.0 {
                std::f64::consts::TAU * (a.powi(3) / body.mu).sqrt()
            } else {
                f64::NAN
            },
            delta_v_mps: f.map(|f| {
                f.stage_list
                    .iter()
                    .map(|s| s.delta_v_now_mps.max(0.0))
                    .sum()
            }),
            power: f
                .filter(|f| f.electric_capacity > 0.0)
                .map(|f| (f.electric_charge, f.electric_capacity)),
            crew: f
                .map(|f| f.crew.iter().map(|c| c.1.clone()).collect())
                .unwrap_or_default(),
        };
        Some(tracking::render_vessel_map_info(r, &extra))
    }

    /// Every celestial body in hierarchy order (each followed by its moons), with its depth.
    fn body_tree(&self) -> Vec<(usize, String, usize)> {
        let Some(scene) = &self.scene else {
            return Vec::new();
        };
        let mut out = Vec::new();
        // Depth-first, each body's moons outward from it (by semi-major axis), as the original lists them.
        fn walk(
            bodies: &[ose_net::BodyInfo],
            parent: Option<u16>,
            depth: usize,
            out: &mut Vec<(usize, String, usize)>,
        ) {
            let sma = |b: &ose_net::BodyInfo| b.orbit.map(|o| o.semi_major_axis_m).unwrap_or(0.0);
            let mut kids: Vec<usize> = (0..bodies.len())
                .filter(|&i| bodies[i].parent == parent)
                .collect();
            kids.sort_by(|&a, &b| sma(&bodies[a]).total_cmp(&sma(&bodies[b])));
            for i in kids {
                out.push((i, bodies[i].id.clone(), depth));
                walk(bodies, Some(i as u16), depth + 1, out);
            }
        }
        walk(&scene.bodies, None, 0, &mut out);
        out
    }

    /// The information panel's figures for body `i`.
    fn body_card(&self, i: usize) -> Option<tracking::BodyCard> {
        let scene = self.scene.as_ref()?;
        let b = scene.bodies.get(i)?;
        let synopsis = self
            .loc
            .get(&format!("Menu/TrackingStation/Synopsis/{}", b.id))
            .cloned()
            .unwrap_or_default();
        Some(tracking::BodyCard {
            name: b.id.clone(),
            synopsis,
            is_star: b.is_star,
            radius_m: b.radius_m,
            mu: b.mu,
            soi_m: b.soi_radius_m,
            rotation_s: self
                .body_spins
                .get(i)
                .map(|s| s.rotation_period_s)
                .unwrap_or(0.0),
            atmosphere: b.has_atmosphere.then(|| {
                (
                    b.atmosphere_depth_m,
                    vab::surface_pressure_atm(&b.id),
                    matches!(b.id.as_str(), "Kerbin" | "Laythe"),
                )
            }),
            orbit: b.orbit.as_ref().and_then(|o| {
                let p = scene.bodies.get(usize::from(b.parent?))?;
                Some((
                    p.id.clone(),
                    p.mu,
                    o.semi_major_axis_m,
                    o.eccentricity,
                    o.inclination_deg,
                ))
            }),
        })
    }

    fn tracking_rows(&self) -> Vec<tracking::Row> {
        let Some(scene) = &self.scene else {
            return Vec::new();
        };
        let ut = self.time.ut_at(now_ms());
        scene
            .vessels
            .iter()
            // a wreck is gone (the server removes it shortly after the crash)
            .filter(|v| v.situation() != Some(ose_net::FlightSituation::Crashed))
            .filter_map(|v| {
                let body = scene.bodies.get(v.reference_body as usize)?;
                let orbit = scene::orbit_from(body.mu, &v.orbit);
                let (pe, ap) = (orbit.periapsis(), orbit.apoapsis());
                let atmo = if body.has_atmosphere {
                    body.atmosphere_depth_m
                } else {
                    0.0
                };
                let owner = v.owner.and_then(|o| {
                    self.campaign
                        .as_ref()
                        .and_then(|(_, m)| m.iter().find(|m| m.player_id == o))
                });
                let altitude = v.altitude_m().unwrap_or_else(|| {
                    let rb = v.reference_body as usize;
                    (scene.vessel_position(v, ut) - scene.position(rb, ut)).length() - body.radius_m
                });
                Some(tracking::Row {
                    favorite: self
                        .ts_favorites
                        .contains(&tracking::favorite_key(Some(v.id), None).unwrap_or_default()),
                    id: v.id,
                    name: v.name.clone(),
                    mine: v.owner.is_some() && v.owner == self.player_id,
                    can_fly: self.can_fly(v),
                    body: body.id.clone(),
                    situation: tracking::situation(v, body.radius_m, atmo, pe),
                    altitude_m: altitude,
                    apoapsis_m: ap - body.radius_m,
                    periapsis_m: pe - body.radius_m,
                    owner: owner.map(|m| m.display_name.clone()).unwrap_or_default(),
                    owner_rgb: owner
                        .map(|m| {
                            let [r, g, b] = hud::player_rgb(m);
                            format!("#{r:02x}{g:02x}{b:02x}")
                        })
                        .unwrap_or_default(),
                    kind: if v.is_eva() {
                        "eva"
                    } else if v.name.ends_with(" flag") {
                        "flag"
                    } else if v.name.ends_with(" debris") {
                        "debris"
                    } else {
                        "vessel"
                    },
                })
            })
            .collect()
    }

    /// Ask the server for the colonies (the Colonies tab), at most every 3 s.
    fn ask_colonies(&mut self, now: f64) {
        if now - self.colonies_asked_ms < 3000.0 {
            return;
        }
        self.colonies_asked_ms = now;
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::ColoniesInfo);
        }
    }

    /// Ask the server for the routes, proving flights and depots, at most every 3 s.
    fn ask_routes(&mut self, now: f64) {
        if now - self.routes_asked_ms < 3000.0 {
            return;
        }
        self.routes_asked_ms = now;
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::RoutesInfo);
        }
    }

    /// The Routes tab: routes, proving flights and depots, and the picked route's or recording's card.
    fn render_routes_tab(&mut self) {
        let gone = match self.ts_route_pick {
            Some(routes_ui::Pick::Route(id)) => !self.routes.iter().any(|r| r.id == id),
            Some(routes_ui::Pick::Recording(id)) => {
                !self.route_recordings.iter().any(|p| p.id == id)
            }
            None => false,
        };
        if gone {
            self.ts_route_pick = None;
        }
        let list = routes_ui::render_list(
            &self.routes,
            &self.route_recordings,
            &self.depots,
            self.ts_route_pick,
        );
        let info = match self.ts_route_pick {
            Some(routes_ui::Pick::Route(id)) => self
                .routes
                .iter()
                .find(|r| r.id == id)
                .map(|r| routes_ui::render_route(r, &self.depots, self.time.ut_at(now_ms()))),
            Some(routes_ui::Pick::Recording(id)) => {
                self.route_recordings.iter().find(|p| p.id == id).map(|p| {
                    let made = self.routes.iter().any(|r| r.recording == id);
                    routes_ui::render_recording(p, self.player_id, made)
                })
            }
            None => None,
        }
        .unwrap_or_else(|| {
            "<div class=\"ts-hint\">Select a route or a proving flight</div>".into()
        });
        for (id, html) in [
            ("ts-list", list),
            ("ts-info", info),
            ("ts-filters", String::new()),
        ] {
            if let Some(el) = self.doc.get_element_by_id(id) {
                let key = format!("{}:{}", html.len(), hud::fnv(&html));
                if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
                    el.set_inner_html(&html);
                    el.set_attribute("data-ose-key", &key).ok();
                }
            }
        }
        for (id, on) in [
            ("ts-tab-all", false),
            ("ts-tab-mine", false),
            ("ts-tab-favorites", false),
            ("ts-tab-colonies", false),
            ("ts-tab-routes", true),
        ] {
            if let Some(el) = self.doc.get_element_by_id(id) {
                el.class_list().toggle_with_force("on", on).ok();
            }
        }
    }

    /// A click on one of the routes controls in the tracking station; false when it was not one.
    fn route_click(&mut self, el: &Element) -> bool {
        let attr = |name: &str| {
            el.closest(&format!("[{name}]"))
                .ok()
                .flatten()
                .and_then(|e| e.get_attribute(name))
        };
        let num = |name: &str| attr(name).and_then(|s| s.parse::<u64>().ok());
        let msg = if let Some(id) = num("data-ose-route-pause") {
            let paused = attr("data-ose-paused").as_deref() == Some("true");
            Some(ClientMessage::PauseRoute {
                id,
                paused: !paused,
            })
        } else if let Some(id) = num("data-ose-route-delete") {
            let name = self
                .routes
                .iter()
                .find(|r| r.id == id)
                .map(|r| r.name.clone())
                .unwrap_or_default();
            let sure = web_sys::window()
                .and_then(|w| {
                    w.confirm_with_message(&format!(
                        "Delete the route {name}? A run on its way is left where it is."
                    ))
                    .ok()
                })
                .unwrap_or(false);
            sure.then_some(ClientMessage::DeleteRoute { id })
        } else if let Some(id) = num("data-ose-route-end") {
            let when = match attr("data-ose-end").as_deref() {
                Some("Stay") => RouteEnd::Stay,
                Some("Return") => RouteEnd::Return,
                Some("LetGo") => RouteEnd::LetGo,
                _ => RouteEnd::Rotate,
            };
            Some(ClientMessage::SetRouteEnd { id, when })
        } else if let Some(id) = num("data-ose-route-stayed") {
            let what = match attr("data-ose-what").as_deref() {
                Some("SendHome") => StayedRun::SendHome,
                Some("LetGo") => StayedRun::LetGo,
                _ => StayedRun::Keep,
            };
            Some(ClientMessage::RouteStayed { id, what })
        } else if let Some(id) = num("data-ose-rec-route") {
            let name = self
                .doc
                .get_element_by_id("rt-name")
                .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
                .map(|i| i.value().trim().to_string())
                .unwrap_or_default();
            Some(ClientMessage::CreateRoute {
                recording: id,
                name,
            })
        } else if let Some(id) = num("data-ose-rec-forget") {
            Some(ClientMessage::ForgetRecording { id })
        } else if num("data-ose-rec-stop").is_some() {
            Some(ClientMessage::StopRecording)
        } else if let Some(vessel) = num("data-ose-rec-start") {
            Some(ClientMessage::RecordRoute { vessel })
        } else if let Some(vessel) = num("data-ose-depot") {
            let depot = attr("data-ose-depot-on").as_deref() == Some("true");
            Some(ClientMessage::SetDepot { vessel, depot })
        } else if let Some(id) = num("data-ose-route") {
            self.ts_route_pick = Some(routes_ui::Pick::Route(id));
            self.render_tracking();
            return true;
        } else if let Some(id) = num("data-ose-recording") {
            self.ts_route_pick = Some(routes_ui::Pick::Recording(id));
            self.render_tracking();
            return true;
        } else {
            // typing a route name is not a click on the list behind it
            return el.closest("#rt-name").ok().flatten().is_some();
        };
        if let (Some(msg), Some(ws)) = (msg, &self.ws) {
            send(ws, &msg);
        }
        true
    }

    /// The Colonies tab: the list and the picked colony's card.
    fn render_colonies_tab(&mut self) {
        if self
            .ts_colony
            .is_some_and(|id| !self.colonies.iter().any(|c| c.id == id))
        {
            self.ts_colony = None;
        }
        let list = colonies_ui::render_list(&self.colonies, self.ts_colony);
        let info = match self
            .ts_colony
            .and_then(|id| self.colonies.iter().find(|c| c.id == id))
        {
            Some(c) => colonies_ui::render_info(c, self.player_id),
            None => "<div class=\"ts-hint\">Select a colony</div>".to_string(),
        };
        for (id, html) in [
            ("ts-list", list),
            ("ts-info", info),
            ("ts-filters", String::new()),
        ] {
            if let Some(el) = self.doc.get_element_by_id(id) {
                let key = format!("{}:{}", html.len(), hud::fnv(&html));
                if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
                    el.set_inner_html(&html);
                    el.set_attribute("data-ose-key", &key).ok();
                }
            }
        }
        for (id, on) in [
            ("ts-tab-all", false),
            ("ts-tab-mine", false),
            ("ts-tab-favorites", false),
            ("ts-tab-colonies", true),
        ] {
            if let Some(el) = self.doc.get_element_by_id(id) {
                el.class_list().toggle_with_force("on", on).ok();
            }
        }
    }

    fn render_tracking(&mut self) {
        self.ts_rendered_ms = now_ms();
        if self.ts_routes {
            self.render_routes_tab();
            return;
        }
        if let Some(el) = self.doc.get_element_by_id("ts-tab-routes") {
            el.class_list().toggle_with_force("on", false).ok();
        }
        if self.ts_colonies {
            self.render_colonies_tab();
            return;
        }
        if let Some(el) = self.doc.get_element_by_id("ts-tab-colonies") {
            el.class_list().toggle_with_force("on", false).ok();
        }
        let rows = self.tracking_rows();
        if let Some(el) = self.doc.get_element_by_id("ts-list") {
            // KSP2's object picker search (`Search for "Mun"`): names or object types
            let query = input_string(&self.doc, "ts-search").unwrap_or_default();
            let favs = &self.ts_favorites;
            let fav_body = |name: &str| {
                favs.contains(&tracking::favorite_key(None, Some(name)).unwrap_or_default())
            };
            let mut found = tracking::search_rows(&rows, &query);
            let mut bodies = tracking::search_bodies(&self.body_tree(), &query);
            // KSP2's Favorites (`ObjectPickerSortType.SortByFavorites`): only the objects marked with a middle click
            if self.ts_favorites_only {
                found.retain(|r| r.favorite);
                bodies.retain(|b| fav_body(&b.1));
            }
            let mut html = if self.ts_favorites_only && found.is_empty() && bodies.is_empty() {
                format!(
                    "<li class=\"ts-empty\" data-ose=\"ts-empty-favorites\">{}</li>",
                    tracking::EMPTY_FAVORITES
                )
            } else {
                let mut html = tracking::render_list(
                    &found,
                    self.ts_selected,
                    self.ts_mine_only,
                    &self.ts_hidden,
                );
                html.push_str(&tracking::render_body_list(
                    &bodies,
                    self.ts_body,
                    &fav_body,
                ));
                html
            };
            if self.ts_favorites_only {
                html = html.replace("<li class=\"ts-empty\">no vessels being tracked</li>", "");
            }
            // The list is redrawn twice a second; only touch the page when it changed (keeps hover and scroll).
            let key = format!("{}:{}", html.len(), hud::fnv(&html));
            if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
                el.set_inner_html(&html);
                el.set_attribute("data-ose-key", &key).ok();
            }
        }
        if let Some(el) = self.doc.get_element_by_id("ts-filters") {
            let html = tracking::render_filters(&rows, &self.ts_hidden);
            if el.inner_html() != html {
                el.set_inner_html(&html);
            }
        }
        for (id, on) in [
            ("ts-tab-all", !self.ts_mine_only && !self.ts_favorites_only),
            ("ts-tab-mine", self.ts_mine_only && !self.ts_favorites_only),
            ("ts-tab-favorites", self.ts_favorites_only),
        ] {
            if let Some(el) = self.doc.get_element_by_id(id) {
                el.class_list().toggle_with_force("on", on).ok();
            }
        }
        if let Some(el) = self.doc.get_element_by_id("ts-info") {
            let html = match (
                self.ts_selected
                    .and_then(|id| rows.iter().find(|r| r.id == id)),
                self.ts_body.and_then(|i| self.body_card(i)),
            ) {
                (Some(r), _) => {
                    let mut html = tracking::render_info(r);
                    let recording = self
                        .route_recordings
                        .iter()
                        .any(|p| Some(p.player) == self.player_id && p.state == "Recording");
                    let depot = self.depots.iter().any(|d| d.vessel == Some(r.id));
                    html.push_str(&routes_ui::vessel_actions(r.id, depot, r.mine, recording));
                    html
                }
                (None, Some(card)) => tracking::render_body_info(&card, self.ts_body.unwrap_or(0)),
                _ => "<div class=\"ts-hint\">Select a vessel or a celestial body</div>".to_string(),
            };
            let key = format!("{}:{}", html.len(), hud::fnv(&html));
            if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
                el.set_inner_html(&html);
                el.set_attribute("data-ose-key", &key).ok();
            }
        }
    }

    /// Show or hide the station and refresh it twice a second while it is open.
    fn update_tracking(&mut self, now: f64) {
        if let Some(b) = self.doc.body() {
            b.class_list()
                .toggle_with_force("map-view", self.map_mode && self.flying.is_some())
                .ok();
        }
        let visible = self.tracking_open && self.flying.is_none() && self.in_session;
        if let Some(el) = self.doc.get_element_by_id("tracking") {
            el.class_list().toggle_with_force("open", visible).ok();
        }
        // the colony markers on the map and in flight: the server tells everyone of a founding or an abandonment, and this
        // catches a colony founded before the client joined
        let map_shown = visible || self.flying.is_some();
        if map_shown && !self.ts_colonies && now - self.colonies_asked_ms > COLONIES_MAP_REFRESH_MS
        {
            self.ask_colonies(now);
        }
        if visible && now - self.ts_rendered_ms > 500.0 {
            if self.ts_colonies {
                self.ask_colonies(now);
            }
            // the routes (for the vessel card's depot button too), every 3 s while the station is open
            self.ask_routes(now);
            self.render_tracking();
        }
    }

    fn draw_thumbnails(&self) {
        let ids: Vec<u64> = self.craft_docs.keys().copied().collect();
        for id in ids {
            self.draw_thumbnail(id);
        }
    }

    /// Paint the side-view silhouette of a library craft into its list canvas, if that canvas is on screen.
    fn draw_thumbnail(&self, id: u64) {
        let Some(craft) = self.craft_docs.get(&id) else {
            return;
        };
        let Ok(all) = self
            .doc
            .query_selector_all(&format!("canvas[data-ose-thumb=\"{id}\"]"))
        else {
            return;
        };
        for i in 0..all.length() {
            if let Some(canvas) = all
                .item(i)
                .and_then(|n| n.dyn_into::<HtmlCanvasElement>().ok())
            {
                self.paint_thumbnail(craft, &canvas);
            }
        }
    }

    fn paint_thumbnail(&self, craft: &ose_data::craft::Craft, canvas: &HtmlCanvasElement) {
        let Ok(Some(ctx)) = canvas.get_context("2d") else {
            return;
        };
        let Ok(ctx) = ctx.dyn_into::<CanvasRenderingContext2d>() else {
            return;
        };
        let sizes = &self.part_sizes;
        let size_of = |pid: &str| sizes.get(pid).copied();
        let Some((boxes, bounds)) = thumb::layout(craft, &size_of) else {
            return;
        };
        let (w, h) = (canvas.width() as f64, canvas.height() as f64);
        ctx.clear_rect(0.0, 0.0, w, h);
        let to_px = thumb::fit(&bounds, w, h, 6.0);
        let stages = craft.stages.len().max(1) as f64;
        for b in &boxes {
            let (x0, y0) = to_px(b.min.x, b.max.y);
            let (x1, y1) = to_px(b.max.x, b.min.y);
            // Later stages (fired first) darker, so the stack reads top to bottom.
            let t = if b.stage < 0 {
                1.0
            } else {
                1.0 - 0.5 * (b.stage as f64 / stages).min(1.0)
            };
            let c = (120.0 + 100.0 * t) as u32;
            ctx.set_fill_style_str(&format!(
                "rgb({c},{},{})",
                (c as f64 * 0.95) as u32,
                (c as f64 * 1.05).min(255.0) as u32
            ));
            ctx.set_stroke_style_str("#2c3d63");
            ctx.fill_rect(x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0));
            ctx.stroke_rect(x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0));
        }
        canvas
            .set_attribute("data-ose-thumb-parts", &boxes.len().to_string())
            .ok();
    }

    /// The chosen launch site's name (Launchpad 1 when none is chosen or the server has not listed them).
    fn launch_site_name(&self) -> String {
        let id = self.launch_site.as_deref().unwrap_or("LaunchPad_1");
        self.launch_sites
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "Launchpad 1".to_string())
    }

    /// The chosen launch site as the server last listed it.
    fn chosen_site(&self) -> Option<&ose_net::LaunchSite> {
        let id = self.launch_site.as_deref().unwrap_or("LaunchPad_1");
        self.launch_sites.iter().find(|s| s.id == id)
    }

    /// Whether the vessel standing on a launch site is the player's own.
    fn site_is_mine(&self, site: &ose_net::LaunchSite) -> bool {
        let Some(vessel) = site.occupant else {
            return false;
        };
        match self.scene.as_ref().and_then(|s| s.vessel(vessel)) {
            Some(v) => v.owner.is_some() && v.owner == self.player_id,
            // before the vessel list arrives: the owner's display name is ours
            None => site.occupied_by.as_deref() == Some(self.player_name.as_str()),
        }
    }

    /// The player's own vessel on the chosen launch site (`LaunchpadDialog`: "Vessel at Launchpad 1").
    fn vessel_on_chosen_site(&self) -> Option<(u64, String)> {
        let site = self.chosen_site()?;
        if !self.site_is_mine(site) {
            return None;
        }
        Some((
            site.occupant?,
            site.occupant_name
                .clone()
                .unwrap_or_else(|| "Vessel".into()),
        ))
    }

    /// Take control of the vessel standing on the launch site (`TakeControlOfVesselAtLauchsite`): back into
    /// the flight view on it, as the original's Launch does while its pad is occupied.
    fn fly_vessel_on_site(&mut self, vessel: u64) {
        self.pending_launch = None;
        self.tracking_open = false;
        let craft = stored(&self.craft_link_key(vessel)).and_then(|c| c.parse::<u64>().ok());
        self.start_flight(vessel, craft);
        self.show_menu(false);
        if let Some(name) = self.vessel_name(vessel) {
            hud::push(&self.doc, &format!("Switched to {name}"), "passive");
        }
    }

    /// Fill the launch-site choosers (VAB header and launch pad dialog) from the server's list.
    fn render_launch_sites(&self) {
        let chosen = self.launch_site.clone().unwrap_or_default();
        let mut html = String::new();
        for s in &self.launch_sites {
            html.push_str(&format!(
                "<option value=\"{id}\"{sel}{disabled}>{name}  -  {status}</option>",
                disabled = if s.occupied_by.is_some() && !self.site_is_mine(s) {
                    " disabled"
                } else {
                    ""
                },
                status = esc(&match (&s.occupied_by, &s.occupant_name) {
                    (Some(_), Some(vessel)) if self.site_is_mine(s) => format!("Your {vessel}"),
                    (Some(name), _) => format!("In use by {name}"),
                    _ => "Available".into(),
                }),
                id = esc(&s.id),
                sel = if s.id == chosen || (chosen.is_empty() && s.id == "LaunchPad_1") {
                    " selected"
                } else {
                    ""
                },
                name = esc(&s.name),
            ));
        }
        // The launch dialog is titled after the site, as the original's is.
        set_text(&self.doc, "lp-title", &self.launch_site_name());
        self.render_launchpad_info();
        for id in ["vab-site", "lp-site"] {
            if let Some(el) = self.doc.get_element_by_id(id) {
                el.set_inner_html(&html);
                if let Ok(e) = el.clone().dyn_into::<HtmlElement>() {
                    e.style()
                        .set_property("display", if html.is_empty() { "none" } else { "" })
                        .ok();
                }
            }
        }
    }

    /// Roll a library craft out to the chosen launch site (the original's launch: landed, engines off).
    /// Planes and rovers start level on the runway, as the original's do: a craft laid along the floor or
    /// with rover wheels.
    fn runway_craft(&self, id: u64) -> bool {
        self.craft_docs.get(&id).is_some_and(|c| {
            c.parts.iter().any(|p| p.part_id.starts_with("wheel_"))
                || vab::Editor::from_craft(c.clone()).is_plane()
        })
    }

    fn launch_craft(&mut self, id: u64) {
        // A vessel of ours still on the pad: the original's VAB asks to clear the launchpad first and rolls
        // the new craft out after (`ObjectAssemblyBuilder.HandleOccupiedLaunchpadWarningModal`,
        // `ClearAndLaunch`). Flying the old vessel instead put an earlier, edited craft on screen with the
        // new craft's parts missing.
        if let Some((_, name)) = self.vessel_on_chosen_site() {
            let sure = web_sys::window()
                .and_then(|w| {
                    w.confirm_with_message(&format!(
                        "Selected launchpad is occupied by your {name}. Do you want to clear the launchpad?"
                    ))
                    .ok()
                })
                .unwrap_or(true);
            if !sure {
                return;
            }
            let site = self.chosen_site().map(|s| s.id.clone());
            if let Some(ws) = &self.ws {
                self.launch_after_clear = Some(id);
                send(ws, &ClientMessage::ClearLaunchSite { site });
            }
            return;
        }
        let on_pad = !self
            .launch_site
            .as_deref()
            .is_some_and(|s| s.starts_with("Runway"));
        // This launch only: the chosen site stays for the next rocket.
        let site = if on_pad
            && self.runway_craft(id)
            && self.launch_sites.iter().any(|s| s.id == "Runway_1")
        {
            hud::push(
                &self.doc,
                "Planes and rovers start on the runway",
                "passive",
            );
            Some("Runway_1".to_string())
        } else {
            self.launch_site.clone()
        };
        set_text(&self.doc, "menu-note", "rolling out to the launch pad...");
        self.pending_launch = Some(id);
        if let Some(ws) = &self.ws {
            send(
                ws,
                &ClientMessage::LaunchSavedAt {
                    id,
                    site,
                    // The server fills the seats itself unless the player chose the crew for this craft (a
                    // client-side fill could name a Kerbal the server has just sent flying).
                    crew: (self.lp_crew_for == Some(id) && !self.roster.is_empty())
                        .then(|| self.launch_crew(id)),
                },
            );
        }
        // The picks were for this launch; the next one starts from the roster again.
        self.lp_crew_for = None;
    }

    /// Put a library craft straight into orbit (the earlier shortcut, kept for testing orbits).
    fn launch_craft_to_orbit(&mut self, id: u64) {
        let altitude_m = input_value(&self.doc, "launch-altitude").unwrap_or(100.0) * 1000.0;
        set_text(&self.doc, "menu-note", "launching to orbit...");
        self.pending_launch = Some(id);
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::LaunchSavedCraft { id, altitude_m });
        }
    }

    // ---- Flight

    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn flight_active(&self) -> bool {
        self.flying.is_some()
            && !self.map_mode
            && self
                .doc
                .get_element_by_id("menu")
                .map(|m| m.class_list().contains("hidden"))
                .unwrap_or(false)
    }

    /// The Game Menu is open over a view (it is an overlay: what it was opened over keeps drawing behind it).
    fn paused_over(&self, screens: &[&str]) -> bool {
        self.screen_open("paused") && self.paused_from.get().is_some_and(|s| screens.contains(&s))
    }

    /// The flight view is on screen, alone or behind the Game Menu.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn flight_visible(&self) -> bool {
        self.flight_active()
            || (self.flying.is_some()
                && !self.map_mode
                && self.screen_open("paused")
                && self.paused_from.get().is_none())
    }

    /// The VAB is on screen, alone or behind the Game Menu.
    fn vab_visible(&self) -> bool {
        self.vab_active() || self.paused_over(&["vab"])
    }

    /// The KSC (or its launch pad view) is on screen, alone or behind the Game Menu.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn ksc_visible(&self) -> bool {
        self.ksc_active() || self.launchpad_active() || self.paused_over(&["ksc", "launchpad"])
    }

    fn start_flight(&mut self, vessel: u64, craft_id: Option<u64>) {
        self.rdv_release();
        self.ftue("FTUE_Flight");
        self.carried.clear();
        self.lesson_event("VesselCreatedMessage");
        self.lesson_event("LaunchSequenceInitiatedMessage");
        self.flying = Some(vessel);
        self.take_control_if_free();
        self.running.clear();
        self.request_science_inventory();
        self.rdv_start(vessel);
        // The server keeps a target per vessel; the one picked carries over to the vessel flown now.
        if self.target == Some(ose_net::TargetId::Vessel(vessel)) {
            self.target = None;
        }
        self.send_target();
        self.flight_craft = craft_id
            .and_then(|c| self.craft_docs.get(&c))
            .map(|craft| ose_data::craft::level_layout(craft).unwrap_or_else(|| craft.clone()));
        self.flight_craft_id = craft_id;
        // A craft not fetched yet (launched from another screen, or after a reload): ask for it; the flight
        // view draws it when it arrives.
        if let (None, Some(c), Some(ws)) = (&self.flight_craft, craft_id, &self.ws) {
            send(ws, &ClientMessage::GetCraft { id: c });
        }
        if let Some(c) = craft_id {
            store(&self.craft_link_key(vessel), &c.to_string());
        }
        self.map_mode = false;
        self.throttle = 0.0;
        self.attitude = ose_net::AttitudeMode::Up;
        self.adopt_attitude = true;
        self.follow = Some(vessel);
        if let Some(el) = self.doc.get_element_by_id("flight-hud") {
            el.class_list().add_1("open").ok();
            el.set_attribute("data-ose-vessel", &vessel.to_string())
                .ok();
        }
    }

    /// Tell the server which vessel this view follows when that changes: the vessels near it come in full
    /// detail, the rest without their per-part lists.
    fn sync_viewing(&mut self) {
        let now = self.flying.or(self.follow);
        // Only a signed-in session may send it: before Hello the server refuses any other message and
        // closes the socket (which used to drop the sign-in screen's preconnection).
        if self.viewing_sent == Some(now) || self.player_id.is_none() {
            return;
        }
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::Viewing { vessel: now });
            self.viewing_sent = Some(now);
        }
    }

    /// The other player piloting `vessel` now (only one player pilots a vessel; the others ride along).
    fn pilot_of(&self, vessel: u64) -> Option<&str> {
        let (_, members) = self.campaign.as_ref()?;
        members
            .iter()
            .find(|m| m.online && m.flying == Some(vessel) && Some(m.player_id) != self.player_id)
            .map(|m| m.display_name.as_str())
    }

    /// Pilot the vessel in view when nobody else does (when it is entered, and when its pilot lets go), and
    /// say who does otherwise.
    fn take_control_if_free(&mut self) {
        let Some(vessel) = self.flying else { return };
        let pilot = self.pilot_of(vessel).map(str::to_string);
        set_text(
            &self.doc,
            "fh-pilot",
            &pilot
                .as_ref()
                .map(|p| format!("Riding along: {p} is piloting"))
                .unwrap_or_default(),
        );
        if let Some(el) = self.doc.get_element_by_id("flight-hud") {
            if pilot.is_some() {
                el.set_attribute("data-ose-passenger", "true").ok();
            } else {
                el.remove_attribute("data-ose-passenger").ok();
            }
        }
        if pilot.is_some() {
            return;
        }
        let mine = self.campaign.as_ref().and_then(|(_, members)| {
            members
                .iter()
                .find(|m| Some(m.player_id) == self.player_id)
                .and_then(|m| m.flying)
        });
        if mine != Some(vessel) {
            if let Some(ws) = &self.ws {
                send(ws, &ClientMessage::TakeControl { vessel });
            }
        }
    }

    fn end_flight(&mut self) {
        self.rdv_release();
        if self.flying.is_some() {
            if let Some(ws) = &self.ws {
                send(ws, &ClientMessage::ReleaseControl);
            }
        }
        self.flying = None;
        self.crash_report_due.set(None);
        self.flight_craft = None;
        if let Some(el) = self.doc.get_element_by_id("flight-hud") {
            el.class_list().remove_1("open").ok();
        }
    }

    fn request_science_inventory(&self) {
        if let (Some(ws), Some(vessel)) = (&self.ws, self.flying) {
            send(ws, &ClientMessage::ScienceInventory { vessel });
        }
    }

    fn send_controls(&mut self) {
        let Some(vessel) = self.flying else { return };
        if self.pilot_of(vessel).is_some() {
            self.controls_dirty = false;
            return;
        }
        if let Some(ws) = &self.ws {
            self.controls_dirty = false;
            send(
                ws,
                &ClientMessage::SetControls {
                    vessel,
                    throttle: self.throttle,
                    attitude: self.attitude,
                },
            );
        }
    }

    /// Parts the campaign has not researched (empty in sandbox or before the science state arrives): every
    /// part no researched node unlocks, those no node unlocks at all included, as the server counts them.
    fn locked_parts(&self) -> std::collections::HashSet<String> {
        if !self.science.as_ref().map(|s| s.tech_tree).unwrap_or(false) {
            return Default::default();
        }
        let unlocked: std::collections::HashSet<&str> = self
            .tech
            .iter()
            .filter(|n| self.researched.contains(&n.id))
            .flat_map(|n| n.parts.iter().map(|p| p.as_str()))
            .collect();
        self.catalog
            .keys()
            .filter(|id| !unlocked.contains(id.as_str()))
            .cloned()
            .collect()
    }

    /// Grey out a launch pad entry whose craft uses parts the campaign has not researched (the pad refuses it).
    fn mark_craft_research(&self, id: u64) {
        let Some(craft) = self.craft_docs.get(&id) else {
            return;
        };
        let locked = self.locked_parts();
        let missing: Vec<&str> = craft
            .parts
            .iter()
            .map(|p| p.part_id.as_str())
            .filter(|p| locked.contains(*p))
            .collect();
        if let Ok(Some(li)) = self
            .doc
            .query_selector(&format!("#crafts li[data-ose-id=\"{id}\"]"))
        {
            li.class_list()
                .toggle_with_force("locked", !missing.is_empty())
                .ok();
            if missing.is_empty() {
                li.remove_attribute("title").ok();
            } else {
                li.set_attribute(
                    "title",
                    &format!("not researched yet: {} parts", missing.len()),
                )
                .ok();
            }
        }
    }

    /// Crew actions from the flight HUD: EVA, board the nearest craft, plant a flag, undock.
    fn crew_action(&self, id: &str) {
        let Some(vessel) = self.flying else { return };
        let Some(ws) = &self.ws else { return };
        let msg = match id {
            "fh-grab" => {
                send(
                    ws,
                    &ClientMessage::EvaControls {
                        vessel,
                        run: false,
                        jump: false,
                        grab: true,
                        climb: 0.0,
                    },
                );
                return;
            }
            "fh-eva" => {
                self.crew_eva(None);
                return;
            }
            "fh-board" => {
                let Some(target) = self.board_candidate() else {
                    set_text(&self.doc, "fh-note", "no craft within reach to board");
                    return;
                };
                self.board_target.set(Some(target));
                hud::dismiss(&self.doc, LADDER_HINT);
                ClientMessage::Board { vessel, target }
            }
            "fh-flag" => {
                #[cfg(target_arch = "wasm32")]
                self.flight3d.plant_flag(now_ms());
                ClientMessage::PlantFlag { vessel }
            }
            "fh-takeflag" => {
                let Some(flag) = self.flag_candidate() else {
                    set_text(&self.doc, "fh-note", "no flag within reach");
                    return;
                };
                ClientMessage::TakeFlag { vessel, flag }
            }
            _ => ClientMessage::Undock { vessel, port: None },
        };
        self.crew_pending.set(Some(match id {
            "fh-eva" => "fh-eva",
            "fh-board" => "fh-board",
            "fh-flag" => "fh-flag",
            "fh-takeflag" => "fh-takeflag",
            _ => "fh-undock",
        }));
        send(ws, &msg);
    }

    /// Send a Kerbal of the flown vessel out on EVA (`None`: whoever the server picks).
    fn crew_eva(&self, kerbal: Option<String>) {
        let Some(vessel) = self.flying else { return };
        let Some(ws) = &self.ws else { return };
        // KSP2's crew portraits disable EVA while time warps at any rate (`IVAPortraits`).
        if self.time.warp > 1 {
            self.warp_blocked_note(EVA_BLOCKED_BY_WARP);
            return;
        }
        self.ftue("FTUE_First_EVA");
        self.crew_pending.set(Some("fh-eva"));
        send(ws, &ClientMessage::GoEva { vessel, kerbal });
    }

    /// The nearest other vessel (not a Kerbal or a flag) within 10 m of the Kerbal flown.
    fn board_candidate(&self) -> Option<u64> {
        let scene = self.scene.as_ref()?;
        let me = scene.vessel(self.flying?)?;
        if let Some((parent, _)) = me.flight.as_ref().and_then(|f| f.on_ladder) {
            return Some(parent);
        }
        let ut = self.time.ut_at(now_ms());
        let here = scene.vessel_position(me, ut);
        scene
            .vessels
            .iter()
            .filter(|v| v.id != me.id && v.reference_body == me.reference_body)
            .filter(|v| !v.flight.as_ref().is_some_and(|f| f.eva) && !v.name.ends_with(" flag"))
            .map(|v| (v.id, (scene.vessel_position(v, ut) - here).length()))
            .filter(|(_, d)| *d < 10.0)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(id, _)| id)
    }

    /// The nearest planted flag within a Kerbal's reach (`ose_sim::crew::FLAG_REACH_M`, 6 m) of the flown
    /// Kerbal, to take down.
    fn flag_candidate(&self) -> Option<u64> {
        let scene = self.scene.as_ref()?;
        let me = scene.vessel(self.flying?)?;
        let ut = self.time.ut_at(now_ms());
        let here = scene.vessel_position(me, ut);
        scene
            .vessels
            .iter()
            .filter(|v| v.id != me.id && v.reference_body == me.reference_body)
            .filter(|v| v.name.ends_with(" flag"))
            .map(|v| (v.id, (scene.vessel_position(v, ut) - here).length()))
            .filter(|(_, d)| *d < 6.0)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(id, _)| id)
    }

    /// A label OSE writes itself, in the player's language: the game's `term`, or OSE's own English (`own`).
    fn tr(&self, term: &str, own: &str) -> String {
        i18n::pick_text(&self.loc, term, own, self.lang == "en").to_string()
    }

    /// Part names in the chosen language (the game's `Parts/Title/<id>`); in English only parts the catalog
    /// left untitled change, and switching back puts the catalog's own names back.
    fn localize_parts(&mut self) {
        let english = self.lang == "en";
        let loc = &self.loc;
        for p in self.catalog.values_mut() {
            let own = self
                .part_titles
                .entry(p.id.clone())
                .or_insert_with(|| p.title.clone())
                .clone();
            let term = loc.get(&format!("Parts/Title/{}", p.id));
            p.title = match term {
                Some(t) if !english || own.is_empty() || own == p.id => t.clone(),
                _ => own,
            };
        }
    }

    /// The free stack nodes a held part can snap to: none for a part that only goes on another's side
    /// (wings, radial decouplers), which goes where the pointer meets a part instead.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn snap_nodes(
        &self,
        held: Option<&str>,
    ) -> Vec<(usize, String, ose_math::DVec3, ose_math::DVec3)> {
        let stacks = held
            .and_then(|id| self.catalog.get(id))
            .is_none_or(|s| s.attach_nodes.iter().any(vab::PartSpec::is_stack_node))
            && !(self.keys.is("AltLeft") || self.keys.is("AltRight"));
        if stacks {
            self.editor.free_nodes(&self.catalog)
        } else {
            Vec::new()
        }
    }

    /// The parts manager window: the parts still on the flown vessel (staged-off ones gone), by name.
    fn render_parts_manager(&self) {
        let Some(el) = self.doc.get_element_by_id("fh-parts-list") else {
            return;
        };
        let open = self
            .doc
            .get_element_by_id("fh-parts")
            .is_some_and(|e| e.class_list().contains("open"));
        if !open {
            return;
        }
        let Some(craft) = &self.flight_craft else {
            el.set_inner_html("");
            return;
        };
        let fired = self
            .flying
            .and_then(|id| self.scene.as_ref()?.vessel(id))
            .and_then(|v| v.flight.as_ref())
            .map(|f| f.stage as usize)
            .unwrap_or(0);
        let catalog = &self.catalog;
        let gone: Vec<bool> = self
            .flight_present(craft, fired)
            .into_iter()
            .map(|p| !p)
            .collect();
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, p) in craft.parts.iter().enumerate() {
            if gone.get(i).copied().unwrap_or(false) {
                continue;
            }
            let title = catalog
                .get(&p.part_id)
                .map(|s| s.display_title().to_string())
                .unwrap_or_else(|| p.part_id.clone());
            match groups.iter_mut().find(|(t, _)| *t == title) {
                Some((_, v)) => v.push(i),
                None => groups.push((title, vec![i])),
            }
        }
        let html = hud::parts_html(&groups);
        let key = format!("{}:{}", html.len(), hud::fnv(&html));
        if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
            el.set_inner_html(&html);
            el.set_attribute("data-ose-key", &key).ok();
        }
    }

    /// The resource manager window: the burning stage's and the whole vessel's resources (protocol 34).
    fn render_resource_manager(&self) {
        let Some(el) = self.doc.get_element_by_id("fh-res-list") else {
            return;
        };
        let open = self
            .doc
            .get_element_by_id("fh-res")
            .is_some_and(|e| e.class_list().contains("open"));
        if !open {
            return;
        }
        let Some(f) = self
            .flying
            .and_then(|id| self.scene.as_ref()?.vessel(id))
            .and_then(|v| v.flight.as_ref())
        else {
            return;
        };
        let mut html = hud::resources_html(&f.stage_resources, &f.resources);
        let title = |i: u16| {
            self.flight_craft
                .as_ref()
                .and_then(|c| c.parts.get(i as usize))
                .map(|p| {
                    self.catalog
                        .get(&p.part_id)
                        .map(|s| s.display_title().to_string())
                        .unwrap_or_else(|| p.part_id.clone())
                })
                .unwrap_or_else(|| format!("part {i}"))
        };
        let tanks: Vec<hud::Tank> = f
            .part_resources
            .iter()
            // What the original lets flow between tanks: not solid fuel, charge or ablator.
            .filter(|r| !matches!(r.1.as_str(), "ElectricCharge" | "Ablator" | "SolidFuel"))
            .map(|(p, r, s, c)| (*p, title(*p), r.clone(), *s, *c))
            .collect();
        html.push_str(&hud::transfers_html(
            &tanks,
            &self.xfer_pick,
            f.transfer.as_ref(),
        ));
        let key = format!("{}:{}", html.len(), hud::fnv(&html));
        if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
            el.set_inner_html(&html);
            el.set_attribute("data-ose-key", &key).ok();
        }
    }

    /// The Kerbal Manager: the crewed parts still aboard, their seats and crew.
    fn render_kerbal_manager(&self) {
        let Some(el) = self.doc.get_element_by_id("fh-km-list") else {
            return;
        };
        let open = self
            .doc
            .get_element_by_id("fh-km")
            .is_some_and(|e| e.class_list().contains("open"));
        if !open {
            return;
        }
        let (Some(f), Some(craft)) = (
            self.flying
                .and_then(|id| self.scene.as_ref()?.vessel(id))
                .and_then(|v| v.flight.as_ref()),
            self.flight_craft.as_ref(),
        ) else {
            return;
        };
        let present = self.flight_present(craft, f.stage as usize);
        let parts: Vec<(u16, String, u32, Vec<String>)> = craft
            .parts
            .iter()
            .enumerate()
            .filter(|(i, _)| present.get(*i).copied().unwrap_or(true))
            .filter_map(|(i, p)| {
                let spec = self.catalog.get(&p.part_id)?;
                let crew: Vec<String> = f
                    .crew
                    .iter()
                    .filter(|c| c.0 as usize == i)
                    .map(|c| c.1.clone())
                    .collect();
                (spec.crew_capacity > 0 || !crew.is_empty()).then(|| {
                    (
                        i as u16,
                        spec.display_title().to_string(),
                        spec.crew_capacity.max(crew.len() as u32),
                        crew,
                    )
                })
            })
            .collect();
        let portraits = self
            .doc
            .get_element_by_id("fh-crewbox")
            .is_none_or(|e| !e.class_list().contains("off"));
        let html = hud::kerbal_manager_html(&parts, self.km_selected.as_deref(), portraits);
        let key = format!("{}:{}", html.len(), hud::fnv(&html));
        if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
            el.set_inner_html(&html);
            el.set_attribute("data-ose-key", &key).ok();
        }
    }

    /// Which parts of the craft as launched are still on the flown vessel (stages dropped, debris gone).
    #[cfg_attr(not(target_arch = "wasm32"), allow(clippy::unused_self))]
    fn flight_present(&self, craft: &ose_data::craft::Craft, fired: usize) -> Vec<bool> {
        // The parts the server last said the vessel has, even when a newer revision is on its way: a guess
        // from the stages fired cannot follow stages rearranged in flight or radial decouplers and could
        // bring back a part already gone.
        if let Some(known) = self
            .flying
            .and_then(|id| self.vessel_crafts.get(&id))
            .and_then(|k| k.1.as_ref())
        {
            let guids: std::collections::HashSet<&str> =
                known.parts.iter().map(|p| p.guid.as_str()).collect();
            return craft
                .parts
                .iter()
                .map(|p| guids.contains(p.guid.as_str()))
                .collect();
        }
        #[cfg(target_arch = "wasm32")]
        {
            let catalog = &self.catalog;
            let is_dec = |pid: &str| catalog.get(pid).map(|p| p.is_decoupler).unwrap_or(false);
            flight3d::jettisoned(craft, fired, &is_dec)
                .into_iter()
                .map(|g| !g)
                .collect()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = fired;
            vec![true; craft.parts.len()]
        }
    }

    /// The players window: who is in the campaign, their colour and their vessels.
    fn render_players(&self) {
        let Some(el) = self.doc.get_element_by_id("fh-players-list") else {
            return;
        };
        let open = self
            .doc
            .get_element_by_id("fh-players")
            .is_some_and(|e| e.class_list().contains("open"));
        if !open {
            return;
        }
        let Some((_, members)) = &self.campaign else {
            return;
        };
        let vessels = |owner: u64| {
            self.scene
                .as_ref()
                .map(|s| {
                    s.vessels
                        .iter()
                        .filter(|v| v.owner == Some(owner))
                        .filter(|v| !v.name.ends_with(" flag"))
                        .map(|v| v.name.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        let vessel_name = |id: u64| self.scene.as_ref()?.vessel(id).map(|v| v.name.clone());
        let time = |p: u64| {
            self.player_times
                .iter()
                .find(|t| t.player == p)
                .map(|t| (t.ahead_s, t.warp))
        };
        let html = hud::players_html(
            members,
            self.player_id,
            &vessels,
            &vessel_name,
            &time,
            self.syncing_to,
        );
        // What each player flies is not pushed: ask again every few seconds while the window is open.
        if now_ms() - self.players_asked_ms.get() > 3000.0 {
            self.players_asked_ms.set(now_ms());
            if let Some(ws) = &self.ws {
                send(ws, &ClientMessage::CampaignInfo);
            }
        }
        let key = format!("{}:{}", html.len(), hud::fnv(&html));
        if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
            el.set_inner_html(&html);
            el.set_attribute("data-ose-key", &key).ok();
        }
    }

    /// The Research Inventory window: the reports aboard and Transmit All (greyed without a link).
    fn render_inventory(&self) {
        let Some(el) = self.doc.get_element_by_id("fh-inv-list") else {
            return;
        };
        let linked = self
            .flying
            .and_then(|id| self.scene.as_ref()?.vessel(id))
            .and_then(|v| v.flight.as_ref())
            .is_some_and(|f| f.comm_connected);
        let loc = &self.loc;
        let name = |id: &str| {
            let exp = id.trim_start_matches("Experiment_");
            loc.get(&format!("Science/Experiments/{exp}"))
                .cloned()
                .unwrap_or_else(|| experiment_name(id))
        };
        let html = hud::inventory_html(&self.carried, loc, &name, linked);
        let key = format!("{}:{}", html.len(), hud::fnv(&html));
        if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
            el.set_inner_html(&html);
            el.set_attribute("data-ose-key", &key).ok();
        }
    }

    /// The action groups window: each group's state from the readout.
    fn render_action_groups(&self) {
        let Some(el) = self.doc.get_element_by_id("fh-ag-list") else {
            return;
        };
        let open = self
            .doc
            .get_element_by_id("fh-ag")
            .is_some_and(|e| e.class_list().contains("open"));
        if !open {
            return;
        }
        let Some(f) = self
            .flying
            .and_then(|id| self.scene.as_ref()?.vessel(id))
            .and_then(|v| v.flight.as_ref())
        else {
            return;
        };
        let html = hud::action_groups_html(f.lights, f.rcs, f.abort, &f.custom_groups);
        let key = format!("{}:{}", html.len(), hud::fnv(&html));
        if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
            el.set_inner_html(&html);
            el.set_attribute("data-ose-key", &key).ok();
        }
    }

    fn update_crew_buttons(&self, f: &ose_net::FlightReadout) {
        // Science on its way home (protocol 47): the Transmit button fills as a report goes, with the reports
        // still waiting, and says why when it stalls (no link, no power).
        // KSP2's Transmission Failed alert (`ScienceStorageComponent`), once each time a transmission stalls.
        let stall = f.transmitting.as_ref().and_then(|t| t.4.clone());
        if *self.transmit_stall_seen.borrow() != stall {
            if let Some(why) = &stall {
                hud::push(&self.doc, &hud::transmission_failed_text(why), "alert");
            }
            self.transmit_stall_seen.replace(stall);
        }
        if let Some(el) = self
            .doc
            .get_element_by_id("fh-transmit")
            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
        {
            let (text, pct, stalled, title) = match &f.transmitting {
                Some((exp, place, share, waiting, stall)) => (
                    format!(
                        "{} {:.0}%{}",
                        if stall.is_some() {
                            "Stalled"
                        } else {
                            "Sending"
                        },
                        share * 100.0,
                        if *waiting > 0 {
                            format!(" +{waiting}")
                        } else {
                            String::new()
                        }
                    ),
                    share * 100.0,
                    stall.is_some(),
                    match stall {
                        Some(why) => format!("Transmission stalled: {why}"),
                        None => format!(
                            "Transmitting {} ({}); {waiting} more waiting",
                            exp,
                            hud::report_place(place)
                        ),
                    },
                ),
                None => (
                    "Transmit".to_string(),
                    0.0,
                    false,
                    "Send the reports home".to_string(),
                ),
            };
            if el.text_content().as_deref() != Some(text.as_str()) {
                el.set_text_content(Some(&text));
            }
            el.set_title(&title);
            el.style().set_property("--p", &format!("{pct:.1}%")).ok();
            el.class_list()
                .toggle_with_force("sending", f.transmitting.is_some())
                .ok();
            el.class_list().toggle_with_force("stalled", stalled).ok();
        }
        self.render_players();
        self.render_kerbal_manager();
        self.render_parts_manager();
        self.render_resource_manager();
        self.render_action_groups();
        let landed = matches!(f.situation, ose_net::FlightSituation::Landed);
        set_text(
            &self.doc,
            "fh-grab",
            if f.on_ladder.is_some() {
                "Let go (F)"
            } else {
                "Grab (F)"
            },
        );
        if let Some(el) = self.doc.get_element_by_id("flight-hud") {
            el.set_attribute(
                "data-ose-eva-attached",
                if f.on_ladder.is_some() {
                    "true"
                } else {
                    "false"
                },
            )
            .ok();
        }
        if let Some(el) = self.doc.get_element_by_id("fh-crewbox") {
            let face = |name: &str| {
                self.roster
                    .iter()
                    .find(|k| k.name == name)
                    .map(|k| training::face(k, "fh-face"))
            };
            let html = hud::crew_html(&f.crew, !f.eva, &f.eva_blocked, &face);
            let key = format!("{}:{}", html.len(), hud::fnv(&html));
            if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
                el.set_inner_html(&html);
                el.set_attribute("data-ose-key", &key).ok();
            }
        }
        for (id, show) in [
            ("fh-eva", !f.eva && !f.crew.is_empty()),
            ("fh-board", f.eva),
            ("fh-grab", f.eva),
            (
                "fh-flag",
                f.eva && landed && f.flag_carried && f.on_ladder.is_none(),
            ),
            (
                "fh-takeflag",
                f.eva && landed && self.flag_candidate().is_some(),
            ),
            ("fh-undock", !f.docked.is_empty()),
        ] {
            if let Some(el) = self.doc.get_element_by_id(id) {
                el.class_list().toggle_with_force("hidden", !show).ok();
            }
        }
    }

    /// Science from the flight HUD: 0 runs the vessel's experiments, 1 transmits its reports, 2 recovers it.
    fn flight_science(&self, what: u8) {
        let Some(vessel) = self.flying else { return };
        let Some(ws) = &self.ws else { return };
        let msg = match what {
            0 => ClientMessage::RunExperiments { vessel },
            1 => ClientMessage::TransmitScience { vessel },
            _ => ClientMessage::RecoverVessel { vessel },
        };
        set_text(&self.doc, "fh-note", "");
        send(ws, &msg);
    }

    /// Whether the flown vessel's current stage has fired: before the first Space nothing burns and stage 0
    /// goes next; after it, `stage` is the stage burning now.
    fn stage_lit(&self, id: u64, f: &ose_net::FlightReadout) -> bool {
        self.staged.contains(&id)
            || f.stage > 0
            || f.thrust_kn > 0.1
            || f.situation != ose_net::FlightSituation::Landed
    }

    /// Stages still to fire on the flown vessel (the original's staging stack below the active stage).
    fn stages_left(&self) -> Option<u32> {
        let id = self.flying?;
        let v = self.scene.as_ref()?.vessel(id)?;
        let f = v.flight.as_ref()?;
        Some(
            f.stages
                .saturating_sub(f.stage + u32::from(self.stage_lit(id, f))),
        )
    }

    fn flight_stage(&mut self) {
        let Some(vessel) = self.flying else { return };
        // KSP2's `OnStage`: staging waits for normal time (`ActionBlockedByTimeWarpMessage`).
        if self.rails_warping() {
            self.warp_blocked_note(WARP_BLOCKED);
            return;
        }
        // As the original's: with no stages left Space does nothing (the server would end the last stage's
        // burn and drop its propellant).
        if self.stages_left() == Some(0) {
            return;
        }
        self.lesson_event("StageActivatedMessage");
        self.staged.insert(vessel);
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::Stage { vessel });
        }
    }

    fn set_throttle(&mut self, t: f64) {
        if t > 0.0 && self.warp_to.is_some() {
            self.stop_warp();
        }
        self.throttle = t.clamp(0.0, 1.0);
        self.control_cadence.sent(now_ms());
        self.send_controls();
    }

    fn set_attitude(&mut self, a: ose_net::AttitudeMode) {
        self.rendezvous.hold = false;
        self.attitude = a;
        self.control_cadence.sent(now_ms());
        self.send_controls();
    }

    /// The camera's forward and up in the flown vessel's inertial frame (the frame of its readout's
    /// `facing`), from the last rendered frame.
    fn eva_camera_now(&self) -> Option<EvaCamera> {
        #[cfg(target_arch = "wasm32")]
        let local = self.flight3d.look_local;
        #[cfg(not(target_arch = "wasm32"))]
        let local: Option<(glam::DVec3, glam::DVec3)> = None;
        let (forward, up) = local?;
        let f = self.scene.as_ref()?.vessel(self.flying?)?.flight.as_ref()?;
        let g = |d: ose_math::DVec3| glam::DVec3::new(d.x, d.y, d.z);
        let (facing, roll) = (g(f.facing), g(f.roll_ref));
        if facing.length() < 0.5 || roll.length() < 0.5 {
            return None;
        }
        let right = facing.cross(roll);
        let world = |l: glam::DVec3| {
            let w = (right * l.x + facing * l.y + roll * l.z).normalize_or_zero();
            (w.x as f32, w.y as f32, w.z as f32)
        };
        Some((world(forward), world(up)))
    }

    /// Send the jetpack camera when it has turned more than half a degree since the last one sent (at most
    /// ten a second), or `None` once it is not to be used.
    fn send_eva_camera(&mut self, vessel: u64, now: f64, camera: Option<EvaCamera>) {
        let dot = |a: (f32, f32, f32), b: (f32, f32, f32)| a.0 * b.0 + a.1 * b.1 + a.2 * b.2;
        let turned = match (self.eva_camera_sent, camera) {
            (None, None) => false,
            (Some(a), Some(b)) => {
                let still = 0.5_f32.to_radians().cos();
                (dot(a.0, b.0) < still || dot(a.1, b.1) < still)
                    && now - self.eva_camera_at >= 100.0
            }
            _ => true,
        };
        if !turned {
            return;
        }
        self.eva_camera_sent = camera;
        self.eva_camera_at = now;
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::EvaCamera { vessel, camera });
        }
    }

    /// Where the vessel points now as pitch above the horizon and compass heading, from the flight view's
    /// navball frame (None before the first flight frame).
    /// The compass heading the flight camera looks along, once it has drawn (degrees).
    fn camera_look_heading(&self) -> Option<f64> {
        #[cfg(target_arch = "wasm32")]
        return self.flight3d.look_heading_deg;
        #[cfg(not(target_arch = "wasm32"))]
        None
    }

    fn facing_pitch_heading(&self) -> Option<(f64, f64)> {
        let nav = self.current_nav()?;
        let f = nav.forward;
        let pitch = f.dot(nav.up).clamp(-1.0, 1.0).asin().to_degrees();
        let heading = if pitch.abs() > 89.5 {
            0.0
        } else {
            f.dot(nav.east).atan2(f.dot(nav.north)).to_degrees()
        };
        Some((pitch, heading.rem_euclid(360.0)))
    }

    fn current_nav(&self) -> Option<navball::NavFrame> {
        let scene = self.scene.as_ref()?;
        let v = scene.vessel(self.flying?)?;
        let f = v.flight.as_ref()?;
        let now = now_ms();
        let ut = self.time.ut_at(now);
        let rb = v.reference_body as usize;
        let body = scene.bodies.get(rb)?;
        let g = |v: ose_math::DVec3| glam::DVec3::new(v.x, v.y, v.z);
        let r = g(scene.vessel_position(v, ut) - scene.position(rb, ut));
        let orbit = scene::orbit_from(body.mu, &v.orbit);
        let (_, velocity) = orbit.state_at(ut);
        let (facing, top) = scene
            .vessel_attitude(v.id, now)
            .unwrap_or((g(f.facing), g(f.roll_ref)));
        let (facing, top) = orientation::from_axes(facing, top)
            .map(|q| q * glam::DQuat::from_array(f.control_rotation))
            .map(|q| (q * glam::DVec3::Y, q * glam::DVec3::Z))
            .unwrap_or((facing, top));
        let omega = scene.spin_omega.get(rb).copied().unwrap_or(0.0);
        let mut nav = navball::NavFrame::new(r, g(velocity), facing, top, omega, self.speed_orbit);
        nav.target = self.target_dir().map(g).map(|d| d.normalize_or_zero());
        nav.maneuver = self
            .node
            .as_ref()
            .filter(|n| n.vessel == v.id)
            .and_then(|n| {
                let pro = g(velocity).normalize_or_zero();
                let normal = r.cross(pro).normalize_or_zero();
                let d =
                    pro * n.prograde_mps + normal * n.normal_mps + normal.cross(pro) * n.radial_mps;
                (d.length() > 0.01).then(|| d.normalize_or_zero())
            });
        nav.guidance = self.rendezvous.active_cue().map(g);
        if self.speed_target {
            nav.prograde = v.target.as_ref().and_then(|t| {
                let relative = -g(t.relative_velocity_mps);
                (relative.length() > 0.01).then(|| relative.normalize_or_zero())
            });
        }
        Some(nav)
    }

    fn draw_navball(&mut self) {
        let Some(nav) = self.current_nav() else {
            return;
        };
        let Some(canvas) = self
            .doc
            .get_element_by_id("fh-navball")
            .and_then(|e| e.dyn_into::<HtmlCanvasElement>().ok())
        else {
            return;
        };
        // Draw at the size it is shown on this screen (CSS size times the device pixel ratio), so the browser
        // does not rescale it: rescaling was what made the ball's lines jagged.
        let want = (canvas.client_width() as f64 * self.dpr).round().max(64.0) as u32;
        if canvas.client_width() > 0 && canvas.width() != want {
            canvas.set_width(want);
            canvas.set_height(want);
        }
        canvas
            .set_attribute(
                "data-ose-forward",
                &format!(
                    "{:.6},{:.6},{:.6}",
                    nav.forward.x, nav.forward.y, nav.forward.z
                ),
            )
            .ok();
        // The craft's own axes too, so a test can tell which way each key turns it (top = its "up", right).
        for (attr, d) in [("data-ose-top", nav.top), ("data-ose-right", nav.right)] {
            canvas
                .set_attribute(attr, &format!("{:.6},{:.6},{:.6}", d.x, d.y, d.z))
                .ok();
        }
        // And where the nose points on screen, for which way a key turns the craft as the player sees it.
        #[cfg(target_arch = "wasm32")]
        if let Some(((cx, cy), (nx, ny))) = self.flight3d.nose_screen {
            canvas
                .set_attribute(
                    "data-ose-nose-screen",
                    &format!("{:.2},{:.2}", nx - cx, ny - cy),
                )
                .ok();
        }
        if self.navball.draw(&canvas, &nav) {
            canvas.set_attribute("data-ose-navball", "drawn").ok();
        }
    }

    /// T: SAS stability assist, holding the direction the vessel points now. (The server always holds some
    /// direction, so there is no free-drifting "SAS off".)
    /// T: SAS off (the craft keeps turning as it was, keys apply torque) or back on, holding where it points.
    fn toggle_sas(&mut self) {
        if matches!(self.attitude, ose_net::AttitudeMode::Free) {
            self.sas_hold();
            hud::push(&self.doc, "SAS on", "passive");
        } else {
            self.set_attitude(ose_net::AttitudeMode::Free);
            hud::push(&self.doc, "SAS off", "passive");
        }
    }

    fn sas_hold(&mut self) {
        let facing = self
            .scene
            .as_ref()
            .and_then(|s| s.vessel(self.flying?))
            .and_then(|v| v.flight.as_ref())
            .map(|f| {
                let q = orientation::from_axes(
                    glam::DVec3::new(f.facing.x, f.facing.y, f.facing.z),
                    glam::DVec3::new(f.roll_ref.x, f.roll_ref.y, f.roll_ref.z),
                )
                .unwrap_or(glam::DQuat::IDENTITY);
                let v = q * glam::DQuat::from_array(f.control_rotation) * glam::DVec3::Y;
                ose_math::DVec3::new(v.x, v.y, v.z)
            });
        self.set_attitude(
            facing
                .map(ose_net::AttitudeMode::Fixed)
                .unwrap_or(ose_net::AttitudeMode::Up),
        );
    }

    /// G: fold the landing legs and wheels out, or in when any is out.
    fn toggle_gear(&mut self) {
        let Some(vessel) = self.flying else { return };
        let out = self
            .scene
            .as_ref()
            .and_then(|s| s.vessel(vessel))
            .and_then(|v| v.flight.as_ref())
            .map(|f| f.gear.iter().any(|(_, o)| *o))
            .unwrap_or(false);
        if let Some(ws) = &self.ws {
            send(
                ws,
                &ClientMessage::DeployGear {
                    vessel,
                    deploy: !out,
                },
            );
        }
    }

    /// Flight keys that act while held, once per frame: W/S/A/D turn the attitude target at a steady rate
    /// (CapsLock for precision), Shift/Ctrl move the throttle at 100% a second, and on the ground W/S/A/D and
    /// B also drive the wheels (the original binds both, `WheelThrottle`/`WheelSteer`/`WheelBrakes`).
    /// True while the flown vessel is a Kerbal on EVA.
    /// A Kerbal on EVA at or below its body's `navballSwitchAltitudeLow` (`GetCameraModesToUse`).
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn surface_eva(&self) -> bool {
        let Some(v) = self.flying.and_then(|id| self.scene.as_ref()?.vessel(id)) else {
            return false;
        };
        let body = self
            .scene
            .as_ref()
            .and_then(|s| s.bodies.get(v.reference_body as usize))
            .map(|b| b.id.as_str())
            .unwrap_or("");
        v.flight
            .as_ref()
            .is_some_and(|f| f.eva && f.altitude_m <= camera_modes::navball_switch_altitude_m(body))
    }

    fn flying_eva(&self) -> bool {
        self.flying
            .and_then(|id| self.scene.as_ref()?.vessel(id))
            .and_then(|v| v.flight.as_ref())
            .is_some_and(|f| f.eva)
    }

    /// A Kerbal on EVA, as the original's EVA keys (protocol 33). On the ground W/S/A/D (and Q/E) walk away
    /// from, toward, left and right of the camera and the Kerbal turns to face where it walks, as the
    /// original's `MoveGroundKerbalCharacterStateHandler`; Shift runs and Space jumps. In the air the
    /// jetpack: Shift or Space up, Ctrl down, W/S push ahead and back, A/D and Q/E sideways, all along the
    /// camera, and the Kerbal turns to face the way the camera looks (protocol 82). The server
    /// walks a Kerbal with throttle and a level heading; the pack takes `Translate` (y up along the Kerbal,
    /// z its front, x its right).
    fn eva_keys_tick(&mut self, now: f64, dt: f64) {
        let k = &self.keys;
        let (walk, strafe, turn) = (-k.pitch(), k.roll(), k.yaw());
        // On the ground A/D step sideways like Q/E.
        let side = (strafe + turn).clamp(-1.0, 1.0);
        // the original's EVA map: Run and MoveUpDown are left Shift and left Ctrl only
        let shift = k.is("ShiftLeft");
        let ctrl = k.is("ControlLeft");

        let Some(vessel) = self.flying else { return };
        let flight = self
            .scene
            .as_ref()
            .and_then(|s| s.vessel(vessel))
            .and_then(|v| v.flight.as_ref());
        // In the water W/S/A/D swim as they walk on the ground, Shift the faster stroke; no jumping. With the
        // jetpack on (RCS) the keys fly the pack instead, as KSP2's `IsJetpackInUse` takes over from swimming.
        let swimming = flight.is_some_and(|f| {
            f.situation == ose_net::FlightSituation::Splashed && !f.rcs && f.on_ladder.is_none()
        });
        let landed = swimming
            || flight.is_some_and(|f| matches!(f.situation, ose_net::FlightSituation::Landed));
        if swimming != self.eva_swimming {
            self.eva_swimming = swimming;
            if swimming {
                hud::push(
                    &self.doc,
                    "Swimming: W/S/A/D swim, Shift swims faster, R turns the jetpack on",
                    "passive",
                );
            }
        }
        let heading = match self.attitude {
            ose_net::AttitudeMode::PitchHeading { heading_deg, .. } => heading_deg,
            _ => self.facing_pitch_heading().map(|(_, h)| h).unwrap_or(90.0),
        };
        let heading = if landed {
            heading
        } else {
            (heading + turn * 90.0 * dt).rem_euclid(360.0)
        };
        let look = self.camera_look_heading();
        // On a ladder (protocol 45): W/S climb while held, Space lets go; nothing else moves the Kerbal.
        let on_ladder = self
            .scene
            .as_ref()
            .and_then(|s| s.vessel(vessel))
            .and_then(|v| v.flight.as_ref())
            .is_some_and(|f| f.on_ladder.is_some());
        if on_ladder != self.eva_on_ladder {
            self.eva_on_ladder = on_ladder;
            if on_ladder {
                hud::push(&self.doc, LADDER_HINT, "passive");
            } else {
                hud::dismiss(&self.doc, LADDER_HINT);
            }
        }
        // Run and jump: run held while Shift is down on the ground, a jump on each new Space press there.
        let run = landed && shift;
        // A press is caught on key down, so a tap shorter than a frame still jumps.
        let jump = std::mem::take(&mut self.eva_jump) && ((landed && !swimming) || on_ladder);
        #[cfg(target_arch = "wasm32")]
        if jump && !on_ladder {
            self.flight3d.jump();
        }
        let grab = std::mem::take(&mut self.eva_grab);
        let climb = if on_ladder { walk as f32 } else { 0.0 };
        if run != self.eva_run_sent || jump || grab || climb != self.eva_climb_sent {
            self.eva_run_sent = run;
            self.eva_climb_sent = climb;
            if let Some(ws) = &self.ws {
                send(
                    ws,
                    &ClientMessage::EvaControls {
                        vessel,
                        run,
                        jump,
                        grab,
                        climb,
                    },
                );
            }
        }
        if (on_ladder || landed) && self.eva_camera_sent.is_some() {
            self.send_eva_camera(vessel, now, None);
        }
        if on_ladder {
            return;
        }
        if !landed {
            // KSP2's jetpack reads the keys against the camera and turns the Kerbal to face along it
            // (protocol 82): A/D (and Q/E) push sideways (`MoveLeftRight`) rather than turn
            let camera = self.eva_camera_now();
            self.send_eva_camera(vessel, now, camera);
            let (side, turn) = if camera.is_some() {
                (side, 0.0)
            } else {
                (strafe, turn)
            };
            let translate = (side as f32, f32::from(shift) - f32::from(ctrl), walk as f32);
            if translate != self.translate_sent {
                self.translate_sent = translate;
                if let Some(ws) = &self.ws {
                    send(
                        ws,
                        &ClientMessage::Translate {
                            vessel,
                            x: translate.0,
                            y: translate.1,
                            z: translate.2,
                        },
                    );
                }
            }
            self.attitude = ose_net::AttitudeMode::Free;
            self.throttle = 0.0;
            if self.control_cadence.due(now, true, [walk, turn, strafe]) {
                if let Some(ws) = &self.ws {
                    send(
                        ws,
                        &ClientMessage::SetControls {
                            vessel,
                            throttle: 0.0,
                            attitude: ose_net::AttitudeMode::Free,
                        },
                    );
                    send(
                        ws,
                        &ClientMessage::SetRotation {
                            vessel,
                            pitch: 0.0,
                            yaw: turn as f32,
                            roll: 0.0,
                        },
                    );
                }
            }
            return;
        }
        // The jetpack in the air.
        let translate = if landed {
            (0.0, 0.0, 0.0)
        } else {
            let up = f32::from(shift) - f32::from(ctrl);
            (strafe as f32, up, walk as f32)
        };
        if translate != self.translate_sent {
            self.translate_sent = translate;
            if let Some(ws) = &self.ws {
                send(
                    ws,
                    &ClientMessage::Translate {
                        vessel,
                        x: translate.0,
                        y: translate.1,
                        z: translate.2,
                    },
                );
            }
        }
        // Walking: the direction relative to the camera (ahead, back, either side or between), or to the
        // Kerbal's own heading before the camera has drawn. Under the pack in the air the Kerbal stands
        // upright and keeps its heading.
        let moving = landed && (walk != 0.0 || side != 0.0);
        let held_pitch = match self.attitude {
            ose_net::AttitudeMode::PitchHeading { pitch_deg, .. } => pitch_deg,
            _ => 0.0,
        };
        let (pitch_deg, heading_deg, throttle) = if !landed && translate != (0.0, 0.0, 0.0) {
            (85.0, heading, 0.0)
        } else if !landed {
            // A hop or a coast: hold the pose it has.
            (held_pitch, heading, 0.0)
        } else if moving {
            let off = side.atan2(walk).to_degrees();
            let base = match look {
                Some(l) => l,
                None => *self.eva_walk_base.get_or_insert(heading),
            };
            (
                0.0,
                (base + off).rem_euclid(360.0),
                walk.hypot(side).min(1.0),
            )
        } else {
            (0.0, heading, 0.0)
        };
        if !moving {
            self.eva_walk_base = None;
        }
        let attitude = ose_net::AttitudeMode::PitchHeading {
            pitch_deg,
            // Backing up or stepping sideways faces the walk direction for the server; the kept heading stays
            // the Kerbal's own.
            heading_deg,
        };
        // Walking, the Kerbal turns to face the way it goes and keeps that heading when it stops.
        self.attitude = attitude;
        let changed = throttle != self.throttle || (!landed && turn != 0.0) || moving;
        if changed || self.controls_dirty {
            self.throttle = throttle;
            self.controls_dirty = true;
        }
        if self
            .control_cadence
            .due(now, self.controls_dirty, [walk, turn, side])
        {
            self.controls_dirty = false;
            if let Some(ws) = &self.ws {
                send(
                    ws,
                    &ClientMessage::SetControls {
                        vessel,
                        throttle,
                        attitude,
                    },
                );
            }
        }
    }

    fn flight_keys_tick(&mut self, now: f64) {
        let dt = ((now - self.keys_tick_ms) / 1000.0).clamp(0.0, 0.1);
        self.keys_tick_ms = now;
        let menu_open = self
            .doc
            .get_element_by_id("menu")
            .map(|m| !m.class_list().contains("hidden"))
            .unwrap_or(false);
        let Some(vessel) = self.flying else { return };
        // The wreck flown here is gone (the server removes a crashed craft after a while): back to the KSC.
        let crashed_here = self.flight_watch.borrow().as_ref().is_some_and(|w| {
            w.vessel == vessel && w.situation == Some(ose_net::FlightSituation::Crashed)
        });
        if crashed_here
            && self
                .scene
                .as_ref()
                .is_some_and(|s| s.vessel(vessel).is_none())
        {
            self.tracking_open = false;
            self.end_flight();
            self.open_ksc();
            return;
        }
        if menu_open {
            self.keys.clear();
        }
        if self.adopt_attitude && now >= self.adopt_after_ms {
            let held = self
                .scene
                .as_ref()
                .and_then(|s| s.vessel(vessel))
                .and_then(|v| v.flight.as_ref())
                .map(|f| (f.attitude, f.throttle));
            if let Some((att, thr)) = held {
                self.attitude = att;
                self.throttle = thr;
                self.adopt_attitude = false;
            }
        }
        if self.adopt_hold_after_ms.is_some_and(|t| now >= t) {
            self.adopt_hold_after_ms = None;
            let held = self
                .scene
                .as_ref()
                .and_then(|s| s.vessel(vessel))
                .and_then(|v| v.flight.as_ref())
                .map(|f| f.attitude);
            if let Some(att @ ose_net::AttitudeMode::Fixed(_)) = held {
                if matches!(
                    self.attitude,
                    ose_net::AttitudeMode::Up | ose_net::AttitudeMode::Fixed(_)
                ) {
                    self.attitude = att;
                }
            }
        }
        // Riding along while another player pilots: show what they set, send nothing.
        if self.pilot_of(vessel).is_some() {
            if let Some(f) = self
                .scene
                .as_ref()
                .and_then(|s| s.vessel(vessel))
                .and_then(|v| v.flight.as_ref())
            {
                self.attitude = f.attitude;
                self.throttle = f.throttle;
            }
            self.controls_dirty = false;
            return;
        }
        if self.flying_eva() {
            self.eva_keys_tick(now, dt);
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        let additional = ose_math::DVec3::ZERO;
        #[cfg(target_arch = "wasm32")]
        let additional = {
            let (axes, throttle) = analog::poll(&self.analog);
            if let Some(throttle) =
                throttle.filter(|_| self.warp_to.is_none() && !self.rails_warping())
            {
                if (throttle - self.throttle).abs() > 0.002 {
                    self.throttle = throttle;
                    self.controls_dirty = true;
                }
            }
            ose_math::DVec3::new(axes[0], axes[1], axes[2])
        };
        let (raw_rotation, flight_rotation) = self.keys.flight_axes(dt, additional);
        if self.rendezvous.hold
            && ((!self.lin_mode && raw_rotation.x.hypot(raw_rotation.y) > 1e-6)
                || raw_rotation.z.abs() > 1e-6)
        {
            self.rendezvous.hold = false;
            self.sas_hold();
        }
        let raw = [
            if self.lin_mode {
                0.
            } else {
                raw_rotation.x as f32
            },
            if self.lin_mode {
                0.
            } else {
                raw_rotation.y as f32
            },
            raw_rotation.z as f32,
        ];
        if self.raw_rotation_sent != Some((vessel, raw)) {
            self.raw_rotation_sent = Some((vessel, raw));
            if let Some(ws) = &self.ws {
                send(
                    ws,
                    &ClientMessage::SetRawRotation {
                        vessel,
                        pitch: raw[0],
                        yaw: raw[1],
                        roll: raw[2],
                    },
                );
            }
        }
        let k = &self.keys;
        let (pitch_in, yaw_in, thr_in) = if self.lin_mode {
            (0.0, 0.0, 0.0)
        } else {
            let rotation = flight_rotation;
            // Shift/Ctrl belong to the maneuver editor in map view (including fine gizmo
            // drags). Holding a planning modifier must never also open the engines.
            let throttle = if self.map_mode && self.node.is_some() {
                0.0
            } else {
                k.throttle()
            };
            (rotation.x, rotation.y, throttle)
        };
        if self.precision_sent != Some((vessel, k.precision)) {
            self.precision_sent = Some((vessel, k.precision));
            if let Some(ws) = &self.ws {
                send(
                    ws,
                    &ClientMessage::SetPrecision {
                        vessel,
                        enabled: k.precision,
                    },
                );
            }
        }
        let scale = k.scale();
        let drive = (
            k.wheel_throttle() as f32 * scale as f32,
            k.wheel_steer() as f32 * scale as f32,
            k.brakes() || self.brakes_latched,
        );
        if thr_in != 0.0 && self.rails_warping() {
            // KSP2's `OnThrottleDelta` on rails: the throttle holds and says why.
            self.warp_blocked_note(THROTTLE_LOCKED_BY_WARP);
        } else if thr_in != 0.0 {
            if self.warp_to.is_some() {
                self.stop_warp();
            }
            self.throttle = interaction::throttle_step(self.throttle, thr_in, dt);
            self.controls_dirty = true;
        }
        // Throttle changes are coalesced at 20 Hz; rotation intents below send on key edges.
        if self
            .control_cadence
            .due(now, self.controls_dirty, [pitch_in, yaw_in, thr_in])
        {
            self.controls_dirty = false;
            self.send_controls();
        }
        let landed = self
            .scene
            .as_ref()
            .and_then(|s| s.vessel(vessel))
            .and_then(|v| v.flight.as_ref())
            .map(|f| f.situation == ose_net::FlightSituation::Landed)
            .unwrap_or(false);
        let roll = flight_rotation.z as f32;
        // Hold manual axis commands server-side; SAS blends them using the reference override rules.
        let s = 1.0_f32;
        let rotation = (pitch_in as f32 * s, yaw_in as f32 * s, roll);
        // the vessel starts turning on screen now; the server's state takes over as it arrives
        if let Some(scene) = &mut self.scene {
            scene.steer(
                vessel,
                rotation.0 as f64,
                rotation.1 as f64,
                rotation.2 as f64,
                now,
            );
        }
        if rotation != self.rotation_sent {
            // The stability hold follows the keys on the server and stays where they let go: until the
            // client has that hold, its controls must not send the old one back.
            let turning = |r: (f32, f32, f32)| r.0 != 0.0 || r.1 != 0.0;
            if turning(rotation)
                && matches!(
                    self.attitude,
                    ose_net::AttitudeMode::Up | ose_net::AttitudeMode::Fixed(_)
                )
            {
                self.adopt_hold_after_ms = None;
                if let Some(f) = self.current_nav().map(|n| n.forward) {
                    self.attitude =
                        ose_net::AttitudeMode::Fixed(ose_math::DVec3::new(f.x, f.y, f.z));
                }
            } else if turning(self.rotation_sent) && !turning(rotation) {
                // Where the craft points now, until the server's own hold arrives.
                if matches!(self.attitude, ose_net::AttitudeMode::Fixed(_)) {
                    if let Some(f) = self.current_nav().map(|n| n.forward) {
                        self.attitude =
                            ose_net::AttitudeMode::Fixed(ose_math::DVec3::new(f.x, f.y, f.z));
                    }
                    self.adopt_hold_after_ms = Some(now + 300.0);
                }
            }
            self.rotation_sent = rotation;
            if let Some(ws) = &self.ws {
                send(
                    ws,
                    &ClientMessage::SetRotation {
                        vessel,
                        pitch: rotation.0,
                        yaw: rotation.1,
                        roll: rotation.2,
                    },
                );
            }
        }
        // Roll goes with the rotation above; the older roll input stays at zero.
        let roll = 0.0;
        if roll != self.roll_sent {
            self.roll_sent = roll;
            if let Some(ws) = &self.ws {
                send(
                    ws,
                    &ClientMessage::SetRoll {
                        vessel,
                        input: roll,
                    },
                );
            }
        }
        let (tx, ty, tz) = self.keys.translate();
        // Docking mode adds W/S up and down, A/D left and right, Shift/Ctrl forward and back.
        let (tx, ty, tz) = if self.lin_mode {
            (
                (tx + self.keys.yaw()).clamp(-1.0, 1.0),
                (ty + self.keys.throttle()).clamp(-1.0, 1.0),
                (tz - self.keys.pitch()).clamp(-1.0, 1.0),
            )
        } else {
            (tx, ty, tz)
        };
        // The normal flight-input path scales translation before each RCS module
        // applies its own precision reduction.
        let s = self.keys.scale() as f32;
        let translate = (tx as f32 * s, ty as f32 * s, tz as f32 * s);
        if translate != self.translate_sent {
            self.translate_sent = translate;
            if let Some(ws) = &self.ws {
                send(
                    ws,
                    &ClientMessage::Translate {
                        vessel,
                        x: translate.0,
                        y: translate.1,
                        z: translate.2,
                    },
                );
            }
        }
        let drive = if landed { drive } else { (0.0, 0.0, drive.2) };
        if drive != self.drive_sent {
            self.drive_sent = drive;
            if let Some(ws) = &self.ws {
                send(
                    ws,
                    &ClientMessage::Drive {
                        vessel,
                        throttle: drive.0,
                        steer: drive.1,
                        brakes: drive.2,
                    },
                );
            }
        }
    }

    /// Start warping to `ut` (the original's WarpTo on nodes and orbit markers).
    fn start_warp_to(&mut self, ut: f64, what: &str) {
        self.start_warp_to_for_vessel(ut, what, None);
    }

    fn start_warp_to_for_vessel(&mut self, ut: f64, what: &str, vessel: Option<u64>) {
        let now = self.time.ut_at(now_ms());
        if !ut.is_finite() || ut <= now + 10.0 {
            hud::push(&self.doc, "Already close to the warp target", "passive");
            return;
        }
        // Warp-to is a coast, never an engine command. Clear held throttle keys before the
        // next control tick, and send the cutoff before the first warp request on the socket.
        self.keys.clear();
        if let Some(vessel) = vessel.or(self.flying).or(self.follow) {
            if self.flying == Some(vessel) {
                self.set_throttle(0.0);
            } else if let Some(f) = self
                .scene
                .as_ref()
                .and_then(|s| s.vessel(vessel))
                .and_then(|v| v.flight.as_ref())
            {
                if let Some(ws) = &self.ws {
                    send(
                        ws,
                        &ClientMessage::SetControls {
                            vessel,
                            throttle: 0.0,
                            attitude: f.attitude,
                        },
                    );
                }
            }
        }
        self.warp_to = Some((ut, what.to_string()));
        self.warp_to_sent_ms = 0.0;
        self.update_hud(now);
        self.lesson_event("TimeWarpToLocationInitializedMessage");
        hud::push(&self.doc, &format!("Warping to {what}"), "passive");
    }

    fn stop_warp(&mut self) {
        self.warp_to = None;
        self.request_warp(1);
    }

    /// KSP2's time-warp limit notifications in flight, when the height or physics cap (not another player)
    /// holds the rate below the request: `TimewarpCantIncreaseDueToAltitudeMessage` once for a raise it
    /// refuses, `ForceDecreaseTimewarpMessage` when it pulls a running warp down.
    fn warp_limit_notes(&mut self, before: u32, now: u32, held_by_player: bool) {
        if self.requested_warp <= now || held_by_player {
            self.warp_raise_ms = None;
        }
        // Long enough for the request to have reached the server and its rate to have come back.
        let raised = self.warp_raise_ms.is_some_and(|t| now_ms() - t > 800.0);
        if raised {
            self.warp_raise_ms = None;
        }
        if self.flying.is_none() || held_by_player || self.requested_warp <= now {
            return;
        }
        if now < before {
            let body = self
                .flying
                .and_then(|id| {
                    let scene = self.scene.as_ref()?;
                    let v = scene.vessel(id)?;
                    scene.bodies.get(v.reference_body as usize)
                })
                .map(|b| b.id.clone())
                .unwrap_or_else(|| "Celestial Body".into());
            hud::push(
                &self.doc,
                &format!("Approaching {body}, lowering time warp to {now}x for safety!"),
                "alert",
            );
        } else if raised {
            hud::push(
                &self.doc,
                "Time warp limited due to proximity to celestial body",
                "passive",
            );
        }
    }

    /// Whether the vessel flown warps on rails now (`interaction::rails_warp`): KSP2 locks its throttle,
    /// staging and X then.
    fn rails_warping(&self) -> bool {
        let Some(f) = self
            .flying
            .and_then(|id| self.scene.as_ref()?.vessel(id))
            .and_then(|v| v.flight.as_ref())
        else {
            return false;
        };
        interaction::rails_warp(self.time.warp, f.situation, f.surface_speed_mps)
    }

    /// Full throttle (Z, the HUD's up arrow) or cut (X, down arrow) as KSP2's `OnThrottleMax` and
    /// `OnThrottleCutoff`: warping on rails, full throttle is locked and cut stops the warp instead.
    fn throttle_preset_input(&mut self, full: bool) {
        if !self.rails_warping() {
            self.set_throttle(interaction::throttle_preset(full));
        } else if full {
            self.warp_blocked_note(THROTTLE_LOCKED_BY_WARP);
        } else {
            self.stop_warp();
        }
    }

    /// One of KSP2's time-warp notifications, at most every half second while a key is held (as
    /// `NotificationEvents`' throttle-lock note): the throttle lock is passive, a blocked action an alert.
    fn warp_blocked_note(&self, text: &str) {
        let now = now_ms();
        if now - self.warp_note_ms.get() >= 500.0 {
            self.warp_note_ms.set(now);
            let tier = if text == THROTTLE_LOCKED_BY_WARP {
                "passive"
            } else {
                "alert"
            };
            hud::push(&self.doc, text, tier);
        }
    }

    /// Step the warp toward the warp-to point: as fast as leaves a few seconds, 1x for the last ten.
    fn warp_to_tick(&mut self, now: f64) {
        let Some((at, what)) = self.warp_to.clone() else {
            return;
        };
        let ut = self.time.ut_at(now);
        let remaining = at - ut;
        // The original drops to 1x (w + 1) / 2 game seconds out, so a fast warp does not overshoot.
        if remaining <= 2.0 || kerbin_time::warp_drop(self.time.warp, remaining) {
            self.stop_warp();
            hud::push(&self.doc, &format!("Arrived: {what}"), "triumph");
            self.lesson_event("TimeWarpToLocationCompletedMessage");
            return;
        }
        let want = kerbin_time::warp_toward(remaining);
        if want != self.time.warp && now - self.warp_to_sent_ms > 600.0 {
            self.warp_to_sent_ms = now;
            self.request_warp(want);
        }
    }

    /// The direction from the flown vessel to the target (star frame, unit), if both exist.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn target_dir(&self) -> Option<ose_math::DVec3> {
        let scene = self.scene.as_ref()?;
        let ut = self.time.ut_at(now_ms());
        let me = scene.vessel(self.flying?)?;
        let there = match self.target? {
            ose_net::TargetId::Vessel(id) => scene.vessel_position(scene.vessel(id)?, ut),
            ose_net::TargetId::Body(b) => scene.position(b as usize, ut),
        };
        let d = there - scene.vessel_position(me, ut);
        (d.length() > 1e-6).then(|| d * (1.0 / d.length()))
    }

    /// Tell the server the flown vessel's target (protocol 36), or that it has none.
    fn send_target(&self) {
        let (Some(vessel), Some(ws)) = (self.flying, &self.ws) else {
            return;
        };
        send(
            ws,
            &ClientMessage::SetTarget {
                vessel,
                target: self.target,
            },
        );
    }

    /// The target's name: the vessel's, or the body's.
    fn target_name(&self, t: ose_net::TargetId) -> String {
        let Some(scene) = &self.scene else {
            return String::new();
        };
        match t {
            ose_net::TargetId::Vessel(id) => scene.vessel(id).map(|v| v.name.clone()),
            ose_net::TargetId::Body(b) => scene.bodies.get(b as usize).map(|b| b.id.clone()),
        }
        .unwrap_or_default()
    }

    /// Right click on a vessel or body label: make it the target, or clear it when it already is.
    fn toggle_target(&mut self, id: ose_net::TargetId) {
        if Some(id) == self.flying.map(ose_net::TargetId::Vessel) {
            return;
        }
        let name = self.target_name(id);
        if self.target == Some(id) {
            self.target = None;
            self.speed_target = false;
            // A target hold has nothing left to point at.
            if matches!(
                self.attitude,
                ose_net::AttitudeMode::Target | ose_net::AttitudeMode::AntiTarget
            ) {
                self.sas_hold();
            }
            hud::push(&self.doc, "Target cleared", "passive");
        } else {
            self.target = Some(id);
            hud::push(&self.doc, &format!("Target: {name}"), "passive");
        }
        self.send_target();
        self.rdv_target_changed();
        for (vid, el) in &self.vessel_els {
            el.class_list()
                .toggle_with_force(
                    "target",
                    Some(ose_net::TargetId::Vessel(*vid)) == self.target,
                )
                .ok();
        }
    }

    /// Toggle an action group of the flown vessel.
    fn action_group(&self, group: ose_net::ActionGroup) {
        let (Some(vessel), Some(ws)) = (self.flying, &self.ws) else {
            return;
        };
        send(
            ws,
            &ClientMessage::ActionGroup {
                vessel,
                group,
                on: None,
            },
        );
    }

    /// Quicksave, quickload and the reverts (F5, F9 and `[data-save-action]` buttons such as the pause menu's).
    fn save_action(&self, action: ose_net::SaveAction) {
        let Some(ws) = &self.ws else { return };
        let msg = match action {
            ose_net::SaveAction::QuickSave => ClientMessage::QuickSave,
            ose_net::SaveAction::QuickLoad => ClientMessage::QuickLoad,
            ose_net::SaveAction::RevertToLaunch => ClientMessage::RevertToLaunch,
            ose_net::SaveAction::RevertToEditor => ClientMessage::RevertToEditor,
        };
        send(ws, &msg);
    }

    /// A SAS mode or action bar button.
    fn hud_button(&mut self, id: &str) {
        let Some(vessel) = self.flying else { return };
        if id == "fh-sas-toggle" {
            self.toggle_sas();
            return;
        }
        if id == "fh-sas-stability" {
            self.sas_hold();
            return;
        }
        if id == "fh-sas-maneuver" && self.rdv_hold() {
            return;
        }
        if id == "fh-sas-target" || id == "fh-sas-antitarget" {
            if self.target.is_some() {
                self.set_attitude(if id == "fh-sas-target" {
                    ose_net::AttitudeMode::Target
                } else {
                    ose_net::AttitudeMode::AntiTarget
                });
            }
            return;
        }
        if let Some(mode) = hud::sas_mode(id, self.speed_orbit) {
            self.set_attitude(mode);
            return;
        }
        let f = self
            .scene
            .as_ref()
            .and_then(|s| s.vessel(vessel))
            .and_then(|v| v.flight.clone());
        if let Some(part) = id
            .strip_prefix("fh-part-deploy-")
            .and_then(|n| n.parse::<u16>().ok())
        {
            if let Some((_, out)) = f
                .as_ref()
                .and_then(|f| f.panels.iter().chain(&f.antennas).find(|p| p.0 == part))
            {
                if let Some(ws) = &self.ws {
                    send(
                        ws,
                        &ClientMessage::SetPartDeployment {
                            vessel,
                            part,
                            deploy: !out,
                        },
                    );
                }
            }
            return;
        }
        let msg = match id {
            "fh-act-gear" => {
                self.toggle_gear();
                return;
            }
            "fh-act-brakes" => {
                // Latched brakes add to the held B key; the next frame sends them with the wheel input.
                self.brakes_latched = !self.brakes_latched;
                return;
            }
            "fh-act-science" => {
                self.flight_science(0);
                return;
            }
            "fh-act-solar" => {
                // The original's Solar/Deploy group: panels, antennas and dishes go out (or in) together.
                let deploy = !f.as_ref().is_some_and(|f| f.panels_deployed);
                if let Some(ws) = &self.ws {
                    if f.as_ref().is_some_and(|f| !f.antennas.is_empty()) {
                        send(ws, &ClientMessage::DeployAntennas { vessel, deploy });
                    }
                }
                ClientMessage::DeployPanels { vessel, deploy }
            }
            "fh-act-engine" => {
                let Some(i) = self.flight_pam else { return };
                let off = f
                    .as_ref()
                    .is_some_and(|f| f.engines_off.contains(&(i as u16)));
                ClientMessage::PartAction {
                    vessel,
                    part: i as u16,
                    action: "engine".into(),
                    on: off,
                }
            }
            "fh-act-mode" | "fh-act-automode" => {
                let Some(i) = self.flight_pam else { return };
                let Some(m) = f
                    .as_ref()
                    .and_then(|f| f.engine_modes.iter().find(|m| m.0 == i as u16).copied())
                else {
                    return;
                };
                let (action, on) = if id == "fh-act-mode" {
                    // to the other of the two modes (or back, while a change is still waiting)
                    ("mode", m.2.unwrap_or(m.1) == 0)
                } else {
                    ("automode", !m.3)
                };
                ClientMessage::PartAction {
                    vessel,
                    part: i as u16,
                    action: action.into(),
                    on,
                }
            }
            "fh-act-crossfeed" => {
                let Some(i) = self.flight_pam else { return };
                let Some(p) = self.flight_craft.as_mut().and_then(|c| c.parts.get_mut(i)) else {
                    return;
                };
                // the readout carries no crossfeed state: the craft copy here follows the switch
                p.fuel_crossfeed = !p.fuel_crossfeed;
                ClientMessage::PartAction {
                    vessel,
                    part: i as u16,
                    action: "crossfeed".into(),
                    on: p.fuel_crossfeed,
                }
            }
            "fh-act-antenna" => ClientMessage::DeployAntennas {
                vessel,
                deploy: !f
                    .as_ref()
                    .is_some_and(|f| f.antennas.iter().any(|(_, out)| *out)),
            },
            "fh-act-control" => {
                let Some(cur) = self.flight_pam.and_then(|i| self.flight_cur_part(i)) else {
                    return;
                };
                let here = f.as_ref().and_then(|f| f.control_part).map(usize::from) == Some(cur);
                // Pressed again on the part in control: back to the root.
                ClientMessage::ControlFrom {
                    vessel,
                    part: if here { 0 } else { cur as u16 },
                }
            }
            "fh-act-colony" => {
                let base = self
                    .scene
                    .as_ref()
                    .and_then(|s| s.vessel(vessel))
                    .map(|v| format!("{} Colony", v.name))
                    .unwrap_or_else(|| "Colony".into());
                let Some(name) = prompt_text("Name the colony", &base) else {
                    return;
                };
                let name = name.trim().to_string();
                if name.is_empty() {
                    return;
                }
                self.colony_founding = Some(name.clone());
                ClientMessage::FoundColony { vessel, name }
            }
            "fh-act-rename" => {
                let old = self
                    .scene
                    .as_ref()
                    .and_then(|s| s.vessel(vessel))
                    .map(|v| v.name.clone())
                    .unwrap_or_default();
                let Some(name) = prompt_text("Rename vessel", &old) else {
                    return;
                };
                let name = name.trim().to_string();
                if name.is_empty() || name == old {
                    return;
                }
                ClientMessage::RenameVessel { vessel, name }
            }
            "fh-act-stage-earlier" | "fh-act-stage-later" => {
                let Some(i) = self.flight_pam else { return };
                let (Some(cur), Some(stages)) = (self.flight_cur_part(i), self.flight_stages_now())
                else {
                    return;
                };
                let Some(s) = stages.iter().position(|st| st.contains(&i)) else {
                    return;
                };
                let to = if id == "fh-act-stage-earlier" {
                    s + 1
                } else if s > 0 {
                    s - 1
                } else {
                    return;
                };
                ClientMessage::MoveToStage {
                    vessel,
                    part: cur as u16,
                    stage: to as u32,
                }
            }
            "fh-act-chutes" => ClientMessage::DeployParachutes { vessel },
            "fh-act-fairings" => ClientMessage::DeployFairings { vessel },
            "fh-act-bays" => ClientMessage::SetCargoBays {
                vessel,
                open: !f
                    .map(|f| f.cargo_bays.iter().any(|(_, open)| *open))
                    .unwrap_or(false),
            },
            "fh-act-lights" => ClientMessage::ActionGroup {
                vessel,
                group: ose_net::ActionGroup::Lights,
                on: None,
            },
            "fh-act-rcs" => ClientMessage::ActionGroup {
                vessel,
                group: ose_net::ActionGroup::Rcs,
                on: None,
            },
            "fh-act-abort" => ClientMessage::ActionGroup {
                vessel,
                group: ose_net::ActionGroup::Abort,
                on: Some(true),
            },
            "fh-act-converters" => ClientMessage::SetConverters {
                vessel,
                on: !f
                    .map(|f| f.converters.iter().any(|(_, on, _)| *on))
                    .unwrap_or(false),
            },
            _ => return,
        };
        if let Some(ws) = &self.ws {
            send(ws, &msg);
        }
    }

    /// The new flight instruments (`hud`): speed mode, apsides, SAS and action bar lights.
    fn update_flight_instruments(&self) {
        let Some(id) = self.flying else { return };
        let Some(scene) = self.scene.as_ref() else {
            return;
        };
        let Some(v) = scene.vessel(id) else { return };
        let Some(f) = &v.flight else { return };
        let body = scene.bodies.get(v.reference_body as usize);
        let body_vel = scene
            .snapshot
            .get(v.reference_body as usize)
            .map(|b| b.velocity_mps)
            .unwrap_or_default();
        if let (Some(craft), Some(list)) =
            (&self.flight_craft, self.doc.get_element_by_id("fh-stages"))
        {
            // `stage` is the stage burning now; before the first Space nothing burns and stage 0 goes next.
            let lit = self.stage_lit(id, f);
            let next = f.stage as usize + usize::from(lit);
            // The server's craft drops a stage once all its parts are gone (the boosters a fired stage
            // dropped), but `stage` counts the original's: take each fired stage that went off the count, or
            // the list ran past its end (after dropping side tanks only the parachute showed, at 0.0 t).
            let next = next.saturating_sub(self.fired_stages_gone(craft, next));
            // Stages as the server has them now: parts moved in flight (`MoveToStage`) show where they went.
            let moved = self
                .flight_stages_now()
                .filter(|st| *st != craft.stages)
                .map(|stages| ose_data::craft::Craft {
                    stages,
                    ..craft.clone()
                });
            let craft = moved.as_ref().unwrap_or(craft);
            let html = hud::staging_html(craft, &self.catalog, next, &f.parachutes, &f.stage_list);
            // Compare with what was set last (the browser rewrites inner HTML, so it would never match).
            let key = format!("{}:{}", html.len(), hud::fnv(&html));
            if list.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
                list.set_inner_html(&html);
                list.set_attribute("data-ose-key", &key).ok();
            }
        }
        if let (Some(sci), Some(list)) = (
            &self.science,
            self.doc.get_element_by_id("fh-missions-list"),
        ) {
            let html = hud::tracker_html(&sci.missions, &self.loc);
            let key = format!("{}:{}", html.len(), hud::fnv(&html));
            if list.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
                list.set_inner_html(&html);
                list.set_attribute("data-ose-key", &key).ok();
            }
        }
        let ut = self.time.ut_at(now_ms());
        // Burn timer for a node planned on the flown vessel.
        if let Some(el) = self.doc.get_element_by_id("fh-burn") {
            // the next node on the vessel's plan, as the original's timer (not the one being edited)
            let next = self
                .node
                .iter()
                .chain(self.nodes.iter())
                .filter(|n| n.vessel == id)
                .min_by(|a, b| {
                    // while a burn is flown, its node (the earliest); otherwise a node already passed comes
                    // last unless it is the only one
                    let burning = f.burn_left_mps.is_some();
                    let key = |n: &Node| (!burning && n.ut < ut - 1.0, n.ut);
                    key(a)
                        .partial_cmp(&key(b))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .copied();
            match next {
                Some(n) => {
                    let dv = (n.prograde_mps.powi(2) + n.normal_mps.powi(2) + n.radial_mps.powi(2))
                        .sqrt();
                    // Full thrust of the stage that will burn: from the throttle when it is up, else the
                    // stage readout (the engines fly the node by themselves since protocol 55).
                    let full = if f.throttle > 0.01 {
                        f.thrust_kn / f.throttle
                    } else {
                        // stages fire from the highest index down: the first left with engines burns next
                        f.stage_list
                            .iter()
                            .filter(|s| s.thrust_kn > 0.0)
                            .max_by_key(|s| s.stage_id)
                            .map(|s| s.thrust_kn)
                            .unwrap_or(0.0)
                    };
                    // Under way (protocol 55 flies nodes with the engines): the delta-v still to go and a
                    // bar that drains, as the original's burn timer; a burn that stopped short says why.
                    let text = match (f.burn_left_mps, f.burn_stopped.as_deref()) {
                        (Some(left), _) => format!(
                            "BURNING \u{b7} \u{394}v left {:.1} of {:.0} m/s",
                            left.max(0.0),
                            dv
                        ),
                        (None, Some(why)) => format!("Burn stopped: {why}"),
                        _ => match self.node_burn(&n) {
                            Some(e) => hud::burn_line(n.ut - ut, dv, Some(e.seconds), e.short_mps),
                            None => hud::burn_text(n.ut - ut, dv, f.mass_t, full),
                        },
                    };
                    let short = f.burn_left_mps.is_none()
                        && f.burn_stopped.is_none()
                        && self
                            .node_burn(&n)
                            .is_some_and(|e| e.short_mps >= hud::SHORT_MPS);
                    el.class_list().toggle_with_force("short", short).ok();
                    set_text(&self.doc, "fh-burn-text", &text);
                    el.class_list().add_1("on").ok();
                    el.class_list()
                        .toggle_with_force("burning", f.burn_left_mps.is_some())
                        .ok();
                    el.class_list()
                        .toggle_with_force(
                            "stopped",
                            f.burn_left_mps.is_none() && f.burn_stopped.is_some(),
                        )
                        .ok();
                    if let Some(h) = el.dyn_ref::<HtmlElement>() {
                        let left = f.burn_left_mps.map(f64::from).unwrap_or(dv);
                        let pct = if dv > 0.0 {
                            (left / dv).clamp(0.0, 1.0) * 100.0
                        } else {
                            0.0
                        };
                        h.style().set_property("--p", &format!("{pct:.1}%")).ok();
                    }
                }
                None => {
                    el.class_list().remove_1("on").ok();
                }
            }
        }
        let apsides = body
            .map(|b| hud::apsides(&v.orbit, b.radius_m, b.mu, ut))
            .unwrap_or((None, (f64::NAN, f64::NAN)));
        hud::update(
            &self.doc,
            &hud::HudState {
                f,
                attitude: &self.attitude,
                rendezvous_hold: self.rendezvous.hold,
                orbit_speed: self.speed_orbit,
                speed_label: &if self.speed_orbit {
                    self.tr("HUD/Orbit", "ORBIT")
                } else {
                    self.tr("HUD/Surface", "SURFACE")
                },
                orbital_speed_mps: (v.velocity_mps - body_vel).length(),
                apsides,
                brakes_latched: self.brakes_latched,
            },
        );
        // Mission elapsed time and the records for the flight report.
        let launch_ut = stored(&format!("ose.launchUt.{id}"))
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        set_text(
            &self.doc,
            "fh-met",
            &if launch_ut > 0.0 {
                format!(
                    "{} {}",
                    self.tr("HUD/MET", "MET"),
                    hud::fmt_met(ut - launch_ut)
                )
            } else {
                String::new()
            },
        );
        {
            let mut rec = self.flight_records.borrow_mut();
            if rec.as_ref().map(|r| r.vessel) != Some(id) {
                // Going on EVA and boarding again switches vessels and back: each keeps its own records,
                // or the recovery report said a flight to 900 m peaked at the pad's 112 m.
                let mut shelf = self.flight_records_shelf.borrow_mut();
                if let Some(old) = rec.take() {
                    shelf.insert(old.vessel, old);
                }
                *rec = Some(
                    shelf
                        .remove(&id)
                        .unwrap_or_else(|| hud::FlightRecords::new(id, &v.name, launch_ut)),
                );
            }
            if let (Some(r), Some(b)) = (rec.as_mut(), body) {
                if r.launch_ut <= 0.0 && launch_ut > 0.0 {
                    r.launch_ut = launch_ut;
                }
                // height above the ground or the sea under the craft (KSP2's `AltitudeFromSurface`)
                #[cfg(target_arch = "wasm32")]
                let surface = self
                    .flight3d
                    .agl_m
                    .map(|h| h.min(f.altitude_m))
                    .unwrap_or(f.altitude_m);
                #[cfg(not(target_arch = "wasm32"))]
                let surface = f.altitude_m;
                let landed = matches!(
                    f.situation,
                    ose_net::FlightSituation::Landed | ose_net::FlightSituation::Splashed
                );
                let speed = f.surface_speed_mps.max(0.0);
                r.note(&hud::RecordSample {
                    ut,
                    altitude_m: surface,
                    speed_mps: speed,
                    g_force: f.g_force,
                    landed_or_splashed: landed,
                    at_rest: landed && speed * speed < 0.1,
                    body: &b.id,
                    crew: f.crew.iter().map(|c| c.1.clone()).collect(),
                    launched: !f.firing_engines.is_empty() || !landed,
                });
            }
        }
        // KSP2 refreshes an open report's records and log (`_recordsUpdateRate`, 0.9 s).
        if now_ms() - self.report_refresh_ms.get() > 900.0 {
            self.report_refresh_ms.set(now_ms());
            self.refresh_flight_report(ut);
        }
        if f.situation == ose_net::FlightSituation::Crashed
            && self.flight_watch.borrow().as_ref().is_some_and(|w| {
                w.vessel == id && w.situation != Some(ose_net::FlightSituation::Crashed)
            })
        {
            self.crash_report_due.set(Some((id, now_ms() + 2500.0)));
        }
        if let Some((vessel, due)) = self.crash_report_due.get() {
            if vessel != id || f.situation != ose_net::FlightSituation::Crashed {
                self.crash_report_due.set(None);
            } else if now_ms() >= due {
                self.crash_report_due.set(None);
                // the original's FailureStatus, with its reverts when the campaign and the server allow them
                let revert_off = if !self.allow_revert {
                    Some("Revert is off for this campaign")
                } else if self.others_online {
                    Some("Another player is playing this campaign")
                } else if self.revert_vessel != Some(id) {
                    Some("Nothing to revert to")
                } else {
                    None
                };
                self.show_flight_report(hud::FlightOutcome::Lost, None, Some(revert_off));
            }
        }
        // Event toasts from what changed since the last frame.
        let watch = hud::FlightWatch {
            vessel: id,
            comm: f.comm_connected || f.comm_range_m <= 0.0,
            control: f.has_control,
            body: v.reference_body,
            situation: Some(f.situation),
            charge_out: f.electric_capacity > 0.0 && f.electric_charge < 1e-3,
            stage_dry: hud::propellant_left(&f.stage_resources).is_some_and(|x| x < 1e-3),
            vessel_dry: hud::propellant_left(&f.resources).is_some_and(|x| x < 1e-3),
            ablator_out: f
                .part_resources
                .iter()
                .any(|r| r.1 == "Ablator" && r.3 > 0.0 && r.2 < 1e-3),
            // the original recovers a vessel Landed or Splashed on the home world
            recoverable: matches!(
                f.situation,
                ose_net::FlightSituation::Landed | ose_net::FlightSituation::Splashed
            ) && body.is_some_and(|b| b.id == "Kerbin")
                && !f.eva,
            transferring: f.transfer.is_some(),
        };
        // The original's RECOVERABLE tab at the top centre.
        if let Some(el) = self.doc.get_element_by_id("fh-recoverable") {
            el.class_list()
                .toggle_with_force("on", watch.recoverable)
                .ok();
        }
        let before = self.flight_watch.replace(Some(watch.clone()));
        if let Some(before) = before {
            let name = body.map(|b| b.id.as_str()).unwrap_or("the body");
            for (text, tier) in hud::flight_events(&before, &watch, &v.name, name) {
                hud::push(&self.doc, &text, tier);
            }
        }
        if let Some(scene) = &self.scene {
            let mut seen = self.soi_seen.borrow_mut();
            for o in scene
                .vessels
                .iter()
                .filter(|o| o.id != id && o.owner.is_some() && o.owner == self.player_id)
            {
                // KSP2's `OrbiterComponent.CheckInactiveVesselCollision`: an inactive vessel (not debris) in flight
                // whose orbit dips below the highest terrain gets one alert until its orbit clears it again.
                let body = scene.bodies.get(o.reference_body as usize);
                let crashing = !o.name.ends_with(" debris")
                    && matches!(
                        o.situation(),
                        Some(
                            ose_net::FlightSituation::Flying
                                | ose_net::FlightSituation::SubOrbital
                                | ose_net::FlightSituation::Orbit
                                | ose_net::FlightSituation::Escaping
                        )
                    )
                    && body.is_some_and(|b| hud::on_crash_course(&o.orbit, b));
                let mut crash_seen = self.crash_course_seen.borrow_mut();
                if !crashing {
                    crash_seen.remove(&o.id);
                } else if crash_seen.insert(o.id) {
                    hud::push(
                        &self.doc,
                        &format!("Inactive Crash Course: {} on crashing trajectory!", o.name),
                        "warning",
                    );
                }
                let was = seen.insert(o.id, o.reference_body);
                if was.is_some_and(|b| b != o.reference_body) {
                    if let Some(b) = scene.bodies.get(o.reference_body as usize) {
                        hud::push(
                            &self.doc,
                            // `InactiveVesselEnteredSOIMessage`, an alert with its title
                            &format!(
                                "SOI Entered Event: Inactive vessel: {} entered {}'s SOI!",
                                o.name, b.id
                            ),
                            "alert",
                        );
                    }
                }
            }
        }
        // Altimeter mode: sea level (the readout above) or terrain, from the planet map the ground is drawn from.
        #[cfg(target_arch = "wasm32")]
        let agl = self.flight3d.agl_m;
        #[cfg(not(target_arch = "wasm32"))]
        let agl: Option<f64> = None;
        // Height above the drawn ground, unclamped: below zero means the craft is under what is drawn.
        if let (Some(h), Some(el)) = (agl, self.doc.get_element_by_id("flight-hud")) {
            el.set_attribute("data-ose-agl", &format!("{h:.2}")).ok();
        }
        match (self.alt_terrain, agl) {
            (true, Some(h)) => {
                set_text(
                    &self.doc,
                    "fh-alt-mode",
                    &self.tr("HUD/Ground Level", "TERRAIN"),
                );
                set_text(&self.doc, "fh-altitude", &hud::fmt_dist(h.max(0.0)));
            }
            _ => set_text(
                &self.doc,
                "fh-alt-mode",
                &self.tr("HUD/Sea Level", "SEA LEVEL"),
            ),
        }
        // Target: distance and closing speed, the TARGET speed mode, and the SAS target buttons.
        let tgt = match self.target {
            Some(ose_net::TargetId::Vessel(t)) => scene.vessel(t),
            _ => None,
        };
        if matches!(self.target, Some(ose_net::TargetId::Vessel(_))) && tgt.is_none() {
            // The target is gone (recovered, crashed).
            set_text(&self.doc, "fh-target", "");
        }
        // A body target: the server's distance to its surface and speed relative to it.
        let body_rel = match (self.target, v.target) {
            (Some(ose_net::TargetId::Body(b)), Some(r))
                if r.target == ose_net::TargetId::Body(b) =>
            {
                Some((
                    self.target_name(ose_net::TargetId::Body(b)),
                    r.distance_m,
                    r.relative_velocity_mps.length(),
                ))
            }
            _ => None,
        };
        let rel = body_rel.or_else(|| {
            tgt.map(|t| match v.target {
                Some(r) if r.target == ose_net::TargetId::Vessel(t.id) => (
                    t.name.clone(),
                    r.distance_m,
                    r.relative_velocity_mps.length(),
                ),
                _ => {
                    let d = scene.vessel_position(t, ut) - scene.vessel_position(v, ut);
                    (
                        t.name.clone(),
                        d.length(),
                        (t.velocity_mps - v.velocity_mps).length(),
                    )
                }
            })
        });
        match &rel {
            Some((name, dist, speed)) => set_text(
                &self.doc,
                "fh-target",
                &format!(
                    "Target {name} \u{b7} {} \u{b7} {speed:.1} m/s",
                    hud::fmt_dist(*dist)
                ),
            ),
            None => set_text(&self.doc, "fh-target", ""),
        }
        if self.speed_target {
            match &rel {
                Some((_, _, speed)) => {
                    set_text(&self.doc, "fh-speed-mode", &self.tr("HUD/Target", "TARGET"));
                    set_text(&self.doc, "fh-speed", &format!("{speed:.1} m/s"));
                }
                None => set_text(
                    &self.doc,
                    "fh-speed-mode",
                    &self.tr("HUD/Surface", "SURFACE"),
                ),
            }
        }
        for id in ["fh-sas-target", "fh-sas-antitarget"] {
            if let Some(b) = self.doc.get_element_by_id(id) {
                if rel.is_some() {
                    b.remove_attribute("disabled").ok();
                } else {
                    b.set_attribute("disabled", "").ok();
                }
                let on = match self.attitude {
                    ose_net::AttitudeMode::Target => id == "fh-sas-target",
                    ose_net::AttitudeMode::AntiTarget => id == "fh-sas-antitarget",
                    _ => false,
                };
                b.class_list().toggle_with_force("on", on).ok();
            }
        }
    }

    /// Home: put the camera of the current screen back where it starts.
    /// Pivot the VAB camera on a part, or on the whole craft for `None` or the part it already pivots on.
    #[cfg(target_arch = "wasm32")]
    fn vab_focus(&mut self, part: Option<usize>) {
        let on = part.filter(|&i| {
            let again = self.vab_focused == Some(i) && self.vab3d.focus.is_some();
            !again && self.vab3d.focus_part(i)
        });
        if on.is_none() {
            self.vab3d.focus = None;
        }
        self.vab_focused = on;
        let note = match on {
            Some(i) => format!(
                "Camera on {}: V or a middle click off it for the whole craft",
                self.editor
                    .craft
                    .parts
                    .get(i)
                    .and_then(|p| self.catalog.get(&p.part_id))
                    .map(|d| d.title.clone())
                    .unwrap_or_else(|| "the part".into())
            ),
            None => "Camera on the whole craft".into(),
        };
        hud::push(&self.doc, &note, "passive");
    }

    fn reset_camera(&mut self) {
        #[cfg(target_arch = "wasm32")]
        {
            if self.flight_active() {
                self.flight3d.reset_view();
                return;
            }
            if self.in_session && self.vab_active() {
                let plane = self.editor.is_plane();
                self.vab3d.reset_view(plane);
                return;
            }
            if self.in_session && self.ksc_active() {
                self.ksc3d.focus(None);
                return;
            }
        }
        if self.map_mode && self.flying.is_some() {
            self.frame_flight_map();
            return;
        }
        self.frame_focus();
    }

    /// The original's loading screen on a scene change: the destination's art and a loading tip, held until the
    /// scene's models arrive (at least a moment, at most a few seconds). It never takes clicks.
    fn loading_screen(&mut self, place: Option<&'static str>, now: f64) {
        if place != self.loading_place {
            let from = std::mem::replace(&mut self.loading_place, place);
            if let Some(to) = place {
                let art = match (from, to) {
                    (None, _) => {
                        if js_sys::Math::random() < 0.5 {
                            "game"
                        } else {
                            "game2"
                        }
                    }
                    (Some("flight"), "ksc") => "recover",
                    (Some("vab") | Some("ksc"), "flight") => {
                        if self
                            .launch_site
                            .as_deref()
                            .is_some_and(|s| s.starts_with("Runway"))
                        {
                            "runway"
                        } else {
                            "launchpad"
                        }
                    }
                    (_, "flight") => "game2",
                    (_, p) => p,
                };
                let tips: Vec<&String> = (2..400)
                    .map_while(|i| self.loc.get(&format!("LoadingTips/Tip{i}")))
                    .collect();
                let tip = if tips.is_empty() {
                    "Loading...".to_string()
                } else {
                    let i = (js_sys::Math::random() * tips.len() as f64) as usize;
                    tips[i.min(tips.len() - 1)].replace('\u{fffd}', "...")
                };
                if let Some(img) = self.doc.get_element_by_id("loading-art") {
                    img.set_attribute("src", &format!("assets/loading/{art}.jpg"))
                        .ok();
                }
                set_text(&self.doc, "loading-tip", &tip);
                if let Some(el) = self.doc.get_element_by_id("loading") {
                    el.set_attribute("data-ose-art", art).ok();
                    el.class_list().add_1("show").ok();
                }
                self.loading_since = Some(now);
            }
        }
        let Some(t0) = self.loading_since else {
            return;
        };
        #[cfg(target_arch = "wasm32")]
        let loading = self.gpu.as_ref().map(|g| g.models_loading()).unwrap_or(0);
        #[cfg(not(target_arch = "wasm32"))]
        let loading = 0usize;
        let shown = now - t0;
        if self.loading_place.is_none() || (shown > 900.0 && loading == 0) || shown > 6000.0 {
            if let Some(el) = self.doc.get_element_by_id("loading") {
                el.class_list().remove_1("show").ok();
            }
            self.loading_since = None;
        }
    }

    /// The flight's other sounds: wind rising with dynamic pressure, the re-entry roar with heat flux, a sonic
    /// boom through Mach 1, a part overheating, chutes opening and cut, legs and panels moving.
    fn flight_sounds(&mut self, flight: Option<(u64, &ose_net::FlightReadout)>, menu_open: bool) {
        let Some((id, f)) = flight.filter(|_| !menu_open) else {
            self.audio.level_loop("wind", 0.0, 1.0);
            self.audio.level_loop("reentry", 0.0, 1.0);
            self.audio.level_loop("jetpack", 0.0, 1.0);
            self.flight_sound_state = None;
            return;
        };
        let wind = (f.dynamic_pressure_kpa / 25.0).clamp(0.0, 1.0);
        self.audio.level_loop("wind", wind, 0.8 + 0.4 * wind);
        let flux = f.heat.iter().map(|h| h.3).fold(0.0f32, f32::max) as f64;
        self.audio
            .level_loop("reentry", (flux / 300.0).clamp(0.0, 1.0), 1.0);
        let chutes: Vec<(u16, ose_net::ChuteState)> =
            f.parachutes.iter().map(|c| (c.0, c.1)).collect();
        let now = FlightSoundState {
            vessel: id,
            supersonic: f.surface_speed_mps > 343.0 && f.dynamic_pressure_kpa > 1.0,
            lights: f.lights,
            hot: f
                .heat
                .iter()
                .filter(|h| h.2 > 0.0 && h.1 / h.2 > 0.8)
                .map(|h| h.0)
                .collect(),
            chutes,
            chutes_lost: f.chute_safety.iter().filter(|c| c.3).map(|c| c.0).collect(),
            bays: f.cargo_bays.clone(),
            fairings_gone: f.fairings.iter().filter(|x| x.1).count(),
            step_at: self
                .flight_sound_state
                .as_ref()
                .filter(|w| w.vessel == id)
                .map(|w| w.step_at)
                .unwrap_or(0.0),
        };
        // A Kerbal on EVA: footsteps while walking, the jetpack while flying it.
        let landed = matches!(f.situation, ose_net::FlightSituation::Landed);
        // Walking moves the Kerbal without a surface speed, so the keys say when it walks (and runs).
        let k = &self.keys;
        let moving = k.pitch() != 0.0 || k.roll() != 0.0;
        let thrusting = moving || k.is("Space") || k.is("ShiftLeft") || k.is("ControlLeft");
        let running = k.is("ShiftLeft");
        self.audio.level_loop(
            "jetpack",
            if f.eva && !landed && thrusting {
                1.0
            } else {
                0.0
            },
            1.0,
        );
        let mut now = now;
        let t = now_ms();
        let pace = if running { 300.0 } else { 450.0 };
        if f.eva && landed && moving && t - now.step_at > pace {
            self.audio.play("footstep");
            now.step_at = t;
        }
        if let Some(was) = self.flight_sound_state.as_ref().filter(|w| w.vessel == id) {
            for (part, open) in &now.bays {
                if was.bays.iter().any(|b| b.0 == *part && b.1 != *open) {
                    self.audio
                        .play(if *open { "bay_open" } else { "bay_close" });
                }
            }
            if now.fairings_gone > was.fairings_gone {
                self.audio.play("decouple");
            }
            if now.supersonic && !was.supersonic {
                self.audio.play("sonic_boom");
            }
            if now.lights != was.lights && !f.part_lights.is_empty() {
                self.audio
                    .play(if now.lights { "light_on" } else { "light_off" });
            }
            if now.hot.iter().any(|p| !was.hot.contains(p)) {
                self.audio.play("overheat");
            }
            for (part, state) in &now.chutes {
                let before = was.chutes.iter().find(|c| c.0 == *part).map(|c| c.1);
                if before != Some(*state) {
                    match state {
                        ose_net::ChuteState::Deployed | ose_net::ChuteState::SemiDeployed
                            if !matches!(
                                before,
                                Some(ose_net::ChuteState::Deployed)
                                    | Some(ose_net::ChuteState::SemiDeployed)
                            ) =>
                        {
                            self.audio.play("parachute")
                        }
                        ose_net::ChuteState::Cut => self.audio.play("chute_cut"),
                        _ => {}
                    }
                }
            }
            // `Module_Parachute.UpdateCut`: "Parachute Destroyed" (PartModules/Notifications)
            if now.chutes_lost.iter().any(|p| !was.chutes_lost.contains(p)) {
                hud::push(
                    &self.doc,
                    "Parachute Destroyed: parachute was destroyed by aerodynamic or thermal forces",
                    "alert",
                );
            }
        }
        self.flight_sound_state = Some(now);
    }

    fn show_sound_toggle(&self) {
        for id in ["sound-toggle", "main-sound", "settings-sound"] {
            if let Some(el) = self.doc.get_element_by_id(id) {
                el.set_text_content(Some(if self.audio.muted {
                    "Sound: off"
                } else {
                    "Sound: on"
                }));
            }
        }
    }

    /// The scene's music, the engine loop and staging sounds in flight.
    fn update_audio(&mut self, now: f64) {
        let menu_open = self
            .doc
            .get_element_by_id("menu")
            .map(|m| !m.class_list().contains("hidden"))
            .unwrap_or(false);
        let front = self
            .doc
            .query_selector(
                "#menu:not(.hidden) #screen-login.open, #menu:not(.hidden) #screen-name.open, #menu:not(.hidden) #screen-sessions.open",
            )
            .ok()
            .flatten()
            .is_some();
        let flight = self.flying.and_then(|id| {
            let scene = self.scene.as_ref()?;
            let v = scene.vessel(id)?;
            let body = scene.bodies.get(v.reference_body as usize)?.id.clone();
            Some((id, body, v.flight.clone()))
        });
        let scene = match &flight {
            _ if !self.in_session || front => audio::Scene::MainMenu,
            _ if self.vab_visible() => audio::Scene::Vab,
            _ if self.tracking_open && self.flying.is_none() && !menu_open => {
                audio::Scene::Tracking
            }
            _ if self.screen_open("rnd") => audio::Scene::Rnd,
            _ if self.screen_open("mission") => audio::Scene::Mission,
            Some((_, body, _)) if !menu_open => audio::Scene::Flight(body),
            _ => audio::Scene::Ksc,
        };
        self.audio.music(Some(audio::scene_music(scene)));
        let place = match scene {
            audio::Scene::MainMenu => None,
            // The Game Menu is an overlay: opening or closing it is not a trip anywhere.
            _ if self.screen_open("paused") => self.loading_place,
            audio::Scene::Vab => Some("vab"),
            audio::Scene::Rnd => Some("rnd"),
            audio::Scene::Mission => Some("mission"),
            _ if self.screen_open("training") => Some("training"),
            _ if self.flying.is_some() => Some("flight"),
            audio::Scene::Tracking => Some("tracking"),
            _ if self.tracking_open && menu_open => self.loading_place,
            _ => Some("ksc"),
        };
        self.loading_screen(place, now);
        // Ambience under the music: the launch pad emitter around the KSC, the hall in the VAB.
        self.audio.ambience(match scene {
            audio::Scene::Vab => Some("vab_ambience"),
            // The original's launch pad point emitter (machinery, vents) under the KSC's music.
            audio::Scene::Ksc => Some("ksc_launchpad"),
            _ => None,
        });
        // In flight it fades out as the craft leaves the campus.
        #[cfg(target_arch = "wasm32")]
        let pad_near = if flight.is_some() && !menu_open {
            1.0 - ((self.flight3d.ksc_distance - 600.0) / 2_400.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        #[cfg(not(target_arch = "wasm32"))]
        let pad_near = 0.0;
        self.audio.level_loop("ksc_launchpad", pad_near, 1.0);
        let mut level = 0.0;
        let mut solid = false;
        if let Some((id, _, Some(f))) = &flight {
            if f.thrust_kn > 0.1 && !menu_open {
                // Thrust with the throttle closed is solid boosters, which have no throttle.
                solid = f.throttle <= 0.01;
                level = if solid { 1.0 } else { f.throttle.max(0.2) };
            }
            #[cfg(not(target_arch = "wasm32"))]
            let gone = 0usize;
            #[cfg(target_arch = "wasm32")]
            let gone = self
                .flight_craft
                .as_ref()
                .map(|craft| {
                    let catalog = &self.catalog;
                    let is_dec =
                        |pid: &str| catalog.get(pid).map(|p| p.is_decoupler).unwrap_or(false);
                    flight3d::jettisoned(craft, f.stage as usize, &is_dec)
                        .iter()
                        .filter(|g| **g)
                        .count()
                })
                .unwrap_or(0);
            if let Some((vid, stage, was_gone)) = self.last_stage {
                if vid == *id && f.stage > stage {
                    self.audio.play("stage");
                    if gone > was_gone {
                        self.audio.play("decouple");
                    }
                }
            }
            self.last_stage = Some((*id, f.stage, gone));
            if f.situation == ose_net::FlightSituation::Crashed
                && self
                    .last_situation
                    .as_ref()
                    .is_some_and(|(v, s)| *v == *id && *s != ose_net::FlightSituation::Crashed)
            {
                self.audio.play("explosion");
            }
            self.last_situation = Some((*id, f.situation));
        } else {
            self.last_stage = None;
        }
        let mass = flight
            .as_ref()
            .and_then(|(_, _, f)| f.as_ref().map(|f| f.mass_t))
            .unwrap_or(10.0);
        // Heavier rockets rumble lower.
        let rate = (1.15 - 0.08 * mass.max(1.0).ln()).clamp(0.75, 1.15);
        let key = if solid { "engine_srb" } else { "engine_liquid" };
        self.audio.engine(key, level, rate);
        self.flight_sounds(
            flight
                .as_ref()
                .and_then(|(id, _, f)| f.as_ref().map(|f| (*id, f))),
            menu_open,
        );
        self.audio.tick(now, &self.doc);
    }

    /// Refresh the flight HUD from the vessel's readout.
    /// VESSEL-RESOURCES: the G-force the crew feels (the server works it out as KSP2's `geeForce`: the change
    /// in velocity over the last steps less gravity) and charge, monopropellant and ablator.
    fn update_vessel_resources(&self, _v: &ose_net::VesselState, f: &ose_net::FlightReadout) {
        let g = if f.g_force.is_finite() {
            f.g_force
        } else {
            0.0
        };
        set_text(&self.doc, "fh-g-text", &format!("{g:.1} g"));
        if let Some(i) = self
            .doc
            .get_element_by_id("fh-g-fill")
            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
        {
            i.style()
                .set_property(
                    "width",
                    &format!("{:.0}%", (g / 15.0).clamp(0.0, 1.0) * 100.0),
                )
                .ok();
            i.class_list().toggle_with_force("hi", g > 6.0).ok();
        }
        let mut html = String::new();
        for (id, short) in [
            ("ElectricCharge", "EC"),
            ("MonoPropellant", "MP"),
            ("Ablator", "AB"),
        ] {
            if let Some((_, amount, cap)) = f.resources.iter().find(|r| r.0 == id && r.2 > 0.0) {
                html.push_str(&format!(
                    "<div class=\"vr-row\" title=\"{name}\"><span>{short}</span><div class=\"vr-bar\"><i style=\"width:{pct:.0}%\"></i></div><b>{amt}/{capt}</b></div>",
                    amt = if *cap < 10.0 { format!("{amount:.2}") } else { format!("{amount:.0}") },
                    capt = if *cap < 10.0 { format!("{cap:.2}") } else { format!("{cap:.0}") },
                    name = hud::resource_name(id),
                    pct = (amount / cap).clamp(0.0, 1.0) * 100.0,
                ));
            }
        }
        if let Some(el) = self.doc.get_element_by_id("fh-vres-list") {
            let key = format!("{}:{}", html.len(), hud::fnv(&html));
            if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
                el.set_inner_html(&html);
                el.set_attribute("data-ose-key", &key).ok();
            }
        }
    }

    /// The Mission Tracker in the corner: the missions taken on, at the KSC, in the VAB and in the tracking
    /// station; not in sandbox (no missions), on the facility screens or the menus. Flight has its own, on the
    /// app bar (`fh-missions`).
    fn update_mission_tracker(&self) {
        let Some(el) = self.doc.get_element_by_id("mission-tracker") else {
            return;
        };
        let tracked = self
            .science
            .as_ref()
            .filter(|s| s.tech_tree)
            .map(|s| missions::tracked(&s.missions, &self.untracked_missions))
            .unwrap_or_default();
        let place = matches!(self.open_menu_screen(), None | Some("ksc" | "vab"));
        let show = self.in_session && self.flying.is_none() && place && !tracked.is_empty();
        el.class_list().toggle_with_force("open", show).ok();
        if !show {
            return;
        }
        let html = missions::render_tracker(&tracked, &self.loc);
        let key = format!("{}:{}", html.len(), hud::fnv(&html));
        if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
            el.set_inner_html(&html);
            el.set_attribute("data-ose-key", &key).ok();
        }
    }

    fn update_flight_hud(&self) {
        hud::update_thermal(
            &self.doc,
            self.flying
                .and_then(|id| self.scene.as_ref()?.vessel(id)?.flight.as_ref()),
        );
        let Some(id) = self.flying else { return };
        if let Some(el) = self.doc.get_element_by_id("flight-hud") {
            el.class_list().toggle_with_force("map", self.map_mode).ok();
        }
        if self.map_mode {
            self.render_map_info();
        }
        let Some(v) = self.scene.as_ref().and_then(|s| s.vessel(id)) else {
            return;
        };
        // A Kerbal on a ladder: where it is drawn from the craft it holds (along local up, and out from it), m.
        if let (Some(scene), Some((holder, _))) = (
            self.scene.as_ref(),
            v.flight.as_ref().and_then(|f| f.on_ladder),
        ) {
            if let (Some(h), Some(el)) = (
                scene.vessel(holder),
                self.doc.get_element_by_id("flight-hud"),
            ) {
                let ut = self.time.ut_at(now_ms());
                let d = scene.vessel_position(v, ut) - scene.vessel_position(h, ut);
                let up = (scene.vessel_position(h, ut)
                    - scene.position(h.reference_body as usize, ut))
                .normalized();
                let along = d.dot(up);
                let out = (d - up * along).length();
                el.set_attribute("data-ose-ladder", &format!("{along:.2},{out:.2}"))
                    .ok();
            }
        }
        for button in ["fh-science", "fh-act-science"] {
            if let Some(el) = self.doc.get_element_by_id(button) {
                el.class_list()
                    .toggle_with_force("science-ready", v.science_available)
                    .ok();
                if v.science_available {
                    el.remove_attribute("disabled").ok();
                } else {
                    el.set_attribute("disabled", "").ok();
                }
            }
        }
        let Some(f) = &v.flight else {
            // On rails: the readout's last values would be stale; altitude and speed from the orbit.
            if let Some(scene) = &self.scene {
                let rb = v.reference_body as usize;
                if let Some(body) = scene.bodies.get(rb) {
                    let ut = self.time.ut_at(now_ms());
                    let alt = (scene.vessel_position(v, ut) - scene.position(rb, ut)).length()
                        - body.radius_m;
                    set_text(&self.doc, "fh-altitude", &tracking::km(alt));
                    if let Some(el) = self.doc.get_element_by_id("flight-hud") {
                        el.set_attribute("data-ose-altitude", &format!("{alt:.1}"))
                            .ok();
                    }
                }
            }
            for id in ["fh-speed", "fh-vspeed", "fh-twr"] {
                set_text(&self.doc, id, "--");
            }
            set_text(&self.doc, "fh-situation", "on rails");
            return;
        };
        self.update_vessel_resources(v, f);
        let alt = if f.altitude_m.abs() >= 100_000.0 {
            format!("{:.1} km", f.altitude_m / 1000.0)
        } else {
            format!("{:.0} m", f.altitude_m)
        };
        set_text(&self.doc, "fh-altitude", &alt);
        set_text(
            &self.doc,
            "fh-speed",
            &format!("{:.1} m/s", f.surface_speed_mps),
        );
        set_text(
            &self.doc,
            "fh-vspeed",
            &format!("{:+.1} m/s", f.vertical_speed_mps),
        );
        set_text(&self.doc, "fh-situation", &format!("{:?}", f.situation));
        self.update_crew_buttons(f);
        // Where the vessel stands on its body (latitude, longitude in degrees), for the walking test hook.
        if let Some(scene) = &self.scene {
            let rb = v.reference_body as usize;
            let ut = self.time.ut_at(now_ms());
            let r = scene.vessel_position(v, ut) - scene.position(rb, ut);
            let spin = self
                .body_spins
                .get(rb)
                .map(|b| {
                    let w = if b.rotation_period_s > 0.0 {
                        std::f64::consts::TAU / b.rotation_period_s
                    } else {
                        0.0
                    };
                    b.initial_rotation_deg.to_radians() + w * ut
                })
                .unwrap_or(0.0);
            let lat = (r.z / r.length().max(1.0))
                .clamp(-1.0, 1.0)
                .asin()
                .to_degrees();
            let lon = (r.y.atan2(r.x) - spin).to_degrees().rem_euclid(360.0);
            if let Some(el) = self.doc.get_element_by_id("flight-hud") {
                el.set_attribute("data-ose-latlon", &format!("{lat:.6},{lon:.6}"))
                    .ok();
            }
        }
        // Timed experiments counting down from the server's last report.
        let elapsed = (now_ms() - self.running_since_ms) / 1000.0;
        let running: Vec<String> = self
            .running
            .iter()
            .map(|r| match &r.paused {
                // Waiting (protocol 56): the original's experiment status says why, and the clock stops.
                Some(why) => format!(
                    "{} paused ({:.0} s left): {why}",
                    experiment_name(&r.experiment),
                    r.remaining_s.max(0.0).ceil()
                ),
                None => format!(
                    "{} {:.0} s",
                    experiment_name(&r.experiment),
                    (r.remaining_s - elapsed).max(0.0).ceil()
                ),
            })
            .collect();
        if let Some(el) = self.doc.get_element_by_id("fh-running") {
            el.set_text_content(Some(&running.join(" \u{b7} ")));
            el.set_attribute("data-ose-running", &self.running.len().to_string())
                .ok();
        }
        // The original's active stage card header: the stage's delta-v left and its number (01, 02...).
        let (now, of) = ((f.stage + 1).min(f.stages.max(1)), f.stages.max(1));
        if let Some(el) = self.doc.get_element_by_id("fh-stage") {
            let html = format!(
                "<span class=\"sdv\">\u{394}v</span><b>{}</b><i>{now:02}</i>",
                hud::thousands(f.delta_v_now_mps.max(0.0))
            );
            if el.get_attribute("data-ose-key").as_deref() != Some(html.as_str()) {
                el.set_inner_html(&html);
                el.set_attribute("data-ose-key", &html).ok();
                el.set_attribute("title", &format!("stage {now} of {of}: delta-v left in it"))
                    .ok();
            }
        }
        // The GO button carries the stages left to fire and the delta-v, as the original's; with none left it
        // reads NO STAGES over the active stage's number (`HUD/NoStages`).
        let left = self.stages_left().unwrap_or(0);
        if let Some(b) = self.doc.get_element_by_id("fh-stage-btn") {
            b.class_list().toggle_with_force("none", left == 0).ok();
        }
        set_text(
            &self.doc,
            "fh-go-n",
            &if left == 0 {
                f.stages.min(f.stage + 1).max(1).to_string()
            } else {
                left.to_string()
            },
        );
        set_text(
            &self.doc,
            "fh-go-dv",
            &format!("\u{394}v {:.0} m/s", f.delta_v_now_mps.max(0.0) + 0.0),
        );
        set_text(
            &self.doc,
            "fh-twr",
            &format!("TWR {:.2} \u{b7} {:.0} kN", f.twr, f.thrust_kn),
        );
        // A stage with no propellant of its own (decouplers only): the fuel waiting in the next stage with
        // engines, so it does not read as an empty craft.
        let next_fuel = f
            .stage_list
            .iter()
            .filter(|s| s.thrust_kn > 0.0)
            .max_by_key(|s| s.stage_id)
            .map(|s| (s.start_mass_t - s.end_mass_t).max(0.0))
            .filter(|&t| t > 0.0 && f.propellant_t <= 1e-6);
        set_text(
            &self.doc,
            "fh-fuel",
            &match next_fuel {
                Some(t) => format!("next stage {t:.1} t (Space)"),
                None => format!(
                    "{:.1} t ({:.0}%)",
                    f.propellant_t,
                    f.propellant_fraction * 100.0
                ),
            },
        );
        if let Some(el) = self.doc.get_element_by_id("fh-stage-res") {
            let html = hud::stage_resources_html(&f.stage_resources);
            let key = format!("{}:{}", html.len(), hud::fnv(&html));
            if el.get_attribute("data-ose-key").as_deref() != Some(key.as_str()) {
                el.set_inner_html(&html);
                el.set_attribute("data-ose-key", &key).ok();
            }
        }
        let att = match f.attitude {
            ose_net::AttitudeMode::PitchHeading {
                pitch_deg,
                heading_deg,
            } => format!("pitch {pitch_deg:.0}\u{b0} hdg {heading_deg:.0}\u{b0}"),
            ose_net::AttitudeMode::Fixed(_) if self.rendezvous.hold => {
                "Holding rendezvous cue".to_string()
            }
            ose_net::AttitudeMode::Fixed(_) => "Holding a direction".to_string(),
            ose_net::AttitudeMode::SurfacePrograde => "Prograde (surface)".to_string(),
            ose_net::AttitudeMode::SurfaceRetrograde => "Retrograde (surface)".to_string(),
            ose_net::AttitudeMode::OrbitPrograde => "Prograde (orbit)".to_string(),
            ose_net::AttitudeMode::OrbitRetrograde => "Retrograde (orbit)".to_string(),
            ose_net::AttitudeMode::AntiNormal => "Anti-normal".to_string(),
            ose_net::AttitudeMode::RadialOut => "Radial out".to_string(),
            ose_net::AttitudeMode::RadialIn => "Radial in".to_string(),
            ose_net::AttitudeMode::SurfaceNormal => "Normal (surface: north)".to_string(),
            ose_net::AttitudeMode::SurfaceAntiNormal => "Anti-normal (surface: south)".to_string(),
            ose_net::AttitudeMode::SurfaceRadialOut => "Radial out (surface: up)".to_string(),
            ose_net::AttitudeMode::SurfaceRadialIn => "Radial in (surface: down)".to_string(),
            ose_net::AttitudeMode::Free => "SAS off".to_string(),
            ose_net::AttitudeMode::Target => "Target".to_string(),
            ose_net::AttitudeMode::AntiTarget => "Anti-target".to_string(),
            other => format!("{other:?}"),
        };
        set_text(&self.doc, "fh-attitude", &att);
        // The heading box over the navball (the original's compass heading).
        let heading = self.facing_pitch_heading().map(|(pitch, h)| {
            // Pointing straight up the original reads the heading of the craft's top (180 on the
            // pad, where rockets stand with their top to the south).
            match self.current_nav() {
                Some(n) if pitch > 89.5 => n.top.dot(n.east).atan2(n.top.dot(n.north)).to_degrees(),
                _ => h,
            }
        });
        set_text(
            &self.doc,
            "fh-heading",
            &heading
                // 359.6 reads 000, not 360
                .map(|h| format!("{:03}\u{b0}", (h.round() as i64).rem_euclid(360)))
                .unwrap_or_else(|| "--".into()),
        );
        if let Some(el) = self.doc.get_element_by_id("fh-bezel") {
            el.set_inner_html(&hud::navball_bezel_svg(
                f.throttle,
                f.vertical_speed_mps,
                heading,
            ));
        }
        // Joint stress: worst joint load over its break limit (1 breaks), as the bar's fill and colour.
        let stress = f.joint_stress.clamp(0.0, 1.0);
        if let Some(bar) = self
            .doc
            .get_element_by_id("fh-stress-fill")
            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
        {
            let hue = 120.0 * (1.0 - stress);
            bar.style()
                .set_property("width", &format!("{:.0}%", stress * 100.0))
                .ok();
            bar.style()
                .set_property("background", &format!("hsl({hue:.0}, 85%, 50%)"))
                .ok();
        }
        if let Some(el) = self.doc.get_element_by_id("flight-hud") {
            el.set_attribute("data-ose-stress", &format!("{:.3}", f.joint_stress))
                .ok();
            el.set_attribute("data-ose-flex", &f.flex.len().to_string())
                .ok();
        }
        set_text(
            &self.doc,
            "fh-ec",
            &format!("EC {:.0} / {:.0}", f.electric_charge, f.electric_capacity),
        );
        set_text(
            &self.doc,
            "fh-control",
            if f.has_control {
                ""
            } else {
                "NO CONTROL: the probe cores are out of electric charge"
            },
        );
        if let Some(bar) = self
            .doc
            .get_element_by_id("fh-throttle-fill")
            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
        {
            bar.style()
                .set_property("height", &format!("{:.0}%", f.throttle * 100.0))
                .ok();
        }
        if let Some(el) = self.doc.get_element_by_id("flight-hud") {
            el.set_attribute("data-ose-altitude", &format!("{:.1}", f.altitude_m))
                .ok();
            el.set_attribute("data-ose-situation", &format!("{:?}", f.situation))
                .ok();
            // Test hook: the largest control surface deflection this readout carries, degrees.
            let deflection = f
                .control_surfaces
                .iter()
                .map(|c| c.1.abs())
                .fold(0.0f32, f32::max);
            el.set_attribute(
                "data-ose-deflection",
                &format!("{:.1}", deflection.to_degrees()),
            )
            .ok();
            // Test hook: the largest engine gimbal angle in the readout, degrees.
            let gimbal = f
                .gimbals
                .iter()
                .map(|g| g.1.abs().max(g.2.abs()))
                .fold(0.0f32, f32::max);
            el.set_attribute("data-ose-gimbal", &format!("{:.2}", gimbal.to_degrees()))
                .ok();
            // Test hook: metres to the nearest other vessel around the same body, from the latest snapshot
            // (every vessel in it is at the same tick), whether or not the 3D view draws it.
            if let Some(scene) = self.scene.as_ref() {
                if let Some(me) = self.flying.and_then(|id| scene.vessel(id)) {
                    let nearest = scene
                        .vessels
                        .iter()
                        .filter(|o| o.id != me.id && o.reference_body == me.reference_body)
                        .map(|o| (o.position_m - me.position_m).length())
                        .fold(f64::INFINITY, f64::min);
                    if nearest.is_finite() {
                        el.set_attribute("data-ose-nearest-m", &format!("{nearest:.0}"))
                            .ok();
                    } else {
                        el.remove_attribute("data-ose-nearest-m").ok();
                    }
                }
            }
        }
    }

    fn render_sessions(&self, sessions: &[SessionInfo]) {
        let Some(list) = self.doc.get_element_by_id("sessions") else {
            return;
        };
        let mut html = String::new();
        for s in sessions {
            // A picture for each campaign (the original shows one of its screenshots), steady per campaign.
            const ART: [&str; 7] = [
                "ksc",
                "launchpad",
                "runway",
                "tracking",
                "mission",
                "rnd",
                "game2",
            ];
            let art = ART[(hud::fnv(&s.id) % ART.len() as u64) as usize];
            let ownership = match s.owner {
                Some(owner) if Some(owner) == self.player_id => "Owned by you".to_string(),
                Some(_) => format!("Owner: {}", s.owner_name.as_deref().unwrap_or("unknown")),
                None => "Unowned".to_string(),
            };
            let manage = if s.owner.is_none() {
                format!("<button data-ose=\"session-claim\" data-ose-session=\"{}\">Own session</button>", esc(&s.id))
            } else if s.owner == self.player_id {
                format!("<button data-ose=\"session-delete\" data-ose-session=\"{}\" {} title=\"All players must leave before deletion\">Delete</button>", esc(&s.id), if s.players > 0 { "disabled" } else { "" })
            } else {
                String::new()
            };
            html.push_str(&format!(
                "<li data-ose=\"session\" data-ose-id=\"{id}\" class=\"has-thumb\"><i class=\"sess-thumb\" style=\"background-image:url(assets/loading/{art}.jpg)\"></i><div><div class=\"name\">{name}</div>\
                 <div class=\"meta\">{mode} \u{b7} {ut} \u{b7} {players} {pl} online \u{b7} {ownership}</div></div>\
                 <div class=\"session-actions\"><button data-ose=\"session-join\" data-ose-session=\"{id}\">Resume</button><button data-ose=\"session-share\" data-ose-session=\"{id}\">Share</button>{manage}</div></li>",
                ownership = esc(&ownership),
                id = esc(&s.id),
                name = esc(&s.name),
                mode = mode_name(s.mode),
                ut = kerbin_time::format_ut(s.ut_s),
                players = s.players,
                pl = if s.players == 1 { "player" } else { "players" },
            ));
        }
        if html.is_empty() {
            html = "<li class=\"empty\">no campaigns yet; start a new one</li>".into();
        }
        list.set_inner_html(&html);
    }

    fn join_session(&mut self, id: &str) {
        set_text(&self.doc, "menu-note", &format!("joining {id}..."));
        if let Some(ws) = &self.ws {
            send(ws, &ClientMessage::SelectSession { id: id.to_string() });
        }
    }

    fn render_presets(&self) {
        let Some(sel) = self.doc.get_element_by_id("create-preset") else {
            return;
        };
        let mut html = String::new();
        for (i, p) in self.difficulty_presets.iter().enumerate() {
            let selected = if p.name.eq_ignore_ascii_case("normal") {
                " selected"
            } else {
                ""
            };
            html.push_str(&format!(
                "<option value=\"{i}\"{selected}>{}</option>",
                esc(&p.name)
            ));
        }
        html.push_str("<option value=\"custom\">Custom</option>");
        sel.set_inner_html(&html);
    }

    /// One row per definition: a checkbox for Bool, a slider for Percentage; exploration rows only in
    /// Exploration mode.
    fn render_difficulty_form(&self) {
        let Some(grid) = self.doc.get_element_by_id("difficulty") else {
            return;
        };
        let mode = select_value(&self.doc, "create-mode").unwrap_or_default();
        let mut html = String::new();
        let mut section = String::new();
        for d in &self.difficulty_defs {
            if d.group == "exploration" && mode != "Exploration" {
                continue;
            }
            if d.section != section {
                section = d.section.clone();
                html.push_str(&format!("<div class=\"section\">{}</div>", esc(&section)));
            }
            let id = format!("diff-{}", esc(&d.id));
            let label = d.id.replace('_', " ");
            if d.kind == "Bool" {
                html.push_str(&format!(
                    "<span>{label}</span><input id=\"{id}\" type=\"checkbox\" data-ose-diff=\"{did}\" />",
                    did = esc(&d.id)
                ));
            } else {
                let (min, max, step) = (
                    d.min.unwrap_or(0.0),
                    d.max.unwrap_or(2.0),
                    d.step.unwrap_or(0.1),
                );
                html.push_str(&format!(
                    "<span>{label}</span><span><input id=\"{id}\" type=\"range\" min=\"{min}\" max=\"{max}\" step=\"{step}\" data-ose-diff=\"{did}\" /> <output for=\"{id}\"></output></span>",
                    did = esc(&d.id)
                ));
            }
        }
        grid.set_inner_html(&html);
        self.apply_preset();
    }

    /// Copy the chosen preset's values into the form.
    fn apply_preset(&self) {
        let Some(v) = select_value(&self.doc, "create-preset") else {
            return;
        };
        let Some(preset) = v
            .parse::<usize>()
            .ok()
            .and_then(|i| self.difficulty_presets.get(i))
        else {
            self.refresh_difficulty_outputs();
            return;
        };
        for o in &preset.options {
            let id = format!("diff-{}", o.id);
            match &o.value {
                DifficultyValue::Bool(b) => {
                    if let Some(el) = self
                        .doc
                        .get_element_by_id(&id)
                        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
                    {
                        el.set_checked(*b);
                    }
                }
                DifficultyValue::Number(n) => set_input_value(&self.doc, &id, *n),
                DifficultyValue::Choice(c) => {
                    if let Some(el) = self
                        .doc
                        .get_element_by_id(&id)
                        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
                    {
                        el.set_value(c);
                    }
                }
            }
        }
        self.refresh_difficulty_outputs();
    }

    fn refresh_difficulty_outputs(&self) {
        for d in &self.difficulty_defs {
            if d.kind != "Bool" {
                let id = format!("diff-{}", d.id);
                if let Some(v) = input_value(&self.doc, &id) {
                    if let Ok(Some(out)) = self.doc.query_selector(&format!("output[for=\"{id}\"]"))
                    {
                        out.set_text_content(Some(&format!("{:.0}%", v * 100.0)));
                    }
                }
            }
        }
    }

    fn difficulty_from_form(&self) -> Vec<DifficultyOption> {
        let mode = select_value(&self.doc, "create-mode").unwrap_or_default();
        self.difficulty_defs
            .iter()
            .filter(|d| d.group != "exploration" || mode == "Exploration")
            .filter_map(|d| {
                let id = format!("diff-{}", d.id);
                let value = if d.kind == "Bool" {
                    DifficultyValue::Bool(checkbox(&self.doc, &id)?)
                } else {
                    DifficultyValue::Number(input_value(&self.doc, &id)?)
                };
                Some(DifficultyOption {
                    id: d.id.clone(),
                    value,
                })
            })
            .collect()
    }

    fn create_session(&mut self) {
        let name = input_string(&self.doc, "create-name")
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "New campaign".into());
        let mode = match select_value(&self.doc, "create-mode").as_deref() {
            Some("Sandbox") => SessionMode::Sandbox,
            _ => SessionMode::Exploration,
        };
        let difficulty = self.difficulty_from_form();
        set_text(&self.doc, "menu-note", "creating...");
        if let Some(ws) = &self.ws {
            send(
                ws,
                &ClientMessage::CreateSession {
                    name,
                    mode,
                    difficulty,
                },
            );
        }
    }

    fn send_agency(&mut self) {
        let flag_id = input_string(&self.doc, "agency-flag")
            .map(|f| f.trim().to_string())
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| "default".into());
        let primary = input_string(&self.doc, "agency-primary").unwrap_or_else(|| "#a7aaaf".into());
        let secondary =
            input_string(&self.doc, "agency-secondary").unwrap_or_else(|| "#697184".into());
        store("ose.flag", &flag_id);
        store("ose.primary", &primary);
        store("ose.secondary", &secondary);
        if let Some(ws) = &self.ws {
            send(
                ws,
                &ClientMessage::SetAgency {
                    agency: Agency {
                        flag_id,
                        primary_rgb: parse_rgb(&primary),
                        secondary_rgb: parse_rgb(&secondary),
                    },
                },
            );
            self.agency_sent = true;
        }
    }

    fn player_name_of(&self, id: u64) -> String {
        self.campaign
            .as_ref()
            .and_then(|(_, m)| m.iter().find(|m| m.player_id == id))
            .map(|m| m.display_name.clone())
            .unwrap_or_else(|| format!("player #{id}"))
    }

    /// "warp held by X" when another player's lower warp request wins the lowest-wins arbitration.
    /// Or, with players in other times (warp is each player's own): catching up with one, or how many are
    /// in another time.
    fn update_warp_holder(&self) {
        let apart = self
            .player_times
            .iter()
            .filter(|t| t.ahead_s.abs() >= 1.0)
            .count();
        let text = match self.warp_holder {
            Some(p) if Some(p) != self.player_id => {
                format!("warp held by {}", self.player_name_of(p))
            }
            _ => match self.syncing_to {
                Some(p) => format!("catching up with {}\u{2026}", self.player_name_of(p)),
                None if apart == 1 => "1 player in another time".to_string(),
                None if apart > 1 => format!("{apart} players in another time"),
                None => String::new(),
            },
        };
        set_text(&self.doc, "warp-holder", &text);
    }

    /// Breadcrumbs: star > body > ... > vessel for what the camera looks at; rebuilt only on change.
    fn update_breadcrumbs(&mut self) {
        let Some(scene) = &self.scene else {
            return;
        };
        let (mut body, vessel) = match self.follow.and_then(|id| scene.vessel(id)) {
            Some(v) => (v.reference_body as usize, Some((v.id, v.name.clone()))),
            None => (self.camera.focus, None),
        };
        let mut chain = vec![body];
        while let Some(p) = scene.bodies[body].parent {
            body = p as usize;
            chain.push(body);
            if chain.len() > 32 {
                break;
            }
        }
        chain.reverse();
        let mut html = String::new();
        for (k, i) in chain.iter().enumerate() {
            if k > 0 {
                html.push_str(" \u{203a} ");
            }
            html.push_str(&format!(
                "<span data-ose-index=\"{i}\">{}</span>",
                scene.bodies[*i].id
            ));
        }
        if let Some((id, name)) = vessel {
            html.push_str(&format!(
                " \u{203a} <span data-ose-vessel=\"{id}\">{}</span>",
                name.replace('<', "&lt;")
            ));
        }
        if html != self.crumbs {
            if let Some(el) = self.doc.get_element_by_id("crumbs") {
                el.set_inner_html(&html);
            }
            self.crumbs = html;
        }
    }

    /// The player's own vessel, if the server has sent one.
    /// The vessel to plan for: the one followed if it is yours, else one of yours in orbit (on rails), else
    /// any of yours. A craft standing on the pad has no orbit to put a node on.
    fn my_vessel(&self) -> Option<(u64, usize)> {
        let scene = self.scene.as_ref()?;
        let mine: Vec<&ose_net::VesselState> = scene
            .vessels
            .iter()
            .filter(|v| v.owner.is_some() && v.owner == self.player_id)
            .collect();
        // The vessel being flown first: nodes and the orbit pick belong to it.
        mine.iter()
            .find(|v| Some(v.id) == self.flying)
            .or_else(|| mine.iter().find(|v| Some(v.id) == self.follow))
            .or_else(|| mine.iter().find(|v| v.flight.is_none()))
            .or_else(|| mine.first())
            .map(|v| (v.id, v.reference_body as usize))
    }

    fn add_node(&mut self) {
        if self.warp_to.is_some() {
            self.stop_warp();
        }
        let Some((vessel, rb)) = self.my_vessel() else {
            set_text(&self.doc, "node-reason", "no vessel to plan for yet");
            return;
        };
        self.ftue("FTUE_First_Maneuver");
        self.lesson_event("ManeuverCreatedMessage");
        self.lesson_event("OrbitClickedMessage");
        let now = self.time.ut_at(now_ms());
        // Another node goes after the last one planned (the original chains them); the first two minutes ahead.
        if let Some(n) = self.node.take() {
            if n.vessel == vessel {
                self.nodes.push(n);
            }
        }
        self.nodes.retain(|n| n.vessel == vessel);
        let last = self.nodes.iter().map(|n| n.ut).fold(f64::NAN, f64::max);
        let dt = if last.is_finite() {
            (last - now).max(0.0) + 600.0
        } else {
            120.0
        };
        self.node = Some(Node {
            vessel,
            anchor_ut: now,
            ut: now + dt,
            prograde_mps: 0.0,
            normal_mps: 0.0,
            radial_mps: 0.0,
        });
        set_input_value(&self.doc, "node-dt", hud::node_dt_to_slider(dt));
        set_input_value(&self.doc, "node-prograde", 0.0);
        set_input_value(&self.doc, "node-normal", 0.0);
        set_input_value(&self.doc, "node-radial", 0.0);
        if let Some(panel) = self.doc.get_element_by_id("node-panel") {
            panel.class_list().add_1("open").ok();
        }
        if self.node_el.is_none() {
            if let Some(el) = self
                .doc
                .create_element("div")
                .ok()
                .and_then(|e| e.dyn_into::<HtmlElement>().ok())
            {
                el.set_class_name("node");
                el.set_attribute("data-ose", "maneuver-node").ok();
                el.set_attribute("title", "maneuver node").ok();
                self.labels.append_child(&el).ok();
                self.node_el = Some(el);
            }
        }
        self.follow_vessel(vessel, rb);
        self.send_node();
    }

    /// A left press on a maneuver handle (the handles sit in #labels, which takes no pointer events, so the
    /// press is matched by position): start dragging it. True when a handle took the press.
    fn mnv_press(&mut self, x: f64, y: f64) -> bool {
        if self.warp_to.is_some() {
            self.stop_warp();
        }
        let Some(node) = self.node else { return false };
        let hit = (0..6).find(|k| {
            self.doc
                .get_element_by_id(&format!(
                    "mnv-{}",
                    [
                        "prograde",
                        "retrograde",
                        "normal",
                        "antinormal",
                        "radialout",
                        "radialin"
                    ][*k]
                ))
                .filter(|e| {
                    e.dyn_ref::<HtmlElement>()
                        .map(|h| {
                            h.style().get_property_value("visibility").ok().as_deref()
                                == Some("visible")
                        })
                        .unwrap_or(false)
                })
                .map(|e| {
                    let r = e.get_bounding_client_rect();
                    let (cx, cy) = (r.left() + r.width() * 0.5, r.top() + r.height() * 0.5);
                    (cx - x).powi(2) + (cy - y).powi(2) < 13.0 * 13.0
                })
                .unwrap_or(false)
        });
        let Some(k) = hit else { return false };
        self.mnv_along = 0.0;
        self.mnv_drag = Some((
            k,
            x,
            y,
            [node.prograde_mps, node.normal_mps, node.radial_mps],
        ));
        true
    }

    /// Dragging a handle outward adds delta-v along it: 1 m/s per pixel, 0.1 with Shift.
    /// A handle dragged: how far it is held out along its own direction (the slide handle moves the node).
    fn mnv_drag_to(&mut self, x: f64, y: f64) {
        let Some((k, x0, y0, _)) = self.mnv_drag else {
            return;
        };
        if k == 6 {
            self.mnv_slide(x, y);
            return;
        }
        let (ux, uy) = self.mnv_dirs[k];
        self.mnv_along = (x - x0) * ux + (y - y0) * uy;
    }

    /// Each frame a handle is held out, KSP2 adds (pixels / DPI)^2 m/s along it (`MapManeuverGizmo`): a rate
    /// control, so holding it further out burns faster, and holding still keeps adding.
    fn mnv_hold_tick(&mut self) {
        let Some((k, ..)) = self.mnv_drag.filter(|d| d.0 < 6) else {
            return;
        };
        let dv = interaction::maneuver_frame_mps(self.mnv_along, interaction::MANEUVER_DPI, 1.0);
        if dv == 0.0 {
            return;
        }
        let (axis, sign) = (k / 2, if k % 2 == 0 { 1.0 } else { -1.0 });
        let Some(node) = self.node.as_mut() else {
            return;
        };
        let now_value = [node.prograde_mps, node.normal_mps, node.radial_mps][axis];
        let value = (now_value + sign * dv).clamp(-5000.0, 5000.0);
        match axis {
            0 => node.prograde_mps = value,
            1 => node.normal_mps = value,
            _ => node.radial_mps = value,
        }
        let (id, v) = (["node-prograde", "node-normal", "node-radial"][axis], value);
        if let Some(el) = self
            .doc
            .get_element_by_id(id)
            .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
        {
            let max: f64 = el.max().parse().unwrap_or(1500.0);
            if v.abs() > max {
                el.set_max(&format!("{:.0}", v.abs().ceil()));
                el.set_min(&format!("{:.0}", -v.abs().ceil()));
            }
        }
        set_input_value(&self.doc, id, v);
        set_text(&self.doc, &format!("{id}-text"), &format!("{v:.1} m/s"));
        let now = now_ms();
        if now - self.mnv_sent_ms > 100.0 {
            self.mnv_sent_ms = now;
            self.send_node();
        }
    }

    /// Slide continuously along the orbit, keeping the revolution when crossing its screen seam.
    fn mnv_slide(&mut self, x: f64, y: f64) {
        let rect = self.gpu_canvas.get_bounding_client_rect();
        let (x, y) = (x - rect.left(), y - rect.top());
        let Some(n) = self.node else { return };
        let period = self.scene.as_ref().and_then(|s| {
            let v = s.vessel(n.vessel)?;
            let patch = s.trajectories.get(&n.vessel).and_then(|patches| {
                patches
                    .iter()
                    .find(|p| p.start_ut <= n.ut && n.ut <= p.end_ut)
            });
            let (body, elements) = patch
                .map(|p| (p.body as usize, &p.orbit))
                .unwrap_or((v.reference_body as usize, &v.orbit));
            Some(scene::orbit_from(s.bodies[body].mu, elements).period)
        });
        let Some((_, t)) = maneuver::pick_time(&self.orbit_pick, x, y, Some(n.ut), period) else {
            return;
        };
        if self.warp_to.is_some() {
            self.stop_warp();
        }
        let Some(node) = self.node.as_mut() else {
            return;
        };
        node.ut = t;
        let dt = t - node.anchor_ut;
        set_input_value(&self.doc, "node-dt", hud::node_dt_to_slider(dt));
        let now = now_ms();
        if now - self.mnv_sent_ms > 100.0 {
            self.mnv_sent_ms = now;
            self.send_node();
        }
    }

    /// A click on the map near the planning vessel's orbit puts a maneuver node there (CSS px).
    fn map_click(&mut self, x: f64, y: f64) -> bool {
        let best = maneuver::pick_time(&self.orbit_pick, x, y, None, None);
        let hit = best.filter(|(d2, _)| *d2 <= 14.0 * 14.0);
        let Some((_, t)) = hit else {
            // a click off the orbit closes the point's popup, as the original's
            self.close_orbit_popup();
            return false;
        };
        self.open_orbit_popup(t, x, y);
        true
    }

    /// The original's orbit click (`OrbitClickedMessage`): a popup at the clicked point with the time to it,
    /// Add maneuver and Warp to. `x`, `y` are canvas pixels.
    fn open_orbit_popup(&mut self, ut: f64, x: f64, y: f64) {
        self.orbit_popup = Some(ut);
        self.lesson_event("OrbitClickedMessage");
        let Some(el) = self
            .doc
            .get_element_by_id("orbit-popup")
            .and_then(|e| e.dyn_into::<HtmlElement>().ok())
        else {
            return;
        };
        let rect = self.gpu_canvas.get_bounding_client_rect();
        let style = el.style();
        style
            .set_property("left", &format!("{:.0}px", rect.left() + x + 12.0))
            .ok();
        style
            .set_property("top", &format!("{:.0}px", rect.top() + y + 12.0))
            .ok();
        el.set_attribute("data-ose-ut", &format!("{ut:.1}")).ok();
        el.class_list().add_1("open").ok();
        self.update_node_eta();
    }

    fn close_orbit_popup(&mut self) {
        if self.orbit_popup.take().is_some() {
            if let Some(el) = self.doc.get_element_by_id("orbit-popup") {
                el.class_list().remove_1("open").ok();
            }
        }
    }

    /// Add maneuver on the orbit popup: a node at the clicked point.
    fn orbit_popup_add_node(&mut self) {
        let Some(t) = self.orbit_popup else { return };
        self.close_orbit_popup();
        // Keep the view where it is: add_node frames the vessel's orbit.
        let (dist, focus, offset) = (self.orbit_dist_km, self.camera.focus, self.camera.offset);
        let m_per_px = self.camera.m_per_px;
        self.add_node();
        (self.orbit_dist_km, self.camera.focus, self.camera.offset) = (dist, focus, offset);
        self.camera.m_per_px = m_per_px;
        if let Some(node) = self.node.as_mut() {
            node.anchor_ut = self.time.ut_at(now_ms());
            node.ut = t;
            let dt = t - node.anchor_ut;
            set_input_value(&self.doc, "node-dt", hud::node_dt_to_slider(dt));
        }
        self.send_node();
    }

    /// Warp to on the orbit popup: coast to the clicked point.
    fn orbit_popup_warp(&mut self) {
        let Some(t) = self.orbit_popup else { return };
        self.close_orbit_popup();
        self.start_warp_to(t, "the orbit point");
    }

    /// A node the engines have flown (its time passed, no burn under way and none stopped short) is done:
    /// the next one is edited, or the last goes, as the original removes a completed node.
    fn node_tick(&mut self) {
        let Some(node) = self.node else { return };
        let ut = self.time.ut_at(now_ms());
        let f = self
            .scene
            .as_ref()
            .and_then(|s| s.vessel(node.vessel))
            .and_then(|v| v.flight.as_ref());
        let burning = f.is_some_and(|f| f.burn_left_mps.is_some());
        let stopped = f.is_some_and(|f| f.burn_stopped.is_some());
        if ut > node.ut + 5.0 && !burning && !stopped {
            self.delete_node();
        }
    }

    /// Delete the node being edited; the nearest other one becomes the one edited (the original's trash).
    fn delete_node(&mut self) {
        if self.warp_to.is_some() {
            self.stop_warp();
        }
        let Some(node) = self.node else { return };
        self.nodes.retain(|n| n.vessel == node.vessel);
        if self.nodes.is_empty() {
            self.clear_node();
            return;
        }
        let k = (0..self.nodes.len())
            .min_by(|&a, &b| {
                (self.nodes[a].ut - node.ut)
                    .abs()
                    .total_cmp(&(self.nodes[b].ut - node.ut).abs())
            })
            .unwrap_or(0);
        let next = self.nodes.remove(k);
        self.node = Some(next);
        self.show_node_inputs();
        self.send_node();
    }

    /// The burn timer's Delete All Maneuvers (`ManeuverProvider.DeleteActiveNode`): the active node, the next
    /// one the timer counts down to, goes with every node after it. Nodes before it are already flown, so the
    /// whole plan goes, and a burn under way stops.
    fn delete_all_maneuvers(&mut self) {
        let Some(vessel) = self
            .node
            .map(|n| n.vessel)
            .or_else(|| self.nodes.first().map(|n| n.vessel))
        else {
            return;
        };
        if self.node.is_none() {
            self.node = Some(self.nodes.remove(0));
        }
        self.nodes.retain(|n| n.vessel == vessel);
        self.clear_node();
    }

    /// Edit another planned node (a click on its marker): the one edited joins the others.
    fn select_node(&mut self, k: usize) {
        if self.warp_to.is_some() {
            self.stop_warp();
        }
        if k >= self.nodes.len() {
            return;
        }
        let picked = self.nodes.remove(k);
        if let Some(cur) = self.node.replace(picked) {
            self.nodes.push(cur);
        }
        self.show_node_inputs();
    }

    /// The node panel's sliders and labels for the node being edited.
    fn show_node_inputs(&mut self) {
        let Some(mut node) = self.node else { return };
        let now = self.time.ut_at(now_ms());
        node.anchor_ut = now;
        self.node = Some(node);
        let dt = node.ut - now;
        set_input_value(&self.doc, "node-dt", hud::node_dt_to_slider(dt));
        set_input_value(&self.doc, "node-prograde", node.prograde_mps);
        set_input_value(&self.doc, "node-normal", node.normal_mps);
        set_input_value(&self.doc, "node-radial", node.radial_mps);
        for (id, v) in [
            ("node-prograde-text", node.prograde_mps),
            ("node-normal-text", node.normal_mps),
            ("node-radial-text", node.radial_mps),
        ] {
            set_text(&self.doc, id, &format!("{v:.0} m/s"));
        }
    }

    /// `path_state` in the scene shown.
    fn path_state(&self, vessel: u64, t: f64) -> Option<(usize, ose_math::DVec3, ose_math::DVec3)> {
        path_state(self.scene.as_ref()?, vessel, t)
    }

    fn clear_node(&mut self) {
        if self.warp_to.is_some() {
            self.stop_warp();
        }
        self.mnv_drag = None;
        self.nodes.clear();
        if let (Some(node), Some(ws)) = (self.node.take(), &self.ws) {
            send(
                ws,
                &ClientMessage::ClearBurn {
                    vessel: node.vessel,
                },
            );
        }
        if let Some(el) = self.node_el.take() {
            el.remove();
        }
        if let Some(panel) = self.doc.get_element_by_id("node-panel") {
            panel.class_list().remove_1("open").ok();
        }
        set_text(&self.doc, "node-reason", "");
    }

    fn node_inputs_changed(&mut self, id: &str) {
        let Some(mut node) = self.node else {
            return;
        };
        let Some(value) = input_value(&self.doc, id).filter(|v| v.is_finite()) else {
            return;
        };
        if self.warp_to.is_some() {
            self.stop_warp();
        }
        // Ranges sanitize values to their step and bounds. Reading unrelated ranges here
        // used to quantize a map drag's exact time and fractional delta-v on the next edit.
        match id {
            "node-dt" => node.ut = node.anchor_ut + hud::node_slider_to_dt(value),
            "node-prograde" => node.prograde_mps = value,
            "node-normal" => node.normal_mps = value,
            "node-radial" => node.radial_mps = value,
            _ => return,
        }
        self.node = Some(node);
        self.send_node();
    }

    /// Ends a camera (or maneuver handle) drag whose mouseup never arrived: the camera stops following the
    /// mouse, and a dragged maneuver node is sent as it stands.
    fn end_camera_drag(&mut self) {
        if self.mnv_drag.take().is_some() {
            self.send_node();
        }
        self.drag = None;
        self.press = None;
        self.canvas.class_list().remove_1("dragging").ok();
        self.gpu_canvas.class_list().remove_1("dragging").ok();
    }

    fn send_node(&mut self) {
        let Some(node) = self.node else {
            return;
        };
        // Every node of the vessel, in time order; ones already passed are done and left out.
        let now = self.time.ut_at(now_ms());
        let mut burns: Vec<ose_net::Burn> = self
            .nodes
            .iter()
            .chain(std::iter::once(&node))
            .filter(|n| n.vessel == node.vessel && n.ut > now)
            .map(|n| ose_net::Burn {
                ut: n.ut,
                prograde_mps: n.prograde_mps,
                normal_mps: n.normal_mps,
                radial_mps: n.radial_mps,
            })
            .collect();
        burns.sort_by(|a, b| a.ut.total_cmp(&b.ut));
        if let Some(ws) = &self.ws {
            send(
                ws,
                &ClientMessage::ScheduleBurns {
                    vessel: node.vessel,
                    burns,
                },
            );
        }
        set_text(
            &self.doc,
            "node-prograde-text",
            &format!("{:.0} m/s", node.prograde_mps),
        );
        set_text(
            &self.doc,
            "node-normal-text",
            &format!("{:.0} m/s", node.normal_mps),
        );
        set_text(
            &self.doc,
            "node-radial-text",
            &format!("{:.0} m/s", node.radial_mps),
        );
        let dv =
            (node.prograde_mps.powi(2) + node.normal_mps.powi(2) + node.radial_mps.powi(2)).sqrt();
        if let Some(el) = &self.node_el {
            el.set_attribute("data-ose-dv", &format!("{dv:.1}")).ok();
        }
        if let Some(el) = &self.node_el {
            el.set_attribute("data-ose-ut", &format!("{:.1}", node.ut))
                .ok();
            el.set_attribute("data-ose-prograde", &format!("{:.1}", node.prograde_mps))
                .ok();
        }
    }

    /// The node panel's countdown to the node being edited. Every frame, in flight as well as in the map: it used
    /// to be refreshed only by the map's drawing, so in flight it froze at the value the map last showed.
    fn update_node_eta(&mut self) {
        let ut = self.time.ut_at(now_ms());
        let set = |id: &str, text: &str| {
            if let Some(el) = self.doc.get_element_by_id(id) {
                if el.text_content().as_deref() != Some(text) {
                    el.set_text_content(Some(text));
                }
            }
        };
        if let Some(node) = self.node {
            set("node-dt-text", &hud::fmt_dt(node.ut - ut));
            // The node's delta-v, its burn time and whether the stages hold it (the original's maneuver
            // panel and its not-enough-delta-v warning).
            let dv = node_dv(&node);
            let est = self.node_burn(&node);
            let mut text = format!("\u{394}v {dv:.1} m/s");
            if let Some(e) = est {
                text.push_str(&format!(" \u{b7} burn {}", hud::fmt_burn(e.seconds)));
            }
            let short = est.map(|e| e.short_mps).unwrap_or(0.0);
            if short >= hud::SHORT_MPS {
                text.push_str(&format!(
                    " \u{b7} not enough \u{394}v: {short:.0} m/s short"
                ));
            }
            set("node-summary", &text);
            if let Some(el) = self.doc.get_element_by_id("node-summary") {
                el.class_list()
                    .toggle_with_force("short", short >= hud::SHORT_MPS)
                    .ok();
                el.set_attribute("data-ose-short", &format!("{short:.1}"))
                    .ok();
            }
        }
        // The orbit point's popup counts down too, and goes with the map or once the point is passed.
        if let Some(t) = self.orbit_popup {
            if self.flight_active() || t <= ut {
                self.close_orbit_popup();
            } else {
                set("orbit-popup-t", &hud::fmt_dt(t - ut));
            }
        }
    }

    /// How node `n` falls on its vessel's stages, after the delta-v of the nodes planned before it: the
    /// burn time at full throttle and what the stages lack. None without a stage readout (the vessel is not
    /// flown here) or with no engine and propellant left.
    fn node_burn(&self, n: &Node) -> Option<hud::BurnEstimate> {
        let f = self.scene.as_ref()?.vessel(n.vessel)?.flight.as_ref()?;
        let before: f64 = self
            .nodes
            .iter()
            .filter(|m| m.vessel == n.vessel && m.ut < n.ut)
            .map(node_dv)
            .sum();
        hud::burn_estimate(&f.stage_list, before, node_dv(n))
    }

    /// Place the node marker on the vessel's current orbit at the burn time.
    fn draw_node(&self, positions: &[ose_math::DVec3], centre: ose_math::DVec3) {
        let (Some(node), Some(el)) = (self.node, &self.node_el) else {
            return;
        };
        let Some((rb, rel, _)) = self.path_state(node.vessel, node.ut) else {
            return;
        };
        let (x, y) = self.camera.to_screen(positions[rb] + rel, centre);
        let style = el.style();
        style.set_property("left", &format!("{x:.1}px")).ok();
        style.set_property("top", &format!("{y:.1}px")).ok();
        let ctx = &self.ctx;
        ctx.set_stroke_style_str("rgba(150,170,255,0.9)");
        ctx.set_line_width(1.0);
        ctx.begin_path();
        ctx.arc(x, y, 9.0, 0.0, std::f64::consts::TAU).ok();
        ctx.stroke();
    }

    fn vessel_click_target(ev: &MouseEvent) -> Option<u64> {
        let t: Element = ev.target()?.dyn_into().ok()?;
        t.get_attribute("data-ose-vessel")?.parse().ok()
    }

    fn label_click_target(ev: &MouseEvent) -> Option<usize> {
        let t: Element = ev.target()?.dyn_into().ok()?;
        t.get_attribute("data-ose-index")?.parse().ok()
    }

    fn update_hud(&self, ut: f64) {
        self.ut_el
            .set_text_content(Some(&format!("UT {}", kerbin_time::format_ut_clock(ut))));
        let warp_text = if self.requested_warp > self.time.warp {
            format!(
                "\u{d7}{} (requested \u{d7}{})",
                self.time.warp, self.requested_warp
            )
        } else {
            format!("\u{d7}{}", self.time.warp)
        };
        self.warp_el.set_text_content(Some(&warp_text));
        if let Some(pips) = self.doc.get_element_by_id("warp-pips") {
            let mut html = String::new();
            for (i, w) in kerbin_time::WARP_LADDER.iter().enumerate() {
                html.push_str(&format!(
                    "<i data-warp=\"{w}\" title=\"\u{d7}{w}\"{}></i>",
                    if i > 0 && *w <= self.time.warp {
                        " class=\"on\""
                    } else {
                        ""
                    }
                ));
            }
            if pips.get_attribute("data-ose-warp").as_deref() != Some(&self.time.warp.to_string()) {
                pips.set_inner_html(&html);
                pips.set_attribute("data-ose-warp", &self.time.warp.to_string())
                    .ok();
            }
        }
        let title = if self.requested_warp > self.time.warp {
            format!("Requested {}×; running at {}×. Physics flight is limited to 4× until vessels can coast safely on rails; this limit applies to the selected fleet.", self.requested_warp, self.time.warp)
        } else {
            "Increase time warp".to_string()
        };
        self.warp_el.set_attribute("title", &title).ok();
        self.warp_el
            .set_attribute("data-ose-requested-warp", &self.requested_warp.to_string())
            .ok();
        let auto = self.warp_to.is_some();
        set_text(
            &self.doc,
            "node-warp",
            if auto { "Stop warp" } else { "Warp to" },
        );
        if let Some(button) = self.doc.get_element_by_id("node-warp") {
            button
                .set_attribute(
                    "title",
                    if auto {
                        "Cancel automatic warp and return to real time"
                    } else {
                        "Coast with engines off to just before the maneuver"
                    },
                )
                .ok();
        }
    }

    /// Feed the smoothness counters this frame's motion of the flown vessel, and publish the last second's
    /// summary when it is due.
    fn sample_smoothness(&mut self, now: f64, ut: f64) {
        let motion = self.flying.and_then(|id| {
            let scene = self.scene.as_ref()?;
            let v = scene.vessel(id)?;
            let p = scene.vessel_position(v, ut);
            // The displayed path's own derivative, corrections and all.
            let h = 0.004;
            let vel =
                (scene.vessel_position(v, ut + h) - scene.vessel_position(v, ut - h)) * (0.5 / h);
            Some((id, [p.x, p.y, p.z], [vel.x, vel.y, vel.z]))
        });
        self.net.frame(now, ut, motion);
        if let Some(json) = self.net.report(now) {
            self.diagnostics.network_summary(&json);
            if let Some(body) = self.doc.body() {
                body.set_attribute("data-ose-net", &json).ok();
            }
        }
    }

    fn frame(&mut self) {
        if !self.doc.hidden() {
            self.diagnostics.frame(now_ms());
        }
        self.mnv_hold_tick();
        self.update_node_eta();
        let t = now_ms();
        if self.frame_at_ms > 0.0 {
            self.frame_dt_s = ((t - self.frame_at_ms) / 1000.0).clamp(0.001, 0.1);
        }
        self.frame_at_ms = t;
        #[cfg(target_arch = "wasm32")]
        if let Some(gpu) = &self.gpu {
            let usage = if let Some(preview) = &self.planet_preview {
                format!("planet-{}", preview.body)
            } else if !self.in_session {
                "menu".into()
            } else if self.flight_visible() {
                self.scene
                    .as_ref()
                    .and_then(|scene| {
                        let v = scene.vessel(self.flying?)?;
                        Some(format!(
                            "planet-{}",
                            scene.bodies.get(v.reference_body as usize)?.id
                        ))
                    })
                    .unwrap_or_else(|| "flight-shared".into())
            } else if self.vab_visible() {
                "vab".into()
            } else if self.screen_open("mission") {
                "mission-control".into()
            } else if self.ksc_visible() {
                "ksc".into()
            } else {
                "core".into()
            };
            preload::tick(
                !self.in_session && self.planet_preview.is_none(),
                &usage,
                &self.gpu_canvas,
            );
            let scene = if gpu.model_textured("vab") {
                "vab"
            } else if gpu.model_textured("ksc") {
                "ksc"
            } else {
                ""
            };
            if self
                .gpu_canvas
                .get_attribute("data-ose-textured-scene")
                .as_deref()
                != Some(scene)
            {
                self.gpu_canvas
                    .set_attribute("data-ose-textured-scene", scene)
                    .ok();
            }
        }
        let now = now_ms();
        self.render_timings.record(now);
        let ut = self.time.ut_at(now);
        self.sample_smoothness(now, ut);
        self.update_tracking(now);
        self.update_audio(now);
        if now - self.hud_since_ms >= 50.0 {
            self.hud_since_ms = now;
            if self.time.have_time {
                self.update_hud(ut);
            }
            self.update_flight_hud();
            self.update_flight_instruments();
            self.toasts.watch(&self.doc, "fh-note", "alert");
            if self.flight_pam.is_some() {
                if self.flying.is_none() {
                    self.flight_open_pam(None, 0.0, 0.0);
                } else {
                    self.flight_pam_refresh();
                }
            }
        }
        self.rendezvous_tick(now);
        self.update_mission_tracker();
        self.sync_viewing();
        self.draw_navball();
        // FPS counter, refreshed twice a second while shown.
        self.fps_frames += 1;
        if now - self.fps_since_ms >= 500.0 {
            let fps = self.fps_frames as f64 * 1000.0 / (now - self.fps_since_ms).max(1.0);
            self.fps_frames = 0;
            self.fps_since_ms = now;
            let mut text = format!(
                "{fps:.0} FPS · frame max {:.0} ms",
                self.render_timings.worst_ms
            );
            if self.in_session {
                text.push_str(&format!(
                    " · state max {:.0} ms",
                    self.state_timings.worst_at(now)
                ));
            }
            set_text(&self.doc, "fps", &text);
        }
        self.warp_to_tick(now);
        self.node_tick();
        self.lesson_tick();
        if self.in_session && self.vab_active() {
            self.vab_report_tick(now);
        }
        #[cfg(target_arch = "wasm32")]
        if let (Some(p), Some(gpu)) = (self.planet_preview.as_mut(), self.gpu.as_mut()) {
            if let Some(menu) = self.doc.get_element_by_id("menu") {
                menu.class_list().add_1("hidden").ok();
            }
            if let Some(gc) = self.doc.get_element_by_id("gpu") {
                gc.set_attribute("data-ose-planet-preview", &p.body).ok();
            }
            p.frame(gpu, now);
            return;
        }
        #[cfg(target_arch = "wasm32")]
        if self.flight_visible() && self.frame_flight(ut) {
            return;
        }
        // The KSC hub screen shows the campus in 3D; elsewhere its tooltip must not linger.
        #[cfg(target_arch = "wasm32")]
        if !(self.in_session && self.ksc_active()) && self.ksc3d.hovered.is_some() {
            self.ksc3d.hovered = None;
            self.place_ksc_tooltip();
        }
        #[cfg(target_arch = "wasm32")]
        if self.in_session && self.vab_visible() {
            let empty = self.editor.is_empty();
            self.vab3d.com = self.vab_com.filter(|_| self.vab_show_com && !empty);
            self.vab3d.cot = self.vab_cot.filter(|_| self.vab_show_cot && !empty);
            self.vab3d.col = self.vab_col.filter(|_| self.vab_show_col && !empty);
            self.vab3d.ghosts = self
                .vab3d
                .held
                .as_ref()
                .map(|(id, _)| id.clone())
                .and_then(|id| {
                    let (spot, sym) = self.vab_surface(&id)?;
                    let spec = self.catalog.get(&id)?;
                    let mut poses = self.editor.surface_poses(spec, &self.catalog, spot, sym);
                    // On a part of a symmetry set, a copy shows on each of the others too.
                    let own = vab::mirror_own(Some(spec));
                    if let Some(&(p, q)) = poses.first() {
                        for (_, m) in self.editor.symmetry_maps(spot.target) {
                            poses.push(m.pose(p, q, own));
                        }
                    }
                    Some(poses)
                })
                .unwrap_or_default();
            // Snapping on a node of a symmetric part shows the copies on its set; the set of the selected and
            // the hovered part light up with it.
            self.vab3d.sym_of = if self.vab3d.held.is_some() {
                (0..self.editor.craft.parts.len())
                    .filter_map(|i| {
                        let m = self.editor.symmetry_maps(i);
                        (!m.is_empty()).then(|| (i, m.into_iter().map(|(_, m)| m).collect()))
                    })
                    .collect()
            } else {
                Default::default()
            };
            // The move and rotate tool (2) shows its gizmo on the selected part.
            self.vab3d.gizmo = if self.vab_offset && self.vab3d.held.is_none() {
                self.editor
                    .selected
                    .and_then(|i| self.editor.craft.parts.get(i))
                    .map(|p| p.local_position)
            } else {
                None
            };
            if self.vab3d.gizmo.is_none() {
                self.vab3d.gizmo_hot = None;
            }
            self.vab3d.hold_target = self.vab_gizmo.is_some();
            self.vab3d.sym_lit = self
                .editor
                .selected
                .map(|i| self.editor.counterparts(i))
                .unwrap_or_default();
            self.vab3d.sym_hover = self
                .vab3d
                .hovered
                .map(|i| self.editor.counterparts(i))
                .unwrap_or_default();
            // A fuel line or strut waiting for its far end: a line from it to the part under the cursor.
            if self
                .vab_linking
                .is_some_and(|f| !self.editor.unlinked(&self.catalog).contains(&f))
            {
                // undone or removed meanwhile
                self.vab_linking = None;
            }
            self.vab3d.link_preview = self.vab_linking.and_then(|f| {
                let from = self.editor.craft.parts.get(f)?.local_position;
                let to = self
                    .gpu
                    .as_ref()
                    .and_then(|g| self.vab3d.surface_hit(g))
                    .filter(|(t, _, _)| *t != f)
                    .map(|(_, h, _)| h);
                Some((from, to))
            });
            let held = self.vab3d.held.as_ref().map(|(id, _)| id.clone());
            let free = self.snap_nodes(held.as_deref());
            // The builder's agency colours paint parts without colours of their own.
            self.vab3d.paint = self
                .player_id
                .and_then(|me| {
                    self.campaign
                        .as_ref()
                        .and_then(|c| c.1.iter().find(|m| m.player_id == me))
                })
                .and_then(|m| m.agency.as_ref())
                .map(|a| (a.primary_rgb, a.secondary_rgb));
            if let Some(gpu) = &mut self.gpu {
                let was_ready = self.vab3d.is_ready();
                if self
                    .vab3d
                    .frame(gpu, &self.editor.craft, self.editor.selected, &free)
                    && !was_ready
                {
                    self.gpu_canvas
                        .set_attribute("data-ose-vab-scene", "ready")
                        .ok();
                }
                return;
            }
        }
        #[cfg(target_arch = "wasm32")]
        if self.in_session && self.ksc_visible() {
            let on_pad = self.launchpad_active() || self.paused_over(&["launchpad"]);
            if on_pad != self.ksc_on_pad {
                self.ksc_on_pad = on_pad;
                self.ksc3d
                    .focus(if on_pad { Some("Launchpad_1") } else { None });
            }
            if let Some(gpu) = &mut self.gpu {
                let was_ready = self.ksc3d.is_ready();
                // The real sun over the KSC at the server's time.
                let sun = self.scene.as_ref().and_then(|scene| {
                    let k = scene.index_of("Kerbin")?;
                    let star = scene.root()?;
                    let ut = self.time.ut_at(now_ms());
                    let d = scene.position(star, ut) - scene.position(k, ut);
                    let spin = self.body_spins.get(k).map(|b| flight3d::Spin {
                        period_s: b.rotation_period_s,
                        initial_deg: b.initial_rotation_deg,
                    });
                    self.flight3d.ksc_sun(
                        scene.bodies[k].radius_m,
                        glam::DVec3::new(d.x, d.y, d.z),
                        spin,
                        ut,
                    )
                });
                // Kerbin itself around the campus (terrain, rivers, sea, sky, clouds) once its planet is ready.
                let kerbin_r = self
                    .scene
                    .as_ref()
                    .and_then(|scene| scene.index_of("Kerbin").map(|k| scene.bodies[k].radius_m));
                let backdrop = sun.zip(kerbin_r).and_then(|(s, r)| {
                    self.flight3d
                        .ksc_planet(gpu, r, self.ksc3d.camera_local(), s, now_ms())
                });
                let drawn = match backdrop {
                    Some((rot, scatter)) => match self.flight3d.ksc_planet_pass() {
                        Some(pass) => self.ksc3d.frame_over(gpu, sun, Some((rot, scatter, pass))),
                        None => self.ksc3d.frame(gpu, sun),
                    },
                    None => self.ksc3d.frame(gpu, sun),
                };
                if drawn {
                    if !was_ready {
                        self.gpu_canvas
                            .set_attribute("data-ose-ksc-scene", "ready")
                            .ok();
                    }
                    self.place_ksc_tooltip();
                }
                return;
            }
        }
        // Before a session is joined the 3D view shows the menu backdrop.
        #[cfg(target_arch = "wasm32")]
        if !self.in_session {
            if let Some(gpu) = &mut self.gpu {
                let was_ready = self.menu3d.is_ready();
                if self.menu3d.frame(gpu, now) && !was_ready {
                    if let Some(v) = self.menu3d.vessel_name() {
                        self.gpu_canvas
                            .set_attribute("data-ose-menu-vessel", v)
                            .ok();
                    }
                }
                let progress = self.menu3d.presentation_progress(gpu);
                if let Some(value) = progress {
                    let value = value.to_string();
                    if self
                        .gpu_canvas
                        .get_attribute("data-ose-menu-progress")
                        .as_deref()
                        != Some(&value)
                    {
                        self.gpu_canvas
                            .set_attribute("data-ose-menu-progress", &value)
                            .ok();
                    }
                }
                let presentation = if progress == Some(100) {
                    "ready"
                } else if self.menu3d.unavailable() {
                    "static"
                } else {
                    "loading"
                };
                if self
                    .gpu_canvas
                    .get_attribute("data-ose-menu-scene")
                    .as_deref()
                    != Some(presentation)
                {
                    self.gpu_canvas
                        .set_attribute("data-ose-menu-scene", presentation)
                        .ok();
                }
                return;
            }
        }
        let Some(scene) = &self.scene else {
            return;
        };
        let cam = self.camera;
        let positions: Vec<_> = (0..scene.len()).map(|i| scene.position(i, ut)).collect();
        let followed = self
            .follow
            .and_then(|id| scene.vessel(id))
            .map(|v| scene.vessel_position(v, ut));
        let centre = followed.unwrap_or(positions[cam.focus]);
        #[cfg(target_arch = "wasm32")]
        if self.is_3d() {
            self.frame_3d(ut, &positions, centre);
            return;
        }
        // The map canvas is hidden under WebGPU views. Clear it only when it is actually being drawn.
        let dpr = self.dpr;
        let (w, h) = (self.camera.width, self.camera.height);
        let ctx = &self.ctx;
        ctx.set_transform(dpr, 0.0, 0.0, dpr, 0.0, 0.0).ok();
        ctx.set_fill_style_str("#06080f");
        ctx.fill_rect(0.0, 0.0, w, h);
        // Exposed for tests and debugging: current scale and the star-space position of the focus body.
        self.canvas
            .set_attribute("data-ose-scale", &format!("{:.3e}", cam.m_per_px))
            .ok();
        self.canvas
            .set_attribute(
                "data-ose-focus",
                &format!(
                    "{} {:.3e} {:.3e}",
                    scene.bodies[cam.focus].id, centre.x, centre.y
                ),
            )
            .ok();

        // Orbits: each body's path around its parent's current position.
        ctx.set_line_width(1.0);
        for i in 0..scene.len() {
            let (Some(orbit), Some(p)) = (scene.orbit(i), scene.bodies[i].parent) else {
                continue;
            };
            let parent_pos = positions[p as usize];
            let r_px = orbit.semi_major_axis().abs() / cam.m_per_px;
            if !(2.0..=1.0e5).contains(&r_px) {
                continue;
            }
            let alpha = if i == cam.focus { 0.9 } else { 0.45 };
            ctx.set_stroke_style_str(&format!("rgba(120,150,210,{alpha})"));
            ctx.begin_path();
            let n = 180;
            for k in 0..=n {
                let nu = k as f64 / n as f64 * std::f64::consts::TAU;
                let (rel, _) = orbit.state_at_true_anomaly(nu);
                let (x, y) = cam.to_screen(parent_pos + rel, centre);
                if k == 0 {
                    ctx.move_to(x, y);
                } else {
                    ctx.line_to(x, y);
                }
            }
            ctx.stroke();
        }

        // Bodies and their labels.
        for (i, b) in scene.bodies.iter().enumerate() {
            // A moon whose whole orbit is a few pixels wide is hidden inside its parent at this zoom.
            let orbit_px = scene
                .orbit(i)
                .map(|o| o.semi_major_axis().abs() / cam.m_per_px)
                .unwrap_or(f64::INFINITY);
            let shown = orbit_px >= 6.0 || i == cam.focus;
            if let Some(el) = self.label_els.get(i) {
                if !shown {
                    el.style().set_property("visibility", "hidden").ok();
                }
            }
            if !shown {
                continue;
            }
            let (x, y) = cam.to_screen(positions[i], centre);
            let r_px = (b.radius_m / cam.m_per_px).max(if b.is_star { 6.0 } else { 3.0 });
            let colour = body_colour(&b.id, b.is_star);
            if let Some(soi) = b.soi_radius_m {
                let soi_px = soi / cam.m_per_px;
                if soi_px > r_px + 4.0 && soi_px < 1.0e5 {
                    ctx.set_stroke_style_str("rgba(90,110,150,0.25)");
                    ctx.begin_path();
                    ctx.arc(x, y, soi_px, 0.0, std::f64::consts::TAU).ok();
                    ctx.stroke();
                }
            }
            ctx.set_fill_style_str(colour);
            ctx.begin_path();
            ctx.arc(x, y, r_px.min(1.0e5), 0.0, std::f64::consts::TAU)
                .ok();
            ctx.fill();

            if let Some(el) = self.label_els.get(i) {
                let visible = x > -200.0 && x < w + 200.0 && y > -50.0 && y < h + 50.0;
                let style = el.style();
                style
                    .set_property("left", &format!("{:.1}px", x + r_px.min(40.0)))
                    .ok();
                style.set_property("top", &format!("{y:.1}px")).ok();
                style
                    .set_property("visibility", if visible { "visible" } else { "hidden" })
                    .ok();
                let cls = el.class_list();
                if i == cam.focus {
                    cls.add_1("focus").ok();
                } else {
                    cls.remove_1("focus").ok();
                }
            }
        }
        self.draw_vessels(ut, &positions, centre);
        if let Some(scene) = &self.scene {
            let planner = self.my_vessel().map(|(id, _)| id);
            let cam = self.camera;
            self.orbit_pick = orbit_pick_points(scene, planner, self.node, ut, &positions, |p| {
                Some(cam.to_screen(p, centre))
            });
            let vessel_px = planner
                .and_then(|id| scene.vessel(id))
                .map(|v| cam.to_screen(scene.vessel_position(v, ut), centre));
            publish_orbit_points(&self.gpu_canvas, &self.orbit_pick, vessel_px);
        }
        self.draw_node(&positions, centre);
        self.update_breadcrumbs();
    }

    /// The 3D map: planets from the exported GLBs at true scale, orbit lines, trajectories, and the DOM
    /// labels projected through the same camera. Kilometres, relative to the camera.
    #[cfg(target_arch = "wasm32")]
    /// One frame of the flight view; false when it cannot draw (no renderer, vessel unknown yet).
    #[cfg(target_arch = "wasm32")]
    fn frame_flight(&mut self, ut: f64) -> bool {
        let Some(id) = self.flying else { return false };
        let Some(scene) = &self.scene else {
            return false;
        };
        let Some(v) = scene.vessel(id) else {
            return false;
        };
        let target_dir = self.target_dir().map(|d| glam::DVec3::new(d.x, d.y, d.z));
        let Some(gpu) = self.gpu.as_mut() else {
            return false;
        };
        let rb = v.reference_body as usize;
        let Some(body) = scene.bodies.get(rb) else {
            return false;
        };
        let vp = scene.vessel_position(v, ut);
        let bp = scene.position(rb, ut);
        let dt = 0.5;
        let vv =
            (scene.vessel_position(v, ut + dt) - scene.vessel_position(v, ut - dt)) * (0.5 / dt);
        let bv = (scene.position(rb, ut + dt) - scene.position(rb, ut - dt)) * (0.5 / dt);
        let star = scene
            .root()
            .map(|i| scene.position(i, ut))
            .unwrap_or_default();
        let g = |d: ose_math::DVec3| glam::DVec3::new(d.x, d.y, d.z);
        // Other bodies (not the star, not the body flown over) for eclipses in the planet renderer.
        let root = scene.root();
        let others: Vec<(glam::DVec3, f64)> = scene
            .bodies
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != rb && Some(*i) != root)
            .map(|(i, b)| (g(scene.position(i, ut)), b.radius_m))
            .collect();
        let star_radius = root
            .and_then(|i| scene.bodies.get(i))
            .map(|b| b.radius_m)
            .unwrap_or(0.0);
        let catalog = &self.catalog;
        let is_dec = |pid: &str| catalog.get(pid).map(|p| p.is_decoupler).unwrap_or(false);
        // A vessel's owner's agency colours (primary as base, secondary as accent).
        let members = self
            .campaign
            .as_ref()
            .map(|c| c.1.clone())
            .unwrap_or_default();
        let agency_paint = |owner: Option<u64>| {
            members
                .iter()
                .find(|m| Some(m.player_id) == owner)
                .and_then(|m| m.agency.as_ref())
                .map(|a| (a.primary_rgb, a.secondary_rgb))
        };
        // Vessels within a few kilometres are drawn in full: their crafts come from the server
        // (GetVesselCraft, asked again whenever craft_rev changes).
        let mut ask: Vec<(u64, u32)> = Vec::new();
        let nearby_vessels: Vec<flight3d::NearVessel> = scene
            .vessels
            .iter()
            .filter(|o| o.id != id && o.reference_body == v.reference_body)
            .map(|o| {
                let pos = scene.vessel_position(o, ut);
                let near = (pos - vp).length() < 5_000.0;
                let known = self.vessel_crafts.get(&o.id);
                if near
                    && !matches!(stand_of(&self.roster, o), flight3d::Stand::Kerbal { .. })
                    && known.map(|k| k.0) != Some(o.craft_rev)
                    && self.vessel_craft_asked.get(&o.id) != Some(&o.craft_rev)
                {
                    ask.push((o.id, o.craft_rev));
                }
                flight3d::NearVessel {
                    pos: g(pos),
                    stand: stand_of(&self.roster, o),
                    craft: known.and_then(|k| k.1.as_ref()),
                    facing: o
                        .flight
                        .as_ref()
                        .filter(|f| g(f.facing).length() > 0.5)
                        .map(|f| (g(f.facing), g(f.roll_ref))),
                    paint: agency_paint(o.owner),
                    clip: o.flight.as_ref().and_then(|f| {
                        if f.boarding {
                            Some("ladder_up")
                        } else {
                            f.on_ladder.map(|_| "ladder_idle")
                        }
                    }),
                    landed: o
                        .flight
                        .as_ref()
                        .is_some_and(|f| f.situation == ose_net::FlightSituation::Landed),
                    id: o.id,
                    flight: o.flight.as_ref(),
                }
            })
            .collect();
        if self.vessel_crafts.get(&id).map(|k| k.0) != Some(v.craft_rev)
            && self.vessel_craft_asked.get(&id) != Some(&v.craft_rev)
            && !matches!(stand_of(&self.roster, v), flight3d::Stand::Kerbal { .. })
        {
            ask.push((id, v.craft_rev));
        }
        if let Some(ws) = &self.ws {
            for (vessel, rev) in &ask {
                send(ws, &ClientMessage::GetVesselCraft { vessel: *vessel });
                self.vessel_craft_asked.insert(*vessel, *rev);
            }
        }
        // Test hook: vessels drawn nearby, and how many of them have their craft.
        if let Some(el) = self.doc.get_element_by_id("flight-hud") {
            let near = nearby_vessels
                .iter()
                .filter(|n| (n.pos - g(vp)).length() < 5_000.0)
                .count();
            let full = nearby_vessels
                .iter()
                .filter(|n| (n.pos - g(vp)).length() < 5_000.0 && n.craft.is_some())
                .count();
            el.set_attribute("data-ose-near", &format!("{near}:{full}"))
                .ok();
        }
        // What the server says the flown vessel still has, by part guid.
        // The last craft the server sent, even a revision behind (a newer one is asked for): guessing from
        // the stages fired instead can show parts that are gone.
        let present: Option<std::collections::HashSet<String>> = self
            .vessel_crafts
            .get(&id)
            .and_then(|k| k.1.as_ref())
            .map(|c| c.parts.iter().map(|p| p.guid.clone()).collect());
        // the colonies on this body, for their markers in the view
        let site_colonies: Vec<&ose_net::ColonyInfo> = self
            .colonies
            .iter()
            .filter(|c| c.body == body.id && !c.orbital)
            .collect();
        let sites: Vec<(f64, f64)> = site_colonies
            .iter()
            .map(|c| (c.lat_deg, c.lon_deg))
            .collect();
        let inp = flight3d::FlightInput {
            sites: &sites,
            vessel: v,
            attitude: scene.vessel_attitude(id, now_ms()),
            nearby_vessels: &nearby_vessels,
            stand: stand_of(&self.roster, v),
            vessel_pos: g(vp),
            vessel_vel: g(vv),
            body_pos: g(bp),
            body_vel: g(bv),
            star_pos: g(star),
            body_id: &body.id,
            body_radius: body.radius_m,
            body_mu: body.mu,
            atmosphere_m: if body.has_atmosphere {
                body.atmosphere_depth_m
            } else {
                0.0
            },
            soi_m: body.soi_radius_m.unwrap_or(f64::INFINITY),
            ut,
            // The server's craft as it flies it (laid out wheels-down for a rover, say) while it still has
            // every part of the launched one, so readout part indices agree; the launched document after
            // staging, where the jettison logic hides what has gone.
            craft: self
                .vessel_crafts
                .get(&id)
                .and_then(|k| k.1.as_ref())
                .filter(|c| {
                    // Controlling from a part turns the server's craft into that part's frame (and renumbers
                    // its parts as they stand), so only its own craft draws it right then.
                    v.flight.as_ref().is_some_and(|f| f.control_part.is_some())
                        || self
                            .flight_craft
                            .as_ref()
                            .is_none_or(|d| d.parts.len() == c.parts.len())
                })
                .or(self.flight_craft.as_ref()),
            present: present.as_ref(),
            paint: agency_paint(v.owner),
            is_decoupler: &is_dec,
            maneuver: self
                .node
                .as_ref()
                .filter(|n| n.vessel == id)
                .map(|n| (n.prograde_mps, n.normal_mps, n.radial_mps)),
            target: target_dir,
            guidance_point: self.rendezvous.point.map(g),
            port_point: self.rendezvous.axis_point.map(g),
            now_ms: now_ms(),
            others: &others,
            star_radius,
            spin: self.body_spins.get(rb).map(|b| flight3d::Spin {
                period_s: b.rotation_period_s,
                initial_deg: b.initial_rotation_deg,
            }),
            aero: match (&v.flight, self.aero_overlay) {
                (Some(f), true) => &f.aero_forces,
                _ => &[],
            },
        };
        // The part whose window is open stays lit while the window is.
        self.flight3d.selected = self.flight_pam;
        let drawn = self.flight3d.frame(gpu, &inp);
        // colony markers over the view: the KSC map icon, the name and how far
        let markers: String = if self.map_mode {
            String::new()
        } else {
            site_colonies
                .iter()
                .zip(&self.flight3d.site_screens)
                .filter_map(|(c, at)| {
                    let (x, y, d) = (*at)?;
                    let mine = Some(c.owner) == self.player_id;
                    Some(colonies_ui::flight_marker(
                        c,
                        mine,
                        x / self.dpr,
                        y / self.dpr,
                        d,
                    ))
                })
                .collect()
        };
        if let Some(el) = self.doc.get_element_by_id("fh-colonies") {
            if el.inner_html() != markers {
                el.set_inner_html(&markers);
            }
        }
        for cue in self.flight3d.audio_events.drain(..) {
            self.audio.play(&cue);
        }
        // The aero overlay's arrows, drawn over the view.
        if let Some(svg) = self.doc.get_element_by_id("aero-svg") {
            let mut html = String::new();
            if self.aero_overlay {
                for (a, b, lift) in &self.flight3d.aero_segments {
                    html.push_str(&format!(
                        "<line x1=\"{:.0}\" y1=\"{:.0}\" x2=\"{:.0}\" y2=\"{:.0}\" class=\"{}\" />",
                        a[0],
                        a[1],
                        b[0],
                        b[1],
                        if *lift { "lift" } else { "drag" }
                    ));
                }
            }
            svg.set_inner_html(&html);
            svg.set_attribute("viewBox", &format!("0 0 {} {}", gpu.width, gpu.height))
                .ok();
        }
        if drawn {
            if let Some(hud) = self.doc.query_selector("[data-ose=flight]").ok().flatten() {
                hud.set_attribute(
                    "data-ose-particles",
                    &gpu.engine_particle_count().to_string(),
                )
                .ok();
                hud.set_attribute(
                    "data-ose-engine-fx-layers",
                    &gpu.engine_fx_layers().to_string(),
                )
                .ok();
                hud.set_attribute("data-ose-effect-assets", &gpu.effect_assets())
                    .ok();
                match self.flight3d.kerbal_pose() {
                    Some(pose) => hud.set_attribute("data-ose-kerbal", &pose).ok(),
                    None => hud.remove_attribute("data-ose-kerbal").ok(),
                };
            }
        }
        drawn
    }

    #[cfg(target_arch = "wasm32")]
    fn frame_3d(&mut self, ut: f64, positions: &[ose_math::DVec3], centre: ose_math::DVec3) {
        use glam::{DQuat, DVec3 as GV};
        let planner = self.my_vessel().map(|(id, _)| id);
        let in_flight = self.flight_active();
        let target = match self.target {
            Some(ose_net::TargetId::Vessel(id)) => Some(id),
            _ => None,
        };
        let Some(scene) = &self.scene else {
            return;
        };
        let to_km = |p: ose_math::DVec3| GV::new(p.x / 1000.0, p.z / 1000.0, -p.y / 1000.0); // Z-up -> Y-up
        let centre_km = to_km(centre);
        let dir = GV::new(
            self.orbit_pitch.cos() * self.orbit_yaw.sin(),
            self.orbit_pitch.sin(),
            self.orbit_pitch.cos() * self.orbit_yaw.cos(),
        );
        let cam_km = centre_km + dir * self.orbit_dist_km;
        let forward = -dir;
        let near = (self.orbit_dist_km * 1.0e-3).max(1.0e-3);
        let far = (self.orbit_dist_km * 2.0e4).max(1.0e4);
        let gpu = self.gpu.as_mut().unwrap();
        gpu.set_camera(forward, GV::Y, 50f64.to_radians(), near, far);

        // Ask for every body model once; draw the ones that have arrived.
        let star = scene.root();
        let star_km = star.map(|i| to_km(positions[i])).unwrap_or(GV::ZERO);
        // The focused body through the planet renderer (clouds, air, terrain, the starfield behind), as in
        // flight; its mesh stands in until the planet's assets are in. The map's frame is the body's model frame
        // (bodies are not turned here).
        let focus = self.camera.focus;
        let planet_ready = match scene.bodies.get(focus) {
            Some(fb) if !fb.is_star => {
                let pos_km = to_km(positions[focus]);
                let planet = self.flight3d.planet_renderer(gpu);
                planet.prepare(
                    gpu,
                    &crate::planet::PlanetView {
                        body_id: &fb.id,
                        radius_m: fb.radius_m,
                        cam: (cam_km - pos_km) * 1000.0,
                        sun: (star_km - pos_km).normalize_or_zero(),
                        time_s: ut,
                        occluders: &[],
                        sun_radius_rad: 0.004,
                    },
                )
            }
            _ => false,
        };
        let mut items: Vec<render::DrawItem> = Vec::new();
        let mut lines: Vec<render::LineItem> = Vec::new();
        for (i, b) in scene.bodies.iter().enumerate() {
            let name = format!("body:{}", b.id);
            gpu.request_model(&name, &format!("assets/bodies/{}.glb", b.id));
            let pos_km = to_km(positions[i]);
            if planet_ready && i == focus {
                // drawn by the planet renderer
            } else if let Some(model) = gpu.model(&name) {
                let scale = (b.radius_m / 1000.0) / model.mesh_radius.max(1e-9);
                let light = if b.is_star { GV::Y } else { star_km - pos_km };
                items.push(render::DrawItem {
                    animation: None,
                    blend: Vec::new(),
                    node_turns: Vec::new(),
                    node_rotations: Vec::new(),
                    model: name.clone(),
                    rel_pos_km: pos_km - cam_km,
                    rotation: DQuat::IDENTITY,
                    scale,
                    light_dir: light,
                    emissive: if b.is_star { 1.0 } else { 0.0 },
                    color: if b.is_star {
                        [1.0, 0.95, 0.75, 1.0]
                    } else {
                        [1.0; 4]
                    },
                    fill_dir: GV::ZERO,
                    fill: 0.0,
                    ambient: 0.0,
                    atmosphere: false,
                    mirror_z: true,
                    sun: 1.0,
                    glow: 0.0,
                    exposure: 0.0,
                    true_metal: false,
                    highlight: 0.0,
                    paint: None,
                    hide_containing: None,
                    haze: None,
                });
            }
            if let (Some(orbit), Some(p)) = (scene.orbit(i), b.parent) {
                let key = format!("orbit:{}", b.id);
                let pts = if gpu.has_line(&key) {
                    Vec::new()
                } else {
                    let n = 256;
                    (0..=n)
                        .map(|k| {
                            let nu = k as f64 / n as f64 * std::f64::consts::TAU;
                            let (rel, _) = orbit.state_at_true_anomaly(nu);
                            to_km(rel)
                        })
                        .collect()
                };
                let origin = to_km(positions[p as usize]) - cam_km;
                let focus = i == self.camera.focus;
                lines.push(render::LineItem::new(
                    format!("orbit:{}", b.id),
                    pts,
                    origin,
                    if focus {
                        [0.55, 0.65, 0.95, 0.9]
                    } else {
                        [0.45, 0.55, 0.8, 0.45]
                    },
                    if focus { 2.5 } else { 1.75 },
                ));
            }
        }
        // Vessel trajectories: one strip per patch, keyed by the prediction version. The planning vessel's
        // path grows and brightens with the pointer over it, where a click puts a maneuver node.
        // (As `map_click`: not from flight, where the path takes no clicks.)
        let path_hover = !in_flight
            && self.map_cursor.is_some_and(|(x, y)| {
                self.orbit_pick
                    .iter()
                    .any(|(px, py, _)| (px - x).powi(2) + (py - y).powi(2) < 14.0 * 14.0)
            });
        let planning = planner;
        self.gpu_canvas
            .class_list()
            .toggle_with_force("over-path", path_hover)
            .ok();
        let mut traj: Vec<render::LineItem> = Vec::new();
        for v in &scene.vessels {
            let mine = v.owner == self.player_id;
            if let Some(patches) = scene.trajectories.get(&v.id) {
                for (pi, patch) in patches.iter().enumerate() {
                    let Some(body) = scene.bodies.get(patch.body as usize) else {
                        continue;
                    };
                    let key = format!("traj:{}:{}:{}", v.id, pi, scene.trajectory_version(v.id));
                    let mut pts = Vec::new();
                    if !gpu.has_line(&key) {
                        let orbit = scene::orbit_from(body.mu, &patch.orbit);
                        let soi = body.soi_radius_m.unwrap_or(f64::INFINITY);
                        pts = scene::trajectory_points(&orbit, patch.start_ut, patch.end_ut, soi)
                            .into_iter()
                            .map(to_km)
                            .collect();
                    }
                    let colour = match patch.end {
                        PatchEnd::Final => [0.47, 0.86, 0.63, 0.95],
                        PatchEnd::Encounter => [0.94, 0.78, 0.35, 0.95],
                        PatchEnd::Escape => [0.94, 0.51, 0.35, 0.95],
                        PatchEnd::Collision => [0.94, 0.35, 0.35, 0.95],
                        PatchEnd::Maneuver => [0.59, 0.67, 1.0, 0.95],
                        #[allow(unreachable_patterns)]
                        _ => [0.8, 0.8, 0.8, 0.7],
                    };
                    let lit = path_hover && planning == Some(v.id);
                    let colour = if lit {
                        [
                            colour[0] + (1.0 - colour[0]) * 0.4,
                            colour[1] + (1.0 - colour[1]) * 0.4,
                            colour[2] + (1.0 - colour[2]) * 0.4,
                            1.0,
                        ]
                    } else {
                        colour
                    };
                    let width = if lit {
                        5.0
                    } else if mine {
                        3.0
                    } else {
                        2.25
                    };
                    let origin = to_km(positions[patch.body as usize]) - cam_km;
                    traj.push(render::LineItem::new(key, pts, origin, colour, width));
                }
            }
        }
        lines.extend(traj);
        let rdv_route = self.rendezvous.active_route();
        let rdv_origin = self
            .flying
            .and_then(|id| scene.vessel(id))
            .map(|v| positions[v.reference_body as usize])
            .unwrap_or_default();
        if let Some(route) = rdv_route {
            for (k, (orbit, start, end)) in route.segments(ut).iter().enumerate() {
                let points = (0..=512)
                    .map(|i| to_km(orbit.position_at(start + (end - start) * i as f64 / 512.0)))
                    .collect();
                let line = render::LineItem::new(
                    format!("rdv-path-{k}"),
                    points,
                    to_km(rdv_origin) - cam_km,
                    [0.80, 0.63, 1.0, 1.0],
                    3.5,
                );
                gpu.update_line(&line);
                lines.push(line);
            }
        }
        let extra: Option<&dyn render::ExtraPass> = if planet_ready {
            Some(self.flight3d.planet_renderer(gpu) as &dyn render::ExtraPass)
        } else {
            None
        };
        gpu.frame_with(
            "assets/bodies/",
            &items,
            &lines,
            [0.024, 0.031, 0.059],
            extra,
        );

        // Labels and markers through the 3D camera.
        let (w, h) = (self.camera.width, self.camera.height);
        let dpr = self.dpr;
        let project = |p: GV| gpu.project(p - cam_km).map(|(x, y)| (x / dpr, y / dpr));
        rendezvous_ui::map_nodes(&self.doc, &self.labels, rdv_route, |p| {
            project(to_km(rdv_origin + p))
        });
        for (i, b) in scene.bodies.iter().enumerate() {
            let Some(el) = self.label_els.get(i) else {
                continue;
            };
            let style = el.style();
            let orbit_px = scene
                .orbit(i)
                .map(|o| o.semi_major_axis().abs() / 1000.0 / self.orbit_dist_km * h)
                .unwrap_or(f64::INFINITY);
            let shown = orbit_px >= 6.0 || i == self.camera.focus;
            match project(to_km(positions[i])) {
                Some((x, y))
                    if shown && x > -200.0 && x < w + 200.0 && y > -50.0 && y < h + 50.0 =>
                {
                    let r_px =
                        (b.radius_m / 1000.0 / self.orbit_dist_km * h * 0.6).clamp(3.0, 40.0);
                    style
                        .set_property("left", &format!("{:.1}px", x + r_px))
                        .ok();
                    style.set_property("top", &format!("{y:.1}px")).ok();
                    style.set_property("visibility", "visible").ok();
                }
                _ => {
                    style.set_property("visibility", "hidden").ok();
                }
            }
            let cls = el.class_list();
            if i == self.camera.focus {
                cls.add_1("focus").ok();
            } else {
                cls.remove_1("focus").ok();
            }
        }
        // A marker behind a planet or moon is hidden, as the original's are.
        let hidden_by_body = |p: GV| {
            scene.bodies.iter().enumerate().any(|(i, b)| {
                let c = to_km(positions[i]);
                let r = b.radius_m / 1000.0 * 0.995;
                let d = p - cam_km;
                let len2 = d.length_squared();
                if len2 <= 0.0 {
                    return false;
                }
                let t = ((c - cam_km).dot(d) / len2).clamp(0.0, 1.0);
                t < 0.999 && (cam_km + d * t - c).length() < r
            })
        };
        for v in &scene.vessels {
            if let Some((_, el)) = self.vessel_els.iter().find(|(id, _)| *id == v.id) {
                let style = el.style();
                let at = to_km(scene.vessel_position(v, ut));
                match project(at).filter(|_| !hidden_by_body(at)) {
                    Some((x, y)) => {
                        style
                            .set_property("left", &format!("{:.1}px", x + 8.0))
                            .ok();
                        style.set_property("top", &format!("{y:.1}px")).ok();
                        style.set_property("visibility", "visible").ok();
                    }
                    None => {
                        style.set_property("visibility", "hidden").ok();
                    }
                }
            }
        }
        // colonies stand on their bodies' surfaces: hidden behind them, and while the body is too small to
        // pick them out from its label
        for (id, el) in &self.colony_els {
            let style = el.style();
            let place = self
                .colonies
                .iter()
                .find(|c| c.id == *id)
                .filter(|c| {
                    scene
                        .bodies
                        .iter()
                        .find(|b| b.id == c.body)
                        .is_some_and(|b| {
                            b.radius_m / 1000.0 / self.orbit_dist_km * h >= COLONY_MARKER_MIN_PX
                        })
                })
                .and_then(|c| {
                    // an orbital colony is where its station (the first of its vessels) is
                    if c.orbital {
                        let v = scene.vessel(*c.vessels.first()?)?;
                        Some(scene.vessel_position(v, ut))
                    } else {
                        colony_position(scene, &self.body_spins, c, ut)
                    }
                })
                .map(to_km);
            match place.filter(|p| !hidden_by_body(*p)).and_then(project) {
                Some((x, y)) => {
                    style.set_property("left", &format!("{x:.1}px")).ok();
                    style.set_property("top", &format!("{y:.1}px")).ok();
                    style.set_property("visibility", "visible").ok();
                }
                None => {
                    style.set_property("visibility", "hidden").ok();
                }
            }
        }
        // Pick points along the planning vessel's path (one orbit of each patch at most): a click puts a node
        // there, also after another node (protocol 46 chains them). The patch that ends at the node being
        // edited runs on past it, so the node slides along its orbit.
        self.orbit_pick = orbit_pick_points(scene, planner, self.node, ut, positions, |p| {
            project(to_km(p))
        });
        let vessel_px = planner
            .and_then(|id| scene.vessel(id))
            .and_then(|v| project(to_km(scene.vessel_position(v, ut))));
        publish_orbit_points(&self.gpu_canvas, &self.orbit_pick, vessel_px);
        // Closest approach to the target over the next orbit (the original's ClosestApproach event), when both
        // go around the same body: a marker on each orbit with the separation and the time.
        let approach = (|| {
            let me = scene.vessel(planner?)?;
            let t = scene.vessel(target?)?;
            let (bi, elements, end) = match scene.trajectories.get(&me.id).and_then(|p| p.first()) {
                Some(p) => (p.body as usize, p.orbit, p.end_ut),
                None => (me.reference_body as usize, me.orbit, f64::INFINITY),
            };
            if t.reference_body as usize != bi {
                return None;
            }
            let body = scene.bodies.get(bi)?;
            let mine = scene::orbit_from(body.mu, &elements);
            let theirs = scene::orbit_from(body.mu, &t.orbit);
            let span = if mine.period.is_finite() {
                mine.period.min(end - ut)
            } else {
                (end - ut).min(6.0 * 3600.0)
            };
            if !(span.is_finite() && span > 0.0) {
                return None;
            }
            let cached = self.map_approach.sample(
                map_prediction::Key {
                    vessel: me.id,
                    target: t.id,
                    body: bi as u16,
                    warp: self.time.warp,
                    vessel_prediction: scene.trajectory_version(me.id),
                    target_prediction: scene.trajectory_version(t.id),
                },
                now_ms(),
                ut,
                || {
                    let mut best = (f64::INFINITY, ut);
                    for k in 0..=720 {
                        let when = ut + span * k as f64 / 720.0;
                        let d = (mine.position_at(when) - theirs.position_at(when)).length();
                        if d < best.0 {
                            best = (d, when);
                        }
                    }
                    Some(map_prediction::Approach {
                        vessel: mine.position_at(best.1),
                        target: theirs.position_at(best.1),
                        distance: best.0,
                        ut: best.1,
                    })
                },
            )?;
            Some((
                to_km(positions[bi] + cached.vessel),
                to_km(positions[bi] + cached.target),
                format!(
                    "Closest {} {}",
                    hud::fmt_dist(cached.distance),
                    hud::fmt_dt(cached.ut - ut)
                ),
            ))
        })();
        for (k, id) in ["map-ca-me", "map-ca-target"].iter().enumerate() {
            let el = match self.doc.get_element_by_id(id) {
                Some(e) => e,
                None => {
                    let Ok(e) = self.doc.create_element("div") else {
                        continue;
                    };
                    e.set_id(id);
                    e.set_class_name("apsis target");
                    e.set_attribute("data-ose", "closest-approach").ok();
                    self.labels.append_child(&e).ok();
                    e
                }
            };
            let Some(el) = el.dyn_ref::<HtmlElement>() else {
                continue;
            };
            let style = el.style();
            let at = approach.as_ref().and_then(|(a, b, text)| {
                project(if k == 0 { *a } else { *b }).map(|xy| (xy, text))
            });
            match at {
                Some(((x, y), text)) => {
                    style.set_property("left", &format!("{x:.1}px")).ok();
                    style.set_property("top", &format!("{y:.1}px")).ok();
                    style.set_property("visibility", "visible").ok();
                    let text = if k == 0 {
                        text.clone()
                    } else {
                        "Target here".to_string()
                    };
                    if el.text_content().as_deref() != Some(text.as_str()) {
                        el.set_text_content(Some(&text));
                    }
                }
                None => {
                    style.set_property("visibility", "hidden").ok();
                }
            }
        }
        // Trajectory events (Map3DTrajectoryEvents): where the planning vessel enters or leaves a sphere of
        // influence or hits the ground, and the periapsis around each body it is captured by, with countdowns.
        // (where, label, when): a click on one warps to it.
        let mut events: Vec<(GV, String, f64)> = Vec::new();
        if let Some(patches) = planner.and_then(|id| scene.trajectories.get(&id)) {
            for (k, p) in patches.iter().enumerate() {
                let Some(body) = scene.bodies.get(p.body as usize) else {
                    continue;
                };
                let orbit = scene::orbit_from(body.mu, &p.orbit);
                let at = |t: f64| to_km(positions[p.body as usize] + orbit.position_at(t));
                if p.end_ut.is_finite() && p.end_ut > ut {
                    let when = hud::fmt_dt(p.end_ut - ut);
                    let text = match p.end {
                        PatchEnd::Encounter => patches
                            .get(k + 1)
                            .and_then(|n| scene.bodies.get(n.body as usize))
                            .map(|b| format!("{} encounter {when}", b.id)),
                        PatchEnd::Escape => Some(format!("{} escape {when}", body.id)),
                        PatchEnd::Collision => Some(format!("Impact {when}")),
                        _ => None,
                    };
                    if let Some(text) = text {
                        events.push((at(p.end_ut), text, p.end_ut));
                    }
                }
                // Periapsis inside a later patch around another body (a flyby or capture).
                if k > 0 && Some(p.body) != patches.first().map(|f| f.body) {
                    let (_, (pe_alt, pe_dt)) = hud::apsides(&p.orbit, body.radius_m, body.mu, ut);
                    let pe_ut = ut + pe_dt;
                    if pe_dt.is_finite() && pe_ut >= p.start_ut && pe_ut <= p.end_ut {
                        events.push((
                            at(pe_ut),
                            format!(
                                "{} Pe {} {}",
                                body.id,
                                hud::fmt_dist(pe_alt),
                                hud::fmt_dt(pe_dt)
                            ),
                            pe_ut,
                        ));
                    }
                }
            }
            // The ascending and descending nodes against the target's orbit (KSP2's AnDnMarker, "Ascending
            // Node" / "Descending Node"), with the relative inclination, when both go around the same body.
            let target_orbit = target
                .and_then(|t| scene.vessel(t))
                .filter(|t| patches.first().is_some_and(|p| p.body == t.reference_body));
            if let (Some(p), Some(t)) = (patches.first(), target_orbit) {
                if let Some(body) = scene.bodies.get(p.body as usize) {
                    let mine = scene::orbit_from(body.mu, &p.orbit);
                    let theirs = scene::orbit_from(body.mu, &t.orbit);
                    // KSP2's intersect markers (`OrbitTargeter.UpdateIntersectNodes`): where the orbits pass
                    // closest, on my next pass, with the separation then, and where the target is at that time
                    for (k, nu) in scene::orbit_intersects(&mine, &theirs)
                        .into_iter()
                        .enumerate()
                    {
                        let dt = mine.time_to_true_anomaly(nu, ut);
                        let when = ut + dt;
                        if !(dt.is_finite() && dt >= 0.0 && when <= p.end_ut) {
                            continue;
                        }
                        let here = mine.state_at_true_anomaly(nu).0;
                        let there = theirs.position_at(when);
                        events.push((
                            to_km(positions[p.body as usize] + here),
                            format!(
                                "Intersect {} {} {}",
                                k + 1,
                                hud::fmt_dist((here - there).length()),
                                hud::fmt_dt(dt)
                            ),
                            when,
                        ));
                        events.push((
                            to_km(positions[p.body as usize] + there),
                            format!("Target @ Intersect {}", k + 1),
                            when,
                        ));
                    }
                    for (nu, label, inc) in scene::relative_nodes(&mine, &theirs) {
                        let dt = mine.time_to_true_anomaly(nu, ut);
                        let when = ut + dt;
                        if !(dt.is_finite() && dt >= 0.0 && when <= p.end_ut) {
                            continue;
                        }
                        events.push((
                            to_km(positions[p.body as usize] + mine.state_at_true_anomaly(nu).0),
                            format!("{label} {inc:.1}\u{b0} {}", hud::fmt_dt(dt)),
                            when,
                        ));
                    }
                }
            }
        }
        for k in 0..12 {
            let id = format!("map-ev-{k}");
            let el = match self.doc.get_element_by_id(&id) {
                Some(e) => e,
                None => {
                    let Ok(e) = self.doc.create_element("div") else {
                        continue;
                    };
                    e.set_id(&id);
                    e.set_class_name("apsis event");
                    e.set_attribute("data-ose", "trajectory-event").ok();
                    self.labels.append_child(&e).ok();
                    e
                }
            };
            let Some(el) = el.dyn_ref::<HtmlElement>() else {
                continue;
            };
            let style = el.style();
            match events
                .get(k)
                .and_then(|(p, t, when)| project(*p).map(|xy| (xy, t, when)))
            {
                Some(((x, y), text, when)) => {
                    el.set_attribute("data-ose-ut", &format!("{when:.1}")).ok();
                    el.set_title(&format!("{text} (click to warp there)"));
                    style.set_property("left", &format!("{x:.1}px")).ok();
                    style.set_property("top", &format!("{y:.1}px")).ok();
                    style.set_property("visibility", "visible").ok();
                    if el.text_content().as_deref() != Some(text.as_str()) {
                        el.set_text_content(Some(text));
                    }
                }
                None => {
                    style.set_property("visibility", "hidden").ok();
                }
            }
        }
        // Apoapsis and periapsis markers on the followed vessel's current patch, with the altitude and the time
        // to each (the original's Map3DTrajectoryEvents Ap/Pe markers).
        let marked = self.flying.or(self.follow);
        for (id, nu, label) in [
            ("map-ap", std::f64::consts::PI, "Ap"),
            ("map-pe", 0.0, "Pe"),
        ] {
            let el = match self.doc.get_element_by_id(id) {
                Some(e) => e,
                None => {
                    let Ok(e) = self.doc.create_element("div") else {
                        continue;
                    };
                    e.set_id(id);
                    e.set_class_name("apsis");
                    e.set_attribute("data-ose", id).ok();
                    e.set_attribute("title", "Click to warp here").ok();
                    self.labels.append_child(&e).ok();
                    e
                }
            };
            let Some(el) = el.dyn_ref::<HtmlElement>() else {
                continue;
            };
            let at = marked
                .and_then(|vid| scene.vessel(vid))
                .and_then(|v| {
                    let patch = scene.trajectories.get(&v.id).and_then(|p| p.first());
                    let (bi, elements) = match patch {
                        Some(p) => (p.body as usize, p.orbit),
                        None => (v.reference_body as usize, v.orbit),
                    };
                    let body = scene.bodies.get(bi)?;
                    if nu > 0.0 && elements.eccentricity >= 1.0 {
                        return None;
                    }
                    let orbit = scene::orbit_from(body.mu, &elements);
                    let (rel, _) = orbit.state_at_true_anomaly(nu);
                    let (ap, pe) = hud::apsides(&elements, body.radius_m, body.mu, ut);
                    let (alt, t) = if nu > 0.0 { ap? } else { pe };
                    Some((positions[bi] + rel, alt, t))
                })
                .and_then(|(p, alt, t)| project(to_km(p)).map(|xy| (xy, alt, t)));
            let style = el.style();
            match at {
                Some(((x, y), alt, t)) => {
                    self.apsis_ut[usize::from(id == "map-pe")] = ut + t;
                    style.set_property("left", &format!("{x:.1}px")).ok();
                    style.set_property("top", &format!("{y:.1}px")).ok();
                    style.set_property("visibility", "visible").ok();
                    let text = format!("{label} {}  {}", hud::fmt_dist(alt), hud::fmt_dt(t));
                    if el.text_content().as_deref() != Some(text.as_str()) {
                        el.set_text_content(Some(&text));
                    }
                }
                None => {
                    style.set_property("visibility", "hidden").ok();
                }
            }
        }
        // The maneuver gizmo (MapManeuverGizmo): six handles around the node along prograde, retrograde,
        // normal, anti-normal, radial out and radial in, in the burn frame flight3d uses for the node marker.
        let gizmo = self.node.and_then(|node| {
            let (rb, r, vel) = path_state(scene, node.vessel, node.ut)?;
            let pro = to_km(vel).normalize_or_zero();
            let nrm = to_km(r.cross(vel)).normalize_or_zero();
            let rad = nrm.cross(pro);
            let at = to_km(positions[rb] + r);
            let (cx, cy) = project(at)?;
            let reach = self.orbit_dist_km * 0.03;
            let dirs = [pro, -pro, nrm, -nrm, rad, -rad].map(|d| {
                project(at + d * reach)
                    .map(|(x, y)| {
                        let (dx, dy) = (x - cx, y - cy);
                        let len = (dx * dx + dy * dy).sqrt();
                        if len > 1e-6 {
                            (dx / len, dy / len)
                        } else {
                            (0.0, 0.0)
                        }
                    })
                    .unwrap_or((0.0, 0.0))
            });
            Some((cx, cy, dirs))
        });
        const HANDLES: [(&str, &str); 6] = [
            (
                "prograde",
                "Prograde: drag outward to add speed along the orbit",
            ),
            ("retrograde", "Retrograde: drag outward to slow down"),
            ("normal", "Normal: tilt the orbit"),
            ("antinormal", "Anti-normal: tilt the orbit the other way"),
            ("radialout", "Radial out"),
            ("radialin", "Radial in"),
        ];
        for (k, (name, tip)) in HANDLES.iter().enumerate() {
            let id = format!("mnv-{name}");
            let el = match self.doc.get_element_by_id(&id) {
                Some(e) => e,
                None => {
                    let Ok(e) = self.doc.create_element("div") else {
                        continue;
                    };
                    e.set_id(&id);
                    e.set_class_name(&format!("mnv-h {name}"));
                    e.set_attribute("data-mnv", &k.to_string()).ok();
                    e.set_attribute("data-ose", "maneuver-handle").ok();
                    e.set_attribute("title", tip).ok();
                    self.labels.append_child(&e).ok();
                    e
                }
            };
            let Some(el) = el.dyn_ref::<HtmlElement>() else {
                continue;
            };
            let style = el.style();
            match gizmo {
                Some((cx, cy, dirs)) if dirs[k] != (0.0, 0.0) => {
                    self.mnv_dirs[k] = dirs[k];
                    let (x, y) = (cx + dirs[k].0 * 48.0, cy + dirs[k].1 * 48.0);
                    style.set_property("left", &format!("{x:.1}px")).ok();
                    style.set_property("top", &format!("{y:.1}px")).ok();
                    style.set_property("visibility", "visible").ok();
                    let a = dirs[k].1.atan2(dirs[k].0).to_degrees();
                    style.set_property("--a", &format!("{a:.1}deg")).ok();
                }
                _ => {
                    style.set_property("visibility", "hidden").ok();
                }
            }
        }
        // Other nodes whose time has passed are done (the engines flew them, protocol 55).
        self.nodes.retain(|n| n.ut > ut - 5.0);
        // The other planned nodes, each where the path will be at its time.
        for k in 0..8 {
            let id = format!("node-other-{k}");
            let el = match self.doc.get_element_by_id(&id) {
                Some(e) => e,
                None => {
                    let Ok(e) = self.doc.create_element("div") else {
                        continue;
                    };
                    e.set_id(&id);
                    e.set_class_name("node-other");
                    e.set_attribute("data-ose", "maneuver-node-other").ok();
                    e.set_attribute("title", "another maneuver node: click to edit it")
                        .ok();
                    self.labels.append_child(&e).ok();
                    e
                }
            };
            let Some(el) = el.dyn_ref::<HtmlElement>() else {
                continue;
            };
            let at = self.nodes.get(k).and_then(|n| {
                let (rb, rel, _) = path_state(scene, n.vessel, n.ut)?;
                project(to_km(positions[rb] + rel))
            });
            let style = el.style();
            match at {
                Some((x, y)) => {
                    style.set_property("left", &format!("{x:.1}px")).ok();
                    style.set_property("top", &format!("{y:.1}px")).ok();
                    style.set_property("visibility", "visible").ok();
                }
                None => {
                    style.set_property("visibility", "hidden").ok();
                }
            }
        }
        if let (Some(node), Some(el)) = (self.node, &self.node_el) {
            if let Some((rb, rel, _)) = path_state(scene, node.vessel, node.ut) {
                if let Some((x, y)) = project(to_km(positions[rb] + rel)) {
                    let style = el.style();
                    style.set_property("left", &format!("{x:.1}px")).ok();
                    style.set_property("top", &format!("{y:.1}px")).ok();
                }
            }
        }
        self.canvas
            .set_attribute(
                "data-ose-scale",
                &format!("{:.3e}", self.orbit_dist_km * 1000.0 / h),
            )
            .ok();
        self.canvas
            .set_attribute(
                "data-ose-focus",
                &format!(
                    "{} {:.3e} {:.3e}",
                    scene.bodies[self.camera.focus].id, centre.x, centre.y
                ),
            )
            .ok();
        self.update_breadcrumbs();
    }

    /// Vessels: predicted trajectory patches, then a marker and label per vessel.
    fn draw_vessels(&self, ut: f64, positions: &[ose_math::DVec3], centre: ose_math::DVec3) {
        let Some(scene) = &self.scene else {
            return;
        };
        let cam = self.camera;
        let ctx = &self.ctx;
        let rdv_route = self.rendezvous.active_route();
        let rdv_origin = self
            .flying
            .and_then(|id| scene.vessel(id))
            .map(|v| positions[v.reference_body as usize])
            .unwrap_or_default();
        if let Some(route) = rdv_route {
            ctx.set_line_width(2.5);
            ctx.set_stroke_style_str("#cca1ff");
            for (orbit, start, end) in route.segments(ut) {
                ctx.begin_path();
                for i in 0..=512 {
                    let p =
                        rdv_origin + orbit.position_at(start + (end - start) * i as f64 / 512.0);
                    let (x, y) = cam.to_screen(p, centre);
                    if i == 0 {
                        ctx.move_to(x, y);
                    } else {
                        ctx.line_to(x, y);
                    }
                }
                ctx.stroke();
            }
        }
        rendezvous_ui::map_nodes(&self.doc, &self.labels, rdv_route, |p| {
            Some(cam.to_screen(rdv_origin + p, centre))
        });
        for v in &scene.vessels {
            let mine = v.owner.is_some() && v.owner == self.player_id;
            if let Some(patches) = scene.trajectories.get(&v.id) {
                for patch in patches {
                    let Some(body) = scene.bodies.get(patch.body as usize) else {
                        continue;
                    };
                    let orbit = scene::orbit_from(body.mu, &patch.orbit);
                    let origin = positions[patch.body as usize];
                    let soi = body.soi_radius_m.unwrap_or(f64::INFINITY);
                    ctx.set_line_width(if mine { 1.5 } else { 1.0 });
                    let colour = match patch.end {
                        PatchEnd::Final => "rgba(120,220,160,0.9)",
                        PatchEnd::Encounter => "rgba(240,200,90,0.9)",
                        PatchEnd::Escape => "rgba(240,130,90,0.9)",
                        PatchEnd::Collision => "rgba(240,90,90,0.9)",
                        PatchEnd::Maneuver => "rgba(150,170,255,0.9)",
                        #[allow(unreachable_patterns)]
                        _ => "rgba(200,200,200,0.7)",
                    };
                    ctx.set_stroke_style_str(colour);
                    ctx.begin_path();
                    let mut started = false;
                    for rel in scene::trajectory_points(&orbit, patch.start_ut, patch.end_ut, soi) {
                        let (x, y) = cam.to_screen(origin + rel, centre);
                        if started {
                            ctx.line_to(x, y);
                        } else {
                            ctx.move_to(x, y);
                            started = true;
                        }
                    }
                    ctx.stroke();
                }
            }
            let p = scene.vessel_position(v, ut);
            let (x, y) = cam.to_screen(p, centre);
            ctx.set_fill_style_str(if mine { "#9ef0c0" } else { "#d0d8e8" });
            ctx.begin_path();
            ctx.move_to(x, y - 6.0);
            ctx.line_to(x + 5.0, y + 4.0);
            ctx.line_to(x - 5.0, y + 4.0);
            ctx.close_path();
            ctx.fill();
            if let Some((_, el)) = self.vessel_els.iter().find(|(id, _)| *id == v.id) {
                let style = el.style();
                style
                    .set_property("left", &format!("{:.1}px", x + 8.0))
                    .ok();
                style.set_property("top", &format!("{y:.1}px")).ok();
            }
        }
    }
}

/// Where a colony's site is at `ut`, in star space (m), turning with its body; `None` for a body the
/// scene does not have.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn colony_position(
    scene: &Scene,
    spins: &[ose_net::BodySpin],
    c: &ose_net::ColonyInfo,
    ut: f64,
) -> Option<ose_math::DVec3> {
    let i = scene.bodies.iter().position(|b| b.id == c.body)?;
    let b = &scene.bodies[i];
    // the same frame as the flight HUD's latitude and longitude: z up, longitude from x, turned by the
    // body's spin
    let spin = spins
        .get(i)
        .map(|s| {
            let w = if s.rotation_period_s > 0.0 {
                std::f64::consts::TAU / s.rotation_period_s
            } else {
                0.0
            };
            s.initial_rotation_deg.to_radians() + w * ut
        })
        .unwrap_or(0.0);
    let (lat, lon) = (c.lat_deg.to_radians(), c.lon_deg.to_radians() + spin);
    let up = ose_math::DVec3::new(lat.cos() * lon.cos(), lat.cos() * lon.sin(), lat.sin());
    Some(scene.position(i, ut) + up * b.radius_m)
}

/// How often the map asks for the colonies while it is open (ms).
const COLONIES_MAP_REFRESH_MS: f64 = 30_000.0;

/// The smallest a body is drawn (radius, px) for its colonies' markers to show apart from its own.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
const COLONY_MARKER_MIN_PX: f64 = 12.0;

/// For tests that click the orbit away from the vessel's own marker and label and from the HUD: every tenth
/// pick point (canvas pixels, `x y;x y;...`) as `data-ose-orbit-points`, the number of patches they cover as
/// `data-ose-orbit-patches`, and the planning vessel's own place as `data-ose-orbit-vessel`, on the map canvas.
fn publish_orbit_points(
    canvas: &HtmlCanvasElement,
    pick: &[(f64, f64, f64)],
    vessel: Option<(f64, f64)>,
) {
    let set = |name: &str, value: String| {
        if canvas.get_attribute(name).as_deref() != Some(value.as_str()) {
            canvas.set_attribute(name, &value).ok();
        }
    };
    let points: Vec<String> = pick
        .iter()
        .step_by(10)
        .filter(|p| p.0.is_finite() && p.1.is_finite())
        .map(|(x, y, _)| format!("{x:.0} {y:.0}"))
        .collect();
    set("data-ose-orbit-points", points.join(";"));
    // how many patches the points cover: a cleared node's planned orbit lingers until the server's new
    // prediction arrives, and a test must not click it in that gap
    let patches = pick.iter().filter(|p| p.0.is_nan()).count();
    set("data-ose-orbit-patches", patches.to_string());
    set(
        "data-ose-orbit-vessel",
        vessel
            .map(|(x, y)| format!("{x:.0} {y:.0}"))
            .unwrap_or_default(),
    );
}

/// Pick points along the planning vessel's path (one orbit of each patch at most), as screen pixels with
/// their UT: a click there offers a maneuver node or a warp (`map_click`), also after another node (protocol
/// 46 chains them). The patch that ends at the node being edited runs on past it, so the node slides along
/// its orbit. NaN entries separate patches. `project` maps a world position (metres) to the screen.
fn orbit_pick_points(
    scene: &scene::Scene,
    planner: Option<u64>,
    node: Option<Node>,
    ut: f64,
    positions: &[ose_math::DVec3],
    project: impl Fn(ose_math::DVec3) -> Option<(f64, f64)>,
) -> Vec<(f64, f64, f64)> {
    let mut pick = Vec::new();
    if let Some(v) = planner.and_then(|id| scene.vessel(id)) {
        let edited = node.filter(|n| n.vessel == v.id).map(|n| n.ut);
        let spans: Vec<(usize, ose_net::OrbitElements, f64, f64)> =
            match scene.trajectories.get(&v.id) {
                Some(ps) if !ps.is_empty() => ps
                    .iter()
                    .take(8)
                    .map(|p| {
                        let open = p.end == PatchEnd::Maneuver
                            && edited.is_some_and(|e| (e - p.end_ut).abs() < 1.0);
                        (
                            p.body as usize,
                            p.orbit,
                            p.start_ut.max(ut),
                            if open { f64::INFINITY } else { p.end_ut },
                        )
                    })
                    .collect(),
                _ => vec![(v.reference_body as usize, v.orbit, ut, f64::INFINITY)],
            };
        for (bi, elements, start, end) in spans {
            let Some(body) = scene.bodies.get(bi) else {
                continue;
            };
            let orbit = scene::orbit_from(body.mu, &elements);
            let span = if orbit.period.is_finite() {
                orbit.period.min(end - start)
            } else {
                (end - start).min(6.0 * 3600.0)
            };
            if span.is_finite() && span > 0.0 {
                for k in 0..=360 {
                    let t = start + span * k as f64 / 360.0;
                    if let Some((x, y)) = project(positions[bi] + orbit.position_at(t)) {
                        pick.push((x, y, t));
                    }
                }
                // A truncated closed patch can end many revolutions before the next
                // patch starts. Never interpolate a straight line through that gap.
                pick.push((f64::NAN, f64::NAN, f64::NAN));
            }
        }
    }
    pick
}

fn body_colour(id: &str, is_star: bool) -> &'static str {
    if is_star {
        return "#ffd87a";
    }
    match id {
        "Kerbin" => "#4aa3ff",
        "Mun" => "#aab2bd",
        "Minmus" => "#b8e0d2",
        "Eve" => "#b06be0",
        "Gilly" => "#8a7a6a",
        "Duna" => "#e0683a",
        "Ike" => "#8e8e8e",
        "Jool" => "#6fd36a",
        "Laythe" => "#3f7fd0",
        "Vall" => "#c8d8e8",
        "Tylo" => "#d8d0c0",
        "Bop" => "#8c7a5a",
        "Pol" => "#d0c070",
        "Moho" => "#c08050",
        "Dres" => "#9a9a9a",
        "Eeloo" => "#e8eef5",
        _ => "#c0c8d8",
    }
}

/// Wire the label-click handler; called from `start` after the labels container exists.
fn install_label_clicks(app: &Shared) -> Result<(), JsValue> {
    let labels = app.borrow().labels.clone();
    install_focus_clicks(app, &labels)?;
    if let Some(crumbs) = app.borrow().doc.get_element_by_id("crumbs") {
        install_focus_clicks(app, &crumbs)?;
    }
    Ok(())
}

/// Clicking an element with `data-ose-index` focuses that body; `data-ose-vessel` follows that vessel.
fn install_focus_clicks(app: &Shared, target: &Element) -> Result<(), JsValue> {
    let a = app.clone();
    let on_click = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        if let Some(i) = App::label_click_target(&ev) {
            a.borrow_mut().set_focus(i);
        } else if let Some(id) = App::vessel_click_target(&ev) {
            let mut app = a.borrow_mut();
            let rb = app
                .scene
                .as_ref()
                .and_then(|s| s.vessel(id))
                .map(|v| v.reference_body as usize);
            if let Some(rb) = rb {
                app.follow_vessel(id, rb);
            }
        }
    });
    target.add_event_listener_with_callback("click", on_click.as_ref().unchecked_ref())?;
    on_click.forget();
    let a = app.clone();
    let on_dbl = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        if let Some(id) = App::vessel_click_target(&ev) {
            a.borrow_mut().control_vessel(id);
        }
    });
    target.add_event_listener_with_callback("dblclick", on_dbl.as_ref().unchecked_ref())?;
    on_dbl.forget();
    let a = app.clone();
    let on_apsis = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        let ev_target = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
        let ev_text = ev_target.as_ref().and_then(|e| e.text_content());
        let id = ev_target.as_ref().map(|e| e.id()).unwrap_or_default();
        let k = match id.as_str() {
            other if other.starts_with("node-other-") => {
                if let Ok(k) = other["node-other-".len()..].parse::<usize>() {
                    a.borrow_mut().select_node(k);
                }
                return;
            }
            "map-ap" => 0,
            "map-pe" => 1,
            ev if ev.starts_with("map-ev-") => {
                // An encounter, escape, impact or periapsis on the way: warp to just before it.
                let el = ev_target.clone();
                let ut = el
                    .and_then(|e| e.get_attribute("data-ose-ut"))
                    .and_then(|s| s.parse::<f64>().ok());
                let text = ev_text.clone().unwrap_or_default();
                if let Some(ut) = ut {
                    // "Mun encounter 2h 3m" -> "Mun encounter", "Impact 5m" -> "impact".
                    let words: Vec<&str> = text.split_whitespace().collect();
                    let what = if words.first() == Some(&"Impact") {
                        "impact".to_string()
                    } else {
                        words.iter().take(2).copied().collect::<Vec<_>>().join(" ")
                    };
                    a.borrow_mut().start_warp_to(ut - 30.0, &what);
                }
                return;
            }
            _ => return,
        };
        let mut app = a.borrow_mut();
        let ut = app.apsis_ut[k];
        let vessel = app.flying.or(app.follow);
        app.start_warp_to_for_vessel(ut, if k == 0 { "apoapsis" } else { "periapsis" }, vessel);
    });
    target.add_event_listener_with_callback("click", on_apsis.as_ref().unchecked_ref())?;
    on_apsis.forget();
    let a = app.clone();
    let on_menu = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
        if let Some(id) = App::vessel_click_target(&ev) {
            ev.prevent_default();
            a.borrow_mut().toggle_target(ose_net::TargetId::Vessel(id));
        } else if let Some(i) = App::label_click_target(&ev) {
            // A planet or moon (not the Sun) on the map.
            ev.prevent_default();
            let mut app = a.borrow_mut();
            let star = app
                .scene
                .as_ref()
                .and_then(|s| s.bodies.get(i))
                .is_none_or(|b| b.is_star);
            if !star && app.flying.is_some() {
                app.toggle_target(ose_net::TargetId::Body(i as u16));
            }
        }
    });
    target.add_event_listener_with_callback("contextmenu", on_menu.as_ref().unchecked_ref())?;
    on_menu.forget();
    Ok(())
}

/// Attach nodes of a catalog part as (position, orientation) in its own frame, for the part held in the VAB.
#[cfg(target_arch = "wasm32")]
fn vab_nodes(catalog: &vab::Catalog, id: &str) -> Vec<(glam::DVec3, glam::DVec3)> {
    catalog
        .get(id)
        .map(|s| {
            s.attach_nodes
                .iter()
                .map(|n| {
                    (
                        glam::DVec3::new(n.position.x, n.position.y, n.position.z),
                        glam::DVec3::new(n.orientation.x, n.orientation.y, n.orientation.z),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The Resource Manager pick for `res`, made empty when there is none yet.
fn xfer_pick_for(picks: &mut Vec<hud::XferPick>, res: String) -> &mut hud::XferPick {
    let k = match picks.iter().position(|p| p.0 == res) {
        Some(k) => k,
        None => {
            picks.push((res, Vec::new(), Vec::new()));
            picks.len() - 1
        }
    };
    &mut picks[k]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teammates_hear_what_the_agency_did() {
        use ose_net::AgencyEvent as E;
        let tech = |id: &str| format!("<{id}>");
        let mission = |id: &str| format!("[{id}]");
        let t = |by, e| agency_news_text(by, &e, tech, mission);
        assert_eq!(
            t(Some("Val"), E::TechResearched { node: "n1".into() }),
            ("Val researched <n1>".into(), "triumph")
        );
        assert_eq!(
            t(
                None,
                E::MissionCompleted {
                    mission: "m".into()
                }
            )
            .0,
            "Mission complete: [m]"
        );
        assert_eq!(
            t(
                Some("Bob"),
                E::MissionTurnedIn {
                    mission: "m".into(),
                    science: 25.0
                }
            )
            .0,
            "Bob turned in [m]: +25 science"
        );
        assert_eq!(
            t(
                Some("Bob"),
                E::ScienceEarned {
                    science: 24.4,
                    reports: 1
                }
            )
            .0,
            "Bob earned 24 science (1 report)"
        );
    }

    /// Whether every path point is on a 16:9 screen from where `flight_map_view` puts the camera (Z up,
    /// metres from the body's centre), looking at the vessel with north up.
    fn path_on_screen(r: ose_math::DVec3, view: (f64, f64, f64), path: &[ose_math::DVec3]) -> bool {
        use ose_math::DVec3;
        let (dist_km, yaw, pitch) = view;
        // Y-up (X, Y, Z) = Z-up (x, z, -y)
        let (dx, dy, dz) = (
            pitch.cos() * yaw.sin(),
            pitch.sin(),
            pitch.cos() * yaw.cos(),
        );
        let dir = DVec3::new(dx, -dz, dy);
        let cam = r + dir * (dist_km * 1000.0);
        let north = DVec3::new(0.0, 0.0, 1.0);
        let up = (north - dir * north.dot(dir)).normalized();
        let right = dir.cross(up);
        let tan_v = (MAP_FOV_DEG * 0.5).to_radians().tan();
        path.iter().all(|p| {
            let d = *p - cam;
            let depth = -d.dot(dir);
            depth > 0.0
                && d.dot(up).abs() <= depth * tan_v
                && d.dot(right).abs() <= depth * tan_v * 16.0 / 9.0
        })
    }

    fn circle(radius: f64, n: usize) -> Vec<ose_math::DVec3> {
        (0..n)
            .map(|i| {
                let a = std::f64::consts::TAU * i as f64 / n as f64;
                ose_math::DVec3::new(radius * a.cos(), radius * a.sin(), 0.0)
            })
            .collect()
    }

    #[test]
    fn flight_map_opens_on_a_100km_orbit_with_the_whole_orbit_in_view() {
        let (kerbin, a) = (600e3, 700e3);
        let r = ose_math::DVec3::new(a, 0.0, 0.0);
        let vel = ose_math::DVec3::new(0.0, 2246.0, 0.0);
        let path = circle(a, 120);
        let view = flight_map_view(kerbin, r, vel, &path, 16.0 / 9.0);
        // a few thousand km, not the whole Kerbin system (Minmus orbits at 47 000 km)
        assert!(view.0 > 1500.0 && view.0 < 4000.0, "{view:?}");
        assert!(path_on_screen(r, view, &path), "{view:?}");
        // seen from above the equatorial orbit's plane, at a slant
        assert!(view.2 > 0.4 && view.2 < 1.2, "{view:?}");
    }

    #[test]
    fn flight_map_opens_close_on_a_suborbital_hop() {
        let kerbin = 600e3;
        let r = ose_math::DVec3::new(kerbin + 31e3, 0.0, 0.0);
        let vel = ose_math::DVec3::new(380.0, 600.0, 0.0);
        // the arc from here over a 40 km apoapsis down to the ground some 150 km east
        let path: Vec<_> = (0..=40)
            .map(|i| {
                let t = i as f64 / 40.0;
                let h = 31e3 + 9e3 * (std::f64::consts::PI * t * 0.8).sin() - 31e3 * t * t;
                let ang = 0.25 * t;
                ose_math::DVec3::new((kerbin + h) * ang.cos(), (kerbin + h) * ang.sin(), 0.0)
            })
            .collect();
        let view = flight_map_view(kerbin, r, vel, &path, 16.0 / 9.0);
        assert!(
            view.0 >= kerbin * 0.35 / 1000.0 && view.0 < 800.0,
            "{view:?}"
        );
        assert!(path_on_screen(r, view, &path), "{view:?}");
    }

    #[test]
    fn flight_map_opens_on_a_mun_orbit_at_mun_scale() {
        let (mun, a) = (200e3, 230e3);
        let r = ose_math::DVec3::new(0.0, a, 0.0);
        let vel = ose_math::DVec3::new(-540.0, 0.0, 0.0);
        let path = circle(a, 120);
        let view = flight_map_view(mun, r, vel, &path, 16.0 / 9.0);
        assert!(view.0 > 400.0 && view.0 < 1500.0, "{view:?}");
        assert!(path_on_screen(r, view, &path), "{view:?}");
    }

    #[test]
    fn flight_map_without_a_path_opens_at_the_originals_distance() {
        let r = ose_math::DVec3::new(610e3, 0.0, 0.0);
        // straight up: no orbit plane, so the view comes from the north
        let view = flight_map_view(600e3, r, r * 0.001, &[], 16.0 / 9.0);
        assert_eq!(view.0, MAP_OPEN_DIST_KM);
        assert!(view.2 > 0.4 && view.2.is_finite(), "{view:?}");
    }

    #[test]
    fn esc_never_hides_the_menu_over_nothing() {
        // the KSC and the VAB open the Game Menu, which Esc closes again
        assert_eq!(esc_action(true, Some("ksc")), EscAction::Pause);
        assert_eq!(esc_action(true, Some("vab")), EscAction::Pause);
        assert_eq!(esc_action(true, Some("paused")), EscAction::Resume);
        // the facilities go back to the KSC
        for s in ["rnd", "mission", "training", "launchpad"] {
            assert_eq!(esc_action(true, Some(s)), EscAction::ToKsc);
        }
        // flight, map, tracking station
        assert_eq!(esc_action(true, None), EscAction::Pause);
        // the title menu stays up
        assert_eq!(esc_action(false, Some("sessions")), EscAction::Nothing);
        assert_eq!(esc_action(false, None), EscAction::ShowMenu);
    }
}
