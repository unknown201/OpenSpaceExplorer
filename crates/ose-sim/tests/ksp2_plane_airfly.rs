//! KSP2 parity for the hangar's planes in the air (`tools/ksp2-parity-pilot/AirFly.cs`, `run-planes.ps1 -Mode
//! airfly`): each plane is put where KSP2's was when its SAS let go (3 km up, about 140 m/s), turned and spinning
//! as KSP2's was, and flown with the same stick: hands off, then half pitch, half roll and half yaw for a second
//! each. Its attitude, speed and climb are held to KSP2's through the run. Release builds only (CI runs them so).
use std::collections::HashMap;

use ose_math::DVec3;
use ose_sim::{flight, structure::Structure, Universe, TICKS_PER_SECOND};

type Row = HashMap<String, String>;

/// Ticks between a stick change in KSP2's trace and its first push on the air (see `fly`).
const INPUT_LAG_TICKS: usize = 2;
/// How far each plane may stray (see `report`). The wings weigh 4 to 6 percent more than KSP2's (docs/PHYSICS-GAPS.md
/// P04), which these runs barely feel.
const LIMIT_STRAIGHT: [f64; 6] = [1.0, 1.5, 1.5, 0.5, 1.0, 0.1];
const LIMIT_SWEPT: [f64; 6] = [0.5, 0.8, 0.5, 0.3, 0.5, 0.1];
const LIMIT_SMALL: [f64; 6] = [0.6, 1.5, 0.5, 0.3, 1.0, 0.15];

fn csv(text: &str) -> Vec<Row> {
    let mut lines = text.lines();
    let head: Vec<String> = lines
        .next()
        .unwrap()
        .split(',')
        .map(str::to_string)
        .collect();
    lines
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            head.iter()
                .cloned()
                .zip(l.split(',').map(str::to_string))
                .collect()
        })
        .collect()
}
fn num(r: &Row, k: &str) -> f64 {
    r[k].parse().unwrap_or(f64::NAN)
}
fn vec3(r: &Row, k: &str) -> DVec3 {
    DVec3::new(
        num(r, &format!("{k}x")),
        num(r, &format!("{k}y")),
        num(r, &format!("{k}z")),
    )
}

fn plane(name: &str) -> ose_data::craft::Craft {
    let planes: Vec<ose_data::craft::Craft> =
        serde_json::from_str(include_str!("data/editor-planes.json")).unwrap();
    planes.into_iter().find(|c| c.name == name).unwrap()
}

/// The plane on a lone Kerbin, shaped and laid level as the server launches one.
fn on_kerbin(c: &ose_data::craft::Craft) -> (Universe, bevy_ecs::entity::Entity, f64, f64) {
    let defs: Vec<ose_data::PartDef> =
        serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
    let res: Vec<ose_data::ResourceDef> =
        serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
    let mut c = c.clone();
    c.apply_shapes(&defs);
    let c = ose_sim::structure::level_layout(&c).expect("built nose-forward");
    let bodies: Vec<ose_data::CelestialBody> =
        serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
    let mut kerbin = bodies.into_iter().find(|b| b.id == "Kerbin").unwrap();
    kerbin.parent = None;
    kerbin.orbit = None;
    kerbin.soi_radius_m = None;
    let (spin, radius) = (
        std::f64::consts::TAU / kerbin.rotation_period_s,
        kerbin.radius_m,
    );
    let mut u = Universe::with_bodies(&[kerbin]);
    u.set_part_catalog(defs.clone(), res.clone());
    let body = u.body_entity("Kerbin").unwrap();
    let report = ose_data::staging::delta_v_by_stage(&c, &defs, &res);
    let spec = flight::FlightSpec::from_report(&report, &[], &[], 1.5);
    let v = u.spawn_powered_on_surface(&c.name, body, spec, 0.0, 0.0);
    u.set_craft(v, c.clone());
    u.set_structure(v, Structure::build(&c, &defs, &res));
    assert!(u.set_level(v, 90.0));
    (u, v, spin, radius)
}

/// Rotate `v` by the quaternion (x, y, z, w).
fn rotate(q: (f64, f64, f64, f64), v: DVec3) -> DVec3 {
    let u = DVec3::new(q.0, q.1, q.2);
    let t = u.cross(v) * 2.0;
    v + t * q.3 + u.cross(t)
}

/// KSP2's frame at a row, as (along the surface velocity, up square to it, right): KSP2's axes are left-handed,
/// so its own cross product of along and up points left, and `right` is the reverse of it.
struct Ksp2Frame {
    along: DVec3,
    up: DVec3,
    right: DVec3,
}

