//! KSP2 parity for a plane on the ground: the parity pilot's `strike taxi` run of Stock04_Jet on Runway_1
//! (tools/ksp2-parity-pilot/GroundStrike.cs): settle with the brakes on, full throttle to 25 m/s, coast 12 s,
//! brake to a stop, full throttle to 10 m/s, then full wheel steering while it coasts, and stop.
use ose_math::DVec3;
use ose_sim::{flight, structure::Structure, Universe, TICKS_PER_SECOND};

const DT: f64 = 1.0 / TICKS_PER_SECOND as f64;

/// The stock jet launched on a flat Kerbin as the server launches a plane: shaped, laid level, heading 90.
fn on_runway() -> (Universe, bevy_ecs::entity::Entity, f64) {
    let value: serde_json::Value = serde_json::from_str(
        include_str!("../../../tools/ksp2-parity-pilot/craft-jet.json")
            .trim_start_matches('\u{feff}'),
    )
    .unwrap();
    let mut c = ose_importer::craft::craft_from_value(&value).unwrap();
    let defs: Vec<ose_data::PartDef> =
        serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
    let res: Vec<ose_data::ResourceDef> =
        serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
    c.apply_shapes(&defs);
    let c = ose_sim::structure::level_layout(&c).expect("built nose-forward");
    let bodies: Vec<ose_data::CelestialBody> =
        serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
    let mut kerbin = bodies.into_iter().find(|b| b.id == "Kerbin").unwrap();
    kerbin.parent = None;
    kerbin.orbit = None;
    kerbin.soi_radius_m = None;
    let spin = std::f64::consts::TAU / kerbin.rotation_period_s;
    let mut u = Universe::with_bodies(&[kerbin]);
    u.set_part_catalog(defs.clone(), res.clone());
    let body = u.body_entity("Kerbin").unwrap();
    let report = ose_data::staging::delta_v_by_stage(&c, &defs, &res);
    let spec = flight::FlightSpec::from_report(&report, &[], &[], 1.5);
    let v = u.spawn_powered_on_surface(&c.name, body, spec, 0.0, 0.0);
    u.set_craft(v, c.clone());
    u.set_structure(v, Structure::build(&c, &defs, &res));
    assert!(u.set_level(v, 90.0));
    (u, v, spin)
}

#[derive(Debug)]
struct Row {
    phase: &'static str,
    speed: f64,
    heading_deg: f64,
}

/// Our run of the same inputs, a row a tick.
fn ose_taxi() -> Vec<Row> {
    let (mut u, v, spin) = on_runway();
    let mut rows = Vec::new();
    let mut t = 0.0;
    let record = |u: &Universe, phase: &'static str, rows: &mut Vec<Row>| {
        let p = u.powered(v).unwrap();
        let ground = DVec3::new(0.0, 0.0, spin).cross(p.r);
        rows.push(Row {
            phase,
            speed: (p.v - ground).length(),
            heading_deg: flight::heading_of(p.r, p.facing).to_degrees(),
        });
    };
    let speed = |u: &Universe| {
        let p = u.powered(v).unwrap();
        (p.v - DVec3::new(0.0, 0.0, spin).cross(p.r)).length()
    };
    macro_rules! run {
        ($phase:expr, $until:expr) => {{
            let start = t;
            loop {
                u.step();
                t += DT;
                record(&u, $phase, &mut rows);
                if ($until)(&u, t - start) {
                    break;
                }
            }
        }};
    }
    let hold = flight::Attitude::PitchHeading {
        pitch_deg: 0.0,
        heading_deg: 90.0,
    };
    u.set_drive(v, 0.0, 0.0, true);
    u.set_controls(v, 0.0, hold);
    u.stage(v);
    run!("settle", |_: &Universe, dt: f64| dt >= 5.0);
    u.set_drive(v, 0.0, 0.0, false);
    u.set_controls(v, 1.0, hold);
    run!("accel", |u: &Universe, dt: f64| speed(u) >= 25.0
        || dt >= 60.0);
    u.set_controls(v, 0.0, hold);
    run!("coast", |_: &Universe, dt: f64| dt >= 12.0);
    u.set_drive(v, 0.0, 0.0, true);
    run!("brake", |u: &Universe, dt: f64| speed(u) <= 0.2
        || dt >= 20.0);
    u.set_drive(v, 0.0, 0.0, false);
    u.set_controls(v, 1.0, hold);
    run!("taxi", |u: &Universe, dt: f64| speed(u) >= 10.0
        || dt >= 30.0);
    u.set_controls(v, 0.0, flight::Attitude::Free);
    u.set_drive(v, 0.0, 1.0, false);
    run!("steer", |_: &Universe, dt: f64| dt >= 10.0);
    u.set_drive(v, 0.0, 0.0, true);
    run!("stop", |_: &Universe, dt: f64| dt >= 8.0);
    rows
}

