//! A Kerbal on EVA from a lander on the Mun, Minmus and Kerbin, over each body's own terrain height map (the
//! embedded global maps the server falls back to): out onto the ladder, let go, walk, turn, jump, fly the jetpack
//! and land again. Every tick the Kerbal must be on or above the ground, and where snapshots report it (its
//! orbit, `seen_state`) must be where it is. Facing is checked against KSP2 trace run 14
//! (reference/ksp2-run14-eva): the Kerbal stays upright with the same heading through a jump.
use bevy_ecs::entity::Entity;
use ose_math::DVec3;
use ose_sim::{bodies, flight, structure::Structure, ActionGroup, Universe, TICKS_PER_SECOND};

const DT: f64 = 1.0 / TICKS_PER_SECOND as f64;

/// `world` alone (no parent), with its terrain, and the run-1 craft standing at `lat`, `lon`.
fn lander(world: &str, lat: f64, lon: f64) -> (Universe, Entity) {
    let mut body = serde_json::from_str::<Vec<ose_data::CelestialBody>>(include_str!(
        "../../../assets/own/kerbol-system.json"
    ))
    .unwrap()
    .into_iter()
    .find(|b| b.id == world)
    .unwrap();
    body.parent = None;
    body.orbit = None;
    body.soi_radius_m = None;
    let radius = body.radius_m;
    let value: serde_json::Value = serde_json::from_str(
        include_str!("../../../tools/ksp2-parity-pilot/craft-rotation.json")
            .trim_start_matches('\u{feff}'),
    )
    .unwrap();
    let craft = ose_importer::craft::craft_from_value(&value).unwrap();
    let defs: Vec<ose_data::PartDef> =
        serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
    let res: Vec<ose_data::ResourceDef> =
        serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
    let mut u = Universe::with_bodies(&[body]);
    u.set_part_catalog(defs.clone(), res.clone());
    let index: ose_data::terrain::TerrainIndex =
        serde_json::from_str(include_str!("../../../assets/own/terrain/index.json")).unwrap();
    let entry = index.bodies.iter().find(|b| b.id == world).unwrap();
    let map = ose_data::terrain::TerrainMap::from_entry(
        entry,
        include_bytes!("../../../assets/own/terrain/terrain.bin"),
        radius,
    )
    .unwrap();
    assert!(u.set_terrain(world, map));
    let b = u.body_entity(world).unwrap();
    let report = ose_data::staging::delta_v_by_stage(&craft, &defs, &res);
    let spec = flight::FlightSpec::from_report(&report, &[], &[], 1.5);
    let v = u.spawn_powered_on_surface("lander", b, spec, lat, lon);
    u.set_structure(v, Structure::build(&craft, &defs, &res));
    for _ in 0..(2 * TICKS_PER_SECOND) {
        u.step();
    }
    assert!(u.powered(v).unwrap().landed, "the lander stands");
    (u, v)
}

struct Eva {
    u: Universe,
    craft: Entity,
    jeb: Entity,
    world: String,
    /// The lowest the Kerbal's centre came to the ground under it, m.
    lowest_m: f64,
    /// The furthest snapshots put the Kerbal from where it is, m.
    reported_off_m: f64,
}

impl Eva {
    fn out(world: &str, lat: f64, lon: f64) -> Self {
        let (mut u, craft) = lander(world, lat, lon);
        let jeb = u.go_eva(craft, None).expect("out on EVA");
        assert!(u.on_ladder(jeb).is_some(), "steps out onto the ladder");
        Eva {
            u,
            craft,
            jeb,
            world: world.into(),
            lowest_m: f64::INFINITY,
            reported_off_m: 0.0,
        }
    }

    fn body(&self) -> bodies::Body {
        let b = self.u.body_entity(&self.world).unwrap();
        self.u.world.get::<bodies::Body>(b).unwrap().clone()
    }

    /// Height of the Kerbal's centre over the terrain under it, m.
    fn height(&self) -> f64 {
        let b = self.u.body_entity(&self.world).unwrap();
        let terrain = self.u.world.get::<flight::Terrain>(b).map(|t| t.0.clone());
        let r = self.k().r;
        r.length() - flight::ground_radius(&self.body(), terrain.as_deref(), r, self.u.ut())
    }

