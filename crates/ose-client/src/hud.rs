//! Flight HUD instruments after the original's (`KSP.UI.Flight/*Instrument.cs`): the SAS mode buttons around
//! the navball, the speed mode toggle, the apoapsis/periapsis readout and the action bar with its state lights.

use ose_net::{AttitudeMode, ChuteState, FlightReadout, OrbitElements};
use std::f64::consts::{PI, TAU};
use web_sys::Document;

/// Persistent heat feedback, driven by authoritative part temperatures, including during cooling
/// in vacuum. Plasma itself is driven independently by airspeed/density in the 3D renderer.
pub fn update_thermal(doc: &Document, flight: Option<&FlightReadout>) {
    let Some(el) = doc.get_element_by_id("fh-thermal") else {
        return;
    };
    let flight = flight.filter(|f| f.situation != ose_net::FlightSituation::Crashed);
    let fraction = flight
        .map(|f| crate::reentry::heat_fraction(&f.heat))
        .unwrap_or(0.0);
    let heating = flight.is_some_and(|f| {
        f.atmosphere_density > 0.0
            && f.mach_number > 1.0
            && f.heat.iter().any(|h| h.3.is_finite() && h.3 >= 1.0)
    });
    let level = crate::reentry::thermal_level(fraction, heating);
    el.set_attribute("data-level", level).ok();
    el.set_attribute("data-ose-heat-fraction", &format!("{fraction:.3}"))
        .ok();
    let label = match level {
        "critical" => format!("OVERHEATING · {:.0}% OF LIMIT", fraction * 100.0),
        "hot" => format!("HIGH TEMPERATURE · {:.0}% OF LIMIT", fraction * 100.0),
        "heating" => "ATMOSPHERIC HEATING".to_string(),
        _ => String::new(),
    };
    if let Some(text) = doc.get_element_by_id("fh-thermal-text") {
        text.set_text_content(Some(&label));
    }
    if let Some(fill) = doc.get_element_by_id("fh-thermal-fill") {
        fill.set_attribute("style", &format!("width:{:.1}%", fraction * 100.0))
            .ok();
    }
}

/// SAS buttons in the original's order (`NavballInstrument`), with the mode each selects. Prograde and
/// retrograde follow the speed mode (surface or orbit) as the original's navball does. The maneuver
/// button follows the active rendezvous cue or the scheduled burn.
pub const SAS_BUTTONS: &[(&str, &str, &str)] = &[
    (
        "fh-sas-toggle",
        "Flight-ICO-StabilityAssist",
        "SAS on / off (T)",
    ),
    (
        "fh-sas-stability",
        "Flight-ICO-StabilityAssist",
        "Stability assist: hold the current direction (T toggles SAS on and off)",
    ),
    (
        "fh-sas-prograde",
        "Flight-ICO-Prograde",
        "Prograde: point along the velocity (surface or orbit, as the speed readout)",
    ),
    (
        "fh-sas-retrograde",
        "Flight-ICO-Retrograde",
        "Retrograde: point against the velocity",
    ),
    (
        "fh-sas-normal",
        "Flight-ICO-Normal",
        "Normal: square to the orbit plane",
    ),
    ("fh-sas-antinormal", "Flight-ICO-AntiNormal", "Anti-normal"),
    (
        "fh-sas-radialin",
        "Flight-ICO-RadialIn",
        "Radial in: toward the body",
    ),
    (
        "fh-sas-radialout",
        "Flight-ICO-RadialOut",
        "Radial out: away from the body",
    ),
    (
        "fh-sas-target",
        "Flight-ICO-Target",
        "Target: point at the target (set one by right-clicking a vessel on the map)",
    ),
    (
        "fh-sas-antitarget",
        "Flight-ICO-AntiTarget",
        "Anti-target: point away from the target",
    ),
    (
        "fh-sas-maneuver",
        "Flight-ICO-Maneuver",
        "Maneuver: follow the rendezvous cue or planned burn",
    ),
];

/// The game's name for a SAS mode button (`HUD/Tooltips/*`), its tooltip outside English.
pub fn sas_term(id: &str) -> Option<&'static str> {
    Some(match id {
        "fh-sas-stability" => "HUD/Tooltips/StabilityAssistSystem",
        "fh-sas-prograde" => "HUD/Tooltips/Prograde",
        "fh-sas-retrograde" => "HUD/Tooltips/Retrograde",
        "fh-sas-normal" => "HUD/Tooltips/Normal",
        "fh-sas-antinormal" => "HUD/Tooltips/AntiNormal",
        "fh-sas-radialin" => "HUD/Tooltips/RadialIn",
        "fh-sas-radialout" => "HUD/Tooltips/RadialOut",
        "fh-sas-target" => "HUD/Tooltips/Target",
        "fh-sas-antitarget" => "HUD/Tooltips/AntiTarget",
        "fh-sas-maneuver" => "HUD/Tooltips/Maneuver",
        _ => return None,
    })
}

/// The attitude a SAS button asks for; `None` for stability assist and buttons handled by the caller.
pub fn sas_mode(id: &str, orbit_speed: bool) -> Option<AttitudeMode> {
    Some(match (id, orbit_speed) {
        ("fh-sas-prograde", false) => AttitudeMode::SurfacePrograde,
        ("fh-sas-prograde", true) => AttitudeMode::OrbitPrograde,
        ("fh-sas-retrograde", false) => AttitudeMode::SurfaceRetrograde,
        ("fh-sas-retrograde", true) => AttitudeMode::OrbitRetrograde,
        // KSP2 (`VesselAutopilot.SetAutopilotSurface`): on surface speed normal/radial hold the horizon
        ("fh-sas-normal", true) => AttitudeMode::Normal,
        ("fh-sas-normal", false) => AttitudeMode::SurfaceNormal,
        ("fh-sas-antinormal", true) => AttitudeMode::AntiNormal,
        ("fh-sas-antinormal", false) => AttitudeMode::SurfaceAntiNormal,
        ("fh-sas-radialin", true) => AttitudeMode::RadialIn,
        ("fh-sas-radialin", false) => AttitudeMode::SurfaceRadialIn,
        ("fh-sas-radialout", true) => AttitudeMode::RadialOut,
        ("fh-sas-radialout", false) => AttitudeMode::SurfaceRadialOut,
        ("fh-sas-maneuver", _) => AttitudeMode::Maneuver,
        _ => return None,
    })
}

/// Which SAS button is lit for an attitude target.
pub fn sas_lit(att: &AttitudeMode) -> &'static str {
    match att {
        AttitudeMode::SurfacePrograde | AttitudeMode::OrbitPrograde => "fh-sas-prograde",
        AttitudeMode::SurfaceRetrograde | AttitudeMode::OrbitRetrograde => "fh-sas-retrograde",
        AttitudeMode::Normal | AttitudeMode::SurfaceNormal => "fh-sas-normal",
        AttitudeMode::AntiNormal | AttitudeMode::SurfaceAntiNormal => "fh-sas-antinormal",
        AttitudeMode::RadialIn | AttitudeMode::SurfaceRadialIn => "fh-sas-radialin",
        AttitudeMode::RadialOut | AttitudeMode::SurfaceRadialOut => "fh-sas-radialout",
        AttitudeMode::Maneuver => "fh-sas-maneuver",
        // SAS off: no mode button lit
        AttitudeMode::Free => "",
        AttitudeMode::Target => "fh-sas-target",
        AttitudeMode::AntiTarget => "fh-sas-antitarget",
        AttitudeMode::Up | AttitudeMode::PitchHeading { .. } | AttitudeMode::Fixed(_) => {
            "fh-sas-stability"
        }
    }
}

/// Action bar buttons (`ActionBar.cs`): id, icon, tooltip, enabled.
pub fn deploy_target(parts: &[(u16, bool)], non_retractable: &[u16]) -> bool {
    let reversible: Vec<_> = parts
        .iter()
        .filter(|p| !non_retractable.contains(&p.0))
        .collect();
    if reversible.is_empty() {
        !parts.iter().any(|p| p.1)
    } else {
        !reversible.iter().any(|p| p.1)
    }
}

pub const ACTIONS: &[(&str, &str, &str, bool)] = &[
    (
        "fh-act-gear",
        "ICO-Action-LandingGear-24x24",
        "Landing gear (G)",
        true,
    ),
    (
        "fh-act-brakes",
        "ICO-Action-Brakes-24x24",
        "Brakes (hold B, click to latch)",
        true,
    ),
    (
        "fh-act-lights",
        "ICO-Action-Lights-24x24",
        "Lights (U)",
        true,
    ),
    ("fh-act-rcs", "ICO-Action-Jetpack-24x24", "RCS (R)", true),
    (
        "fh-act-solar",
        "ICO-Action-Solar-24x24",
        "Solar panels",
        true,
    ),
    (
        "fh-act-antennas",
        "ICO-Flight-Cluster-Commnet",
        "Radio antennas",
        true,
    ),
    (
        "fh-act-bays",
        "ICO-AppBar-Tray-24x24",
        "Cargo bays: open or close",
        true,
    ),
    (
        "fh-act-chutes",
        "Staging-ICO-Chute-Stowed",
        "Arm the parachutes",
        true,
    ),
    (
        "fh-act-science",
        "ICO-AppBar-ResearchManager-24x24",
        "Run every experiment on board",
        true,
    ),
    (
        "fh-act-converters",
        "ICO-AppBar-ActionGroup-24x24",
        "Fuel cells and reactors on or off",
        true,
    ),
    (
        "fh-act-abort",
        "ICO-Action-Abort-24x24",
        "Abort: cut the throttle and arm the parachutes",
        true,
    ),
];

/// Altitude above the surface and seconds until the apsides: (apoapsis, periapsis), each `(altitude m,
/// seconds from now)`. No apoapsis on an escape trajectory; the periapsis time is negative once passed on one.
pub fn apsides(
    o: &OrbitElements,
    radius_m: f64,
    mu: f64,
    ut: f64,
) -> (Option<(f64, f64)>, (f64, f64)) {
    let (a, e) = (o.semi_major_axis_m, o.eccentricity);
    let pe_alt = a * (1.0 - e) - radius_m;
    let n = (mu / a.abs().powi(3)).sqrt();
    if !(n.is_finite() && n > 0.0) {
        return (None, (pe_alt, f64::NAN));
    }
    let m = o.mean_anomaly_at_epoch_rad + n * (ut - o.epoch_s);
    if e >= 1.0 || a <= 0.0 {
        return (None, (pe_alt, -m / n));
    }
    let m = m.rem_euclid(TAU);
    let t_pe = (TAU - m).rem_euclid(TAU) / n;
    let t_ap = (PI - m).rem_euclid(TAU) / n;
    (Some((a * (1.0 + e) - radius_m, t_ap)), (pe_alt, t_pe))
}

/// SVG path of a ring segment between radii `r0` and `r1` from `a0` to `a1` degrees (clockwise from +x, y
/// down, as SVG draws).
fn ring_seg(r0: f64, r1: f64, a0: f64, a1: f64) -> String {
    let p = |r: f64, a: f64| {
        let t = a.to_radians();
        (r * t.cos(), r * t.sin())
    };
    let (x0, y0) = p(r1, a0);
    let (x1, y1) = p(r1, a1);
    let (x2, y2) = p(r0, a1);
    let (x3, y3) = p(r0, a0);
    let large = if (a1 - a0).abs() > 180.0 { 1 } else { 0 };
    let sweep = if a1 > a0 { 1 } else { 0 };
    format!(
        "M{x0:.1} {y0:.1}A{r1} {r1} 0 {large} {sweep} {x1:.1} {y1:.1}L{x2:.1} {y2:.1}A{r0} {r0} 0 {large} {} {x3:.1} {y3:.1}Z",
        1 - sweep
    )
}

/// Where vertical speed `v` (m/s) sits on the original's log scale beside the navball: -1 (falling 1000 m/s
/// or more) to 1 (climbing as fast), 0 level.
pub fn vspeed_scale(v: f64) -> f64 {
    (v.signum() * (1.0 + v.abs()).log10() / 3.0).clamp(-1.0, 1.0)
}

/// The original's bezel round the navball (navball radius 100 in its own units): the heading tape over the
/// top, the throttle as a segmented arc on the left, the vertical speed on a log arc on the right.
pub fn navball_bezel_svg(throttle: f64, vspeed: f64, heading: Option<f64>) -> String {
    let mut s = String::new();
    // The dark ring the heading tape sits on.
    s.push_str(&format!(
        "<path d=\"{}\" fill=\"#121722\" stroke=\"#2a3348\" stroke-width=\"1\"/>",
        ring_seg(101.0, 124.0, 200.0, 340.0)
    ));
    if let Some(h) = heading {
        for k in -14..=14 {
            let mark = ((h / 5.0).round() + k as f64) * 5.0;
            let a = 270.0 + (mark - h);
            if !(203.0..=337.0).contains(&a) {
                continue;
            }
            let deg = (mark.round() as i64).rem_euclid(360);
            let t = a.to_radians();
            let (c, sn) = (t.cos(), t.sin());
            let major = deg % 10 == 0;
            let r0 = if major { 112.0 } else { 116.0 };
            s.push_str(&format!(
                "<line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"#8fa6d6\" stroke-width=\"1\"/>",
                r0 * c,
                r0 * sn,
                123.0 * c,
                123.0 * sn
            ));
            if deg % 30 == 0 {
                let label = match deg {
                    0 => "N".to_string(),
                    90 => "E".to_string(),
                    180 => "S".to_string(),
                    270 => "W".to_string(),
                    d => d.to_string(),
                };
                let color = if deg % 90 == 0 { "#ff5a4a" } else { "#b8c6e6" };
                s.push_str(&format!(
                    "<text x=\"{:.1}\" y=\"{:.1}\" fill=\"{color}\" font-size=\"9\" text-anchor=\"middle\" dominant-baseline=\"middle\" transform=\"rotate({:.1} {:.1} {:.1})\">{label}</text>",
                    106.0 * c,
                    106.0 * sn,
                    a + 90.0,
                    106.0 * c,
                    106.0 * sn
                ));
            }
        }
        // The lubber mark at the top.
        s.push_str("<path d=\"M0 -100L-4 -94L4 -94Z\" fill=\"#3fe05a\"/>");
    }
    // Throttle: twenty segments from the lower left up to the upper left, lit up to the setting.
    let (a_lo, a_hi) = (128.0_f64, 232.0_f64);
    let n = 20;
    let lit = (throttle.clamp(0.0, 1.0) * n as f64).round() as i32;
    for k in 0..n {
        let a0 = a_lo + (a_hi - a_lo) * k as f64 / n as f64;
        let a1 = a_lo + (a_hi - a_lo) * (k as f64 + 0.8) / n as f64;
        let on = k < lit;
        s.push_str(&format!(
            "<path d=\"{}\" fill=\"{}\"/>",
            ring_seg(134.0, 156.0, a0, a1),
            if on { "#3fe05a" } else { "#1a2a22" }
        ));
    }
    let t = a_hi.to_radians();
    s.push_str(&format!(
        "<text x=\"{:.1}\" y=\"{:.1}\" fill=\"#e6ecf7\" font-size=\"11\" font-weight=\"700\" text-anchor=\"middle\" dominant-baseline=\"middle\">{:.0}</text>",
        150.0 * t.cos() + 6.0,
        150.0 * t.sin() - 12.0,
        throttle.clamp(0.0, 1.0) * 100.0
    ));
    // Vertical speed: a log scale on the right, level at the middle, climbing up; the fill runs from level.
    let span = 55.0;
    s.push_str(&format!(
        "<path d=\"{}\" fill=\"#121722\" stroke=\"#2a3348\" stroke-width=\"1\"/>",
        ring_seg(134.0, 146.0, -span, span)
    ));
    let at = -vspeed_scale(vspeed) * span;
    if at.abs() > 0.3 {
        s.push_str(&format!(
            "<path d=\"{}\" fill=\"{}\"/>",
            ring_seg(135.0, 145.0, at.min(0.0), at.max(0.0)),
            if vspeed >= 0.0 { "#3a8bff" } else { "#ff7a3a" }
        ));
    }
    for (v, label) in [
        (1000.0, "+1k"),
        (100.0, "+100"),
        (10.0, "+10"),
        (0.0, "0"),
        (-10.0, "-10"),
        (-100.0, "-100"),
        (-1000.0, "-1k"),
    ] {
        let a = (-vspeed_scale(v) * span).to_radians();
        let (c, sn) = (a.cos(), a.sin());
        s.push_str(&format!(
            "<line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"#8fa6d6\" stroke-width=\"1\"/><text x=\"{:.1}\" y=\"{:.1}\" fill=\"#b8c6e6\" font-size=\"9\" dominant-baseline=\"middle\">{label}</text>",
            146.0 * c,
            146.0 * sn,
            150.0 * c,
            150.0 * sn,
            152.0 * c,
            152.0 * sn
        ));
    }
    let a = at.to_radians();
    s.push_str(&format!(
        "<path d=\"M{:.1} {:.1}L{:.1} {:.1}L{:.1} {:.1}Z\" fill=\"#ffffff\"/>",
        132.0 * a.cos(),
        132.0 * a.sin(),
        126.0 * (a - 0.035).cos(),
        126.0 * (a - 0.035).sin(),
        126.0 * (a + 0.035).cos(),
        126.0 * (a + 0.035).sin()
    ));
    s
}