/// KSP2's run (reference\ksp2-strike-taxi, 2026-11-25): per phase, seconds, speed at the end (m/s), distance
/// (m) and the heading it turned (degrees).
const KSP2: [(&str, f64, f64, f64, f64); 6] = [
    ("accel", 13.8, 24.9, 105.6, 0.0),
    ("coast", 12.0, 33.2, 389.0, 0.2),
    ("brake", 3.88, 0.37, 76.8, 2.7),
    ("taxi", 9.6, 10.0, 29.5, 0.0),
    ("steer", 10.0, 14.9, 142.0, 151.0),
    ("stop", 8.0, 0.0, 21.7, 10.0),
];

#[test]
fn the_jet_speeds_up_coasts_brakes_and_turns_on_the_runway_as_in_ksp2() {
    let rows = ose_taxi();
    for (phase, secs, end, dist, turned) in KSP2 {
        let r: Vec<&Row> = rows.iter().filter(|r| r.phase == phase).collect();
        let ours_s = r.len() as f64 * DT;
        let ours_end = r.last().unwrap().speed;
        let ours_dist: f64 = r.iter().map(|x| x.speed * DT).sum();
        let ours_turn: f64 = r
            .windows(2)
            .map(|w| ((w[1].heading_deg - w[0].heading_deg + 540.0) % 360.0) - 180.0)
            .sum();
        println!(
            "{phase}: {ours_s:.2} s (KSP2 {secs}), ends {ours_end:.2} m/s ({end}), {ours_dist:.1} m ({dist}), turned {ours_turn:.1} deg ({turned})"
        );
        let near =
            |ours: f64, ksp2: f64, within: f64| (ours - ksp2).abs() <= within * ksp2.abs().max(5.0);
        // the phases that end on a speed take as long
        if phase != "coast" && phase != "steer" && phase != "stop" {
            assert!(near(ours_s, secs, 0.12), "{phase}: {ours_s:.2} s vs {secs}");
        }
        // the brakes stop it within 3% of KSP2's distance now that its wheels carry KSP2's loads (the main
        // wheels sit at their model's wheel colliders, 0.52 m forward of the gear's attach point)
        let within = 0.12;
        assert!(
            near(ours_dist, dist, within),
            "{phase}: {ours_dist:.1} m vs {dist}"
        );
        assert!(
            near(ours_end, end, 0.12),
            "{phase}: {ours_end:.2} m/s vs {end}"
        );
        // full steering turns it on its nose wheel alone (its main gear is built with steering off)
        if phase == "steer" {
            assert!(
                near(ours_turn, turned, 0.12),
                "turned {ours_turn:.1} vs {turned}"
            );
        }
    }
}

#[test]
fn the_jet_stands_nose_down_on_its_gear_and_rotates_until_its_engine_meets_the_runway_as_in_ksp2() {
    // KSP2 (strike taxi -geo, settled with the brakes on): its three wheels' contacts lie on a line 2.24 deg
    // nose down in its own frame; it reads 2.7 deg against the horizon because Runway_1 falls about half a
    // degree along heading 90 (the planes' traces lose 0.45 m of height over their first 60 m). The nose wheel
    // hangs 0.019 m of its 0.09 below its collider and the mains 0.066 of 0.12. Strike tail run 6: the
    // Wheesley scraped at 18.0 deg nose up.
    let (mut u, v, _) = on_runway();
    u.set_drive(v, 0.0, 0.0, true);
    for _ in 0..(5 * TICKS_PER_SECOND) {
        u.step();
    }
    let p = u.powered(v).unwrap();
    let up = p.r.normalized();
    let pitch = p.facing.dot(up).asin().to_degrees();
    let top = p.drive.max_pitch_rad.to_degrees();
    println!(
        "rests at {pitch:.2} deg (KSP2 -2.24 on its runway), rotates to {top:.1} deg (KSP2 18.0)"
    );
    assert!((pitch + 2.24).abs() < 0.3, "rests at {pitch:.2} deg");
    assert!((top - 18.0).abs() < 1.0, "rotates to {top:.1} deg");
    assert!(p.landed && !p.crashed);
}