impl Ksp2Frame {
    fn at(r: &Row) -> Self {
        let along = vec3(r, "v").normalized();
        let down = vec3(r, "g").normalized();
        let up = (-down - along * (-down).dot(along)).normalized();
        // (in left-handed axes the cross product of along and up points left)
        let left = along.cross(up).normalized();
        Self {
            along,
            up,
            right: -left,
        }
    }
    /// A KSP2 direction as (along, up, right) components.
    fn parts(&self, v: DVec3) -> DVec3 {
        DVec3::new(v.dot(self.along), v.dot(self.up), v.dot(self.right))
    }
}

/// OSE's frame for the same flight: along the surface velocity, up square to it, right.
fn ose_frame(along: DVec3, up_v: DVec3) -> (DVec3, DVec3, DVec3) {
    let along = along.normalized();
    let up = (up_v - along * up_v.dot(along)).normalized();
    (along, up, along.cross(up))
}

/// Nose pitch, roll and heading as KSP2 reports them (`Pitch_HorizonRelative`, `Roll_HorizonRelative`,
/// `Heading`), degrees, from a nose and a top direction, the local up and north.
fn attitude(nose: DVec3, top: DVec3, up: DVec3, north: DVec3) -> (f64, f64, f64) {
    let pitch = nose.dot(up).clamp(-1.0, 1.0).asin().to_degrees();
    let east = north.cross(up);
    let flat = (nose - up * nose.dot(up)).normalized();
    let heading = flat
        .dot(east)
        .atan2(flat.dot(north))
        .to_degrees()
        .rem_euclid(360.0);
    // roll: the top's lean to the right of the vertical plane through the nose (right wing down is positive)
    let right = nose.cross(up).normalized();
    let roll = top.dot(right).atan2(top.dot(up)).to_degrees();
    (pitch, roll, heading)
}

/// The plane at KSP2's state when its SAS let go (row `r0`): height, surface velocity, attitude and spin, its
/// engine having run `spool_s` seconds on the runway first (KSP2's Wheesley is still spooling up then).
/// Returns the universe, the vessel, Kerbin's spin and which control axis is the plane's top.
fn released(
    name: &str,
    r0: &Row,
    spool_s: f64,
) -> (Universe, bevy_ecs::entity::Entity, f64, usize) {
    let (mut u, v, spin, radius) = on_kerbin(&plane(name));
    // light the engine and let it spool up, brakes on, before the jump to KSP2's state
    assert!(u.set_controls(v, 1.0, flight::Attitude::Free));
    u.stage(v);
    for _ in 0..(spool_s * TICKS_PER_SECOND as f64).round() as usize {
        u.step();
    }
    let k = Ksp2Frame::at(r0);
    let q = (num(r0, "qx"), num(r0, "qy"), num(r0, "qz"), num(r0, "qw"));
    // KSP2's control transform: +Y the nose, -Z the top
    let nose_k = k.parts(rotate(q, DVec3::new(0.0, 1.0, 0.0)));
    let top_k = k.parts(rotate(q, DVec3::new(0.0, 0.0, -1.0)));
    // spin: Unity's angular velocity turns by the left hand, so as a right-handed spin it is the reverse
    let spin_k = k.parts(vec3(r0, "w")) * -1.0;

    let mut p = u.powered(v).unwrap().clone();
    let upv = p.r.normalized();
    let east = DVec3::new(0.0, 0.0, 1.0).cross(upv).normalized();
    let (speed, vs) = (num(r0, "srf_speed"), num(r0, "vspeed"));
    let srf = upv * vs + east * (speed * speed - vs * vs).max(0.0).sqrt();
    let (along, up, right) = ose_frame(srf, upv);
    let map = |c: DVec3| along * c.x + up * c.y + right * c.z;
    let (nose, top) = (map(nose_k).normalized(), map(top_k).normalized());
    let (cx, cy, cz) = flight::control_basis(&p);
    let ctop = [cx, -cx, cz, -cz]
        .into_iter()
        .max_by(|a, b| a.dot(upv).total_cmp(&b.dot(upv)))
        .unwrap();
    let frame = |a: DVec3, b: DVec3| {
        let b = (b - a * b.dot(a)).normalized();
        (a, b, a.cross(b))
    };
    // which of the control frame's axes is the plane's top, kept for reading its roll
    let top_axis = [cx, -cx, cz, -cz].iter().position(|a| *a == ctop).unwrap();
    let (a1, a2, a3) = frame(cy, ctop);
    let (b1, b2, b3) = frame(nose, top);
    let turn = |v: DVec3| b1 * v.dot(a1) + b2 * v.dot(a2) + b3 * v.dot(a3);
    let old_top = flight::vessel_top(&p);
    p.facing = turn(p.facing).normalized();
    p.r = upv * (radius + num(r0, "alt_m"));
    p.v = DVec3::new(0.0, 0.0, spin).cross(p.r) + srf;
    let w = map(spin_k);
    p.roll_rate = w.dot(p.facing);
    p.angvel = w - p.facing * p.roll_rate;
    p.landed = false;
    p.ground_contact = false;
    flight::set_vessel_top(&mut p, turn(old_top));
    // KSP2's speeds are its root part's (`TelemetryComponent.RootVelocity`); the centre of mass trails it by the spin
    p.v = p.v - w.cross(root_offset(&u, v, &p));
    u.set_powered(v, p);
    assert!(u.set_controls(v, 1.0, flight::Attitude::Free));
    (u, v, spin, top_axis)
}

