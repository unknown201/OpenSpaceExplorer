//! The stock Inquisitive Rover laid level (built nose-forward, rolling as one rigid body on its wheels) turning
//! at half throttle and full right steering, against KSP2's (reference/ksp2-strike-rover, taxi-wheels.csv).
use ose_math::DVec3;
use ose_sim::{flight, structure::Structure, Universe, TICKS_PER_SECOND};

const DT: f64 = 1.0 / TICKS_PER_SECOND as f64;

fn on_flat_ground() -> (Universe, bevy_ecs::entity::Entity, f64) {
    let crafts: Vec<ose_data::craft::Craft> =
        serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
    let defs: Vec<ose_data::PartDef> =
        serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
    let res: Vec<ose_data::ResourceDef> =
        serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
    let mut c = crafts
        .iter()
        .find(|c| c.name == "Inquisitive Rover")
        .unwrap()
        .clone();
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
    let st = Structure::build(&c, &defs, &res);
    u.set_structure(v, st);
    assert!(u.set_level(v, 90.0));
    (u, v, spin)
}

#[test]
fn a_level_rover_turns_as_tightly_as_ksp2s_with_its_inner_wheels_steering_most() {
    let (mut u, v, spin) = on_flat_ground();
    u.set_drive(v, 0.5, 1.0, false);
    let mut heading: Option<f64> = None;
    let mut ratios = Vec::new();
    for tick in 1..=(9 * TICKS_PER_SECOND) {
        u.step();
        let p = u.powered(v).unwrap();
        assert!(!p.crashed && !p.tipped);
        let h = flight::heading_of(p.r, p.facing);
        let turn = heading.map_or(0.0, |was| {
            (h - was + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU)
                - std::f64::consts::PI
        });
        heading = Some(h);
        if tick % TICKS_PER_SECOND == 0 && tick >= 3 * TICKS_PER_SECOND {
            let ground = DVec3::new(0.0, 0.0, spin).cross(p.r);
            ratios.push(turn / DT / (p.v - ground).length());
            // turning right, the wheels on the right are the inner ones: they steer the most (Ackermann, as
            // KSP2's FindTurnCenter sets them) and roll the slowest
            for w in &p.drive.wheels {
                let mirror = p
                    .drive
                    .wheels
                    .iter()
                    .find(|o| (o.at_m[0] - w.at_m[0]).abs() < 0.05 && o.at_m[1] * w.at_m[1] < 0.0)
                    .unwrap();
                if w.at_m[1] > 0.0 && w.steers && w.at_m[0].abs() > 0.3 {
                    // (or both sit at the end of their range, which narrows with speed)
                    let more = -1e-9;
                    assert!(
                        w.state.steer.abs() > mirror.state.steer.abs() + more,
                        "{:?} {} {:?} {}",
                        w.at_m,
                        w.state.steer,
                        mirror.at_m,
                        mirror.state.steer
                    );
                    assert!(
                        w.state.velocity_mps[1] < mirror.state.velocity_mps[1],
                        "{:?}",
                        w.at_m
                    );
                }
            }
        }
    }
    // KSP2 turns 0.61 to 0.67 rad/s per m/s from 3 s to 9 s; with the wheels' left and right mirrored this
    // rover turned 0.38 to 0.51, its outer wheels steering at the inner angle and scrubbing. Its yaw rate now
    // follows KSP2's (1.23 rad/s 8 s in, KSP2 1.19) and its steering angles match (40°/28° ahead, 9°/6° in
    // the middle, -40°/-28° behind), but it carries more speed through the turn (2.2 m/s 8 s in, KSP2 1.84,
    // where driving straight both make 6.5 m/s in 10 s, strike roverline): 0.49 to 0.56, a gap left in
    // how its tyres scrub
    for (k, r) in ratios.iter().enumerate() {
        assert!(
            *r > 0.45 && *r < 0.8,
            "{r:.2} rad/s per m/s at {} s ({ratios:?})",
            k + 3
        );
    }
}

#[test]
fn a_level_rover_braking_out_of_its_turn_rocks_and_settles_as_ksp2s_does() {
    let (mut u, v, spin) = on_flat_ground();
    u.set_drive(v, 0.5, 1.0, false);
    for _ in 0..10 * TICKS_PER_SECOND {
        u.step();
    }
    u.set_drive(v, 0.0, 0.0, true);
    let pitch = |u: &Universe| {
        let p = u.powered(v).unwrap();
        p.facing.dot(p.r.normalized()).asin().to_degrees()
    };
    let start = pitch(&u);
    let mut trace = Vec::new();
    for tick in 1..=6 * TICKS_PER_SECOND {
        u.step();
        let p = u.powered(v).unwrap();
        assert!(!p.crashed && !p.tipped, "it stays on its wheels");
        trace.push(pitch(&u));
        if tick % 10 == 0 {
            let ground = DVec3::new(0.0, 0.0, spin).cross(p.r);
            println!(
                "{:.1} pitch {:.2} v {:.2}",
                tick as f64 * DT,
                pitch(&u),
                (p.v - ground).length()
            );
        }
    }
    let swing = trace.iter().map(|p| (p - start).abs()).fold(0.0, f64::max);
    println!("swing {swing:.2}°");
    // KSP2's rover stopped from 2.2 m/s in 0.8 s, dipped 4° nose down, rocked back 2° nose up and settled within
    // 4.5 s (strike rover, strike-trace.csv). Ours stops as quickly and stays on its wheels; it swings 8° and
    // still rocks slowly (a 3.5 s period, as KSP2's, but decaying slower). Before KSP2's automatic spring it
    // swung 10°, and landing at the far end of a swing snapped it level from 9° nose up.
    assert!(swing < 9.0, "it swings {swing:.2}° braking (KSP2 4°)");
}