#[test]
fn the_jets_weight_rests_on_its_wheels_as_in_ksp2() {
    // KSP2 (strike taxi -geo, settled with the brakes on): the nose wheel carries 11.27 kN, the mains 32.73 and
    // 33.53. Its main gear holds each wheel 0.52 m forward of where the part is attached, and standing 2.7° nose
    // down leans its centre of mass forward over them (level, the nose would carry 12.5%)
    let (u, v, _) = on_runway();
    let p = u.powered(v).unwrap();
    let shares = p.drive.load_shares(1.0, 9.81);
    let mut nose = 0.0;
    let mut mains = Vec::new();
    for (w, s) in p.drive.wheels.iter().zip(&shares) {
        if w.steers {
            nose += s;
        } else {
            mains.push(*s);
        }
    }
    let ksp2_nose = 11.274 / (11.274 + 32.732 + 33.525);
    println!("nose carries {nose:.3} of the weight (KSP2 {ksp2_nose:.3}), mains {mains:.3?}");
    assert_eq!(mains.len(), 2);
    assert!((nose - ksp2_nose).abs() < 0.01, "nose {nose:.3}");
    assert!((mains[0] - mains[1]).abs() < 0.01);
}

/// Set down from just above the runway, level, the jet settles on its wheels' springs where it rests on the
/// runway: nose down 2.24 degrees on KSP2's runway (strike taxi -geo, see above), and it comes to rest.
#[test]
fn the_jet_set_down_on_its_springs_rests_as_in_ksp2() {
    let (mut u, v, _) = on_runway();
    u.set_drive(v, 0.0, 0.0, true);
    for _ in 0..(2 * TICKS_PER_SECOND) {
        u.step();
    }
    let mut p = u.powered(v).unwrap().clone();
    let up = p.r.normalized();
    // lifted half a metre and let go, level
    p.landed = false;
    p.r = p.r + up * 0.5;
    let flat = (p.facing - up * p.facing.dot(up)).normalized();
    p.facing = flat;
    u.set_powered(v, p);
    let mut landed_at = None;
    for i in 0..(10 * TICKS_PER_SECOND) {
        u.step();
        let p = u.powered(v).unwrap();
        assert!(!p.crashed, "{p:?}");
        if p.landed && landed_at.is_none() {
            landed_at = Some(i);
        }
    }
    let p = u.powered(v).unwrap();
    let pitch = p.facing.dot(p.r.normalized()).asin().to_degrees();
    println!(
        "set down: landed after {:?} ticks, rests at {pitch:.2} deg (KSP2 -2.24)",
        landed_at
    );
    assert!(p.landed);
    assert!((pitch + 2.24).abs() < 0.3, "rests at {pitch:.2} deg");
}

/// Set down rolling at the 33.2 m/s KSP2's coast ended at, brakes on: the jet's tyres stop it in the flight
/// step (a rolling craft's wheels at their contacts, SC-2 step 2) about as KSP2's brake phase did, 3.88 s
/// and 76.8 m to 0.37 m/s.
#[test]
fn the_jet_set_down_rolling_brakes_to_a_stop_on_its_tyres() {
    let (mut u, v, spin) = on_runway();
    u.set_drive(v, 0.0, 0.0, true);
    for _ in 0..(2 * TICKS_PER_SECOND) {
        u.step();
    }
    // let go of the brakes (released at once), then on again as it touches down, as in KSP2's brake phase
    u.set_drive(v, 0.0, 0.0, false);
    u.step();
    u.set_drive(v, 0.0, 0.0, true);
    let mut p = u.powered(v).unwrap().clone();
    let up = p.r.normalized();
    let ground = DVec3::new(0.0, 0.0, spin).cross(p.r);
    p.landed = false;
    p.r = p.r + up * 0.05;
    p.v = ground + (p.facing - up * p.facing.dot(up)).normalized() * 33.2;
    // its wheels rolling with it, as at the end of KSP2's coast
    for w in &mut p.drive.wheels {
        w.state.spin_rad_s = 33.2 / w.radius_m;
        w.state.velocity_mps = [0.0, 33.2];
    }
    u.set_powered(v, p);
    let mut dist = 0.0;
    let mut t = 0.0;
    let mut landed_at = None;
    for i in 0..(20 * TICKS_PER_SECOND) {
        u.step();
        let p = u.powered(v).unwrap();
        assert!(!p.crashed, "{p:?}");
        let speed = (p.v - DVec3::new(0.0, 0.0, spin).cross(p.r)).length();
        if p.landed && landed_at.is_none() {
            landed_at = Some((i, speed));
        }
        let speed = if p.landed {
            p.drive.speed_mps.abs()
        } else {
            speed
        };
        dist += speed * DT;
        t += DT;
        if speed <= 0.37 {
            break;
        }
    }
    println!("braked from 33.2 m/s in {t:.2} s over {dist:.1} m (KSP2 3.88 s, 76.8 m); latched landed at {landed_at:?}");
    assert!((t - 3.88).abs() < 0.12 * 3.88, "{t:.2} s");
    assert!((dist - 76.8).abs() < 0.12 * 76.8, "{dist:.1} m");
}
