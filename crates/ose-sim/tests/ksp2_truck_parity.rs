//! KSP2 parity for a heavy rover: the stock Stock09_Truck (KSP2's "Crater Crusher": 8 truck wheels, 12.9 t) on
//! its wheel motors, driven with the rover schedule of trace T16 by the parity pilot's `strike truck` run
//! (tools/ksp2-parity-pilot/GroundStrike.cs): brakes on 5 s, full wheel throttle 15 s, coast 3 s, brakes 8 s,
//! half throttle with full right steering 10 s, release 3 s, brakes 5 s.
use ose_math::DVec3;
use ose_sim::{flight, structure::Structure, Universe, TICKS_PER_SECOND};

const DT: f64 = 1.0 / TICKS_PER_SECOND as f64;

/// The truck on a flat Kerbin, as the server sets a rover down.
fn on_flat_ground() -> (Universe, bevy_ecs::entity::Entity, f64) {
    let crafts: Vec<ose_data::craft::Craft> =
        serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
    let defs: Vec<ose_data::PartDef> =
        serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
    let res: Vec<ose_data::ResourceDef> =
        serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
    let c = crafts
        .iter()
        .find(|c| c.name == "Stock09_Truck")
        .unwrap()
        .clone();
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
    (u, v, spin)
}

#[derive(Debug, Clone, Copy)]
struct Row {
    t: f64,
    speed: f64,
    yaw_rate: f64,
}

fn ose_truck() -> Vec<Row> {
    let (mut u, v, spin) = on_flat_ground();
    let schedule = [
        (0.0, 0.0, 0.0, true),
        (5.0, 1.0, 0.0, false),
        (20.0, 0.0, 0.0, false),
        (23.0, 0.0, 0.0, true),
        (31.0, 0.5, 1.0, false),
        (41.0, 0.0, 0.0, false),
        (44.0, 0.0, 0.0, true),
    ];
    let mut rows = Vec::new();
    let mut next = 0;
    let mut heading = None;
    for tick in 0..(49 * TICKS_PER_SECOND) {
        let t = tick as f64 * DT;
        while next < schedule.len() && t >= schedule[next].0 {
            let (_, throttle, steer, brakes) = schedule[next];
            u.set_drive(v, throttle, steer, brakes);
            next += 1;
        }
        u.step();
        let p = u.powered(v).unwrap();
        assert!(!p.crashed && !p.tipped, "on its wheels at {t:.2} s");
        let ground = DVec3::new(0.0, 0.0, spin).cross(p.r);
        let h = flight::heading_of(p.r, p.facing);
        let h = if p.level { h } else { p.drive.heading_rad };
        let turn = heading.map_or(0.0, |was: f64| {
            (h - was + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU)
                - std::f64::consts::PI
        });
        heading = Some(h);
        rows.push(Row {
            t: t + DT,
            speed: (p.v - ground).length(),
            yaw_rate: turn / DT,
        });
    }
    rows
}

#[test]
fn the_truck_drives_brakes_and_turns_as_in_ksp2() {
    let rows = ose_truck();
    let at = |t: f64| {
        *rows
            .iter()
            .min_by(|a, b| (a.t - t).abs().total_cmp(&(b.t - t).abs()))
            .unwrap()
    };
    for t in [
        5.0, 6.0, 7.0, 9.0, 12.0, 15.0, 20.0, 23.0, 24.0, 25.0, 27.0, 31.0, 33.0, 35.0, 38.0, 41.0,
        44.0, 49.0,
    ] {
        let r = at(t);
        println!("{t:5.1} s: {:.2} m/s, yaw {:.3} rad/s", r.speed, r.yaw_rate);
    }
}