/// A whole number with the original's thousands commas (`3,751`).
pub fn thousands(x: f64) -> String {
    let n = x.round().max(0.0) as u64;
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn fmt_dist(m: f64) -> String {
    if !m.is_finite() {
        "--".into()
    } else if m.abs() >= 1.0e9 {
        format!("{:.2} Gm", m / 1.0e9)
    } else if m.abs() >= 1.0e6 {
        format!("{:.2} Mm", m / 1.0e6)
    } else if m.abs() >= 1.0e4 {
        format!("{:.1} km", m / 1000.0)
    } else {
        format!("{m:.0} m")
    }
}

/// Kerbin time: 6-hour days and 426-day years, as the original's countdowns (`T-` before, `T+` after). Under a
/// day it reads as a clock (`T-1:02:05`); from a day on it spells the units out down to seconds
/// (`T-3d 2h 01m 05s`, `T-2y 14d 0h 00m 00s`), so a far node never shows as thousands of minutes.
pub fn fmt_dt(s: f64) -> String {
    if !s.is_finite() {
        return "--".into();
    }
    let sign = if s < 0.0 { "T+" } else { "T-" };
    let t = s.abs().round() as u64;
    let (day, year) = (
        crate::kerbin_time::DAY_S as u64,
        crate::kerbin_time::YEAR_S as u64,
    );
    let (y, d, h, m, sec) = (
        t / year,
        t % year / day,
        t % day / 3600,
        t % 3600 / 60,
        t % 60,
    );
    if y > 0 {
        format!("{sign}{y}y {d}d {h}h {m:02}m {sec:02}s")
    } else if d > 0 {
        format!("{sign}{d}d {h}h {m:02}m {sec:02}s")
    } else if h > 0 {
        format!("{sign}{h}:{m:02}:{sec:02}")
    } else {
        format!("{sign}{m}:{sec:02}")
    }
}

/// The maneuver node panel's time slider is logarithmic: its `0..=NODE_SLIDER_STEPS` positions span from now to
/// `NODE_DT_MAX_S` ahead, fine (fractions of a second) near now and coarse (hours) years out.
pub const NODE_SLIDER_STEPS: f64 = 10_000.0;
/// How far ahead the node time slider reaches: ten Kerbin years.
pub const NODE_DT_MAX_S: f64 = 10.0 * crate::kerbin_time::YEAR_S;
/// Below about this many seconds the slider is close to linear; above it, logarithmic.
const NODE_DT_KNEE_S: f64 = 60.0;

/// Seconds from now for a node time slider position.
pub fn node_slider_to_dt(pos: f64) -> f64 {
    let p = (pos / NODE_SLIDER_STEPS).clamp(0.0, 1.0);
    NODE_DT_KNEE_S * ((1.0 + NODE_DT_MAX_S / NODE_DT_KNEE_S).powf(p) - 1.0)
}

/// The node time slider position for a node `dt` seconds from now (clamped to the slider's ends).
pub fn node_dt_to_slider(dt: f64) -> f64 {
    if !dt.is_finite() {
        return 0.0;
    }
    let p = (1.0 + dt.max(0.0) / NODE_DT_KNEE_S).ln() / (1.0 + NODE_DT_MAX_S / NODE_DT_KNEE_S).ln();
    (p * NODE_SLIDER_STEPS).clamp(0.0, NODE_SLIDER_STEPS)
}

/// Fill the SAS column and the action bar with their buttons (icons masked in the text colour, tooltips naming
/// the key). Clicks are handled by the caller on the containers `#fh-sas` and `#fh-actions`.
pub fn install(doc: &Document) {
    let fill = |container: &str, items: &mut dyn Iterator<Item = (&str, &str, &str, bool)>| {
        let Some(c) = doc.get_element_by_id(container) else {
            return;
        };
        let mut html = String::new();
        for (id, icon, tip, enabled) in items {
            let term = sas_term(id)
                .map(|t| format!(" data-loc-title=\"{t}\""))
                .unwrap_or_default();
            if id == "fh-sas-toggle" {
                html.push_str(&format!(
                    "<button id=\"{id}\" data-ose=\"{id}\" title=\"{tip}\">SAS</button>"
                ));
                continue;
            }
            html.push_str(&format!(
                "<button id=\"{id}\" data-ose=\"{id}\" title=\"{tip}\"{term}{}><i style=\"--ico:url(assets/ui/hud/{icon}.png)\"></i></button>",
                if enabled { "" } else { " disabled" }
            ));
        }
        c.set_inner_html(&html);
    };
    fill(
        "fh-sas",
        &mut SAS_BUTTONS.iter().map(|(id, icon, tip)| {
            (
                *id,
                *icon,
                *tip,
                sas_mode(id, false).is_some()
                    || matches!(*id, "fh-sas-stability" | "fh-sas-toggle"),
            )
        }),
    );
    fill(
        "fh-actions",
        &mut ACTIONS
            .iter()
            .map(|(id, icon, tip, on)| (*id, *icon, *tip, *on)),
    );
}

fn set(doc: &Document, id: &str, text: &str) {
    if let Some(el) = doc.get_element_by_id(id) {
        if el.text_content().as_deref() != Some(text) {
            el.set_text_content(Some(text));
        }
    }
}

fn lit(doc: &Document, id: &str, on: bool) {
    if let Some(el) = doc.get_element_by_id(id) {
        el.class_list().toggle_with_force("on", on).ok();
    }
}

/// Everything the new instruments show, refreshed every frame from the vessel's readout.
pub struct HudState<'a> {
    pub f: &'a FlightReadout,
    pub attitude: &'a AttitudeMode,
    /// Rendezvous uses a Fixed wire attitude while the logical maneuver radial remains selected.
    pub rendezvous_hold: bool,
    pub orbit_speed: bool,
    /// The speed mode's label in the player's language (ORBIT or SURFACE).
    pub speed_label: &'a str,
    pub orbital_speed_mps: f64,
    pub apsides: (Option<(f64, f64)>, (f64, f64)),
    pub brakes_latched: bool,
}

pub fn update(doc: &Document, s: &HudState) {
    let f = s.f;
    set(doc, "fh-speed-mode", s.speed_label);
    if s.orbit_speed {
        set(doc, "fh-speed", &format!("{:.1} m/s", s.orbital_speed_mps));
    }
    if let Some(bar) = doc
        .get_element_by_id("fh-fuel-fill")
        .and_then(|e| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(e).ok())
    {
        bar.style()
            .set_property(
                "width",
                &format!("{:.0}%", (f.propellant_fraction * 100.0).clamp(0.0, 100.0)),
            )
            .ok();
    }
    set(
        doc,
        "fh-throttle-pct",
        &format!("{:.0}%", f.throttle * 100.0),
    );
    let (ap, (pe_alt, pe_t)) = s.apsides;
    match ap {
        Some((alt, t)) => {
            set(doc, "fh-ap", &fmt_dist(alt));
            set(doc, "fh-ap-t", &fmt_dt(t));
        }
        None => {
            set(doc, "fh-ap", "escape");
            set(doc, "fh-ap-t", "");
        }
    }
    set(doc, "fh-pe", &fmt_dist(pe_alt));
    set(doc, "fh-pe-t", &fmt_dt(pe_t));
    let current = if s.rendezvous_hold {
        "fh-sas-maneuver"
    } else {
        sas_lit(s.attitude)
    };
    for (id, _, _) in SAS_BUTTONS {
        lit(
            doc,
            id,
            if *id == "fh-sas-toggle" {
                !matches!(s.attitude, AttitudeMode::Free)
            } else {
                *id == current
            },
        );
    }
    lit(doc, "fh-act-gear", f.gear.iter().any(|(_, out)| *out));
    lit(doc, "fh-act-brakes", f.brakes || s.brakes_latched);
    // Aerodynamics: lift from wings and whether the burning stage is jets (thrust follows speed and air).
    let aero = match (f.lift_kn > 0.1, f.jet) {
        (true, true) => format!("Lift {:.0} kN \u{b7} jets", f.lift_kn),
        (true, false) => format!("Lift {:.0} kN", f.lift_kn),
        (false, true) => "jets".to_string(),
        (false, false) => String::new(),
    };
    set(doc, "fh-aero", &aero);
    lit(doc, "fh-act-solar", f.panels_deployed);
    lit(
        doc,
        "fh-act-antennas",
        f.antennas.iter().any(|(_, out)| *out),
    );
    lit(doc, "fh-act-lights", f.lights);
    lit(doc, "fh-act-rcs", f.rcs);
    lit(doc, "fh-act-abort", f.abort);
    lit(
        doc,
        "fh-act-converters",
        f.converters.iter().any(|(_, on, _)| *on),
    );
    lit(
        doc,
        "fh-act-bays",
        f.cargo_bays.iter().any(|(_, open)| *open),
    );
    if let Some(b) = doc.get_element_by_id("fh-act-bays") {
        if f.cargo_bays.is_empty() {
            b.set_attribute("disabled", "").ok();
        } else {
            b.remove_attribute("disabled").ok();
        }
    }
    if let Some(b) = doc.get_element_by_id("fh-act-converters") {
        if f.converters.is_empty() {
            b.set_attribute("disabled", "").ok();
        } else {
            b.remove_attribute("disabled").ok();
        }
    }
    // CommNet (the original's signal indicator in the flight cluster): linked to the KSC and over how many
    // relays, or no signal.
    if let Some(el) = doc.get_element_by_id("fh-comm") {
        let (text, cls) = if f.comm_connected {
            (
                if f.comm_hops <= 1 {
                    "Signal: KSC".to_string()
                } else {
                    format!("Signal: KSC via {} relays", f.comm_hops - 1)
                },
                "on",
            )
        } else if f.antennas.iter().any(|(_, out)| !out) {
            // A folded antenna or dish adds nothing to the range (protocol 41): say so, a click extends them.
            ("No signal: extend antennas".to_string(), "off")
        } else if f.comm_range_m > 0.0 {
            ("No signal".to_string(), "off")
        } else {
            ("No antenna".to_string(), "off")
        };
        set(doc, "fh-comm-text", &text);
        el.class_list().toggle_with_force("on", cls == "on").ok();
        el.set_attribute("title", control_tooltip(f.has_control, f.comm_connected))
            .ok();
    }
    lit(
        doc,
        "fh-act-chutes",
        f.parachutes
            .iter()
            .any(|(_, st, _)| !matches!(st, ChuteState::Stowed)),
    );
}

/// How a stage stack is drawn: the VAB's and the flight panel's cards come from the same builder, so they
/// look and handle the same way.
pub struct StageCards<'a> {
    /// The part picked in the editor (its icon group is highlighted).
    pub selected: Option<usize>,
    /// Which cards appear (stages that have fired and dropped away are left out in flight).
    pub shown: &'a dyn Fn(usize) -> bool,
    /// Extra class for a card: "next" (fires on the next press), "burning", or none.
    pub class: &'a dyn Fn(usize) -> &'static str,
    /// The figures on a card (delta-v, TWR, burn time), already formatted, or empty.
    pub stats: &'a dyn Fn(usize) -> String,
    /// A part's icon (the editor's from its kind; in flight a parachute shows its state).
    pub icon: &'a dyn Fn(usize, Option<&crate::vab::PartSpec>) -> &'static str,
    /// Whether a card takes and gives up parts (in flight, only stages that have not fired).
    pub editable: &'a dyn Fn(usize) -> bool,
}

/// The icon for a part by its kind, as the staging stack shows it before anything fires.
pub fn stage_icon(spec: Option<&crate::vab::PartSpec>) -> &'static str {
    match spec {
        Some(s) if s.has_engine => "Staging-Icon-Thruster",
        Some(s) if s.is_decoupler => "Staging-Icon-Inline",
        Some(s) if s.stage_type.contains("Parachute") => "Staging-ICO-Chute-Stowed",
        _ => "Staging-ICO-Structure01",
    }
}

/// One card per stage, the last to fire on top and the first at the bottom, as the original's staging stack.
/// The highest stage index fires first (ose_data::staging), so the cards run in index order and count up
/// from the bottom. The same part more than once in a stage is one icon with a count, as the original's
/// stack groups them; dragging it moves the whole group. Editable cards carry the drag hooks
/// (`data-ose-group`, `data-ose-stagehead`) and a gap above them for a new stage of its own.
pub fn stage_cards_html(
    craft: &ose_data::craft::Craft,
    catalog: &crate::vab::Catalog,
    o: &StageCards,
) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('"', "&quot;")
    };
    let count = craft.stages.len();
    // A gap at `g` sits above card `g`: dropping there makes a stage between cards g - 1 and g.
    let gap_ok = |g: usize| (g < count && (o.editable)(g)) || (g > 0 && (o.editable)(g - 1));
    let mut html = String::new();
    for (n, stage) in craft.stages.iter().enumerate() {
        if !(o.shown)(n) || stage.is_empty() {
            continue;
        }
        let editable = (o.editable)(n);
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for &i in stage {
            let Some(p) = craft.parts.get(i) else {
                continue;
            };
            match groups.iter_mut().find(|(id, _)| *id == p.part_id) {
                Some((_, v)) => v.push(i),
                None => groups.push((p.part_id.clone(), vec![i])),
            }
        }
        let parts: Vec<String> = groups
            .iter()
            .map(|(id, members)| {
                let spec = catalog.get(id);
                let icon = (o.icon)(members[0], spec);
                let list: Vec<String> = members.iter().map(|i| i.to_string()).collect();
                let name = spec
                    .map(|s| esc(s.display_title()))
                    .unwrap_or_else(|| esc(id));
                let hooks = if editable {
                    format!(
                        " data-ose-group=\"{}\" title=\"{name}: click to select, drag to another stage or between stages\"",
                        list.join(",")
                    )
                } else {
                    format!(" title=\"{name}\"")
                };
                // The name stays in its own span: the VAB's compact stack shows the icons alone, as the original.
                format!(
                    "<span class=\"p{sel}\" data-ose-index=\"{first}\"{hooks}><i style=\"--ico:url(assets/ui/hud/{icon}.png)\"></i><span class=\"nm\">{name}</span>{count}</span>",
                    sel = if o.selected.is_some_and(|s| members.contains(&s)) {
                        " sel"
                    } else {
                        ""
                    },
                    first = members[0],
                    count = if members.len() > 1 {
                        format!("<b class=\"pc\">\u{d7}{}</b>", members.len())
                    } else {
                        String::new()
                    },
                )
            })
            .collect();
        if gap_ok(n) {
            html.push_str(&format!(
                "<li class=\"sg\" data-ose-gap=\"{n}\" title=\"drop here for a new stage\"></li>"
            ));
        }
        let class = (o.class)(n);
        let (card, head) = if editable {
            (
                format!(" data-ose-stage=\"{n}\""),
                format!(" data-ose-stagehead=\"{n}\" title=\"drag to move the whole stage\""),
            )
        } else {
            (String::new(), String::new())
        };
        html.push_str(&format!(
            "<li{class}{card}><span class=\"st\"{head}><span class=\"sl\">STAGE </span>{:02}</span>{}{}</li>",
            count - n,
            (o.stats)(n),
            parts.join(""),
            class = if class.is_empty() {
                String::new()
            } else {
                format!(" class=\"{class}\"")
            },
        ));
    }
    if count > 0 && gap_ok(count) {
        html.push_str(&format!(
            "<li class=\"sg\" data-ose-gap=\"{count}\" title=\"drop here for a new first stage\"></li>"
        ));
    }
    html
}

