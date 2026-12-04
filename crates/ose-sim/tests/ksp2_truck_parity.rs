//! KSP2 parity for a heavy rover: the stock Stock09_Truck (KSP2's "Crater Crusher": 8 truck wheels, 450 units of
//! charge) on its wheel motors, driven as the parity pilot's `strike truck` run drives it on Runway_1
//! (tools/ksp2-parity-pilot/GroundStrike.cs, reference\ksp2-strike-truck, 2026-12-01): brakes on 5 s, full wheel
//! throttle 15 s, coast 3 s, brakes 8 s, then half throttle with full right steering.
//!
//! KSP2's truck stood on its nose when its brakes locked at 15 m/s, so its run says nothing about the turn after.
use ose_math::DVec3;
use ose_sim::{flight, structure::Structure, Universe, TICKS_PER_SECOND};

/// The truck standing on a flat Kerbin on its wheels.
fn on_flat_ground() -> (Universe, bevy_ecs::entity::Entity, f64) {
    let crafts: Vec<ose_data::craft::Craft> =
        serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
    let defs: Vec<ose_data::PartDef> =
        serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
    let res: Vec<ose_data::ResourceDef> =
        serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
    let mut c = crafts
        .iter()
        .find(|c| c.name == "Stock09_Truck")
        .unwrap()
        .clone();
    c.apply_shapes(&defs);
    // built nose-forward (KSP2's AIRPLANE orientation), it lies level as the server lays it out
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

fn charge(u: &Universe, v: bevy_ecs::entity::Entity) -> f64 {
    let s = u.structure(v).unwrap();
    s.resource_totals()
        .into_iter()
        .find(|(name, _, _)| name == "ElectricCharge")
        .map_or(0.0, |(_, stored, _)| stored)
}

#[test]
fn the_trucks_wheel_motors_draw_charge_as_ksp2s_do_and_braking_stands_it_on_its_nose() {
    let (mut u, v, spin) = on_flat_ground();
    let speed = |u: &Universe| {
        let p = u.powered(v).unwrap();
        (p.v - DVec3::new(0.0, 0.0, spin).cross(p.r)).length()
    };
    let run = |u: &mut Universe, secs: f64| {
        for _ in 0..(secs * TICKS_PER_SECOND as f64).round() as usize {
            u.step();
        }
    };
    u.set_drive(v, 0.0, 0.0, true);
    run(&mut u, 1.0);
    let before = charge(&u, v);
    u.set_drive(v, 1.0, 0.0, false);
    let mut speeds = Vec::new();
    for secs in [1.0, 1.0, 2.0, 3.0, 3.0, 5.0] {
        run(&mut u, secs);
        speeds.push(speed(&u));
    }
    let used = before - charge(&u, v);
    // KSP2: 449.07 -> 356.18 units over the 15 s at full throttle, 6.2 a second for eight wheels with 0.2 a second
    // of its own drawn standing still: each motor asks for its input times its share of peak torque, never times
    // its 3.5/s rate. Ours drew 3.5 times that and ran flat in 15 s.
    println!("full drive used {used:.1} units (KSP2 92.9), speeds {speeds:.2?}");
    assert!((used - 92.9).abs() < 0.1 * 92.9, "used {used:.1}");
    // KSP2's speed gained from 1 s into the drive to 2, 4, 7, 10 and 15 s, less what Runway_1 gave it: driven east
    // it runs downhill, 0.47° (the trace's vertical speed held at -0.0082 of its speed), 0.080 m/s² of gravity
    // along it, of which its eight wheels' spin (VPP 0.5 m r², 0.106 t·m² each at 0.84 m) take back
    // n I / (M r² + n I) = 8.6%: it gained 0.0735 m/s² more than on the flat. On the flat VPP's tyres push as ours
    // do (KSP2's 1.515 kN a wheel at 5.6 m/s is 1.526 without the slope's spin-up; ours 1.52 at 5.3-6.3, at
    // KSP2's 12.695 t), and its truck gains speed as ours does (strike truck with vpp_* columns and spin.csv,
    // 2026-12-04). From the first second on: the drive's start, a tick or two apart, is not compared.
    const RUNWAY_SLOPE_MPS2: f64 = 9.81 * 0.0082 * 0.914;
    let ksp2_at_1s = 0.975;
    for ((ours, ksp2), secs) in speeds[1..]
        .iter()
        .zip([2.31, 4.58, 7.60, 10.51, 14.96])
        .zip([2.0, 4.0, 7.0, 10.0, 15.0])
    {
        let flat = ksp2 - ksp2_at_1s - RUNWAY_SLOPE_MPS2 * (secs - 1.0);
        let gained = ours - speeds[0];
        assert!(
            (gained - flat).abs() < 0.03 * flat,
            "gained {gained:.2} m/s vs {flat:.2}"
        );
    }
    // brakes from 14.5 m/s: KSP2's truck pitched onto its front wheels, bottomed them out, bounced and stood on
    // its nose (88°), pivoting where its tilted wheel colliders' rays met the ground, behind the tyres, until its
    // cab touched (strike truck "-springs"). Driven on to KSP2's speed, on KSP2's automatic spring, its rays, its
    // dampers pulling, its tyres on VPP's Smooth friction curve and pushing at the ground, and no tyre colliders,
    // ours stands on its nose too, at 79°, a little sooner than KSP2's (which walks on over as its front wheels
    // jitter between sticking and slipping)
    while speed(&u) < 14.9 {
        run(&mut u, 0.1);
    }
    u.set_drive(v, 0.0, 0.0, false);
    run(&mut u, 3.0);
    u.set_drive(v, 0.0, 0.0, true);
    let mut dip: f64 = 0.0;
    // (the 8 s KSP2's run held them, and 2 s more for ours to settle back on its wheels)
    for _ in 0..10 * TICKS_PER_SECOND {
        u.step();
        let p = u.powered(v).unwrap();
        dip = dip.max(-p.facing.dot(p.r.normalized()).asin().to_degrees());
    }
    println!("nose down {dip:.1}°");
    let nose = |u: &Universe| {
        let p = u.powered(v).unwrap();
        -p.facing.dot(p.r.normalized()).asin().to_degrees()
    };
    assert!(dip > 70.0, "it stands on its nose: {dip:.1}°");
    assert!(nose(&u) > 60.0, "and stays there: {:.1}°", nose(&u));
    assert!(speed(&u) < 0.3, "the brakes stop it: {:.2} m/s", speed(&u));
    // KSP2's then sat on its nose at 74° through 10 s of half throttle and full steering: its front wheels
    // cannot drive it back onto the others
    u.set_drive(v, 0.5, 1.0, false);
    run(&mut u, 5.0);
    let p = u.powered(v).unwrap();
    assert!(p.drive.powered > 0.5, "its motors still have charge");
    assert!(nose(&u) > 60.0, "still on its nose: {:.1}°", nose(&u));
}

#[test]
fn the_truck_launches_with_ksp2s_one_kerbal_and_weighs_what_ksp2s_did() {
    // KSP2's truck on Runway_1 (reference\ksp2-strike-truck bodies.csv): 12.695 t, its dry and stored mass
    // without the physicsless parts (RCS blocks, struts, antennas) and one 0.095 t Kerbal. KSP2's launch
    // seats only the first command part's minimum crew; ours filled all three seats (12.885 t).
    let (u, v, _) = on_flat_ground();
    let crew = u.crew(v);
    assert_eq!(crew.len(), 1, "{crew:?}");
    let mass = u.structure(v).unwrap().flight_mass_t();
    println!("truck {mass:.4} t (KSP2 12.695)");
    assert!((mass - 12.695).abs() < 0.002, "{mass}");
}