/// The root part's origin from the centre of mass, world axes: where KSP2's telemetry reads the craft's velocity.
fn root_offset(u: &Universe, v: bevy_ecs::entity::Entity, p: &flight::Powered) -> DVec3 {
    let s = u.structure(v).unwrap();
    let r = s.rigid.rest_position(0) - s.mass_properties().centre_m;
    let (x, y, z) = flight::vessel_basis(p);
    x * r.x + y * r.y + z * r.z
}

/// OSE flies `name`'s KSP2 airfly run from 2.5 s after SAS let go; returns, every 0.5 s, (t from the release,
/// OSE (pitch, roll, heading, speed, vspeed, thrust), KSP2's).
fn fly(name: &str, trace: &str) -> Vec<(f64, [f64; 6], [f64; 6])> {
    let rows = csv(trace);
    // 2.5 s after SAS let go: by then the surfaces have come back from SAS's last commands (the straight-winged
    // plane was let go mid-correction, its surfaces still over and rolling it at 0.7 rad/s)
    let free = rows.iter().position(|r| r["phase"] == "free").unwrap();
    let release = (free..rows.len())
        .find(|&i| num(&rows[i], "t") >= num(&rows[free], "t") + 2.5)
        .unwrap();
    let r0 = &rows[release];
    let t0 = num(r0, "t");
    // the engine as far spooled as KSP2's: the runway time whose first tick delivers KSP2's thrust
    let first = |spool_s: f64| {
        let (mut u, v, _, _) = released(name, r0, spool_s);
        u.step();
        u.structure(v).unwrap().delivered_thrust_kn()
    };
    let want = num(&rows[release + 1], "final_thrust_kn");
    let (mut lo, mut hi) = (0.5, 60.0);
    for _ in 0..12 {
        let mid = 0.5 * (lo + hi);
        if first(mid) < want {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let (mut u, v, spin, top_axis) = released(name, r0, 0.5 * (lo + hi));

    let dt = 1.0 / TICKS_PER_SECOND as f64;
    let end = num(rows.last().unwrap(), "t");
    let mut out = Vec::new();
    let mut next = 0.0;
    for step in 1..=((end - t0) / dt) as usize {
        let t = t0 + step as f64 * dt;
        let nearest = |t: f64| {
            rows.iter()
                .min_by(|a, b| (num(a, "t") - t).abs().total_cmp(&(num(b, "t") - t).abs()))
                .unwrap()
        };
        let r = nearest(t);
        // KSP2's stick reaches the air two frames after the row that logs it: the surfaces take it a frame later
        // and lift reads their deflection a frame after that. Two fits all three planes' pitch, roll and climb
        // best (three and four fall further behind at every stick change).
        let input = nearest(t - INPUT_LAG_TICKS as f64 * dt);
        u.set_rotation(
            v,
            num(input, "in_pitch"),
            num(input, "in_yaw"),
            num(input, "in_roll"),
        );
        u.step();
        if t - t0 + 1e-9 >= next {
            next += if std::env::var_os("OSE_AIRFLY_FINE").is_some() {
                0.1
            } else {
                0.5
            };
            let p = u.powered(v).unwrap();
            let upv = p.r.normalized();
            let north = DVec3::new(0.0, 0.0, 1.0);
            let north = (north - upv * north.dot(upv)).normalized();
            let (cx, cy, cz) = flight::control_basis(p);
            let top = [cx, -cx, cz, -cz][top_axis];
            let (pitch, roll, heading) = attitude(cy, top, upv, north);
            // read where KSP2 reads it: at the root part (`TelemetryComponent.RootVelocity`)
            let srf = p.v - DVec3::new(0.0, 0.0, spin).cross(p.r)
                + (p.angvel + p.facing * p.roll_rate).cross(root_offset(&u, v, p));
            // KSP2's own pitch and roll from its attitude (its Roll_HorizonRelative reads the pitch)
            let kq = (num(r, "qx"), num(r, "qy"), num(r, "qz"), num(r, "qw"));
            let kup = -vec3(r, "g").normalized();
            let knose = rotate(kq, DVec3::new(0.0, 1.0, 0.0));
            let ktop = rotate(kq, DVec3::new(0.0, 0.0, -1.0));
            let kright = -knose.cross(kup).normalized();
            out.push((
                t - t0,
                [
                    pitch,
                    roll,
                    heading,
                    srf.length(),
                    srf.dot(upv),
                    u.structure(v).unwrap().delivered_thrust_kn(),
                ],
                [
                    knose.dot(kup).clamp(-1.0, 1.0).asin().to_degrees(),
                    ktop.dot(kright).atan2(ktop.dot(kup)).to_degrees(),
                    num(r, "heading_deg"),
                    num(r, "srf_speed"),
                    num(r, "vspeed"),
                    num(r, "final_thrust_kn"),
                ],
            ));
        }
    }
    out
}

/// How far OSE strays from KSP2 over the run: pitch, roll, heading change since release (KSP2 logs its heading
/// off a different reference, the same few degrees through the whole run), degrees; speed, percent; climb rate,
/// m/s; thrust, kN.
fn report(name: &str, run: &[(f64, [f64; 6], [f64; 6])]) -> [f64; 6] {
    let wrap = |d: f64| (d + 540.0).rem_euclid(360.0) - 180.0;
    let heading0 = wrap(run[0].1[2] - run[0].2[2]);
    let mut worst = [0.0_f64; 6];
    for (t, o, k) in run {
        println!(
            "{name} {t:5.1} s: pitch {:6.1} ({:6.1}) roll {:6.1} ({:6.1}) heading {:6.1} ({:6.1}) speed {:6.1} ({:6.1}) vs {:6.1} ({:6.1}) thrust {:5.1} ({:5.1})",
            o[0], k[0], o[1], k[1], o[2], k[2], o[3], k[3], o[4], k[4], o[5], k[5]
        );
        let off = [
            o[0] - k[0],
            wrap(o[1] - k[1]),
            wrap(o[2] - k[2] - heading0),
            100.0 * (o[3] / k[3] - 1.0),
            o[4] - k[4],
            o[5] - k[5],
        ];
        for (w, d) in worst.iter_mut().zip(off) {
            *w = w.max(d.abs());
        }
    }
    println!(
        "{name} worst: pitch {:.1} deg, roll {:.1} deg, heading {:.1} deg, speed {:.1} %, climb {:.1} m/s, thrust {:.2} kN",
        worst[0], worst[1], worst[2], worst[3], worst[4], worst[5]
    );
    worst
}

/// Each of `worst` within its `limit`.
fn within(name: &str, worst: [f64; 6], limit: [f64; 6]) {
    let labels = ["pitch", "roll", "heading", "speed", "climb", "thrust"];
    for ((w, l), label) in worst.iter().zip(limit).zip(labels) {
        assert!(
            w <= &l,
            "{name}: {label} strays {w:.2} from KSP2's (limit {l})"
        );
    }
}

#[test]
#[cfg_attr(debug_assertions, ignore)]
fn the_straight_winged_plane_answers_its_stick_in_the_air_as_in_ksp2() {
    let run = fly(
        "Small straight",
        include_str!("data/ksp2-airfly-straight/trace.csv"),
    );
    within("straight", report("straight", &run), LIMIT_STRAIGHT);
}

#[test]
#[cfg_attr(debug_assertions, ignore)]
fn the_swept_plane_answers_its_stick_in_the_air_as_in_ksp2() {
    let run = fly(
        "Small swept",
        include_str!("data/ksp2-airfly-swept/trace.csv"),
    );
    within("swept", report("swept", &run), LIMIT_SWEPT);
}

#[test]
#[cfg_attr(debug_assertions, ignore)]
fn the_small_plane_answers_its_stick_in_the_air_as_in_ksp2() {
    let run = fly("Small", include_str!("data/ksp2-airfly-small/trace.csv"));
    within("small", report("small", &run), LIMIT_SMALL);
}