/// The flight panel's stage stack: the editor's cards, with the stage that fires next and the one burning
/// marked, parachutes showing their state and the server's figures for each stage where the vessel is.
/// `next_stage` counts stages fired (0 before the first press). Stages that have not fired can still be
/// rearranged (`SetStages`).
pub fn staging_html(
    craft: &ose_data::craft::Craft,
    catalog: &crate::vab::Catalog,
    next_stage: usize,
    chutes: &[(u16, ChuteState, f32)],
    readouts: &[ose_net::StageReadout],
) -> String {
    let stages = &craft.stages;
    // Firing step k is craft stage len - 1 - k. Once something has fired, the stage burning now (fired last)
    // stays at the bottom, as the original's active stage does, until its engines are dropped.
    let burning = (next_stage > 0)
        .then(|| stages.len().checked_sub(next_stage))
        .flatten();
    let Some(next) = stages
        .len()
        .checked_sub(next_stage + 1)
        .or(burning.map(|_| usize::MAX))
    else {
        return String::new();
    };
    let shown = burning.map(|b| b + 1).unwrap_or(next.wrapping_add(1));
    let unfired = |n: usize| next != usize::MAX && n <= next;
    let class = |n: usize| {
        if n == next {
            "next"
        } else if Some(n) == burning {
            "burning"
        } else {
            ""
        }
    };
    let stats = |n: usize| {
        readouts
            .iter()
            .find(|r| r.stage_id as usize == n && r.delta_v_vacuum_mps > 0.0)
            .map(|r| {
                format!(
                    "<span class=\"sv\" title=\"delta-v and thrust-to-weight here and now, burn time\">\u{394}v {:.0} m/s \u{b7} TWR {:.2} \u{b7} {:.0} s</span>",
                    r.delta_v_now_mps.max(0.0) + 0.0,
                    r.twr_now.max(0.0),
                    r.burn_time_s.max(0.0)
                )
            })
            .unwrap_or_default()
    };
    let icon = |i: usize, spec: Option<&crate::vab::PartSpec>| match chutes
        .iter()
        .find(|(pi, _, _)| *pi as usize == i)
    {
        Some((_, ChuteState::Armed, _)) => "Staging-ICO-Chute-Armed",
        Some((_, ChuteState::SemiDeployed | ChuteState::Deployed, _)) => {
            "Staging-ICO-Chute-Deployed"
        }
        Some((_, ChuteState::Cut, _)) => "Staging-ICO-Chute-Cut",
        Some(_) => "Staging-ICO-Chute-Stowed",
        None => stage_icon(spec),
    };
    stage_cards_html(
        craft,
        catalog,
        &StageCards {
            selected: None,
            shown: &|n| n < shown,
            class: &class,
            stats: &stats,
            icon: &icon,
            editable: &unfired,
        },
    )
}

/// The stage stack after moving `parts` onto the card at `to` (the flight panel's drop on a card).
pub fn stages_moved_to(stages: &[Vec<usize>], parts: &[usize], to: usize) -> Vec<Vec<usize>> {
    stages
        .iter()
        .enumerate()
        .map(|(k, s)| {
            let mut kept: Vec<usize> = s.iter().copied().filter(|i| !parts.contains(i)).collect();
            if k == to {
                kept.extend_from_slice(parts);
            }
            kept
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// The stage stack after putting `parts` in a stage of their own above card `at` (`stages.len()`: below
/// the last card, firing first): the flight panel's drop on a gap.
pub fn stages_inserted_at(stages: &[Vec<usize>], parts: &[usize], at: usize) -> Vec<Vec<usize>> {
    let mut out = Vec::new();
    for (k, s) in stages.iter().enumerate() {
        if k == at {
            out.push(parts.to_vec());
        }
        out.push(s.iter().copied().filter(|i| !parts.contains(i)).collect());
    }
    if at >= stages.len() {
        out.push(parts.to_vec());
    }
    out.into_iter()
        .filter(|s: &Vec<usize>| !s.is_empty())
        .collect()
}

/// FNV-1a of a string, to tell rendered HTML apart cheaply.
pub fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    })
}

/// The mission tracker window (`MissionTracker`): accepted missions not yet handed in, each with its current
/// objective and progress, or that it is ready to turn in at Mission Control.
pub fn tracker_html(
    missions: &[ose_net::MissionInfo],
    loc: &std::collections::HashMap<String, String>,
) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;");
    let mut rows: Vec<&ose_net::MissionInfo> = missions
        .iter()
        .filter(|m| m.accepted && !m.turned_in)
        .collect();
    rows.sort_by_key(|m| (!m.primary, m.complete));
    let mut html = String::new();
    for m in rows {
        let name = crate::rnd::text(loc, &m.name_key);
        let body = if m.complete {
            "<span class=\"done\">Complete: hand it in at Mission Control</span>".to_string()
        } else {
            format!(
                "{} <small>{}/{}</small>",
                esc(&crate::rnd::text(loc, &m.objective_key)),
                m.stage + 1,
                m.stages.max(1)
            )
        };
        html.push_str(&format!(
            "<li class=\"{}\"><b>{}</b><div>{body}</div></li>",
            if m.primary { "primary" } else { "secondary" },
            esc(&name)
        ));
    }
    if html.is_empty() {
        html = "<li class=\"empty\">No missions in progress. Take one on at Mission Control.</li>"
            .into();
    }
    html
}

/// The burn timer (`BurnTimerInstrument`): time to the burn, its delta-v and the burn's length at full
/// throttle. The burn starts at the node, as the original's countdown does (`ManeuverProvider.
/// GetStartBurnTime` counts down to the node's time and the burn then runs for `BurnDuration`).
/// `full_thrust_kn` 0 leaves the length unknown.
pub fn burn_text(to_node_s: f64, dv_mps: f64, mass_t: f64, full_thrust_kn: f64) -> String {
    let burn = (full_thrust_kn > 0.0).then_some(dv_mps * mass_t / full_thrust_kn);
    burn_line(to_node_s, dv_mps, burn, 0.0)
}

/// The burn timer's line, as the original's BURN.TIMER: the delta-v the next node requires, when to start the
/// burn and when to stop it at full throttle. When the stages hold less than the node asks, OSE adds how much
/// is missing (KSP2 has no such warning: it just times the burn past the stages, `burn_estimate`).
pub fn burn_line(to_node_s: f64, dv_mps: f64, burn_s: Option<f64>, short_mps: f64) -> String {
    let mut text = match burn_s {
        Some(b) => format!(
            "\u{394}v required {:.0} m/s \u{b7} start burn {} \u{b7} stop {} ({})",
            dv_mps,
            fmt_dt(to_node_s),
            fmt_dt(to_node_s + b),
            fmt_burn(b)
        ),
        None => format!(
            "\u{394}v required {:.0} m/s \u{b7} node {} \u{b7} throttle up to time the burn",
            dv_mps,
            fmt_dt(to_node_s)
        ),
    };
    if short_mps >= SHORT_MPS {
        text.push_str(&format!(
            " \u{b7} not enough \u{394}v: {short_mps:.0} m/s short"
        ));
    }
    text
}

/// Below this the stages are taken to cover the node (rounding in the stage readout).
pub const SHORT_MPS: f64 = 0.5;

/// A burn's length: seconds under two minutes, then minutes and seconds.
pub fn fmt_burn(s: f64) -> String {
    let s = s.max(0.0);
    if s < 120.0 {
        format!("{s:.0} s")
    } else {
        let s = s.round() as u64;
        format!("{}m {:02}s", s / 60, s % 60)
    }
}

/// How a planned burn falls on the stages, as the original's maneuver burn estimate: the time to deliver
/// it at full throttle and what is missing when the stages run dry first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BurnEstimate {
    pub seconds: f64,
    pub short_mps: f64,
}

/// Fire the stages in order (the highest stage id first, as staging goes), each at full thrust with its
/// mass falling as it burns: skip the delta-v the nodes before this one use (`before_mps`), then time
/// `dv_mps`. Past the stages the rest is timed at the last stage's thrust on its empty mass, as KSP2 does
/// (`reference/ksp2-maneuver`: a 50 m/s node 1.094 s, a 20,000 m/s one 263.0 s on a 1,719 m/s stage). A stage delivers the delta-v the readout gives where the vessel is now (vacuum when it has no
/// figure for here). None when no stage has an engine and propellant.
pub fn burn_estimate(
    stages: &[ose_net::StageReadout],
    before_mps: f64,
    dv_mps: f64,
) -> Option<BurnEstimate> {
    let mut order: Vec<&ose_net::StageReadout> = stages
        .iter()
        .filter(|s| stage_dv(s) > 0.0 && s.burn_time_s > 0.0)
        .collect();
    if order.is_empty() {
        return None;
    }
    order.sort_by_key(|s| std::cmp::Reverse(s.stage_id));
    let mut skip = before_mps.max(0.0);
    let mut want = dv_mps.max(0.0);
    let mut seconds = 0.0;
    // the last stage's thrust and empty mass: KSP2 times what the stages cannot give at that acceleration
    let last = order
        .iter()
        .rev()
        .find(|s| stage_thrust(s) > 0.0 && s.end_mass_t > 0.0)
        .map(|s| (stage_thrust(s), s.end_mass_t));
    for s in order {
        let total = stage_dv(s);
        let used = skip.min(total);
        skip -= used;
        let take = want.min(total - used);
        if take <= 0.0 {
            continue;
        }
        seconds += stage_time(s, used + take) - stage_time(s, used);
        want -= take;
        if want <= 0.0 {
            break;
        }
    }
    if let Some((thrust_kn, mass_t)) = last.filter(|_| want > 0.0) {
        seconds += want * mass_t / thrust_kn;
    }
    Some(BurnEstimate {
        seconds,
        short_mps: want,
    })
}

fn stage_thrust(s: &ose_net::StageReadout) -> f64 {
    if s.thrust_now_kn > 0.0 {
        s.thrust_now_kn
    } else {
        s.thrust_kn
    }
}

fn stage_dv(s: &ose_net::StageReadout) -> f64 {
    if s.delta_v_now_mps > 0.0 {
        s.delta_v_now_mps
    } else {
        s.delta_v_vacuum_mps
    }
}

/// Seconds at full thrust for a stage to deliver its first `dv` m/s: mass flow is steady, so the mass left
/// falls as exp(-dv / exhaust speed) (the rocket equation), linear when the readout has no mass change.
fn stage_time(s: &ose_net::StageReadout, dv: f64) -> f64 {
    let total = stage_dv(s);
    let (m0, m1) = (s.start_mass_t, s.end_mass_t);
    if m0 <= m1 || m1 <= 0.0 || total <= 0.0 {
        return s.burn_time_s * (dv / total.max(1e-9)).min(1.0);
    }
    let ve = total / (m0 / m1).ln();
    let flow = (m0 - m1) / s.burn_time_s;
    (m0 - m0 * (-dv.min(total) / ve).exp()) / flow
}

/// The part window in flight (right click a part, the original's PAM): name, temperature, crew, parachute
/// and gear state, and the actions that apply to it (`data-act` names the action bar button they press).
/// What the flight part window offers beyond the readout (protocol 41): control from it, its stage.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PamPart {
    /// A command part or docking port the vessel could be controlled from.
    pub can_control: bool,
    /// The vessel is controlled from this part (not its root).
    pub controlling: bool,
    /// The part's stage in the craft as flown and how many stages there are.
    pub stage: Option<(usize, usize)>,
}