    fn k(&self) -> &flight::Powered {
        self.u.powered(self.jeb).expect("the Kerbal")
    }

    fn run(&mut self, seconds: f64) {
        for _ in 0..(seconds / DT).round() as u64 {
            self.u.step();
            self.lowest_m = self.lowest_m.min(self.height());
            let (_, _, orbit) = self.u.vessel(self.jeb).unwrap();
            let (r, _) = self.u.seen_state(self.jeb, &orbit);
            self.reported_off_m = self.reported_off_m.max((r - self.k().r).length());
        }
    }

    /// Run until the Kerbal stands on the ground (off any craft), at most `seconds`.
    fn until_on_ground(&mut self, seconds: f64) {
        for _ in 0..(seconds / DT).round() as u64 {
            let p = self.k();
            if p.landed && p.deck.is_none() {
                return;
            }
            if p.landed {
                // on the craft: walk out from its axis
                let c = self.u.powered(self.craft).unwrap().r;
                let up = c.normalized();
                let d = p.r - c;
                let out = (d - up * d.dot(up)).normalized();
                self.u
                    .set_controls(self.jeb, 1.0, flight::Attitude::Fixed(out));
            } else {
                self.u.set_controls(self.jeb, 0.0, flight::Attitude::Free);
            }
            self.run(DT);
        }
        panic!("{}: never reached the ground", self.world);
    }

    /// The Kerbal's forward, level.
    fn forward(&self) -> DVec3 {
        let p = self.k();
        let up = p.r.normalized();
        let f = flight::vessel_top(p);
        (f - up * f.dot(up)).normalized()
    }

    fn level(&self, d: DVec3) -> DVec3 {
        let up = self.k().r.normalized();
        (d - up * d.dot(up)).normalized()
    }
}