pub fn flight_pam_html(
    title: &str,
    idx: usize,
    f: &FlightReadout,
    is_engine: bool,
    is_solar: bool,
    part: PamPart,
) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;");
    // The game's part action wording in the player's language (OSE's own in English).
    let l = |term: &str, own: &str| esc(&crate::i18n::t(term, own));
    let i = idx as u16;
    let mut rows = String::new();
    let mut acts = String::new();
    let row =
        |k: &str, v: String| format!("<div class=\"pam-row\"><span>{k}</span><b>{v}</b></div>");
    if let Some((_, t, max, kw)) = f.heat.iter().find(|h| h.0 == i) {
        rows.push_str(&row("Temperature", format!("{t:.0} / {max:.0} K")));
        if *kw > 0.5 {
            rows.push_str(&row("Re-entry heat", format!("{kw:.0} kW")));
        }
    }
    let crew: Vec<&str> = f
        .crew
        .iter()
        .filter(|c| c.0 == i)
        .map(|c| c.1.as_str())
        .collect();
    if !crew.is_empty() {
        rows.push_str(&row(
            &l("Map/Info/Manifest/Crew", "Crew"),
            esc(&crew.join(", ")),
        ));
    }
    if let Some((_, st, open)) = f.parachutes.iter().find(|c| c.0 == i) {
        rows.push_str(&row(
            &l("PartModules/Parachute/Name", "Parachute"),
            format!(
                "{} {:.0}%",
                l(
                    &format!("PartModules/Parachute/DeploymentStates/{st:?}"),
                    &format!("{st:?}")
                ),
                open * 100.0
            ),
        ));
        // `deploymentSafetyState`, shown while packed or armed
        if let Some((_, safety, _, _)) = f
            .chute_safety
            .iter()
            .find(|c| c.0 == i)
            .filter(|_| matches!(st, ChuteState::Stowed | ChuteState::Armed))
            .filter(|c| c.1 != ose_net::ChuteSafety::None)
        {
            rows.push_str(&row(
                &l("PartModules/Parachute/ChuteSafety", "Chute Safety"),
                l(
                    &format!("PartModules/Parachute/DeploymentSafeStates/{safety:?}"),
                    &format!("{safety:?}"),
                ),
            ));
        }
        if matches!(st, ChuteState::Stowed) {
            acts.push_str(&format!(
                "<button data-act=\"fh-act-chutes\">{}</button>",
                l("PartModules/Parachute/Armed/Enable", "Arm parachutes")
            ));
        }
    }
    if let Some((_, out)) = f.gear.iter().find(|g| g.0 == i) {
        rows.push_str(&row(
            &l("HUD/Tooltips/Gear", "Gear"),
            if *out { "out" } else { "stowed" }.into(),
        ));
        acts.push_str(&format!(
            "<button data-act=\"fh-act-gear\">{}</button>",
            if *out {
                l(
                    "PartModules/Deployable/ToggleExtended/RetractGear",
                    "Retract gear",
                )
            } else {
                l(
                    "PartModules/Deployable/ToggleExtended/ExtendGear",
                    "Deploy gear",
                )
            }
        ));
    }
    if let Some((_, on, rate)) = f.converters.iter().find(|c| c.0 == i) {
        rows.push_str(&row(
            &l("PartModules/ResourceConverter/Name", "Converter"),
            if *on {
                format!("running {:.0}%", rate * 100.0)
            } else {
                "off".into()
            },
        ));
        acts.push_str(&format!(
            "<button data-act=\"fh-act-converters\">{}</button>",
            if *on {
                l("PartModules/ResourceConverter/StopConverter", "Stop")
            } else {
                l("PartModules/ResourceConverter/StartConverter", "Start")
            }
        ));
    }
    if is_solar && !f.panels.iter().any(|p| p.0 == i) {
        rows.push_str(&row("Panels", "fixed".into()));
    }
    if let Some((_, deployed)) = f.panels.iter().find(|p| p.0 == i) {
        rows.push_str(&row(
            &l("PartModules/SolarPanel/Name", "Panels"),
            if *deployed { "deployed" } else { "folded" }.into(),
        ));
        acts.push_str(&format!(
            "<button data-act=\"fh-part-deploy-{i}\" {}>{}</button>",
            if *deployed && f.non_retractable.contains(&i) {
                "disabled"
            } else {
                ""
            },
            if *deployed {
                l(
                    "PartModules/Deployable/ToggleExtended/RetractPanels",
                    "Retract panels",
                )
            } else {
                l(
                    "PartModules/Deployable/ToggleExtended/ExtendPanels",
                    "Extend panels",
                )
            }
        ));
    }
    if let Some((_, out)) = f.antennas.iter().find(|a| a.0 == i) {
        rows.push_str(&row(
            "Antenna",
            if *out { "extended" } else { "retracted" }.into(),
        ));
        acts.push_str(&format!(
            "<button data-act=\"fh-part-deploy-{i}\" {}>{} antenna</button>",
            if *out && f.non_retractable.contains(&i) {
                "disabled"
            } else {
                ""
            },
            if *out { "Retract" } else { "Extend" }
        ));
    }
    if let Some((_, on)) = f.part_lights.iter().find(|a| a.0 == i) {
        rows.push_str(&row("Light", if *on { "on" } else { "off" }.into()));
        acts.push_str("<button data-act=\"fh-act-lights\">Toggle lights (U)</button>");
    }
    // Fairings and cargo bays (protocol 35): jettison, open or close; parts they enclose say so.
    if let Some((_, gone)) = f.fairings.iter().find(|x| x.0 == i) {
        rows.push_str(&row(
            "Fairing",
            if *gone { "jettisoned" } else { "closed" }.into(),
        ));
        if !gone {
            acts.push_str("<button data-act=\"fh-act-fairings\">Deploy fairing</button>");
        }
    }
    if let Some((_, open)) = f.cargo_bays.iter().find(|x| x.0 == i) {
        rows.push_str(&row(
            "Cargo bay",
            if *open { "open" } else { "closed" }.into(),
        ));
        acts.push_str(&format!(
            "<button data-act=\"fh-act-bays\">{}</button>",
            if *open {
                l(
                    "PartModules/Deployable/ToggleExtended/RetractDoors",
                    "Close bay",
                )
            } else {
                l(
                    "PartModules/Deployable/ToggleExtended/ExtendDoors",
                    "Open bay",
                )
            }
        ));
    }
    if f.shielded.contains(&i) {
        rows.push_str(&row("Shielded", "no drag or re-entry heat".into()));
    }
    // Antennas and dishes (protocol 41): they extend and retract together, as the original's Deploy group.
    if let Some((_, out)) = f.antennas.iter().find(|a| a.0 == i) {
        rows.push_str(&row(
            "Antenna",
            if *out { "extended" } else { "retracted" }.into(),
        ));
        acts.push_str(&format!(
            "<button data-act=\"fh-act-antenna\">{}</button>",
            if *out {
                l(
                    "PartModules/Deployable/ToggleExtended/RetractAntenna",
                    "Retract antenna",
                )
            } else {
                l(
                    "PartModules/Deployable/ToggleExtended/ExtendAntenna",
                    "Extend antenna",
                )
            }
        ));
    }
    if part.controlling {
        rows.push_str(&row("Control", "from here".into()));
        acts.push_str("<button data-act=\"fh-act-control\">Control from root</button>");
    } else if part.can_control {
        acts.push_str(&format!(
            "<button data-act=\"fh-act-control\">{}</button>",
            l("PartModules/Command/ControlFromHere", "Control from here")
        ));
    }
    if part.can_control {
        acts.push_str(&format!(
            "<button data-act=\"fh-act-rename\">{}</button>",
            l("PartModules/Command/RenameVessel", "Rename vessel")
        ));
    }
    if let Some((s, n)) = part.stage {
        // Numbered as the staging stack shows it (the top, firing last, has the highest number).
        rows.push_str(&row(
            &l("VAB/DeltaVTool/Stage", "Stage"),
            (n - s).to_string(),
        ));
        // The highest stage fires first; one past the end makes a new first stage.
        if s < n {
            acts.push_str("<button data-act=\"fh-act-stage-earlier\">Stage earlier</button>");
        }
        if s > 0 {
            acts.push_str("<button data-act=\"fh-act-stage-later\">Stage later</button>");
        }
    }
    if is_engine {
        rows.push_str(&row(
            "Stage thrust",
            format!("{:.0} kN at {:.0}%", f.thrust_kn, f.throttle * 100.0),
        ));
    }
    let capabilities = f
        .part_control_capabilities
        .iter()
        .find(|(part, _)| *part == i)
        .map(|(_, c)| *c)
        .unwrap_or(0);
    let settings = f
        .part_controls
        .iter()
        .find(|(part, _)| *part == i)
        .map(|(_, c)| *c)
        .unwrap_or_default();
    let checkbox = |key: &str, label: &str, on: bool| {
        format!("<label class='pam-row'><span>{label}</span><input type='checkbox' data-part-control='{key}' {}></label>",if on {"checked"}else{""})
    };
    let percent = |key: &str, label: &str, value: f64| {
        format!("<label class='pam-row'><span>{label} %</span><input type='number' min='0' max='100' step='1' data-part-control='{key}' value='{:.0}'></label>",value*100.)
    };
    if capabilities & 1 != 0 {
        rows.push_str(&checkbox(
            "wheel_enabled",
            &l("PartModules/ReactionWheel/TorqueEnabled", "Reaction wheels"),
            settings.wheel_enabled,
        ));
        rows.push_str(&percent(
            "wheel_authority",
            &l(
                "PartModules/ReactionWheel/WheelAuthority",
                "Wheel authority",
            ),
            settings.wheel_authority,
        ));
        rows.push_str(&format!(
            "<label class='pam-row'>{} <select data-part-control='wheel_mode'>",
            l("PartModules/ReactionWheel/WheelSetting", "Wheel mode")
        ));
        for (mode, label) in [
            l("PartModules/ReactionWheel/WheelSetting/All", "All"),
            l(
                "PartModules/ReactionWheel/WheelSetting/ManualOnly",
                "Manual only",
            ),
            l("PartModules/ReactionWheel/WheelSetting/SASOnly", "SAS only"),
        ]
        .iter()
        .enumerate()
        {
            rows.push_str(&format!(
                "<option value='{mode}' {}>{label}</option>",
                if settings.wheel_mode as usize == mode {
                    "selected"
                } else {
                    ""
                }
            ));
        }
        rows.push_str("</select></label>");
    }
    if capabilities & 2 != 0 {
        rows.push_str(&checkbox(
            "gimbal_enabled",
            &l("PartModules/Gimbal/IsEnabled", "Engine gimbal"),
            settings.gimbal_enabled,
        ));
        rows.push_str(&percent(
            "gimbal_limiter",
            &l("PartModules/Gimbal/Limiter", "Gimbal travel"),
            settings.gimbal_limiter,
        ));
        for (key, label, on) in [
            (
                "pitch",
                &l("PartModules/Gimbal/PitchEnabled", "Gimbal pitch"),
                settings.pitch,
            ),
            (
                "yaw",
                &l("PartModules/Gimbal/YawEnabled", "Gimbal yaw"),
                settings.yaw,
            ),
            (
                "roll",
                &l("PartModules/Gimbal/RollEnabled", "Gimbal roll"),
                settings.roll,
            ),
        ] {
            rows.push_str(&checkbox(key, label, on));
        }
    }
    if capabilities & 4 != 0 {
        rows.push_str(&checkbox(
            "rcs_enabled",
            &l("PartModules/RCS/IsEnabled", "RCS thrusters"),
            settings.rcs_enabled,
        ));
        rows.push_str(&percent(
            "rcs_limiter",
            &l("PartModules/RCS/RCSThrust", "RCS authority"),
            settings.rcs_limiter,
        ));
    }
    if capabilities & 8 != 0 {
        rows.push_str(&percent(
            "surface_authority",
            &l(
                "PartModules/ControlSurface/AuthorityLimiter",
                "Control surface authority",
            ),
            settings.surface_authority,
        ));
        rows.push_str(&checkbox(
            "surface_deploy",
            &l("PartModules/ControlSurface/Deploy", "Deploy surface"),
            settings.surface_deploy,
        ));
        rows.push_str(&percent(
            "surface_deploy_fraction",
            &l("PartModules/ControlSurface/DeployAngle", "Deploy angle"),
            settings.surface_deploy_fraction,
        ));
        rows.push_str(&checkbox(
            "surface_invert",
            &l("PartModules/ControlSurface/Invert", "Invert surface"),
            settings.surface_invert,
        ));
        for (j, label) in [
            l("PartModules/ControlSurface/PitchEnabled", "Surface pitch"),
            l("PartModules/ControlSurface/RollEnabled", "Surface roll"),
            l("PartModules/ControlSurface/YawEnabled", "Surface yaw"),
        ]
        .iter()
        .enumerate()
        {
            rows.push_str(&checkbox(
                &format!("surface_axis-{j}"),
                label,
                settings.surface_axes[j],
            ));
        }
    }
    if capabilities & 4 != 0 {
        for (j, label) in [
            l("PartModules/RCS/Pitch", "RCS pitch"),
            l("PartModules/RCS/Roll", "RCS roll"),
            l("PartModules/RCS/Yaw", "RCS yaw"),
            "RCS X".to_string(),
            "RCS Y".to_string(),
            "RCS Z".to_string(),
        ]
        .iter()
        .enumerate()
        {
            rows.push_str(&checkbox(
                &format!("rcs_axis-{j}"),
                label,
                settings.rcs_axes[j],
            ));
        }
    }
    if capabilities & 16 != 0 {
        rows.push_str(&percent(
            "thrust_limiter",
            &l("PartModules/Engine/EngineThrustLimiter", "Thrust limiter"),
            settings.thrust_limiter,
        ));
    }
    if capabilities & 32 != 0 {
        acts.push_str(&format!(
            "<button data-control-from>{}</button>",
            l("PartModules/Command/ControlFromHere", "Control from here")
        ));
    }
    if rows.is_empty() {
        rows.push_str("<div class=\"pam-sub\">Nothing to set on this part.</div>");
    }
    format!(
        "<div class=\"pam-head\"><b>{}</b><button id=\"fpam-close\" title=\"Close (Esc)\">&#10005;</button></div>{rows}<div class=\"pam-acts\">{acts}</div>",
        esc(title)
    )
}

/// Mission elapsed time as the original's vessel status shows it: `1d 02:03:04` (Kerbin days of 6 h).
pub fn fmt_met(s: f64) -> String {
    if !s.is_finite() || s < 0.0 {
        return "--".into();
    }
    let t = s.round() as u64;
    let (d, h, m, sec) = (t / 21_600, t % 21_600 / 3600, t % 3600 / 60, t % 60);
    if d > 0 {
        format!("{d}d {h:02}:{m:02}:{sec:02}")
    } else {
        format!("{h:02}:{m:02}:{sec:02}")
    }
}

/// KSP2's `TravelLogManager.MaxSpeedOverGroundAltitudeLimit`: "speed over land" counts below this height
/// above the surface, m.
pub const SPEED_OVER_LAND_ALTITUDE_M: f64 = 25.0;

/// One line of the flight report's log (KSP2's `TravelObjectEvent`): when (universal time), what, and whether
/// it reads as good news (green) or bad (red).
#[derive(Clone, Debug, PartialEq)]
pub struct LogEntry {
    pub ut: f64,
    pub text: String,
    pub good: bool,
}

/// What a flight readout tells the records (KSP2's `TravelObjectVesselUpdateData`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecordSample<'a> {
    pub ut: f64,
    /// Height above the ground or the sea under the craft, m (`AltitudeFromSurface`).
    pub altitude_m: f64,
    /// Surface speed: KSP2 feeds its records `Velocity.relativeVelocity`, which the `travellog` capture shows
    /// is the speed over the turning ground (it read 0 on the pad, where the orbital speed is 175 m/s).
    pub speed_mps: f64,
    pub g_force: f64,
    pub landed_or_splashed: bool,
    /// Standing still on the ground or the sea (`IsVesselAtRest`).
    pub at_rest: bool,
    pub body: &'a str,
    pub crew: Vec<String>,
    /// Out of pre-launch: the first stage has fired (engines burning) or the craft has left the ground.
    pub launched: bool,
}

/// The flight's travel log and records for the flight report (KSP2's `TravelLogManager` statistics and events,
/// shown by `FlightReportUIManager`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FlightRecords {
    pub vessel: u64,
    pub name: String,
    pub launch_ut: f64,
    pub max_altitude_m: f64,
    /// Highest Speed Overall.
    pub max_speed_mps: f64,
    /// Highest Speed Over Land: below `SPEED_OVER_LAND_ALTITUDE_M`.
    pub max_speed_over_land_mps: f64,
    /// Total Distance Traveled, and the part of it on the ground or the sea (Ground Distance Covered).
    pub distance_m: f64,
    pub ground_distance_m: f64,
    pub max_g: f64,
    /// The bodies whose sphere of influence the flight has been in, first the one it started in.
    pub bodies: Vec<String>,
    /// The crew aboard as last seen.
    pub crew: Vec<String>,
    pub log: Vec<LogEntry>,
    last_ut: Option<f64>,
    launched: bool,
    /// Highest point since the last landing, for KSP2's `VesselLandedAfterFlight` (over 100 m).
    climb_m: f64,
    at_rest: bool,
}

impl FlightRecords {
    pub fn new(vessel: u64, name: &str, launch_ut: f64) -> Self {
        FlightRecords {
            vessel,
            name: name.to_string(),
            launch_ut,
            ..Default::default()
        }
    }

    /// Add one readout: KSP2's `UpdateVesselStatistics` with the distance flown since the last one, and the
    /// log's Vessel launched, entered SOI and Vessel landed (at rest after climbing over
    /// 100 m).
    pub fn note(&mut self, s: &RecordSample) {
        if let Some(t0) = self.last_ut {
            let dt = s.ut - t0;
            // a long gap (warp on rails, a reconnect) is not flown at the last speed
            if dt > 0.0 && dt < 5.0 && s.speed_mps > 0.01 {
                let d = s.speed_mps * dt;
                self.distance_m += d;
                if s.landed_or_splashed {
                    self.ground_distance_m += d;
                }
            }
        }
        self.last_ut = Some(s.ut);
        self.max_g = self.max_g.max(s.g_force);
        self.max_altitude_m = self.max_altitude_m.max(s.altitude_m);
        self.max_speed_mps = self.max_speed_mps.max(s.speed_mps);
        if s.altitude_m < SPEED_OVER_LAND_ALTITUDE_M {
            self.max_speed_over_land_mps = self.max_speed_over_land_mps.max(s.speed_mps);
        }
        if !s.crew.is_empty() || !self.launched {
            self.crew = s.crew.clone();
        }
        // KSP2's `VesselLaunchedMessage`: when the vessel leaves pre-launch (the first stage fires), not when it
        // is rolled out (the `travellog` capture logs it at the staging, UT 495.22).
        if !self.launched && s.launched {
            self.launched = true;
            self.event(s.ut, "Vessel launched".into(), true);
        }
        match self.bodies.last() {
            None => self.bodies.push(s.body.to_string()),
            Some(b) if b != s.body => {
                self.bodies.push(s.body.to_string());
                self.event(s.ut, format!("Vessel entered {}'s SOI", s.body), true);
            }
            _ => {}
        }
        self.climb_m = self.climb_m.max(s.altitude_m);
        if s.at_rest && !self.at_rest && self.climb_m > 100.0 {
            self.event(s.ut, "Vessel landed".into(), true);
            self.climb_m = 0.0;
        }
        self.at_rest = s.at_rest;
    }

    /// Log an event (KSP2's `AddObjectsEvent`: the same event at the same time is logged once).
    pub fn event(&mut self, ut: f64, text: String, good: bool) {
        if !self.log.iter().any(|e| e.ut == ut && e.text == text) {
            self.log.push(LogEntry { ut, text, good });
        }
    }

    /// A part lost (KSP2's travel log part events), logged every time: two of the same tank can break at once.
    pub fn part_lost(&mut self, ut: f64, text: String) {
        self.log.push(LogEntry {
            ut,
            text,
            good: false,
        });
    }
}

/// The flight cluster's control-state tooltip (KSP2's `HUD/Tooltips/Commnet/*`, from the command module's
/// `CommandControlState`): a vessel that cannot be controlled lacks a link to the KSC (a probe out of range)
/// or any means of control.
pub fn control_tooltip(has_control: bool, comm_connected: bool) -> &'static str {
    match (has_control, comm_connected) {
        (true, _) => "Full Control: Have control and connected to CommNet. Full flight functionality available.",
        (false, false) => "No CommNet: Out of range for CommNet. Manual controls and maneuvering unavailable.",
        (false, true) => "No Control: Vehicle lacks means to be controlled. All functions unavailable.",
    }
}

/// KSP2's Transmission Failed alert for why a transmission stalled (`Science/Notifications/Transmission_*`).
pub fn transmission_failed_text(why: &str) -> String {
    let w = why.to_lowercase();
    if w.contains("commnet") {
        "Transmission Failed: Research Report: Transmission Failed, Out of Range".into()
    } else if w.contains("electric") {
        "Transmission Failed: Research Report: Transmission Failed, Out of Electrical Charge!"
            .into()
    } else {
        format!("Transmission Failed: {why}")
    }
}

/// KSP2's Research Report Submitted alert (`Science/Notifications/ResearchReportSubmitted`).
pub fn report_submitted_text(points: f64) -> String {
    format!(
        "Research Report Submitted: Your Research Report has earned you {} Science Points",
        fmt_points(points)
    )
}

fn fmt_points(p: f64) -> String {
    if (p - p.round()).abs() < 1e-6 {
        format!("{:.0}", p)
    } else {
        format!("{:.1}", p)
    }
}

/// An orbit whose periapsis is at or below the body's highest terrain (KSP2's crash-course check).
pub fn on_crash_course(orbit: &ose_net::OrbitElements, body: &ose_net::BodyInfo) -> bool {
    let pe = orbit.semi_major_axis_m * (1.0 - orbit.eccentricity);
    !body.is_star && pe.is_finite() && pe <= body.radius_m + body.max_terrain_height_m
}

/// KSP2's travel log line for a lost part (`TravelLogManager`'s partCrashed, partExplodedOverheat and
/// partJointBroken texts), given the parts' names.
pub fn part_loss_text(kind: ose_net::PartLossKind, part: &str, other: &str) -> String {
    match kind {
        ose_net::PartLossKind::Crashed => format!("Part {part} crashed"),
        ose_net::PartLossKind::Overheated => format!("Part {part} exploded due to overheating"),
        ose_net::PartLossKind::JointBroken => {
            format!("Structural failure on linkage between {part} and {other}")
        }
    }
}

/// KSP2's flight report statuses (`_successMessageLocTerms`, `_failureMessageLocTerms`): one is picked at
/// random when the vessel is recovered or lost. (key, English).
pub const SUCCESS_STATUSES: [(&str, &str); 12] = [
    ("Flight/FlightReport/SuccessStatus1", "Well done, pilot!"),
    (
        "Flight/FlightReport/SuccessStatus2",
        "Excellent, you didn't crash!",
    ),
    ("Flight/FlightReport/SuccessStatus3", "Bravo, bravo!"),
    ("Flight/FlightReport/SuccessStatus4", "Outstanding job."),
    (
        "Flight/FlightReport/SuccessStatus5",
        "That was some good flying.",
    ),
    (
        "Flight/FlightReport/SuccessStatus6",
        "Very good, Jeb is proud of you.",
    ),
    ("Flight/FlightReport/SuccessStatus7", "Nicely done."),
    (
        "Flight/FlightReport/SuccessStatus8",
        "You've earned your wings.",
    ),
    ("Flight/FlightReport/SuccessStatus9", "Mastery in motion!"),
    (
        "Flight/FlightReport/SuccessStatus10",
        "You made that look easy!",
    ),
    (
        "Flight/FlightReport/SuccessStatus11",
        "Not bad, not bad at all.",
    ),
    (
        "Flight/FlightReport/SuccessStatus12",
        "I knew you could do it!",
    ),
];
pub const FAILURE_STATUSES: [(&str, &str); 12] = [
    (
        "Flight/FlightReport/FailureStatus1",
        "That could have gone better.",
    ),
    ("Flight/FlightReport/FailureStatus2", "Try again?"),
    (
        "Flight/FlightReport/FailureStatus3",
        "Is that part supposed to be there?",
    ),
    (
        "Flight/FlightReport/FailureStatus4",
        "That was problematic.",
    ),
    (
        "Flight/FlightReport/FailureStatus5",
        "Well, that backfired.",
    ),
    ("Flight/FlightReport/FailureStatus6", "That looked cool!"),
    (
        "Flight/FlightReport/FailureStatus7",
        "Came in a little hot!",
    ),
    (
        "Flight/FlightReport/FailureStatus8",
        "That was kind of ugly.",
    ),
    ("Flight/FlightReport/FailureStatus9", "What did we learn?"),
    (
        "Flight/FlightReport/FailureStatus10",
        "I think that fizzled.",
    ),
    (
        "Flight/FlightReport/FailureStatus11",
        "You have this next time.",
    ),
    (
        "Flight/FlightReport/FailureStatus12",
        "Back to the drawing board.",
    ),
];

/// How the flight stands in the report: KSP2's in-flight status (white), a success (green) or a failure (red).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlightOutcome {
    InFlight,
    Recovered,
    Lost,
}

/// A log time as KSP2 prints it (`FlightReportLogItem`: the universal time's hours of the day, minutes and
/// seconds, `[hh:mm:ss]`).
pub fn fmt_log_time(ut: f64) -> String {
    let t = ut.max(0.0) as u64;
    format!("[{:02}:{:02}:{:02}]", t / 3600 % 24, t / 60 % 60, t % 60)
}

/// The report's records (`Flight/FlightReport/Records/*`), refreshed while it is open.
pub fn flight_records_html(r: &FlightRecords, ut: f64) -> String {
    let row = |k: &str, v: String| format!("<tr><td>{k}</td><td>{v}</td></tr>");
    let mut rows = String::new();
    rows.push_str(&row(
        "Mission Time:",
        if r.launch_ut > 0.0 {
            fmt_met(ut - r.launch_ut)
        } else {
            fmt_met(0.0)
        },
    ));
    rows.push_str(&row("Highest Altitude:", fmt_dist(r.max_altitude_m)));
    rows.push_str(&row(
        "Highest Speed Over Land:",
        format!("{:.1} m/s", r.max_speed_over_land_mps),
    ));
    rows.push_str(&row(
        "Highest Speed Overall:",
        format!("{:.1} m/s", r.max_speed_mps),
    ));
    rows.push_str(&row(
        "Ground Distance Covered:",
        fmt_dist(r.ground_distance_m),
    ));
    rows.push_str(&row("Total Distance Traveled:", fmt_dist(r.distance_m)));
    rows.push_str(&row(
        "Highest G-Force Experienced:",
        format!("{:.2} g", r.max_g),
    ));
    rows
}

/// The report's log, oldest first.
pub fn flight_log_html(r: &FlightRecords) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;");
    r.log
        .iter()
        .map(|e| {
            format!(
                "<li class=\"{}\"><span>{}</span> {}</li>",
                if e.good { "good" } else { "bad" },
                fmt_log_time(e.ut),
                esc(&e.text)
            )
        })
        .collect()
}

/// The flight report window (KSP2's `FlightReportUIManager`): the status (`status`, coloured by `outcome`),
/// the crew, the log, the records and the science recovered. After a loss (`lost`) it offers what
/// `OnActiveVesselDestroyed` enables: Revert to Launch and Revert to VAB (off, with the reason, when `lost`
/// holds one), the Tracking Station and the KSC.
pub fn flight_report_html(
    r: &FlightRecords,
    outcome: FlightOutcome,
    status: &str,
    ut: f64,
    science: Option<f64>,
    lost: Option<Option<&str>>,
) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;");
    let class = match outcome {
        FlightOutcome::InFlight => "",
        FlightOutcome::Recovered => " good",
        FlightOutcome::Lost => " bad",
    };
    let crew = if r.crew.is_empty() {
        String::new()
    } else {
        format!(
            "<div class=\"fr-crew\">{}</div>",
            r.crew
                .iter()
                .map(|c| format!("<span>{}</span>", esc(c)))
                .collect::<String>()
        )
    };
    let science = science
        .map(|s| {
            format!("<table class=\"fr-science\"><tr><td>Science</td><td>{s:.0}</td></tr></table>")
        })
        .unwrap_or_default();
    let mut buttons = String::new();
    if let Some(revert_off) = lost {
        let off = revert_off
            .map(|why| format!(" disabled title=\"{}\"", esc(why).replace('"', "&quot;")))
            .unwrap_or_default();
        buttons.push_str(&format!(
            "<div class=\"fr-actions\"><button id=\"fr-revert-launch\" data-ose=\"fr-revert-launch\" data-save-action=\"RevertToLaunch\"{off}>Revert to Launch</button><button id=\"fr-revert-vab\" data-ose=\"fr-revert-vab\" data-save-action=\"RevertToEditor\"{off}>Revert to VAB</button><button id=\"fr-tracking\" data-ose=\"fr-tracking\">Tracking Station</button><button id=\"fr-ksc\" data-ose=\"fr-ksc\">KSC</button></div>"
        ));
    }
    format!(
        "<h3>Flight Report</h3><div class=\"fr-name\">{name}</div><div class=\"fr-ended{class}\" id=\"fr-status\">{status}</div>{crew}<ul class=\"fr-log\" id=\"fr-log\">{log}</ul><table id=\"fr-records\">{records}</table>{science}{buttons}<button id=\"fr-close\" data-ose=\"fr-close\">Continue</button>",
        name = esc(&r.name),
        status = esc(status),
        log = flight_log_html(r),
        records = flight_records_html(r, ut),
    )
}

/// What the flight events watch, as last seen: vessel, CommNet link, control, reference body, situation, and
/// whether the charge was low.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FlightWatch {
    pub vessel: u64,
    pub comm: bool,
    pub control: bool,
    pub body: u16,
    pub situation: Option<ose_net::FlightSituation>,
    /// It holds electric charge and every unit is spent (`VesselOutOfElectricityMessage`).
    pub charge_out: bool,
    /// The burning stage's propellant is gone; the whole vessel's is gone.
    pub stage_dry: bool,
    pub vessel_dry: bool,
    /// A heat shield has burnt its ablator away.
    pub ablator_out: bool,
    /// Landed or splashed down on Kerbin: it can be recovered.
    pub recoverable: bool,
    /// A resource transfer is running.
    pub transferring: bool,
}

/// Propellant left in a list of (resource, amount, capacity): `None` when it carries none at all.
pub fn propellant_left(list: &[(String, f64, f64)]) -> Option<f64> {
    let props: Vec<&(String, f64, f64)> = list
        .iter()
        .filter(|r| r.2 > 0.0)
        .filter(|r| {
            !matches!(
                r.0.as_str(),
                "ElectricCharge" | "Ablator" | "MonoPropellant"
            )
        })
        .collect();
    (!props.is_empty()).then(|| props.iter().map(|r| r.1).sum())
}

/// The original's `NotificationEvents` the client can tell from two readouts of the same vessel: lost
/// signal, lost control, out of charge, a new sphere of influence, reaching orbit, landing, splashing down
/// and crashing, in KSP2's words (an alert's title, then its line). Returns (text, tier) for each.
pub fn flight_events(
    before: &FlightWatch,
    now: &FlightWatch,
    vessel_name: &str,
    body_name: &str,
) -> Vec<(String, &'static str)> {
    use ose_net::FlightSituation as S;
    let mut out = Vec::new();
    if before.vessel != now.vessel {
        return out;
    }
    // `VesselLeftCommunicationRangeMessage`; KSP2 says nothing when the signal comes back
    if before.comm && !now.comm {
        out.push((
            "CommNet Issue: Your vessel is out of communication range".to_string(),
            "alert",
        ));
    }
    // `VesselLostControlMessage` with its `CommandControlState` description
    if before.control && !now.control {
        let why = if !now.comm {
            "No CommNet Connection"
        } else if now.charge_out {
            "Unpowered"
        } else {
            "Not Enough Crew"
        };
        out.push((
            format!("Vessel Lost Control! Vessel {vessel_name}, lost control due to {why}."),
            "alert",
        ));
    }
    if !before.charge_out && now.charge_out {
        out.push((
            format!("Electric Depleted: Vessel {vessel_name}, is out of EC."),
            "alert",
        ));
    }
    if before.body != now.body {
        out.push((
            format!("Entered {body_name}'s sphere of influence"),
            "passive",
        ));
    }
    // The original's fuel, ablator, recovery and transfer notifications.
    if !before.vessel_dry && now.vessel_dry {
        out.push(("Completely out of fuel".to_string(), "alert"));
    } else if !before.stage_dry && now.stage_dry && !now.vessel_dry {
        out.push((
            "Stage partially out of fuel: stage to go on".to_string(),
            "alert",
        ));
    }
    if !before.ablator_out && now.ablator_out {
        out.push((
            format!("Ablator Depleted! Vessel {vessel_name} will be damaged!"),
            "alert",
        ));
    }
    if !before.recoverable && now.recoverable {
        out.push((
            "Vessel Recoverable! Active vessel is recoverable!".to_string(),
            "alert",
        ));
    }
    if before.transferring && !now.transferring {
        out.push(("Transfer Completed".to_string(), "passive"));
    }
    if before.situation != now.situation {
        match now.situation {
            Some(S::Orbit) => out.push((format!("Stable orbit around {body_name}"), "triumph")),
            Some(S::Landed)
                if before.situation == Some(S::Flying)
                    || before.situation == Some(S::SubOrbital) =>
            {
                out.push((format!("Landed on {body_name}"), "triumph"))
            }
            Some(S::Crashed) => out.push(("The vessel crashed".to_string(), "alert")),
            Some(S::Escaping) => out.push((format!("Escaping {body_name}"), "passive")),
            _ => {}
        }
    }
    out
}

/// Notification toasts (`NotificationManager`): short messages stacked at the top right that fade after a few
/// seconds. Flight messages still land in `#fh-note` (the tests read it); `watch` turns each new one into a toast.
#[derive(Default)]
pub struct Toasts {
    seen: std::collections::HashMap<String, String>,
}

impl Toasts {
    /// Toast the text of element `id` when it changes to something new and non-empty.
    pub fn watch(&mut self, doc: &Document, id: &str, tier: &str) {
        let text = doc
            .get_element_by_id(id)
            .and_then(|e| e.text_content())
            .unwrap_or_default();
        let last = self.seen.entry(id.to_string()).or_default();
        if *last != text {
            *last = text.clone();
            if !text.trim().is_empty() {
                push(doc, &text, tier);
            }
        }
    }
}