/// The whole EVA on one body; `peak_m` is how high a standing jump rises there, and `pack_lifts` whether the
/// jetpack's 0.25 kN (`JetpackMoveForce`) beats the Kerbal's weight there (not on Kerbin, as in KSP2).
fn eva_on(world: &str, lat: f64, lon: f64, peak_m: f64, pack_lifts: bool) {
    let mut e = Eva::out(world, lat, lon);
    // holding the ladder: reported where it holds on
    e.run(3.0);
    assert!(e.u.on_ladder(e.jeb).is_some());
    // let go and come down to the ground
    assert!(e.u.set_eva(e.jeb, false, true));
    e.until_on_ground(30.0);
    e.u.set_controls(e.jeb, 0.0, flight::Attitude::Free);
    e.run(1.0);
    assert!(e.k().landed, "{world}: standing");

    // walk away from the craft, then to the side: the Kerbal turns to face the way it walks
    let away = e.level(e.k().r - e.u.position_of(e.craft).unwrap());
    e.u.set_controls(e.jeb, 1.0, flight::Attitude::Fixed(away));
    e.run(3.0);
    assert!(
        e.forward().dot(away) > 0.999,
        "{world}: faces the way it walks"
    );
    let side = e.level(away.cross(e.k().r.normalized()));
    e.u.set_controls(e.jeb, 1.0, flight::Attitude::Fixed(side));
    // KSP2 turns at up to 800 deg/s, reached at 500 deg/s^2: a quarter turn takes about 0.6 s
    e.run(0.1);
    assert!(
        e.forward().dot(side) < 0.9,
        "{world}: turns, rather than snapping round"
    );
    e.run(1.5);
    assert!(e.forward().dot(side) > 0.999, "{world}: turned to the side");
    // stop: it keeps facing that way
    e.u.set_controls(e.jeb, 0.0, flight::Attitude::Free);
    e.run(1.0);
    assert!(e.forward().dot(side) > 0.999, "{world}: keeps its heading");

    // a standing jump: upright, the same heading all the way (KSP2 run 14), and back on the ground
    let heading = e.forward();
    let start = e.height();
    assert!(e.u.set_eva(e.jeb, false, true));
    let mut peak = start;
    let mut airborne = false;
    for _ in 0..(40 * TICKS_PER_SECOND) {
        e.run(DT);
        let p = e.k();
        airborne |= !p.landed;
        peak = peak.max(e.height());
        assert!(
            p.facing.dot(p.r.normalized()) > 0.999,
            "{world}: upright in the jump"
        );
        assert!(
            e.forward().dot(heading) > 0.999,
            "{world}: kept its heading in the jump"
        );
        if airborne && p.landed {
            break;
        }
    }
    assert!(airborne && e.k().landed, "{world}: jumped and landed");
    let rise = peak - start;
    assert!(
        (rise - peak_m).abs() < 0.2 * peak_m,
        "{world}: rose {rise:.3} m, expected about {peak_m:.3}"
    );

    // a running jump carries it forward, still facing the way it ran
    e.u.set_eva(e.jeb, true, false);
    e.u.set_controls(e.jeb, 1.0, flight::Attitude::Fixed(heading));
    e.run(1.5);
    assert!(e.u.set_eva(e.jeb, true, true));
    e.run(DT);
    assert!(!e.k().landed, "{world}: off the ground");
    for _ in 0..(40 * TICKS_PER_SECOND) {
        e.run(DT);
        assert!(
            e.forward().dot(heading) > 0.999,
            "{world}: running jump heading"
        );
        if e.k().landed {
            break;
        }
    }
    assert!(e.k().landed, "{world}: landed from the running jump");
    e.u.set_eva(e.jeb, false, false);
    e.u.set_controls(e.jeb, 0.0, flight::Attitude::Free);
    e.run(1.0);

    // the jetpack: up off the ground on the pack (on the ground KSP2 drops only its sideways push), then cut it
    // and come down
    e.u.action_group(e.jeb, ActionGroup::Rcs, Some(true));
    e.run(0.5);
    e.u.set_translate(e.jeb, DVec3::new(0.0, 1.0, 0.0));
    e.run(1.5);
    e.u.set_translate(e.jeb, DVec3::ZERO);
    let flown = e.height();
    if pack_lifts {
        assert!(
            flown > start + 1.0,
            "{world}: the pack lifts it ({flown:.2} m)"
        );
    } else {
        assert!(
            flown < start + 0.05,
            "{world}: too heavy for the pack ({flown:.2} m)"
        );
    }
    e.u.action_group(e.jeb, ActionGroup::Rcs, Some(false));
    for _ in 0..(30 * TICKS_PER_SECOND) {
        e.run(DT);
        if e.k().landed {
            break;
        }
    }
    assert!(e.k().landed && !e.k().crashed, "{world}: down again");
    e.run(2.0);

    // never under the ground, and always reported where it is
    assert!(
        e.lowest_m > -0.05,
        "{world}: the Kerbal's centre went {:.2} m under the ground",
        -e.lowest_m
    );
    assert!(
        e.reported_off_m < 0.05,
        "{world}: snapshots put the Kerbal {:.2} m from where it was",
        e.reported_off_m
    );
    assert!(
        (e.height() - start).abs() < 0.3,
        "{world}: stands on the ground at the end ({:.2} m vs {:.2})",
        e.height(),
        start
    );
}

// The jump's rise follows from the push (1.36 kN for 0.286 s, `flight::JUMP_FORCE_KN`) and the body's gravity:
// on Kerbin 0.27 m (KSP2's run 14 rose 0.277 m), on the Mun 4.56 m, on Minmus 16.5 m.

#[test]
fn a_kerbal_out_on_kerbin_stands_walks_jumps_and_flies_on_the_ground() {
    // inland west of the KSC (the KSC itself is sea on the global map without its campus)
    eva_on("Kerbin", -0.3, -76.0, 0.27, false);
}

#[test]
fn a_kerbal_out_on_the_mun_stands_walks_jumps_and_flies_on_the_ground() {
    eva_on("Mun", 0.5, 20.0, 4.56, true);
}

#[test]
fn a_kerbal_out_on_minmus_stands_walks_jumps_and_flies_on_the_ground() {
    eva_on("Minmus", 5.0, -40.0, 16.5, true);
}