/// Show one toast; `tier` is a class: `alert`, `passive` or `triumph`, as the original's tiers.
pub fn push(doc: &Document, text: &str, tier: &str) {
    let Some(stack) = doc.get_element_by_id("toasts") else {
        return;
    };
    let Ok(el) = doc.create_element("div") else {
        return;
    };
    el.set_class_name(&format!("toast {tier}"));
    el.set_attribute("data-ose", "toast").ok();
    el.set_text_content(Some(text));
    stack.append_child(&el).ok();
    // At most four at once; the oldest goes first.
    while stack.child_element_count() > 4 {
        if let Some(first) = stack.first_element_child() {
            first.remove();
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let gone = el.clone();
        let cb = wasm_bindgen::closure::Closure::once_into_js(move || gone.remove());
        if let Some(w) = web_sys::window() {
            w.set_timeout_with_callback_and_timeout_and_arguments_0(cb.unchecked_ref(), 6000)
                .ok();
        }
    }
}

/// Take down a toast still showing `text` (a hint that no longer applies).
pub fn dismiss(doc: &Document, text: &str) {
    let Some(stack) = doc.get_element_by_id("toasts") else {
        return;
    };
    let mut el = stack.first_element_child();
    while let Some(e) = el {
        el = e.next_element_sibling();
        if e.text_content().as_deref() == Some(text) {
            e.remove();
        }
    }
}

/// The crew portraits (`KerbalPortraits`, bottom right in flight): each Kerbal aboard with a name plate and
/// an EVA button that sends that Kerbal out.
/// `face` draws a Kerbal's portrait by name (from the roster); without one the generic Kerbal icon shows.
pub fn crew_html(
    crew: &[(u16, String)],
    can_eva: bool,
    blocked: &[u16],
    face: &dyn Fn(&str) -> Option<String>,
) -> String {
    let mut html = String::new();
    for (seat, name) in crew {
        let n = crate::esc(name);
        let eva = if !can_eva {
            String::new()
        } else if blocked.contains(seat) {
            // KSP2 `IVAPortraitEVAObstacleDetector`: the portrait's EVA button is disabled, its tooltip says why
            format!(
                "<button data-ose=\"crew-eva\" data-eva=\"{n}\" disabled title=\"{EVA_OBSTACLE}\">EVA</button>"
            )
        } else {
            format!(
                "<button data-ose=\"crew-eva\" data-eva=\"{n}\" title=\"{n} climbs out\">EVA</button>"
            )
        };
        html.push_str(&format!(
            "<div class=\"fh-kerbal\" data-ose=\"crew-portrait\"><div class=\"pic\">{pic}{eva}</div><div class=\"plate\" title=\"{n}\">{n}</div></div>",
            pic = face(name).unwrap_or_else(|| {
                "<i style=\"--ico:url(assets/ui/hud/WB-ICO-Kerbal.png)\"></i>".into()
            })
        ));
    }
    html
}

/// KSP2's `#autoLOC_6100027`, the disabled EVA button's tooltip (`ose_sim::crew::EVA_OBSTACLE_MESSAGE`).
pub const EVA_OBSTACLE: &str = "EVA is disabled due to an obstacle.";

/// The parts manager list (`PartsManager`): the vessel's parts grouped by name with their count; a row opens
/// the window of its first part.
pub fn parts_html(groups: &[(String, Vec<usize>)]) -> String {
    let mut html = String::new();
    for (title, parts) in groups {
        let Some(first) = parts.first() else { continue };
        let n = if parts.len() > 1 {
            format!("\u{d7}{}", parts.len())
        } else {
            String::new()
        };
        html.push_str(&format!(
            "<li data-ose=\"parts-row\" data-part=\"{first}\"><span>{}</span><span class=\"n\">{n}</span></li>",
            crate::esc(title)
        ));
    }
    html
}

/// The short name the original's staging box gives a resource (`CH4`, `Ox`, `SF`...).
pub fn resource_short(id: &str) -> &str {
    match id {
        "Methane" => "CH4",
        "Oxidizer" => "Ox",
        "LiquidFuel" => "LF",
        "SolidFuel" => "SF",
        "Hydrogen" => "H2",
        "XenonGas" | "Xenon" => "Xe",
        "MonoPropellant" => "MP",
        "ElectricCharge" => "EC",
        "Ablator" => "AB",
        "IntakeAir" => "Air",
        other => other,
    }
}

/// The burning stage's propellants for the staging box: one row each with a bar and the units left.
pub fn stage_resources_html(list: &[(String, f64, f64)]) -> String {
    let mut html = String::new();
    for (id, amount, cap) in list
        .iter()
        .filter(|r| r.2 > 0.0 && !matches!(r.0.as_str(), "ElectricCharge" | "Ablator"))
    {
        html.push_str(&format!(
            "<div class=\"sr-row\" title=\"{name}\"><span>{short}</span><div class=\"sr-bar\"><i style=\"width:{pct:.0}%\"></i></div><b>{amount}/{cap}</b></div>",
            name = crate::esc(&resource_name(id)),
            short = crate::esc(resource_short(id)),
            pct = (amount / cap).clamp(0.0, 1.0) * 100.0,
            amount = units(*amount),
            cap = units(*cap),
        ));
    }
    html
}

/// Readable name of a resource id (`MonoPropellant` -> `Mono Propellant`), in the player's language: the
/// game's `Resource/DisplayName/*` keys some names by id and others spaced.
pub fn resource_name(id: &str) -> String {
    let mut out = String::new();
    for (i, c) in id.chars().enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            out.push(' ');
        }
        out.push(c);
    }
    let by_id = crate::i18n::t(&format!("Resource/DisplayName/{id}"), &out);
    if by_id != out {
        return by_id;
    }
    crate::i18n::t(&format!("Resource/DisplayName/{out}"), &out)
}

/// Resource units with the precision small tanks need.
fn units(x: f64) -> String {
    if x < 10.0 {
        format!("{x:.2}")
    } else if x < 1000.0 {
        format!("{x:.1}")
    } else {
        format!("{x:.0}")
    }
}

/// The resource manager (`ResourceManager`): the burning stage's and the whole vessel's resources, each with
/// amount, capacity and a bar (orange under a tenth).
pub fn resources_html(stage: &[(String, f64, f64)], vessel: &[(String, f64, f64)]) -> String {
    let rows = |list: &[(String, f64, f64)]| {
        let mut html = String::new();
        for (id, amount, cap) in list.iter().filter(|r| r.2 > 0.0) {
            let frac = (amount / cap).clamp(0.0, 1.0);
            html.push_str(&format!(
                "<div class=\"rs-row{low}\" data-ose=\"res-row\" data-res=\"{id}\"><span>{name}</span><span>{amount} / {cap}</span><div class=\"rs-bar\"><i style=\"width:{pct:.1}%\"></i></div></div>",
                low = if frac < 0.1 { " low" } else { "" },
                id = crate::esc(id),
                name = crate::esc(&resource_name(id)),
                amount = units(*amount),
                cap = units(*cap),
                pct = frac * 100.0,
            ));
        }
        html
    };
    let (s, v) = (rows(stage), rows(vessel));
    let mut html = String::new();
    if !s.is_empty() {
        html.push_str(&format!(
            "<div class=\"rs-head\">{}</div>",
            crate::esc(&crate::i18n::t("VAB/DeltaVTool/Stage", "STAGE"))
        ));
        html.push_str(&s);
    }
    html.push_str(&format!(
        "<div class=\"rs-head\">{}</div>",
        crate::esc(&crate::i18n::t("Menu/TrackingStation/Vessel", "VESSEL"))
    ));
    if v.is_empty() {
        html.push_str("<div class=\"rs-row\"><span>nothing aboard</span></div>");
    } else {
        html.push_str(&v);
    }
    html
}

/// A tank for the resource manager's transfers: part index, part title, resource, stored, capacity.
pub type Tank = (u16, String, String, f64, f64);

/// The resource manager's transfer section (the original's tank-to-tank transfer): for each resource held
/// by two tanks or more, every tank with Out and In toggles, and Transfer once both sides are picked;
/// `pick` is (resource, out, in); `running` the transfer under way.
/// The Resource Manager's picks for one resource: (resource, giving parts, taking parts); a part in both is
/// balanced. One per resource, so methane and oxidizer can be set up and moved together.
pub type XferPick = (String, Vec<u16>, Vec<u16>);

/// Whether a pick moves anything: tanks on both sides, or two to balance (the original's
/// `IsResourceValidForFlowRequest`).
pub fn xfer_pick_valid(p: &XferPick) -> bool {
    let balancing = p.1.iter().filter(|k| p.2.contains(k)).count();
    (p.1.len() > balancing && p.2.len() > balancing) || balancing > 1
}

pub fn transfers_html(
    tanks: &[Tank],
    picks: &[XferPick],
    running: Option<&(String, Vec<u16>, Vec<u16>)>,
) -> String {
    let mut html = format!(
        "<div class=\"rs-head\">{}</div>",
        crate::esc(&crate::i18n::t(
            "Flight/ResourceManager/Transfer",
            "TRANSFER"
        ))
    );
    if let Some((res, from, to)) = running {
        let bal = from.iter().filter(|p| to.contains(p)).count();
        let (from_n, to_n) = (from.len() - bal, to.len() - bal);
        let what = match (from_n > 0 && to_n > 0, bal > 1) {
            (true, true) => format!(
                "from {from_n} to {to_n} tank{}, balancing {bal}",
                if to_n == 1 { "" } else { "s" }
            ),
            (false, true) => format!("balancing {bal} tanks"),
            _ => format!(
                "from {from_n} to {to_n} tank{}",
                if to_n == 1 { "" } else { "s" }
            ),
        };
        html.push_str(&format!(
            "<div class=\"rs-xfer-run\">Moving {} {}<button data-xfer-stop=\"1\" data-ose=\"xfer-stop\">{}</button></div>",
            crate::esc(&resource_name(res)),
            what,
            crate::esc(&crate::i18n::t("Flight/ResourceManager/Stop", "Stop"))
        ));
    }
    let mut resources: Vec<&str> = Vec::new();
    for t in tanks {
        if !resources.contains(&t.2.as_str()) {
            resources.push(&t.2);
        }
    }
    let mut any = false;
    for res in resources {
        let list: Vec<&Tank> = tanks.iter().filter(|t| t.2 == res && t.4 > 0.0).collect();
        if list.len() < 2 {
            continue;
        }
        any = true;
        let none: XferPick = Default::default();
        let pick = picks.iter().find(|p| p.0 == res).unwrap_or(&none);
        let picked = pick.0 == res;
        html.push_str(&format!(
            "<div class=\"rs-xfer-res\">{}</div>",
            crate::esc(&resource_name(res))
        ));
        for (part, title, _, stored, cap) in list {
            // a part in both lists is balanced with the others in both (the original's Balance state)
            let bal = picked && pick.1.contains(part) && pick.2.contains(part);
            let out = picked && pick.1.contains(part) && !bal;
            let into = picked && pick.2.contains(part) && !bal;
            html.push_str(&format!(
                "<div class=\"rs-row rs-tank\"><span>{title}</span><span>{s} / {c}</span>\
                 <span class=\"rs-xfer-btns\"><button class=\"{o}\" data-xfer-out=\"{part}\" data-xfer-res=\"{r}\">{out_t}</button>\
                 <button class=\"{i}\" data-xfer-in=\"{part}\" data-xfer-res=\"{r}\">{in_t}</button><button class=\"{b}\" data-xfer-bal=\"{part}\" data-xfer-res=\"{r}\">{bal_t}</button></span>\
                 <div class=\"rs-bar\"><i style=\"width:{pct:.1}%\"></i></div></div>",
                title = crate::esc(title),
                out_t = crate::esc(&crate::i18n::t("Flight/ResourceManager/Out", "Out")),
                in_t = crate::esc(&crate::i18n::t("Flight/ResourceManager/In", "In")),
                bal_t = crate::esc(&crate::i18n::t("Flight/ResourceManager/Balance", "Balance")),
                b = if bal { "on" } else { "" },
                s = units(*stored),
                c = units(*cap),
                o = if out { "on" } else { "" },
                i = if into { "on" } else { "" },
                r = crate::esc(res),
                pct = (stored / cap).clamp(0.0, 1.0) * 100.0,
            ));
        }
    }
    // one Transfer for every resource set up, as the original's Start moves them all at once
    if picks.iter().any(xfer_pick_valid) {
        html.push_str(
            "<button class=\"rs-xfer-go\" data-xfer-go=\"all\" data-ose=\"xfer-go\">Transfer</button>",
        );
    }
    if !any {
        html.push_str("<div class=\"rs-row\"><span>no two tanks share a resource</span></div>");
    }
    html
}

/// The Kerbal Manager (`KerbalManager`): each crewed part with its seats and who sits there; click a Kerbal,
/// then Move here on a part with room. `parts` is (part index, title, seats, crew).
pub fn kerbal_manager_html(
    parts: &[(u16, String, u32, Vec<String>)],
    selected: Option<&str>,
    portraits: bool,
) -> String {
    let mut html = String::new();
    for (idx, title, seats, crew) in parts {
        html.push_str(&format!(
            "<div class=\"km-part\"><div class=\"km-title\"><span>{}</span><span>{}/{}</span></div><div class=\"km-crew\">",
            crate::esc(title),
            crew.len(),
            seats
        ));
        for k in crew {
            html.push_str(&format!(
                "<button class=\"km-kerbal{on}\" data-km-kerbal=\"{n}\" data-ose=\"km-kerbal\">{n}</button>",
                on = if selected == Some(k.as_str()) { " on" } else { "" },
                n = crate::esc(k),
            ));
        }
        for _ in crew.len()..*seats as usize {
            html.push_str("<span class=\"km-seat\">empty seat</span>");
        }
        html.push_str("</div>");
        if let Some(sel) = selected {
            if !crew.iter().any(|k| k == sel) && (crew.len() as u32) < *seats {
                html.push_str(&format!(
                    "<button class=\"km-move\" data-km-move=\"{idx}\" data-ose=\"km-move\">Move {} here</button>",
                    crate::esc(sel)
                ));
            }
        }
        html.push_str("</div>");
    }
    if parts.is_empty() {
        html.push_str("<div class=\"km-title\"><span>no crewed parts</span></div>");
    }
    html.push_str(&format!(
        "<label class=\"km-portraits\"><input type=\"checkbox\" data-km-portraits=\"1\"{} /> Show crew portraits</label>",
        if portraits { " checked" } else { "" }
    ));
    html
}

/// The action groups app (`ActionGroupManager`): lights, RCS and abort, then groups 1-10, each lit while on;
/// a click toggles it as its key does.
pub fn action_groups_html(lights: bool, rcs: bool, abort: bool, custom: &[bool; 10]) -> String {
    let on = |b: bool| if b { " on" } else { "" };
    let mut html = format!(
        "<div class=\"fh-ag-grid\"><button class=\"wide{}\" data-ag=\"lights\" title=\"U\">Lights</button><button class=\"wide{}\" data-ag=\"rcs\" title=\"R\">RCS</button><button class=\"wide{}\" data-ag=\"abort\" title=\"Backspace\">Abort</button>",
        on(lights),
        on(rcs),
        on(abort)
    );
    for (k, g) in custom.iter().enumerate() {
        let n = k + 1;
        html.push_str(&format!(
            "<button class=\"{}\" data-ag=\"{n}\" data-ose=\"ag-{n}\" title=\"key {}\">{n}</button>",
            on(*g).trim(),
            n % 10
        ));
    }
    html.push_str("</div>");
    html
}

/// A report's place as words: `Kerbin_HighOrbit` -> `Kerbin, High Orbit`, `Kerbin_Landed_KerbinKSC` ->
/// `Kerbin, Landed, KSC` (a region drops its body's name).
pub fn report_place(location: &str) -> String {
    let words = |s: &str| {
        let mut out = String::new();
        for (i, c) in s.chars().enumerate() {
            if i > 0 && c.is_ascii_uppercase() && !out.ends_with(' ') {
                let prev_upper = out.chars().last().is_some_and(|p| p.is_ascii_uppercase());
                if !prev_upper {
                    out.push(' ');
                }
            }
            out.push(c);
        }
        out
    };
    let mut parts = location.split('_');
    let body = parts.next().unwrap_or_default();
    let mut out = vec![body.to_string()];
    for p in parts {
        let p = p.strip_prefix(body).filter(|r| !r.is_empty()).unwrap_or(p);
        out.push(words(p));
    }
    out.join(", ")
}

/// The Research Inventory app (`ReportInventory`): the reports the vessel carries, each with the experiment,
/// data or sample, where it was taken, its worth and the original's flavour text, and Transmit All.
pub fn inventory_html(
    reports: &[ose_net::ReportInfo],
    loc: &std::collections::HashMap<String, String>,
    name: &dyn Fn(&str) -> String,
    linked: bool,
) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;");
    if reports.is_empty() {
        return "<div class=\"inv-empty\">No reports aboard. Run experiments (the science button on the action bar) to collect some.</div>".into();
    }
    let mut html = String::new();
    for r in reports {
        let exp = r.experiment.trim_start_matches("Experiment_");
        let flavor = loc
            .get(&format!(
                "Science/Experiments/{exp}/{}/Flavor/{}",
                if r.sample { "Sample" } else { "Data" },
                r.location
            ))
            .or_else(|| {
                loc.get(&format!(
                    "Science/Experiments/{exp}/{}/Flavor/Default",
                    if r.sample { "Sample" } else { "Data" }
                ))
            })
            .map(|t| crate::ftue::rich_text(t))
            .unwrap_or_default();
        html.push_str(&format!(
            "<div class=\"inv-report\" data-ose=\"inv-report\"><div class=\"inv-head\"><b>{}</b><span>{} \u{b7} {:.0} science</span></div><div class=\"inv-place\">{}</div><div class=\"inv-flavor\">{flavor}</div></div>",
            esc(&name(&r.experiment)),
            if r.sample { "Sample" } else { "Data" },
            r.value,
            esc(&report_place(&r.location)),
        ));
    }
    html.push_str(&format!(
        "<button id=\"inv-transmit\" data-ose=\"inv-transmit\"{}>{}</button>",
        if linked {
            ""
        } else {
            " disabled title=\"no link to the KSC\""
        },
        if linked {
            "Transmit all"
        } else {
            "No connection"
        }
    ));
    html
}

/// The science archive (R&D, the original's completed research reports): reports submitted so far, by body,
/// with where each was taken and what it was worth.
pub fn archive_html(reports: &[ose_net::ReportInfo], name: &dyn Fn(&str) -> String) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;");
    if reports.is_empty() {
        return "<h3>Science archive</h3><p>No research reports submitted yet. Run experiments in flight, then transmit them or recover the vessel.</p>".into();
    }
    let mut bodies: Vec<&str> = reports
        .iter()
        .map(|r| r.location.split('_').next().unwrap_or(""))
        .collect();
    bodies.sort();
    bodies.dedup();
    let total: f64 = reports.iter().map(|r| r.value).sum();
    let mut html = format!(
        "<h3>Science archive</h3><p class=\"ar-sum\">{} report{} \u{b7} {:.0} science</p>",
        reports.len(),
        if reports.len() == 1 { "" } else { "s" },
        total
    );
    for b in bodies {
        html.push_str(&format!(
            "<div class=\"rd-sub\">{}</div><ul class=\"ar-list\">",
            esc(b)
        ));
        for r in reports
            .iter()
            .filter(|r| r.location.split('_').next() == Some(b))
        {
            html.push_str(&format!(
                "<li data-ose=\"archive-report\"><b>{}</b> <span>{} \u{b7} {}</span><em>{:.0}</em></li>",
                esc(&name(&r.experiment)),
                if r.sample { "Sample" } else { "Data" },
                esc(&report_place(&r.location)),
                r.value
            ));
        }
        html.push_str("</ul>");
    }
    html
}

/// A player's colour: their agency's primary colour, or a steady one picked from their id.
pub fn player_rgb(m: &ose_net::CampaignMember) -> [u8; 3] {
    if let Some(a) = &m.agency {
        return a.primary_rgb;
    }
    const PALETTE: [[u8; 3]; 8] = [
        [0x4a, 0xa8, 0xff],
        [0xff, 0x9a, 0x4a],
        [0xc0, 0x8a, 0xff],
        [0xff, 0xd8, 0x4a],
        [0x4a, 0xe0, 0xd0],
        [0xff, 0x6a, 0x9a],
        [0xa8, 0xe0, 0x4a],
        [0xe0, 0xe0, 0xe0],
    ];
    PALETTE[(m.player_id as usize) % PALETTE.len()]
}

/// The players window (multiplayer; the original has none): everyone in the campaign with their colour,
/// whether they are online and what they fly, and the vessels they own; you first, then who is online.
/// How far apart two players are in time, as the players window shows it: `2d 3h ahead`, `5m 10s behind`.
pub fn time_apart(ahead_s: f64) -> String {
    let t = ahead_s.abs().round() as u64;
    let (d, h, m, s) = (t / 21_600, t % 21_600 / 3600, t % 3600 / 60, t % 60);
    let span = if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    };
    format!("{span} {}", if ahead_s > 0.0 { "ahead" } else { "behind" })
}

/// `time`: where a player is in time against this one (`ServerMessage::PlayerTimes`: seconds ahead, their
/// warp), for players in another time; a player ahead gets a Sync button (`data-ose-sync`).
pub fn players_html(
    members: &[ose_net::CampaignMember],
    me: Option<u64>,
    vessels: &dyn Fn(u64) -> Vec<String>,
    vessel_name: &dyn Fn(u64) -> Option<String>,
    time: &dyn Fn(u64) -> Option<(f64, u32)>,
    syncing_to: Option<u64>,
) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;");
    let mut list: Vec<&ose_net::CampaignMember> = members.iter().collect();
    list.sort_by_key(|m| {
        (
            Some(m.player_id) != me,
            !m.online,
            m.display_name.to_lowercase(),
        )
    });
    let mut html = String::new();
    for m in list {
        let [r, g, b] = player_rgb(m);
        let owned = vessels(m.player_id);
        // players in another time: how far apart, and a way to catch up with one ahead
        let when = match time(m.player_id).filter(|_| m.online && Some(m.player_id) != me) {
            _ if syncing_to == Some(m.player_id) => {
                " <span class=\"pl-time\" data-ose=\"player-time\">catching up\u{2026}</span>"
                    .to_string()
            }
            Some((ahead, warp)) if ahead.abs() >= 1.0 => format!(
                " <span class=\"pl-time\" data-ose=\"player-time\">{}{}</span>{}",
                time_apart(ahead),
                if warp > 1 {
                    format!(" \u{b7} {warp}x")
                } else {
                    String::new()
                },
                if ahead > 0.0 {
                    format!(
                        "<button class=\"pl-sync\" data-ose-sync=\"{}\" title=\"Catch up with their time\">Sync</button>",
                        m.player_id
                    )
                } else {
                    String::new()
                }
            ),
            _ => String::new(),
        };
        html.push_str(&format!(
            "<div class=\"pl-row{off}\" data-ose=\"player-row\"><i class=\"pl-dot\" style=\"background:#{r:02x}{g:02x}{b:02x}\"></i><b>{}</b>{}<span class=\"pl-state\">{}</span>{when}<div class=\"pl-vessels\">{}</div></div>",
            esc(&m.display_name),
            if Some(m.player_id) == me { " <span class=\"pl-you\">you</span>" } else { "" },
            match (m.online, m.flying.and_then(vessel_name)) {
                (true, Some(v)) => format!("online \u{b7} flying {}", esc(&v)),
                (true, None) => "online".to_string(),
                (false, _) => "offline".to_string(),
            },
            if owned.is_empty() {
                "no vessels".to_string()
            } else {
                owned.iter().map(|n| esc(n)).collect::<Vec<_>>().join(" \u{b7} ")
            },
            off = if m.online { "" } else { " offline" },
        ));
    }
    html
}

#[cfg(test)]
mod tests {
    #[test]
    fn science_alerts_read_as_ksp2s() {
        assert_eq!(
            transmission_failed_text("no CommNet connection to the KSC"),
            "Transmission Failed: Research Report: Transmission Failed, Out of Range"
        );
        assert!(transmission_failed_text("out of electric charge")
            .ends_with("Out of Electrical Charge!"));
        assert_eq!(
            transmission_failed_text("no working antenna"),
            "Transmission Failed: no working antenna"
        );
        assert_eq!(
            report_submitted_text(12.0),
            "Research Report Submitted: Your Research Report has earned you 12 Science Points"
        );
        assert!(
            report_submitted_text(7.25).contains(" 7.2 ")
                || report_submitted_text(7.25).contains(" 7.3 ")
        );
    }

    #[test]
    fn the_control_tooltip_names_ksp2s_control_states() {
        assert!(control_tooltip(true, false).starts_with("Full Control"));
        assert!(control_tooltip(false, false).starts_with("No CommNet"));
        assert!(control_tooltip(false, true).starts_with("No Control"));
    }

    #[test]
    fn an_orbit_below_the_highest_terrain_is_a_crash_course() {
        let mun = ose_net::BodyInfo {
            id: "Mun".into(),
            parent: Some(1),
            radius_m: 200_000.0,
            mu: 6.5e10,
            soi_radius_m: None,
            is_star: false,
            has_atmosphere: false,
            atmosphere_depth_m: 0.0,
            orbit: None,
            max_terrain_height_m: 7_000.0,
        };
        let orbit = |a: f64, e: f64| ose_net::OrbitElements {
            semi_major_axis_m: a,
            eccentricity: e,
            inclination_deg: 0.0,
            longitude_of_ascending_node_deg: 0.0,
            argument_of_periapsis_deg: 0.0,
            mean_anomaly_at_epoch_rad: 0.0,
            epoch_s: 0.0,
        };
        assert!(
            !on_crash_course(&orbit(210_000.0, 0.0), &mun),
            "10 km clears the peaks"
        );
        // periapsis 5 km up: under the 7 km peaks
        assert!(on_crash_course(
            &orbit(215_000.0, 10_000.0 / 215_000.0),
            &mun
        ));
        // a hyperbolic flyby (negative a) through the ground
        assert!(on_crash_course(&orbit(-100_000.0, 3.05), &mun));
        assert!(!on_crash_course(&orbit(-100_000.0, 4.0), &mun));
    }

    #[test]
    fn lost_parts_read_as_in_the_ksp2_travel_log() {
        use ose_net::PartLossKind::*;
        assert_eq!(part_loss_text(Crashed, "LV-T45", ""), "Part LV-T45 crashed");
        assert_eq!(
            part_loss_text(Overheated, "Mk1 Pod", ""),
            "Part Mk1 Pod exploded due to overheating"
        );
        assert_eq!(
            part_loss_text(JointBroken, "FL-T400", "Mk1 Pod"),
            "Structural failure on linkage between FL-T400 and Mk1 Pod"
        );
        let mut r = FlightRecords::new(1, "hop", 0.0);
        r.part_lost(5.0, part_loss_text(Crashed, "Leg", ""));
        r.part_lost(5.0, part_loss_text(Crashed, "Leg", ""));
        assert_eq!(r.log.len(), 2, "each leg that breaks is logged");
        assert!(!r.log[0].good);
    }

    use super::*;

    #[test]
    fn players_in_another_time_show_how_far_and_one_ahead_can_be_synced_to() {
        let member = |id: u64, name: &str| ose_net::CampaignMember {
            player_id: id,
            display_name: name.into(),
            joined_tick: ose_data::Tick(0),
            agency: None,
            online: true,
            flying: None,
        };
        let members = vec![member(1, "me"), member(2, "ahead"), member(3, "behind")];
        let time = |p: u64| match p {
            2 => Some((2.0 * 21_600.0 + 3.0 * 3600.0, 100)),
            3 => Some((-70.0, 1)),
            _ => None,
        };
        let html = players_html(&members, Some(1), &|_| vec![], &|_| None, &time, None);
        assert!(html.contains("2d 3h ahead \u{b7} 100x"), "{html}");
        assert!(html.contains("1m 10s behind"), "{html}");
        assert!(html.contains("data-ose-sync=\"2\""), "{html}");
        assert!(
            !html.contains("data-ose-sync=\"3\""),
            "nothing goes back in time: {html}"
        );
        let html = players_html(&members, Some(1), &|_| vec![], &|_| None, &time, Some(2));
        assert!(html.contains("catching up"), "{html}");
    }

    #[test]
    fn transfer_rows_offer_balance_and_a_part_in_both_lists_shows_as_balancing() {
        let tanks: Vec<Tank> = vec![
            (1, "A".into(), "Methane".into(), 10.0, 40.0),
            (2, "B".into(), "Methane".into(), 30.0, 40.0),
        ];
        let html = transfers_html(&tanks, &[], None);
        assert!(html.contains("data-xfer-bal=\"1\""), "{html}");
        // two tanks picked to balance: the Transfer button shows, both Balance buttons are on
        let pick = vec![("Methane".to_string(), vec![1, 2], vec![1, 2])];
        let html = transfers_html(&tanks, &pick, None);
        assert!(html.contains("data-xfer-go"), "{html}");
        assert!(html.contains("class=\"on\" data-xfer-bal=\"1\""), "{html}");
        assert!(!html.contains("class=\"on\" data-xfer-out"), "{html}");
        // one alone has nothing to balance with
        let pick = vec![("Methane".to_string(), vec![1], vec![1])];
        assert!(!transfers_html(&tanks, &pick, None).contains("data-xfer-go"));
        let running = ("Methane".to_string(), vec![1, 2], vec![1, 2]);
        assert!(transfers_html(&tanks, &[], Some(&running)).contains("balancing 2 tanks"));
        // methane and oxidizer set up together: one Transfer for both
        let tanks2: Vec<Tank> = tanks
            .iter()
            .cloned()
            .chain([
                (1, "A".into(), "Oxidizer".into(), 10.0, 40.0),
                (2, "B".into(), "Oxidizer".into(), 30.0, 40.0),
            ])
            .collect();
        let picks = vec![
            ("Methane".to_string(), vec![2], vec![1]),
            ("Oxidizer".to_string(), vec![2], vec![1]),
        ];
        let html = transfers_html(&tanks2, &picks, None);
        assert_eq!(html.matches("data-xfer-go").count(), 1, "{html}");
        assert_eq!(
            html.matches("class=\"on\" data-xfer-out").count(),
            2,
            "{html}"
        );
    }

    #[test]
    fn delta_v_reads_with_thousands_commas() {
        assert_eq!(thousands(3751.4), "3,751");
        assert_eq!(thousands(980.0), "980");
        assert_eq!(thousands(1_234_567.0), "1,234,567");
        assert_eq!(thousands(-5.0), "0");
    }

    /// The bezel's scales: vertical speed on the original's log arc, throttle lit by twentieths.
    #[test]
    fn navball_bezel_scales() {
        assert_eq!(vspeed_scale(0.0), 0.0);
        assert!((vspeed_scale(999.0) - 1.0).abs() < 1e-9);
        assert!((vspeed_scale(-9.0) + 1.0 / 3.0).abs() < 1e-9);
        assert_eq!(vspeed_scale(1e6), 1.0);
        let lit = |t: f64| {
            navball_bezel_svg(t, 0.0, Some(90.0))
                .matches("#3fe05a\"/>")
                .count()
        };
        assert_eq!(lit(0.0), 1, "only the lubber mark at no throttle");
        assert_eq!(lit(0.5), 11);
        assert_eq!(lit(1.0), 21);
        assert!(navball_bezel_svg(0.0, 0.0, Some(90.0)).contains(">E<"));
        assert!(!navball_bezel_svg(0.0, 0.0, None).contains(">E<"));
    }

    fn orbit(a: f64, e: f64, m0: f64) -> OrbitElements {
        OrbitElements {
            semi_major_axis_m: a,
            eccentricity: e,
            inclination_deg: 0.0,
            longitude_of_ascending_node_deg: 0.0,
            argument_of_periapsis_deg: 0.0,
            mean_anomaly_at_epoch_rad: m0,
            epoch_s: 0.0,
        }
    }

    #[test]
    fn report_places_read_as_words() {
        assert_eq!(report_place("Kerbin_HighOrbit"), "Kerbin, High Orbit");
        assert_eq!(
            report_place("Kerbin_Landed_KerbinKSC"),
            "Kerbin, Landed, KSC"
        );
        assert_eq!(
            report_place("Mun_Landed_MunHighlands"),
            "Mun, Landed, Highlands"
        );
    }

    #[test]
    fn stage_drops_move_parts_and_open_new_stages() {
        let stages = vec![vec![1], vec![2, 3], vec![4]];
        // onto another card; a card left empty closes up
        assert_eq!(
            super::stages_moved_to(&stages, &[1], 2),
            vec![vec![2, 3], vec![4, 1]]
        );
        // between cards, or below the last for a stage that fires first
        assert_eq!(
            super::stages_inserted_at(&stages, &[3], 1),
            vec![vec![1], vec![3], vec![2], vec![4]]
        );
        assert_eq!(
            super::stages_inserted_at(&stages, &[2, 3], 3),
            vec![vec![1], vec![4], vec![2, 3]]
        );
    }

    #[test]
    fn resources_list_stage_then_vessel() {
        let r = vec![("MonoPropellant".to_string(), 5.0, 100.0)];
        let html = resources_html(&[], &r);
        assert!(html.contains("Mono Propellant"));
        assert!(html.contains("rs-row low"));
        assert!(!html.contains("STAGE"));
        assert_eq!(resource_name("ElectricCharge"), "Electric Charge");
    }

    #[test]
    fn apsides_of_an_ellipse() {
        // Kerbin: radius 600 km, mu 3.5316e12. 100 x 80 km orbit, at periapsis now.
        let (r, mu) = (600_000.0, 3.5316e12);
        let a = r + 90_000.0;
        let e = 10_000.0 / a;
        let (ap, pe) = apsides(&orbit(a, e, 0.0), r, mu, 0.0);
        let (ap_alt, ap_t) = ap.unwrap();
        assert!((ap_alt - 100_000.0).abs() < 1.0);
        assert!((pe.0 - 80_000.0).abs() < 1.0);
        let period = TAU * (a.powi(3) / mu).sqrt();
        assert!((ap_t - period / 2.0).abs() < 1e-6);
        assert!(pe.1.abs() < 1e-6 || (pe.1 - period).abs() < 1e-6);
    }

    #[test]
    fn hyperbola_has_no_apoapsis() {
        let (ap, pe) = apsides(&orbit(-1.0e6, 1.5, 0.5), 600_000.0, 3.5316e12, 0.0);
        assert!(ap.is_none());
        assert!(pe.1 < 0.0);
    }

    #[test]
    fn burn_starts_at_the_node() {
        // 100 m/s on 10 t with 50 kN: a 20 s burn, starting at the node 70 s on (KSP2's countdown)
        let t = burn_text(70.0, 100.0, 10.0, 50.0);
        assert!(
            t.contains("start burn T-1:10 \u{b7} stop T-1:30 (20 s)"),
            "{t}"
        );
        assert!(burn_text(70.0, 100.0, 10.0, 0.0).contains("node T-1:10"));
    }

    fn stage(id: u32, m0: f64, m1: f64, dv: f64, t: f64) -> ose_net::StageReadout {
        ose_net::StageReadout {
            stage_id: id,
            start_mass_t: m0,
            end_mass_t: m1,
            delta_v_vacuum_mps: dv,
            burn_time_s: t,
            thrust_kn: 0.0,
            thrust_asl_kn: 0.0,
            twr_asl: 0.0,
            thrust_now_kn: 0.0,
            twr_now: 0.0,
            delta_v_now_mps: 0.0,
        }
    }

    #[test]
    fn burn_estimate_follows_the_rocket_equation_across_stages() {
        // 10 t to 5 t over 100 s with ve 1000 m/s: dv = 1000 ln 2 = 693 m/s
        let dv = 1000.0 * 2f64.ln();
        let upper = stage(0, 10.0, 5.0, dv, 100.0);
        // half the delta-v leaves m0 / sqrt 2: (10 - 7.07) / 0.05 t/s = 58.6 s, not half the burn
        let e = burn_estimate(std::slice::from_ref(&upper), 0.0, dv / 2.0).unwrap();
        assert!((e.seconds - 58.58).abs() < 0.05, "{e:?}");
        assert_eq!(e.short_mps, 0.0);
        // the same half after another node took the first half: the rest of the burn
        let e = burn_estimate(std::slice::from_ref(&upper), dv / 2.0, dv / 2.0).unwrap();
        assert!((e.seconds - 41.42).abs() < 0.05, "{e:?}");
        // a lower stage fires first (highest id), the upper one finishes the burn
        let lower = stage(1, 20.0, 12.0, 400.0, 40.0);
        let e = burn_estimate(&[upper.clone(), lower], 0.0, 400.0 + dv).unwrap();
        assert!((e.seconds - 140.0).abs() < 1e-6, "{e:?}");
        // asking for more than both hold: what is missing
        let lower = stage(1, 20.0, 12.0, 400.0, 40.0);
        let e = burn_estimate(&[upper, lower], 100.0, 1000.0).unwrap();
        assert!(
            (e.short_mps - (100.0 + 1000.0 - 400.0 - dv)).abs() < 1e-6,
            "{e:?}"
        );
        // no engines or propellant: no estimate
        assert!(burn_estimate(&[stage(0, 1.0, 1.0, 0.0, 0.0)], 0.0, 10.0).is_none());
    }

    #[test]
    fn burn_estimate_matches_ksp2s_maneuver_nodes() {
        // reference/ksp2-maneuver (KSP2 0.2.2, run-1 craft in a 100 km orbit): its one stage reads 1718.74 m/s
        // in vacuum over 29.19 s, 4.7425 t to 2.7425 t at 215 kN. KSP2's ManeuverNodeData.BurnDuration: 50 m/s
        // in 1.0941671 s, and 20,000 m/s (far past the stage, no cap) in 263.022 s.
        let s = ose_net::StageReadout {
            thrust_kn: 215.0,
            ..stage(1, 4.7425, 2.7425, 1718.74, 29.19)
        };
        let small = burn_estimate(std::slice::from_ref(&s), 0.0, 50.0).unwrap();
        assert!((small.seconds - 1.0941671).abs() < 1e-3, "{small:?}");
        let big = burn_estimate(std::slice::from_ref(&s), 0.0, 20_000.0).unwrap();
        assert!((big.seconds / 263.022 - 1.0).abs() < 0.005, "{big:?}");
        assert!((big.short_mps - (20_000.0 - 1718.74)).abs() < 1e-6);
    }

    #[test]
    fn burn_line_warns_when_the_stages_run_dry() {
        let t = burn_line(70.0, 300.0, Some(150.0), 42.4);
        assert!(
            t.starts_with(
                "\u{394}v required 300 m/s \u{b7} start burn T-1:10 \u{b7} stop T-3:40 (2m 30s)"
            ),
            "{t}"
        );
        assert!(t.ends_with("not enough \u{394}v: 42 m/s short"), "{t}");
        assert!(!burn_line(70.0, 300.0, Some(15.0), 0.2).contains("short"));
    }

    #[test]
    fn flight_events_from_two_readouts() {
        use ose_net::FlightSituation as S;
        let a = FlightWatch {
            vessel: 1,
            comm: true,
            control: true,
            body: 1,
            situation: Some(S::SubOrbital),
            ..Default::default()
        };
        let b = FlightWatch {
            comm: false,
            situation: Some(S::Orbit),
            ..a.clone()
        };
        let ev = flight_events(&a, &b, "K1", "Kerbin");
        assert!(ev.iter().any(|(t, k)| t
            == "CommNet Issue: Your vessel is out of communication range"
            && *k == "alert"));
        // Losing control says why, as KSP2's `CommandControlState` descriptions do.
        let dark = FlightWatch {
            control: false,
            charge_out: true,
            ..a.clone()
        };
        let ev = flight_events(&a, &dark, "K1", "Kerbin");
        assert!(ev
            .iter()
            .any(|(t, _)| t == "Vessel Lost Control! Vessel K1, lost control due to Unpowered."));
        assert!(ev
            .iter()
            .any(|(t, _)| t == "Electric Depleted: Vessel K1, is out of EC."));
        let ev = flight_events(&a, &b, "K1", "Kerbin");
        assert!(ev.iter().any(|(t, _)| t == "Stable orbit around Kerbin"));
        // Fuel: the stage running dry, then the whole vessel.
        let dry = FlightWatch {
            stage_dry: true,
            ..a.clone()
        };
        assert!(flight_events(&a, &dry, "K1", "Kerbin")
            .iter()
            .any(|(t, _)| t.starts_with("Stage partially out of fuel")));
        let empty = FlightWatch {
            vessel_dry: true,
            ..dry.clone()
        };
        let ev = flight_events(&dry, &empty, "K1", "Kerbin");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].0, "Completely out of fuel");
        assert_eq!(
            propellant_left(&[("ElectricCharge".into(), 5.0, 10.0)]),
            None
        );
        assert_eq!(
            propellant_left(&[
                ("Methane".into(), 0.0, 10.0),
                ("Oxidizer".into(), 1.0, 40.0)
            ]),
            Some(1.0)
        );
        // Another vessel: nothing (switching is not an event).
        let c = FlightWatch {
            vessel: 2,
            ..b.clone()
        };
        assert!(flight_events(&a, &c, "K1", "Kerbin").is_empty());
    }

    fn sample(ut: f64, altitude_m: f64, speed_mps: f64, landed: bool) -> RecordSample<'static> {
        RecordSample {
            ut,
            altitude_m,
            speed_mps,
            g_force: 1.0,
            landed_or_splashed: landed,
            at_rest: landed && speed_mps < 0.3,
            body: "Kerbin",
            crew: vec!["Jebediah Kerman".into()],
            launched: ut >= 11.0,
        }
    }

    /// KSP2's `TravelLogManager.UpdateVesselStatistics` and its log events.
    #[test]
    fn records_and_log_follow_the_travel_log() {
        let mut r = FlightRecords::new(1, "Kerbal X", 5.0);
        r.note(&sample(10.0, 0.0, 0.0, true));
        // rolling along the ground at 20 m/s for 2 s: ground distance and speed over land
        r.note(&sample(11.0, 0.5, 20.0, true));
        r.note(&sample(12.0, 0.5, 20.0, true));
        // climbing: above 25 m the speed no longer counts as over land
        r.note(&sample(13.0, 24.0, 30.0, false));
        r.note(&sample(14.0, 900.0, 200.0, false));
        let mut hot = sample(15.0, 1500.0, 150.0, false);
        hot.g_force = 4.5;
        r.note(&hot);
        let mut mun = sample(16.0, 3000.0, 100.0, false);
        mun.body = "Mun";
        r.note(&mun);
        // down again and still: landed after flying over 100 m
        for t in [17.0, 18.0] {
            r.note(&RecordSample {
                body: "Mun",
                ..sample(t, 0.4, 0.0, true)
            });
        }
        assert_eq!(r.max_altitude_m, 3000.0);
        assert_eq!(r.max_speed_mps, 200.0);
        assert_eq!(r.max_speed_over_land_mps, 30.0);
        assert_eq!(r.ground_distance_m, 40.0);
        assert_eq!(r.distance_m, 40.0 + 30.0 + 200.0 + 150.0 + 100.0);
        assert_eq!(r.max_g, 4.5);
        assert_eq!(r.bodies, vec!["Kerbin", "Mun"]);
        let log: Vec<&str> = r.log.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(
            log,
            vec![
                "Vessel launched",
                "Vessel entered Mun's SOI",
                "Vessel landed"
            ]
        );
        // the same event at the same time is logged once
        r.event(17.0, "Vessel landed".into(), true);
        assert_eq!(r.log.len(), 3);
        // a gap on rails is not flown at the last speed
        r.note(&RecordSample {
            body: "Mun",
            ..sample(500.0, 0.4, 3.0, true)
        });
        assert_eq!(r.ground_distance_m, 40.0);
        assert_eq!(fmt_met(3725.0), "01:02:05");
        assert_eq!(fmt_met(21_600.0 + 61.0), "1d 00:01:01");
        assert_eq!(fmt_log_time(86_400.0 + 3725.0), "[01:02:05]");
        let html = flight_report_html(
            &r,
            FlightOutcome::Recovered,
            "Nicely done.",
            100.0,
            Some(12.0),
            None,
        );
        for want in [
            "Highest Speed Over Land:",
            "Highest G-Force Experienced:",
            "4.50 g",
            "Jebediah Kerman",
            "fr-ended good",
            "<li class=\"good\"><span>[00:00:16]</span> Vessel entered Mun's SOI</li>",
        ] {
            assert!(html.contains(want), "{want} in {html}");
        }
        assert!(!html.contains("Revert"));
    }

    #[test]
    fn loss_report_offers_the_reverts_and_the_way_back() {
        let r = FlightRecords::default();
        let html = flight_report_html(
            &r,
            FlightOutcome::Lost,
            "Back to the drawing board.",
            0.0,
            None,
            Some(None),
        );
        for want in [
            "data-save-action=\"RevertToLaunch\">Revert to Launch",
            "data-save-action=\"RevertToEditor\">Revert to VAB",
            ">Tracking Station<",
            ">KSC<",
            "id=\"fr-close\"",
            "fr-ended bad",
        ] {
            assert!(html.contains(want), "{want} in {html}");
        }
        assert!(!html.contains("disabled"));
        let off = flight_report_html(
            &r,
            FlightOutcome::Lost,
            "x",
            0.0,
            None,
            Some(Some("revert is off")),
        );
        assert_eq!(off.matches(" disabled title=\"revert is off\"").count(), 2);
    }

    #[test]
    fn countdowns_in_kerbin_days() {
        assert_eq!(fmt_dt(65.0), "T-1:05");
        assert_eq!(fmt_dt(3725.0), "T-1:02:05");
        assert_eq!(fmt_dt(21_600.0 + 7200.0 + 60.0), "T-1d 2h 01m 00s");
        assert_eq!(fmt_dt(-5.0), "T+0:05");
    }

    /// A node 934 minutes out read `T-934:46` in the node panel; past a day it spells out days down to seconds,
    /// and past a year, years.
    #[test]
    fn long_countdowns_spell_out_years_and_days() {
        use crate::kerbin_time::{DAY_S, YEAR_S};
        assert_eq!(fmt_dt(934.0 * 60.0 + 46.0), "T-2d 3h 34m 46s");
        assert_eq!(fmt_dt(DAY_S - 1.0), "T-5:59:59");
        assert_eq!(fmt_dt(DAY_S), "T-1d 0h 00m 00s");
        assert_eq!(
            fmt_dt(2.0 * YEAR_S + 14.0 * DAY_S + 3.0 * 3600.0 + 7.0),
            "T-2y 14d 3h 00m 07s"
        );
        assert_eq!(fmt_dt(-(YEAR_S + 61.0)), "T+1y 0d 0h 01m 01s");
    }

    /// The node time slider is logarithmic out to ten Kerbin years, fine near now, and round-trips.
    #[test]
    fn node_time_slider_is_log_out_to_years() {
        assert_eq!(node_slider_to_dt(0.0), 0.0);
        assert!((node_slider_to_dt(NODE_SLIDER_STEPS) - NODE_DT_MAX_S).abs() < 1.0);
        // One step near now is under a second; the middle of the slider is hours, not years.
        assert!(node_slider_to_dt(1.0) < 1.0);
        let mid = node_slider_to_dt(NODE_SLIDER_STEPS / 2.0);
        assert!(
            mid > 3600.0 && mid < crate::kerbin_time::DAY_S * 30.0,
            "{mid}"
        );
        for dt in [0.5, 120.0, 3600.0, 56_086.0, 1.0e6, 5.0e7] {
            let back = node_slider_to_dt(node_dt_to_slider(dt));
            assert!((back - dt).abs() / dt < 1e-9, "{dt} -> {back}");
        }
        // Monotonic, and clamped past either end.
        assert!(node_dt_to_slider(200.0) > node_dt_to_slider(100.0));
        assert_eq!(node_dt_to_slider(-5.0), 0.0);
        assert_eq!(node_dt_to_slider(1.0e12), NODE_SLIDER_STEPS);
        assert_eq!(node_dt_to_slider(f64::NAN), 0.0);
        // The page's slider has the same number of steps.
        let html = include_str!("../index.html");
        let input = &html[html.find("<input id=\"node-dt\"").expect("node-dt slider")..];
        let input = &input[..input.find("/>").unwrap()];
        assert!(input.contains("min=\"0\""), "{input}");
        assert!(
            input.contains(&format!("max=\"{NODE_SLIDER_STEPS:.0}\"")),
            "{input}"
        );
    }

    #[test]
    fn sas_buttons_round_trip() {
        for (id, _, _) in SAS_BUTTONS {
            if let Some(m) = sas_mode(id, false) {
                assert_eq!(sas_lit(&m), *id);
            }
        }
    }
}
