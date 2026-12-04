//! Bounds-based part contacts, displacement buoyancy and provisional spring/damper suspension.
//! This is a sampled height-field solver; imported collider meshes/materials remain future work.
use crate::{
    bodies::Body,
    flight::{self, Powered, Propulsion, StepOutcome},
    rigid::PartForce,
    structure::Structure,
};
use ose_math::DVec3;

fn world(frame: (DVec3, DVec3, DVec3), v: DVec3) -> DVec3 {
    frame.0 * v.x + frame.1 * v.y + frame.2 * v.z
}
fn local(frame: (DVec3, DVec3, DVec3), v: DVec3) -> DVec3 {
    DVec3::new(v.dot(frame.0), v.dot(frame.1), v.dot(frame.2))
}
fn corners(h: DVec3) -> [DVec3; 8] {
    std::array::from_fn(|i| {
        DVec3::new(
            if i & 1 == 0 { -h.x } else { h.x },
            if i & 2 == 0 { -h.y } else { h.y },
            if i & 4 == 0 { -h.z } else { h.z },
        )
    })
}

/// How close to the ground a model point counts as resting on it, m (our own figure).
const RESTING_GAP_M: f64 = 0.03;

/// Whether the centre of mass (the origin) lies over the points a craft rests on, seen along `up`: inside their
/// outline, so gravity presses it onto them instead of turning it over an edge.
fn over_support(points: &[DVec3], up: DVec3) -> bool {
    let e1 = if up.x.abs() < 0.9 {
        DVec3::new(1.0, 0.0, 0.0)
    } else {
        DVec3::new(0.0, 1.0, 0.0)
    };
    let e1 = (e1 - up * e1.dot(up)).normalized();
    let e2 = up.cross(e1);
    let mut angles: Vec<f64> = Vec::new();
    for q in points {
        let (x, y) = (q.dot(e1), q.dot(e2));
        if x.hypot(y) < 0.01 {
            return true;
        }
        angles.push(y.atan2(x));
    }
    if angles.len() < 3 {
        return false;
    }
    angles.sort_by(f64::total_cmp);
    let wrap = angles[0] + std::f64::consts::TAU - angles[angles.len() - 1];
    let widest = angles.windows(2).map(|w| w[1] - w[0]).fold(wrap, f64::max);
    // every direction has a resting point within a half turn of it
    widest < std::f64::consts::PI - 0.02
}

/// How fast a craft too tall for the slope it stands on starts to fall over, rad/s (our own figure).
const SLOPE_TOPPLE_RAD_S: f64 = 0.3;

/// Exact volume and centroid of a box clipped by `normal.dot(x) <= depth`.
pub fn submerged_box(half: DVec3, normal: DVec3, depth: f64) -> (f64, DVec3) {
    let extent = half.x * normal.x.abs() + half.y * normal.y.abs() + half.z * normal.z.abs();
    if depth >= extent {
        return (8.0 * half.x * half.y * half.z, DVec3::ZERO);
    }
    if depth <= -extent {
        return (0.0, DVec3::ZERO);
    }
    let c = corners(half);
    let mut faces = Vec::new();
    let mut cut: Vec<DVec3> = Vec::new();
    for ids in [
        [0, 2, 6, 4],
        [1, 5, 7, 3],
        [0, 4, 5, 1],
        [2, 3, 7, 6],
        [0, 1, 3, 2],
        [4, 6, 7, 5],
    ] {
        let mut polygon = Vec::new();
        for j in 0..4 {
            let a = c[ids[j]];
            let b = c[ids[(j + 1) % 4]];
            let da = normal.dot(a) - depth;
            let db = normal.dot(b) - depth;
            if da <= 0.0 {
                polygon.push(a);
            }
            if da.abs() < 1e-10 && !cut.iter().any(|q| (*q - a).length_squared() < 1e-20) {
                cut.push(a);
            }
            if (da < 0.0 && db > 0.0) || (da > 0.0 && db < 0.0) {
                let p = a + (b - a) * (da / (da - db));
                polygon.push(p);
                if !cut.iter().any(|q| (*q - p).length_squared() < 1e-20) {
                    cut.push(p);
                }
            }
        }
        if polygon.len() >= 3 {
            faces.push(polygon);
        }
    }
    if cut.len() >= 3 {
        let centre = cut.iter().fold(DVec3::ZERO, |s, p| s + *p) * (1.0 / cut.len() as f64);
        let a = (cut[0] - centre).normalized();
        let b = normal.cross(a);
        cut.sort_by(|p, q| {
            let p = *p - centre;
            let q = *q - centre;
            p.dot(b)
                .atan2(p.dot(a))
                .total_cmp(&q.dot(b).atan2(q.dot(a)))
        });
        faces.push(cut);
    }
    let count: usize = faces.iter().map(Vec::len).sum();
    if count == 0 {
        return (0.0, DVec3::ZERO);
    }
    let inside = faces.iter().flatten().fold(DVec3::ZERO, |s, p| s + *p) * (1.0 / count as f64);
    let (mut volume, mut moment) = (0.0, DVec3::ZERO);
    for f in faces {
        for j in 1..f.len() - 1 {
            let v = ((f[0] - inside).dot((f[j] - inside).cross(f[j + 1] - inside))).abs() / 6.0;
            volume += v;
            moment = moment + (inside + f[0] + f[j] + f[j + 1]) * (v / 4.0);
        }
    }
    (
        volume,
        if volume > 1e-15 {
            moment * (1.0 / volume)
        } else {
            DVec3::ZERO
        },
    )
}

/// Terrain includes flattened height-map sites but excludes the sea surface.
pub fn solid_radius(
    body: &Body,
    terrain: Option<&ose_data::terrain::TerrainMap>,
    r: DVec3,
    ut: f64,
) -> f64 {
    let (lat, lon) = flight::lat_lon(body, r, ut);
    if let Some(radius) = body
        .site
        .as_ref()
        .and_then(|s| s.ground_radius(body.radius_m, crate::campus::direction(lat, lon)))
    {
        return radius;
    }
    body.radius_m + terrain.map(|t| t.height_m(lat, lon)).unwrap_or(0.0)
}
/// A part's contact friction on the ground at `r` (`contact::part_on`): the site's surface material where it
/// is known (the runway's concrete, the lawn's grass), Unity's default elsewhere.
pub fn ground_friction(body: &Body, r: DVec3, ut: f64) -> f64 {
    let (lat, lon) = flight::lat_lon(body, r, ut);
    crate::contact::part_on(
        body.site
            .as_ref()
            .and_then(|s| s.friction(body.radius_m, crate::campus::direction(lat, lon))),
    )
}
fn normal(
    body: &Body,
    terrain: Option<&ose_data::terrain::TerrainMap>,
    r: DVec3,
    ut: f64,
) -> DVec3 {
    let (up, east, north) = flight::surface_frame(r);
    let slope =
        |d| (solid_radius(body, terrain, r + d, ut) - solid_radius(body, terrain, r - d, ut)) * 0.5;
    (up - east * slope(east) - north * slope(north)).normalized()
}
fn spin(body: &Body) -> DVec3 {
    DVec3::new(
        0.0,
        0.0,
        if body.rotation_period_s > 0.0 {
            std::f64::consts::TAU / body.rotation_period_s
        } else {
            0.0
        },
    )
}

/// Effective inverse mass at an offset in a specified impulse direction, craft frame.
pub fn inverse_effective_mass(
    mass: crate::dynamics::MassProperties,
    r: DVec3,
    direction: DVec3,
) -> f64 {
    1.0 / mass.mass_t + direction.dot(mass.inertia.solve(r.cross(direction)).cross(r))
}

/// Landing legs' VehiclePhysics friction (landingleg_*v): `FrictionLimit` and `FrictionAdherent`.
pub const LEG_FRICTION_LIMIT: f64 = 1.0;
pub const LEG_FRICTION_ADHERENT_MPS: f64 = 0.1;

/// A wheel's automatic spring between steps (`Module_WheelSuspension` and its `SuspensionLoadBalancer`).
#[derive(Clone, Debug, Default)]
pub struct WheelSpring {
    /// The weight it is sized for, t-weight (`sprungMassGravity`), eased toward its share a tonne a step.
    pub sprung: f64,
    /// `autoBoost`, `springTweakable` once the automatic spring has set it, and the spring, kN/m, and damper,
    /// kN·s/m, in its collider.
    pub auto_boost: f64,
    pub tweak: Option<f64>,
    pub spring: f64,
    pub collider_spring: f64,
    pub collider_damper: f64,
}

/// `Module_WheelSuspension.BoostCurve`.
fn boost_curve(b: f64, power: f64) -> f64 {
    let x = 1.0 / (1.0 - 2.0 / b.clamp(0.0, 2.0).powf(power.clamp(0.01, 1.0))).abs();
    (x.clamp(0.01, 1e7) * 10.0).round() / 10.0
}

fn inverse_lerp(a: f64, b: f64, v: f64) -> f64 {
    if a != b {
        ((v - a) / (b - a)).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// `Math.Round` / `Mathf.Round`: halves to even.
fn round_even(x: f64) -> f64 {
    x.round_ties_even()
}

impl WheelSpring {
    /// One step of KSP2's automatic spring for a wheel on the ground: `SuspensionLoadBalancer` sizes it for the
    /// craft's weight (`vessel_t` tonnes at `gee` standard gravities) over the `grounded` parts touching the
    /// ground, `SuspensionSpringUpdate` stiffens it with its `compression` (share of `travel`), and the
    /// wheel collider takes the new spring and damper only once they move by more than 3 and 1.05.
    /// Returns the collider's spring, kN/m, and damper, kN·s/m (strike legs-runway run 3,
    /// `legs-wheels.csv`: spring force = spring × depth, 21 kN/m × 0.441 m = 9.26 kN). `manual`: the spring and
    /// damper tweakables of a wheel saved with `autoSpringDamper` off; on, the spring sets its own from the
    /// first spring it carries (`travel`, m, over it).
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        s: &ose_data::SuspensionSpring,
        manual: Option<(f64, f64)>,
        travel: f64,
        compression: f64,
        vessel_t: f64,
        gee: f64,
        grounded: usize,
        dt: f64,
    ) -> (f64, f64) {
        // SuspensionSpringUpdate sizes the spring for last step's sprung weight; the balancer moves it after
        // (strike truck "-springs": the spring trails the sprung weight by a step or two).
        let sized_for = self.sprung;
        // SuspensionLoadBalancer.FixedUpdate (on the ground)
        let weight = round_even(vessel_t * gee * 10.0) / 10.0;
        let share = round_even(100.0 / grounded.max(1) as f64) / 100.0;
        let target = (weight * share).max(0.5);
        let easing = (self.sprung - target).abs() > 1.0;
        self.sprung = if easing {
            if self.sprung < target {
                (self.sprung + 1.0).min(target)
            } else {
                (self.sprung - 1.0).max(target)
            }
        } else {
            target
        };
        let sized_for = if sized_for > 0.0 {
            sized_for
        } else {
            self.sprung
        };
        let c = compression.clamp(0.0, 1.0);
        // (lerp(2000, 10000) by the part's own `sprungMass`, which KSP2 leaves at 0 on a distributed-mass wheel)
        let clamp_max = 2000.0;
        // the load it carries, t-weight: its sprung weight times its compression (`useDistributedMass`)
        let load = sized_for * c;
        if !s.auto_boost {
            self.auto_boost = 0.0;
        } else if c > 0.8 {
            self.auto_boost = (self.auto_boost + 0.2 * dt).clamp(0.85, 2.0);
        } else if c < 0.4 {
            self.auto_boost = (self.auto_boost - 0.2 * dt).max(0.0);
        }
        let boost = 1.0 + (c * boost_curve(gee, 1.0)).clamp(-1.0, 0.5);
        // The tweakables: as saved with `autoSpringDamper` off (the stock Crater Crusher 0.502 / 0.504, kept all
        // through strike truck "-springs"); on, `springTweakable` = lerp(1, 3) by how much of twice its
        // `maximumLoad` the spring holds over its travel, set once it carries one and again while its sprung
        // weight eases or its load passes `maximumLoad` (the Inquisitive Rover, 1.05 all through strike
        // roverline), and `damperTweakable` by the gravity: 1 at 1 g. The damper takes a fudge on loads over 10
        // t-weight (Module_WheelSuspension.SuspensionSpringUpdate).
        let (spring_tweak, damper_tweak) = match manual {
            Some(tweaks) => tweaks,
            None => {
                let restiffen = easing || (s.maximum_load > 0.0 && load > s.maximum_load);
                if self.spring > 0.0 && (self.tweak.is_none() || restiffen) {
                    let held = travel * self.spring / 9.80665;
                    let t = inverse_lerp(0.0, s.maximum_load * 2.0, held);
                    self.tweak = Some(round_even((1.0 + 2.0 * t) * 100.0) / 100.0);
                }
                let damper = if gee < 1.0 {
                    1.1
                } else {
                    round_even((1.0 + inverse_lerp(1.0, 1.6, gee)) * 100.0) / 100.0
                };
                (self.tweak.unwrap_or(1.0), damper)
            }
        };
        let mut spring = (spring_tweak
            * s.spring_ratio
            * sized_for
            * boost_curve(boost, s.boost_ratio + self.auto_boost))
        .clamp(0.01, clamp_max);
        let fudge = 1.0 + 14.0 * inverse_lerp(10.0, 100.0, load);
        let mut damper = (spring * s.damper_ratio * fudge)
            .clamp(0.01, clamp_max)
            .sqrt()
            * damper_tweak;
        // adjustForHighGee (every stock wheel), above 1.5 g
        if gee > 1.5 {
            spring *= 3.0;
            damper *= 1.2;
        }
        let damper = round_even(damper).max(0.1);
        let spring = round_even(spring).max(0.1);
        self.spring = spring;
        if (spring - self.collider_spring).abs() > 3.0 {
            self.collider_spring = spring;
        }
        if (damper - self.collider_damper).abs() > 1.05 {
            self.collider_damper = damper;
        }
        (self.collider_spring.max(1.0), self.collider_damper)
    }
}

/// Implicit spring/damper force, critically damped: a spring that carries `mass` pushed in `sag` of its
/// `travel` (KSP2's automatic spring, `Module_WheelSuspension.SuspensionSpringUpdate`, is sized from the
/// mass each wheel carries).
pub fn suspension_force(
    compression: f64,
    speed: f64,
    travel: f64,
    sag: f64,
    mass: f64,
    gravity: f64,
    dt: f64,
) -> f64 {
    if compression <= 0.0 || travel <= 0.0 || sag <= 0.0 || mass <= 0.0 {
        return 0.0;
    }
    let k = mass * gravity.max(0.1) / sag;
    let c = 2.0 * (k * mass).sqrt();
    ((k * compression.min(travel) - c * speed) / (1.0 + c * dt / mass + k * dt * dt / mass))
        .max(0.0)
}

/// Which way a craft on wheels drives, world frame, laid flat: a plane along its nose, a rover along its root
/// part's pointing direction (`Drive::forward`) turned with the body.
fn drive_ahead(p: &Powered) -> DVec3 {
    let up = p.r.normalized();
    let ahead = if p.level {
        p.facing
    } else {
        // as `Drive::direction` lays it out: `forward` along the vessel's x and z (z its top, the roll
        // reference)
        let [fx, fz] = p.drive.forward;
        world(flight::vessel_basis(p), DVec3::new(fx, 0.0, -fz))
    };
    let flat = ahead - up * ahead.dot(up);
    if flat.length() > 1e-6 {
        flat.normalized()
    } else {
        p.drive.direction(p.r)
    }
}

/// Rolling or at rest, a craft's drive reads its heading and speed from the body: a plane along its nose, a
/// rover along its drive direction.
fn drive_reads_body(p: &mut Powered, body: &Body) {
    if !(p.landed || p.ground_contact) || p.drive.wheels.is_empty() && !p.level {
        return;
    }
    let ground = p.v - spin(body).cross(p.r);
    let ahead = drive_ahead(p);
    // a rover's heading is the way its drive direction points (`Drive::roll_ref` turns it back)
    let heading = flight::heading_of(p.r, ahead);
    p.drive.heading_rad = if p.level {
        heading
    } else {
        let [fx, fz] = p.drive.forward;
        (heading - fx.atan2(fz) + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU)
    };
    p.drive.speed_mps = ground.dot(ahead);
    p.drive.lateral_mps = ground.dot(ahead.cross(p.r.normalized()).normalized());
    // turning right (clockwise seen from above) is positive
    if !p.landed {
        p.drive.yaw_rate_rad_s = -(p.angvel + p.facing * p.roll_rate).dot(p.r.normalized());
    }
}

impl Structure {
    /// Prepare water and suspension forces before the common flight integrator.
    pub fn configure_surface(
        &mut self,
        p: &mut Powered,
        body: &Body,
        terrain: Option<&ose_data::terrain::TerrainMap>,
        ut: f64,
        dt: f64,
        propulsion: &mut Propulsion,
    ) {
        self.surface_loads.clear();
        self.water_strikes.clear();
        self.jets.clear();
        let grounded = self
            .suspension_compression_m
            .iter()
            .filter(|&&c| c > 0.0)
            .count();
        self.suspension_compression_m.fill(0.0);
        propulsion.per_part_contacts = true;
        p.splashed = false;
        p.ground_contact = false;
        if p.crashed || p.ground_anchored {
            return;
        }
        let mass = propulsion.mass;
        let frame = flight::vessel_basis(p);
        // engine exhaust blasting the craft's own parts: heat (taken up by the next heat step) and a push
        for push in self.exhaust_blast(p.throttle) {
            let r = self.rigid.rest_position(push.part) + push.offset_m - mass.centre_m;
            propulsion.force_kn = propulsion.force_kn + push.force_kn;
            propulsion.torque_knm = propulsion.torque_knm + r.cross(push.force_kn);
            self.surface_loads.push(PartForce {
                force_kn: world(frame, push.force_kn),
                ..push
            });
        }
        let up = p.r.normalized();
        let gravity = body.mu / p.r.length_squared();
        let omega = p.angvel + p.facing * p.roll_rate;
        // each wheel's share of the craft where it rests (`Drive::load_shares`, no acceleration), in the
        // order the drive lists its wheels
        let rest_shares = {
            let mut d = p.drive.clone();
            d.acceleration_mps2 = [0.0, 0.0];
            d.pitch_rad = d.rest_pitch_rad;
            d.load_shares(p.mass_t, gravity)
        };
        let drive_wheels: Vec<usize> = (0..self.rigid.len())
            .filter(|&i| {
                self.rigid.present[i]
                    && self.gear_out[i]
                    && self.gear_defs[i]
                        .as_ref()
                        .is_some_and(|g| !g.leg && g.radius_m > 0.0)
            })
            .collect();
        let wheel_share = |i: usize| {
            (drive_wheels.len() == rest_shares.len())
                .then(|| drive_wheels.iter().position(|&k| k == i))
                .flatten()
                .map(|k| rest_shares[k])
                .filter(|s| *s > 0.0)
        };
        let gear_count = (0..self.rigid.len())
            .filter(|&i| {
                self.rigid.present[i]
                    && self.gear_out[i]
                    && self.gear_defs[i]
                        .as_ref()
                        .is_some_and(|g| g.suspension_m > 0.0)
            })
            .count()
            .max(1);
        for i in (0..self.rigid.len()).filter(|&i| self.rigid.present[i]) {
            let (centre, half) = self.part_box(i);
            let offset = centre - mass.centre_m;
            let at = p.r + world(frame, offset);
            let applied_water = std::mem::take(&mut self.water_pending[i]);
            let was_wet = std::mem::replace(&mut self.in_water[i], false);
            if let Some(ocean) = &body.ocean {
                let water = body.radius_m;
                // Land and built facilities displace the water, too.
                if solid_radius(body, terrain, at, ut) < water - 1e-5 {
                    // how deep each corner of the part's bounds is (`CollectPartBoundsAndDepths`)
                    let origin = self.rigid.rest_position(i);
                    let rotate =
                        |v| crate::rigid::to_vessel(crate::aero::rotate(self.part_rot[i], v));
                    let water_corners = self.water_bounds[i].map(rotate);
                    let depths = water_corners
                        .map(|c| water - (p.r + world(frame, origin - mass.centre_m + c)).length());
                    let min_depth = depths.iter().copied().fold(f64::INFINITY, f64::min);
                    let max_depth = depths.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    if max_depth > 0.0 {
                        p.landed = false;
                        p.splashed = true;
                        self.in_water[i] = true;
                        let ws = crate::water::settings();
                        // the vessel's own surface motion, as the original takes it for every part
                        let v_srf = p.v - spin(body).cross(p.r);
                        let speed = v_srf.length();
                        let crash_axis = propulsion
                            .water_reference
                            .map(|f| f.axis(self.buoyancy_center_m[i]))
                            .unwrap_or(up);
                        let down = if speed > 0.0 {
                            v_srf.dot(-crash_axis) / speed
                        } else {
                            1.0
                        };
                        let dot_abs = if speed > 0.0 { down.abs() } else { 1.0 };
                        // Striking the water: the part breaks if the vessel comes down (or a tenth of its
                        // speed) faster than 1.2 times the part's crash tolerance.
                        let tolerance = if self.crash_tolerance[i] > 0.0 {
                            self.crash_tolerance[i]
                        } else {
                            flight::CRASH_SPEED_MPS
                        };
                        if !was_wet && crate::water::breaks_on_entry(speed, down * speed, tolerance)
                        {
                            self.water_strikes
                                .push((i, (ws.min_crash_mult * speed).max(down * speed)));
                        }
                        let density = ocean.density.max(0.0);
                        let submerged = crate::water::submerged_share(min_depth, max_depth);
                        let displaced_t = self.displacement_m3[i]
                            * density
                            * ws.buoyancy_scalar
                            * self.buoyancy[i]
                            * submerged;
                        let buoyancy = up * (displaced_t * gravity);
                        let at_part = crate::water::force_point(
                            water_corners,
                            depths,
                            rotate(self.buoyancy_center_m[i]),
                        );
                        // the water slows each part as a damping of its own motion
                        let part_mass = self.rigid.masses_t[i].max(1e-6);
                        let horizontal = (v_srf - up * v_srf.dot(up)).length();
                        let steering = p.rotation_input.length_squared();
                        let entering = !was_wet;
                        let dir = if speed > 0.0 {
                            local(frame, v_srf) * (1.0 / speed)
                        } else {
                            DVec3::ZERO
                        };
                        let mach = speed / 340.0;
                        let damping = {
                            let me = &*self;
                            let mut state = me.water_drag[i];
                            let damping = state.step(
                                speed,
                                horizontal,
                                dot_abs,
                                entering,
                                steering,
                                || me.area_drag_along(i, dir, mach),
                                submerged,
                                part_mass,
                                density,
                                dt,
                            );
                            self.water_drag[i] = state;
                            damping
                        };
                        self.water_pending[i] = crate::water::PendingWater {
                            force_local: local(frame, buoyancy),
                            point: at_part,
                            damping,
                        };
                    }
                }
            }
            let buoyancy = world(frame, applied_water.force_local);
            let origin = self.rigid.rest_position(i);
            let arm = world(frame, origin + applied_water.point - mass.centre_m);
            let part_centre = self.rigid.rest_mass_position(i);
            let part_arm = world(frame, part_centre - mass.centre_m);
            let v_part = p.v + omega.cross(part_arm) - spin(body).cross(p.r + part_arm);
            let part_mass = self.rigid.masses_t[i].max(1e-6);
            let c = applied_water.damping.linear;
            let drag = crate::water::damping_force(
                v_part,
                buoyancy - up * (part_mass * gravity),
                part_mass,
                c,
                dt,
            );
            let mut torque = arm.cross(buoyancy) + part_arm.cross(drag);
            if let Some(ca) = applied_water.damping.angular {
                let own = self.part_own_inertia(i);
                torque = torque
                    + world(frame, own.apply(local(frame, omega - spin(body))))
                        * (-ca / (1. + ca * dt));
            }
            propulsion.environment_force_kn = propulsion.environment_force_kn + buoyancy + drag;
            propulsion.environment_torque_knm = propulsion.environment_torque_knm + torque;
            if buoyancy.length_squared() > 0. {
                self.surface_loads.push(PartForce {
                    part: i,
                    force_kn: buoyancy,
                    offset_m: applied_water.point,
                });
            }
            if drag.length_squared() > 0. {
                self.surface_loads.push(PartForce {
                    part: i,
                    force_kn: drag,
                    offset_m: part_centre - origin,
                });
            }
            if self.gear_out[i] {
                if let Some(gear) = &self.gear_defs[i] {
                    let n = normal(body, terrain, at, ut);
                    let nl = local(frame, n);
                    // the lowest point of the gear's box along the ground normal; an axis lying flat to the
                    // ground keeps the foot centred on it (`signum` of 0.0 is 1.0, which put a level leg's
                    // foot on a corner, off the craft's axis, and let foot friction rock it)
                    let lowest = |n: f64| if n.abs() < 1e-6 { 0.0 } else { n.signum() };
                    let bottom = centre
                        + DVec3::new(
                            -half.x * lowest(nl.x),
                            -half.y * lowest(nl.y),
                            -half.z * lowest(nl.z),
                        );
                    // a wheel stands on its collider's rim, under its hub along the ground's normal
                    let bottom = if self.part_ids[i].starts_with("wheel_") {
                        // a rover wheel is Unity's WheelCollider: a ray down its suspension axis, the
                        // part's -Y, meeting the ground a radius below the hub along it. Tilted, the ray
                        // lands behind the tyre's lowest point: braked onto its nose, the strike truck pivots
                        // there, its weight nearly over its front wheels at 45°, and goes over
                        self.wheel_hub(i)
                            - crate::rigid::to_vessel(crate::aero::rotate(
                                self.part_rot[i],
                                DVec3::new(0.0, 1.0, 0.0),
                            )) * gear.radius_m
                    } else if self.is_wheel(i) {
                        self.wheel_hub(i) - nl * gear.radius_m
                    } else {
                        bottom
                    };
                    let arm = world(frame, bottom - mass.centre_m);
                    let foot = p.r + arm;
                    let compression =
                        (solid_radius(body, terrain, foot, ut) - foot.length()).max(0.0);
                    self.suspension_compression_m[i] = compression.min(gear.suspension_m);
                    let speed = (p.v + omega.cross(arm) - spin(body).cross(foot)).dot(n);
                    // a wheel's spring carries its share of the craft where it rests, pushed in as far as
                    // KSP2's sits (`flight::static_sag`); a leg's settles at half its travel under an even share
                    let (sprung, sag) = match (gear.leg, wheel_share(i)) {
                        (false, Some(share)) => (
                            share,
                            gear.suspension_m * crate::flight::static_sag(&self.part_ids[i]),
                        ),
                        _ => (mass.mass_t / gear_count as f64, 0.5 * gear.suspension_m),
                    };
                    let push = match (gear.leg, wheel_share(i)) {
                        // a wheel on KSP2's automatic spring (`WheelSpring`): spring times depth, damper
                        // against the rate it is pushed in, no further than its travel
                        // (rover wheels for now: the planes' gear keep the spring their runway runs are
                        // matched on)
                        (false, Some(_))
                            if compression > 0.0 && self.part_ids[i].starts_with("wheel_") =>
                        {
                            // Unity's WheelCollider casts along its suspension axis, the part's -Y: tilted
                            // from the ground's normal its spring is pushed in further for the same depth and
                            // bottoms out sooner, carrying the ground's push only by its cosine (strike truck
                            // "-springs": on its nose at 45° the front wheels sat at 0.48 travel taking 39 kN,
                            // 250 kN/m × 0.21 m × cos 45°)
                            let axis = world(
                                frame,
                                crate::rigid::to_vessel(crate::aero::rotate(
                                    self.part_rot[i],
                                    DVec3::new(0.0, 1.0, 0.0),
                                )),
                            );
                            let cos = axis.normalized().dot(n).clamp(0.2, 1.0);
                            let along = (compression / cos).min(gear.suspension_m);
                            let (k, d) = self.wheel_springs[i].step(
                                &gear.spring,
                                p.part_control(i).wheel_suspension_manual,
                                gear.suspension_m,
                                along / gear.suspension_m.max(1e-6),
                                mass.mass_t,
                                gravity / ose_data::G0,
                                // (last step's; SuspensionLoadBalancer shares the craft by one when no
                                // wheel was on the ground: a craft just set down sizes its first spring
                                // for all of it, which sets its spring tweak and leaves the damper there,
                                // 5 on the Inquisitive Rover's wheels all through strike roverline)
                                grounded.max(1),
                                dt,
                            );
                            k * along * cos - d * speed
                        }
                        _ => suspension_force(
                            compression,
                            speed,
                            gear.suspension_m,
                            sag,
                            sprung,
                            gravity,
                            dt,
                        ),
                    };
                    let force = n * push;
                    // the foot grips the ground: friction against its sliding, up to `FrictionLimit` times
                    // the load, rising from nothing over the first `FrictionAdherent` m/s of slide
                    // (VehiclePhysics' friction curve on the original's legs), never more than stops
                    // the foot's share of the craft this tick
                    // (a wheel's damper may pull, as Unity's WheelCollider's does, but it carries no load then)
                    let load = push.max(0.0);
                    let foot_v = p.v + omega.cross(arm) - spin(body).cross(foot);
                    let slide = foot_v - n * foot_v.dot(n);
                    let slide_mps = slide.length();
                    // only a leg's foot: a wheel rolls, its grip is the tyre's (`wheels`), and a wheel
                    // that scrubbed here held a plane on the runway with its full load (T41)
                    let grip = if gear.leg && load > 0.0 && slide_mps > 1e-9 {
                        let along = local(frame, slide * (1.0 / slide_mps));
                        let inverse = inverse_effective_mass(mass, local(frame, arm), along);
                        let stop = slide_mps / (dt * inverse * gear_count as f64);
                        let mu =
                            LEG_FRICTION_LIMIT * (slide_mps / LEG_FRICTION_ADHERENT_MPS).min(1.0);
                        slide * (-(mu * load).min(stop) / slide_mps)
                    } else {
                        DVec3::ZERO
                    };
                    // a wheel's tyre in the flight step (on the ground the drive runs it): the same tyre
                    // (`DriveWheel::tyre_step`) at its own contact, under the load its spring carries
                    let k = drive_wheels.iter().position(|&k| k == i);
                    let grip = match k {
                        Some(k)
                            if !gear.leg
                                && !p.landed
                                && load > 0.0
                                && drive_wheels.len() == p.drive.wheels.len() =>
                        {
                            let up = n;
                            // a plane drives along its nose; a rover (standing, its nose up) along its
                            // drive direction
                            let ahead = drive_ahead(p);
                            let ahead = (ahead - up * ahead.dot(up)).normalized();
                            let right = ahead.cross(up).normalized();
                            let ground = crate::wheels::TyreGround {
                                throttle: p.drive.throttle.clamp(-1.0, 1.0)
                                    * p.drive.powered.clamp(0.0, 1.0),
                                steer: p.drive.steer,
                                brakes: p.drive.brakes,
                                g: gravity,
                                gee: gravity / ose_data::G0,
                                // gravity along the ground here, which the tyres hold at a crawl
                                slope_acc: {
                                    let vert = p.r.normalized();
                                    let along = (vert - up * vert.dot(up)) * -gravity;
                                    [along.dot(ahead), along.dot(right)]
                                },
                            };
                            let vb = [foot_v.dot(ahead), foot_v.dot(right)];
                            // bottomed out, a gear wheel still carries what its hard stop takes, on its tyre.
                            // A rover wheel on KSP2's automatic spring grips on its spring alone, k × travel at
                            // most, as Unity's WheelCollider does: the strike truck's front wheels, bottomed out
                            // braking onto its nose, reported 98 kN at most, its 243 kN/m spring over 0.44 m
                            // (counting the hard stop too, ours took 250 kN each and threw the truck off its feet)
                            let carried = if self.part_ids[i].starts_with("wheel_") {
                                load
                            } else {
                                load + self.wheel_bottom_kn[i]
                            };
                            let (f, _) =
                                p.drive.wheels[k].tyre_step(&ground, vb, carried / gravity, dt);
                            ahead * f[0] + right * f[1]
                        }
                        _ => grip,
                    };
                    if compression > 0.0 {
                        p.ground_contact = true;
                    }
                    let force = force + grip;
                    propulsion.environment_force_kn = propulsion.environment_force_kn + force;
                    // a rover wheel's tyre pushes where its WheelCollider's ray meets the ground (VPP
                    // applies it at `hit.point`), not at the tyre's foot hung out at full travel below it
                    let pushed_at = if self.part_ids[i].starts_with("wheel_") {
                        arm + n * compression
                    } else {
                        arm
                    };
                    propulsion.environment_torque_knm =
                        propulsion.environment_torque_knm + pushed_at.cross(force);
                    if force.length_squared() > 0.0 {
                        self.surface_loads.push(PartForce {
                            part: i,
                            force_kn: force,
                            offset_m: bottom - self.rigid.rest_position(i),
                        });
                    }
                }
            }
        }
        drive_reads_body(p, body);
    }

    /// Sweep each part's box corners, then resolve accumulated normal/friction impulses at the contact.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_surface(
        &mut self,
        before: &Powered,
        p: &mut Powered,
        body: &Body,
        terrain: Option<&ose_data::terrain::TerrainMap>,
        ut: f64,
        dt: f64,
        out: &mut StepOutcome,
    ) {
        self.wheel_bottom_kn.fill(0.0);
        if p.crashed || p.ground_anchored || dt <= 0.0 {
            return;
        }
        // another craft's hull under this one is solid too (`Universe::crafts_find_decks`)
        let deck = before
            .deck
            .filter(|_| !before.walker)
            .map(|d| d.radius_m)
            .unwrap_or(f64::NEG_INFINITY);
        let deck_mass = before.deck.map(|d| d.part_mass_t).unwrap_or(0.0);
        let on_deck = |r: DVec3, t: f64| deck > solid_radius(body, terrain, r, t);
        let support = |r: DVec3, t: f64| solid_radius(body, terrain, r, t).max(deck);
        for (i, speed) in std::mem::take(&mut self.water_strikes) {
            out.crashed = true;
            out.impact_mps = out.impact_mps.max(speed);
            if !out.contact_damage.contains(&i) {
                out.contact_damage.push(i);
            }
        }
        if before.landed {
            // The rolling/parked proxy changes pitch on the runway. Seat its current rotated bounds
            // on the support plane before the first airborne sweep, so rotating the nose does not
            // create a fictitious high-speed tail strike from an overlapping initial pose.
            let up = p.r.normalized();
            let centre = self.mass_properties().centre_m;
            if p.level || p.tipped || p.walker || before.deck.is_some() {
                let f = flight::vessel_basis(p);
                let lowest = (0..self.rigid.len())
                    .filter(|&i| self.rigid.present[i])
                    .flat_map(|i| {
                        let sag = self.rest_sag_m(i);
                        self.ground_points(i)
                            .into_iter()
                            .map(move |q| world(f, q - centre).dot(up) + sag)
                    })
                    .fold(f64::INFINITY, f64::min);
                let radius = support(p.r, ut + dt) - lowest;
                if p.r.length() < radius {
                    p.r = up * radius;
                }
                return;
            }
            // An upright craft rests on the ground under each of its corners, not under its centre: on a
            // slope KSP2's colliders hold its uphill side up and it settles flush with the ground (or falls
            // over when its centre of mass is past its footprint), where the centre alone left the uphill
            // rim of an engine bell buried in the hillside.
            let gap = |p: &Powered| {
                let f = flight::vessel_basis(p);
                (0..self.rigid.len())
                    .filter(|&i| self.rigid.present[i])
                    .flat_map(|i| {
                        let sag = self.rest_sag_m(i);
                        self.ground_points(i)
                            .into_iter()
                            .map(move |q| (q - centre, sag))
                    })
                    .map(|(q, sag)| {
                        let at = p.r + world(f, q);
                        at.length() - support(at, ut + dt) + sag
                    })
                    .fold(f64::INFINITY, f64::min)
            };
            let before_gap = gap(p);
            let normal = flight::ground_normal(body, terrain, p.r, ut + dt);
            let slope = normal.dot(up).clamp(-1.0, 1.0).acos();
            if p.ground_clearance_m > 0.0 && slope.tan() > p.footprint_m / p.ground_clearance_m {
                // too steep to stand on: it leaves the ground's hold and topples downhill
                let downhill = normal - up * normal.dot(up);
                p.landed = false;
                if downhill.length() > 1e-9 {
                    p.angvel = up.cross(downhill.normalized()) * SLOPE_TOPPLE_RAD_S;
                }
                return;
            }
            // the flight step turned it toward the slope (`flight::SLOPE_SETTLE_RAD_S`) and stood it on the
            // ground under its centre: seat its lowest corner on the ground (only lifted, once it lifts off)
            if before_gap < 0.0 || p.landed {
                p.r = up * (p.r.length() - before_gap);
            }
            return;
        }
        let mass = self.mass_properties();
        let old_frame = flight::vessel_basis(before);
        let mut frame = flight::vessel_basis(p);
        let mut hit = 1.0_f64;
        let mut contacts = Vec::new();
        let mut crossed = false;
        // parts still on the ground they met last step: KSP2 checks a part's crash tolerance only as it strikes
        // (`PartBehavior.OnCollisionEnter`), not while it slides along or rests on the ground
        let mut touching_before = vec![false; self.rigid.len()];
        let met_before = std::mem::replace(&mut self.on_ground, vec![false; self.rigid.len()]);
        let ceiling = (body.radius_m + terrain.map(|t| t.max_m.max(0.0)).unwrap_or(0.0)).max(
            body.site
                .as_ref()
                .map(|s| s.surface_radius_bound(body.radius_m))
                .unwrap_or(body.radius_m),
        );
        for i in (0..self.rigid.len()).filter(|&i| self.rigid.present[i]) {
            let (centre, _) = self.part_box(i);
            let points = self.ground_points(i);
            // a part whose every point stays clear of the ground through the step cannot touch it
            let reach_m = points
                .iter()
                .map(|q| (*q - centre).length())
                .fold(0.0, f64::max)
                + 0.05;
            let from_c = before.r + world(old_frame, centre - mass.centre_m);
            let to_c = p.r + world(frame, centre - mass.centre_m);
            let step_m = (to_c - from_c).length();
            if from_c.length().min(to_c.length()) > ceiling + step_m + reach_m {
                continue;
            }
            let travel = if self.gear_out[i] {
                self.gear_defs[i]
                    .as_ref()
                    .map(|g| g.suspension_m)
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            for point in points {
                let offset = point - mass.centre_m;
                let from = before.r + world(old_frame, offset);
                let to = p.r + world(frame, offset);
                let distance = (to - from).length();
                if from.length().min(to.length()) > ceiling + distance {
                    continue;
                }
                let from_clearance = from.length() - support(from, ut) + travel;
                if met_before[i] && from_clearance <= RESTING_GAP_M {
                    touching_before[i] = true;
                }
                let to_clearance = to.length() - support(to, ut + dt) + travel;
                if from_clearance < 0.0 && to_clearance > from_clearance + 1e-8 {
                    continue;
                }
                // The hard stop lies one suspension travel below the extended foot.
                contacts.push((i, offset, travel));
                if let Some(t) = crate::contact::sweep(distance, |t| {
                    let r = from + (to - from) * t;
                    r.length() - support(r, ut + dt * t) + travel
                }) {
                    hit = hit.min(t);
                    crossed = true;
                }
            }
        }
        if !crossed {
            return;
        }
        p.r = before.r + (p.r - before.r) * hit;
        p.facing = (before.facing + (p.facing - before.facing) * hit).normalized();
        let top = old_frame.2 + (frame.2 - old_frame.2) * hit;
        flight::set_vessel_top(p, (top - p.facing * top.dot(p.facing)).normalized());
        frame = flight::vessel_basis(p);
        // At landing speeds, corners that will reach the ground within the rest of this step take part too, as
        // speculative contacts (PhysX's): a craft coming down on a slope meets it with both rims in one solve, instead of
        // its uphill rim alone flinging it round before the downhill one touches.
        let rest_dt = (dt * (1.0 - hit)).max(1e-6);
        let reach = {
            let v = p.v - spin(body).cross(p.r);
            let w = (p.angvel + p.facing * p.roll_rate).length();
            // a crash is struck corner by corner: speculation would slow it before it lands
            let gentle = v.length() < flight::CRASH_SPEED_MPS;
            move |r: DVec3| {
                if gentle {
                    (v.length() + w * r.length()) * rest_dt
                } else {
                    0.0
                }
            }
        };
        contacts.retain(|&(_, r, travel)| {
            let at = p.r + world(frame, r);
            at.length() - support(at, ut + hit * dt) + travel <= 0.01 + reach(r)
        });
        if contacts.is_empty() {
            return;
        }
        let mut velocity = local(frame, p.v - spin(body).cross(p.r));
        let mut omega = local(frame, p.angvel + p.facing * p.roll_rate);
        let w_before_contact = p.angvel + p.facing * p.roll_rate;
        let mut impulses = vec![DVec3::ZERO; contacts.len()];
        let mut impact = 0.0_f64;
        let mut normal_impact = 0.0_f64;
        let mut deepest = 0.0_f64;
        // Accumulated impulses can be released in later iterations; a symmetric landing cannot
        // gain a spurious torque merely because one corner was visited first.
        let mut normals = Vec::new();
        let mut targets = Vec::new();
        let mut frictions = Vec::new();
        for &(i, r, travel) in &contacts {
            let at = p.r + world(frame, r);
            let n = if on_deck(at, ut + hit * dt) {
                // another craft's hull: part on part, both Unity's default material
                frictions.push(crate::collide::FRICTION);
                local(frame, at.normalized())
            } else {
                frictions.push(ground_friction(body, at, ut + hit * dt));
                local(frame, normal(body, terrain, at, ut + hit * dt))
            };
            normals.push(n);
            let gap = at.length() - support(at, ut + hit * dt) + travel;
            if gap > 0.01 {
                // not touching yet: it may close the gap this step, no faster
                targets.push(-(gap - 0.01) / rest_dt);
                continue;
            }
            let v = velocity + omega.cross(r);
            self.on_ground[i] = true;
            normal_impact = normal_impact.max((-v.dot(n)).max(0.0));
            let speed = if self.gear_out[i] && self.gear_defs[i].is_some() {
                (-v.dot(n)).max(0.0)
            } else {
                v.length()
            };
            impact = impact.max(speed);
            let tolerance = if self.crash_tolerance[i] > 0.0 {
                self.crash_tolerance[i]
            } else {
                flight::CRASH_SPEED_MPS
            };
            // on another craft's hull a part breaks as part on part (KSP2 `IsSurvivableCrash`)
            // only as it strikes: a part already on the ground slides or rests on it (`OnCollisionEnter`)
            let breaks = if touching_before[i] {
                false
            } else if on_deck(at, ut + hit * dt) {
                crate::collide::crash_breaks(speed, deck_mass, tolerance)
            } else {
                speed > tolerance
            };
            if breaks {
                out.crashed = true;
                if !out.contact_damage.contains(&i) {
                    out.contact_damage.push(i);
                }
            }
            // A part struck well over its tolerance breaks without slowing the rest of the craft, which
            // strikes with its next layer as it reaches the ground; one struck barely over it breaks and
            // the craft stops on it (KSP2 crash drops, `flight::CRASH_PASS_THROUGH_MPS`).
            targets.push(
                if breaks && speed - tolerance > flight::CRASH_PASS_THROUGH_MPS {
                    v.dot(n).min(0.0)
                } else {
                    0.0
                },
            );
            if !breaks {
                deepest = deepest.max(support(at, ut + hit * dt) - at.length() - travel);
            }
        }
        for _ in 0..24 {
            for (j, &(i, r, _)) in contacts.iter().enumerate() {
                let n = normals[j];
                let v = velocity + omega.cross(r);
                let old_n = impulses[j].dot(n);
                let new_n =
                    (old_n + (targets[j] - v.dot(n)) / inverse_effective_mass(mass, r, n)).max(0.0);
                let tangent = v - n * v.dot(n);
                let mut friction = impulses[j] - n * old_n;
                // a wheel rolls: what grips the ground along it is its tyre (`DriveWheel::tyre_step`, in
                // `configure_surface`), not the part's own sliding friction
                if self.is_wheel(i) {
                    friction = DVec3::ZERO;
                } else if tangent.length() > 1e-10 {
                    let d = tangent.normalized();
                    friction =
                        friction - d * (tangent.length() / inverse_effective_mass(mass, r, d));
                }
                let cap = frictions[j] * new_n;
                if friction.length() > cap {
                    friction = friction * (cap / friction.length());
                }
                let next = n * new_n + friction;
                let delta = next - impulses[j];
                velocity = velocity + delta * (1.0 / mass.mass_t);
                omega = omega + mass.inertia.solve(r.cross(delta));
                impulses[j] = next;
            }
        }
        // Correct initial overlap, including a bottomed-out suspension. Keep attitude and angular impulse.
        p.r = p.r + p.r.normalized() * deepest.max(0.0);
        p.v = spin(body).cross(p.r) + world(frame, velocity);
        let w = world(frame, omega);
        p.roll_rate = w.dot(p.facing);
        p.angvel = w - p.facing * p.roll_rate;
        out.angvel = w;
        out.angular_accel = out.angular_accel + (w - w_before_contact) * (1.0 / dt);
        out.normal_impact_mps = normal_impact;
        out.impact_mps = impact;
        out.touched_down = true;
        for (j, &(part, _, _)) in contacts.iter().enumerate() {
            if self.is_wheel(part) {
                self.wheel_bottom_kn[part] += impulses[j].dot(normals[j]).max(0.0) / dt;
            }
        }
        for (&(part, r, _), impulse) in contacts.iter().zip(impulses) {
            if impulse.length_squared() > 1e-16 {
                self.surface_loads.push(PartForce {
                    part,
                    force_kn: world(frame, impulse) * (1.0 / dt),
                    offset_m: r + mass.centre_m - self.rigid.rest_position(part),
                });
            }
        }
        let remaining = dt * (1.0 - hit);
        let top = flight::vessel_top(p);
        p.r = p.r + p.v * remaining;
        p.facing = flight::rotate(p.facing, w, remaining).normalized();
        p.roll_rate = w.dot(p.facing);
        p.angvel = w - p.facing * p.roll_rate;
        flight::set_vessel_top(p, flight::rotate(top, w, remaining));
        let end_frame = flight::vessel_basis(p);
        let penetration = (0..self.rigid.len())
            .filter(|&i| self.rigid.present[i] && !out.contact_damage.contains(&i))
            .flat_map(|i| {
                let travel = if self.gear_out[i] {
                    self.gear_defs[i]
                        .as_ref()
                        .map(|g| g.suspension_m)
                        .unwrap_or(0.0)
                } else {
                    0.0
                };
                self.ground_points(i)
                    .into_iter()
                    .map(move |q| (q - mass.centre_m, travel))
            })
            .map(|(r, travel)| {
                let at = p.r + world(end_frame, r);
                support(at, ut + dt) - at.length() - travel
            })
            .fold(0.0, f64::max);
        p.r = p.r + p.r.normalized() * penetration;
        let up = p.r.normalized();
        let aligned = if p.level && !p.drive.wheels.is_empty() {
            // a level craft on its wheels comes to rest at the pitch it stands at (the drive lays it there once
            // landed): rocking on its springs after braking, it slows at each end of its swing without resting
            // there, or it would snap level from 9° nose up
            (p.facing.dot(up).clamp(-1.0, 1.0).asin() - p.drive.rest_pitch_rad).abs()
                < 1.5_f64.to_radians()
        } else if p.level {
            p.facing.dot(up).abs() < 0.2
        } else {
            p.facing.dot(up) > 0.98
        };
        let lean = if p.level {
            p.facing.dot(up).abs().asin()
        } else {
            p.facing.dot(up).clamp(-1.0, 1.0).acos()
        };
        p.tipped = lean.tan().abs() > p.footprint_m / p.ground_clearance_m.max(0.1);
        // A craft lying on its side comes to rest only where it can: with its centre of mass over the ground it
        // touches and the slope within its grip. A tank across a hillside rolls on down it, as on KSP2's
        // colliders, instead of stopping dead where it first lay still for a tick.
        let at_rest = !p.tipped || p.level || p.walker || {
            let ground: Vec<DVec3> = (0..self.rigid.len())
                .filter(|&i| self.rigid.present[i] && !out.contact_damage.contains(&i))
                .flat_map(|i| {
                    let sag = self.rest_sag_m(i);
                    self.ground_points(i)
                        .into_iter()
                        .map(move |q| (q - mass.centre_m, sag))
                })
                .map(|(q, sag)| (p.r + world(end_frame, q), sag))
                .filter(|&(at, sag)| at.length() - support(at, ut + dt) + sag < RESTING_GAP_M)
                .map(|(at, _)| at - p.r)
                .collect();
            let normal = flight::ground_normal(body, terrain, p.r, ut + dt);
            let slope = normal.dot(up).clamp(-1.0, 1.0).acos();
            slope.tan() <= ground_friction(body, p.r, ut + dt) && over_support(&ground, up)
        };
        // a level craft on its wheels rests only once it has stopped (`flight::ROLLING_REST_MPS`)
        let along_ground = {
            let v = velocity - local(frame, up) * velocity.dot(local(frame, up));
            v.length()
        };
        let stopped = p.drive.wheels.is_empty()
            || (along_ground < flight::ROLLING_REST_MPS && p.drive.throttle == 0.0);
        p.landed = out.contact_damage.is_empty()
            && at_rest
            && stopped
            && (aligned || p.tipped)
            && omega.length() < 0.1
            && velocity.dot(local(frame, up)).abs() < 0.1;
        if p.landed {
            p.angvel = DVec3::ZERO;
            p.roll_rate = 0.0;
        }
        drive_reads_body(p, body);
        p.crashed = out.crashed;
        if p.crashed {
            p.throttle = 0.0;
        }
        if out.touched_down {
            p.coasting_since = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(two_parts: bool) -> (Structure, Powered, Body) {
        let (mut craft, mut defs, res) = crate::structure::test_capsule(false);
        craft.parts.truncate(1);
        craft.parts[0].local_position = DVec3::ZERO;
        craft.parts[0].resources.clear();
        craft.parts[0].local_rotation = ose_data::craft::Quat {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        };
        craft.stages.clear();
        let def = defs
            .iter_mut()
            .find(|d| d.id == craft.parts[0].part_id)
            .unwrap();
        def.mass_t = 2.0;
        def.mass_offset_m = DVec3::ZERO;
        def.flight_geometry = Default::default();
        def.resource_containers.clear();
        def.engines.clear();
        def.electric = Default::default();
        def.reaction_wheel_torque_knm = 0.0;
        def.reaction_wheel_axes_knm = None;
        def.crash_tolerance = 1000.0;
        def.bounds = Some(ose_data::PartBounds {
            center_m: DVec3::ZERO,
            size_m: DVec3::new(2.0, 2.0, 2.0),
        });
        def.drag_cubes[0].size = DVec3::new(2.0, 2.0, 2.0);
        def.drag_cubes[0].center = DVec3::ZERO;
        // a solid box: it displaces its whole 8 m^3
        def.drag_cubes[0].area = [4.0; 6];
        def.buoyancy = 1.0;
        def.buoyancy_center_m = DVec3::ZERO;
        if two_parts {
            let mut child = craft.parts[0].clone();
            child.parent = Some(0);
            child.local_position = DVec3::new(0.0, -2.0, 0.0);
            child.own_node = None;
            child.parent_node = None;
            craft.parts.push(child);
        }
        let mut st = Structure::build(&craft, &defs, &res);
        // these are 2 m boxes, not the capsule's model
        st.drop_model_hulls();
        let radius = 1_000_000.0;
        let body = Body {
            id: "Test".into(),
            mu: 10.0 * radius * radius,
            mass_kg: 0.0,
            radius_m: radius,
            soi_radius_m: None,
            rotation_period_s: 0.0,
            initial_rotation_deg: 0.0,
            max_terrain_height_m: 0.0,
            is_star: false,
            site: None,
            ocean: None,
        };
        let mut p = Powered::new(
            flight::FlightSpec {
                stages: vec![flight::StageSpec::default()],
                drag_area_m2: 0.0,
                drag_cd: 0.0,
            },
            DVec3::new(0.0, radius + 5.0, 0.0),
            DVec3::ZERO,
            false,
        );
        p.facing = DVec3::new(0.0, 1.0, 0.0);
        p.attitude = flight::Attitude::Free;
        p.controlled = false;
        st.sync(&mut p);
        (st, p, body)
    }

    fn step(
        st: &mut Structure,
        p: &mut Powered,
        body: &Body,
        terrain: Option<&ose_data::terrain::TerrainMap>,
        dt: f64,
    ) -> StepOutcome {
        let env = flight::EngineEnvironment::default();
        let mut engine = st.propulsion(p, env, dt);
        st.configure_actuators(p, env, &mut engine);
        st.configure_surface(p, body, terrain, 0.0, dt, &mut engine);
        let before = p.clone();
        let mut out =
            flight::integrate_with_propulsion(p, body, None, terrain, 0.0, dt, Some(engine));
        st.resolve_surface(&before, p, body, terrain, 0.0, dt, &mut out);
        out
    }

    #[test]
    fn symmetric_contacts_stop_without_spin_and_load_the_struck_parts_joint() {
        let (mut st, mut p, body) = fixture(true);
        p.r.y = body.radius_m + 2.01;
        p.v = DVec3::new(0.0, -2.0, 0.0);
        let out = step(&mut st, &mut p, &body, None, 0.02);
        assert!(out.touched_down && !out.crashed);
        assert!(
            p.angvel.length() < 0.001 && p.roll_rate.abs() < 0.001,
            "{p:?}"
        );
        assert!(p.v.length() < 0.001);
        assert!(st.surface_loads.iter().all(|f| f.part == 1));
        let impulse = st
            .surface_loads
            .iter()
            .fold(DVec3::ZERO, |s, f| s + f.force_kn)
            * 0.02;
        assert!((impulse.y - 4.0 * 2.2).abs() < 0.001);
        st.apply(&p, &out, 0.02);
        assert!(
            st.rigid.links.iter().any(|l| l.force_kn > 10.0),
            "ground reactions must reach joints even on a landed craft"
        );
        assert!(st.surface_loads.is_empty(), "an impulse is consumed once");
    }

    #[test]
    fn an_edge_impact_turns_the_hull_and_dissipates_energy() {
        let (mut st, mut p, body) = fixture(false);
        let angle = 0.3_f64;
        p.facing = DVec3::new(angle.sin(), angle.cos(), 0.0);
        p.r.y = body.radius_m + angle.sin() + angle.cos() + 0.01;
        p.v = DVec3::new(0.0, -3.0, 0.0);
        let before = p.clone();
        let out = step(&mut st, &mut p, &body, None, 0.02);
        assert!(out.touched_down && !out.crashed);
        assert!(
            p.angvel.length() > 0.2,
            "off-centre reaction must turn the hull"
        );
        let mass = st.mass_properties();
        let f = flight::vessel_basis(&p);
        let w = local(f, p.angvel + p.facing * p.roll_rate);
        let energy = 0.5 * p.mass_t * p.v.length_squared() + 0.5 * w.dot(mass.inertia.apply(w));
        let incoming = 0.5 * p.mass_t * (before.v + DVec3::new(0.0, -0.2, 0.0)).length_squared();
        assert!(
            energy < incoming,
            "inelastic frictional impact cannot add kinetic energy: {energy} > {incoming}"
        );
        assert!(
            !p.landed,
            "a spinning hull continues rotating after first contact"
        );
    }

    #[test]
    fn bounds_sweeps_catch_fast_falls_and_ridges_between_clear_endpoints() {
        let (mut st, mut p, mut body) = fixture(false);
        body.mu = 0.0;
        p.r.y = body.radius_m + 20.0;
        p.v = DVec3::new(0.0, -500.0, 0.0);
        let out = step(&mut st, &mut p, &body, None, 0.1);
        assert!(out.touched_down && !out.crashed);
        assert!(p.r.length() > body.radius_m + 0.99 && p.v.length() < 0.01);
        let terrain = ose_data::terrain::TerrainMap {
            width: 2,
            height: 2,
            scale_m: 0.0,
            offset_m: 0.0,
            has_ocean: false,
            body_radius_m: body.radius_m,
            data: vec![0; 4],
            max_m: 10.0,
            detail: None,
            overlay: None,
            flats: vec![ose_data::terrain::Flat {
                lat_deg: 0.0,
                lon_deg: 90.0,
                radius_m: 2.0,
                falloff_m: 1.0,
                altitude_m: 10.0,
            }],
        };
        let (mut st, mut p, _) = fixture(false);
        p.r = DVec3::new(-10.0, body.radius_m + 2.0, 0.0);
        p.v = DVec3::new(100.0, 0.0, 0.0);
        assert!(solid_radius(&body, Some(&terrain), p.r, 0.0) < p.r.length() - 1.0);
        assert!(
            solid_radius(&body, Some(&terrain), p.r + p.v * 0.2, 0.2)
                < (p.r + p.v * 0.2).length() - 1.0
        );
        let out = step(&mut st, &mut p, &body, Some(&terrain), 0.2);
        assert!(
            out.touched_down,
            "a raised feature between clear endpoints must be detected"
        );
        assert!(!st.surface_loads.is_empty());
    }

    #[test]
    fn a_part_breaks_as_it_strikes_the_ground_not_while_it_slides_along_it() {
        // KSP2 checks a part's crash tolerance in `OnCollisionEnter` against the whole relative speed: its belly
        // landing at 98 m/s broke the parts that struck first, while the cockpit then slid 38 m/s on a 40 m/s
        // tolerance and the gear on 125 kept skidding along the runway (reference\ksp2-strike-belly)
        let (mut st, mut p, mut body) = fixture(true);
        body.mu = 0.0;
        st.crash_tolerance[1] = 20.0;
        // set down gently, then pushed along the ground at 50 m/s
        p.r.y = body.radius_m + 2.01;
        p.v = DVec3::new(0.0, -1.0, 0.0);
        let out = step(&mut st, &mut p, &body, None, 0.02);
        assert!(out.touched_down && out.contact_damage.is_empty(), "{out:?}");
        p.landed = false;
        p.v = DVec3::new(50.0, -0.1, 0.0);
        for _ in 0..10 {
            let out = step(&mut st, &mut p, &body, None, 0.02);
            assert!(out.contact_damage.is_empty(), "sliding: {out:?}");
            p.landed = false;
            p.v.y = -0.1;
        }
        // the same part striking the ground at that speed breaks
        let (mut st, mut p, mut body) = fixture(true);
        body.mu = 0.0;
        st.crash_tolerance[1] = 20.0;
        p.r.y = body.radius_m + 2.05;
        p.v = DVec3::new(50.0, -5.0, 0.0);
        let out = step(&mut st, &mut p, &body, None, 0.02);
        assert_eq!(out.contact_damage, vec![1], "striking");
    }

    #[test]
    fn impact_damage_removes_the_struck_part_and_retains_residual_motion() {
        let (mut st, mut p, body) = fixture(true);
        st.crash_tolerance[1] = 1.0;
        p.r.y = body.radius_m + 2.01;
        p.v = DVec3::new(0.0, -5.0, 0.0);
        let out = step(&mut st, &mut p, &body, None, 0.02);
        assert_eq!(out.contact_damage, vec![1]);
        assert!(
            p.v.y < -4.0,
            "breaking a weak foot cannot erase the surviving hull's impact"
        );
        // where the surviving part is before the struck one goes
        let f = flight::vessel_basis(&p);
        let survivor = |st: &Structure, p: &Powered| {
            p.r + world(f, st.part_box(0).0 - st.mass_properties().centre_m)
        };
        let before = survivor(&st, &p);
        let centre = st.mass_properties().centre_m;
        assert!(st.contact_damage(&out.contact_damage, &p).is_some());
        assert!(st.rigid.present[0] && !st.rigid.present[1]);
        assert!(st.net.present[0] && !st.net.present[1]);
        // the vessel's position follows the centre of mass up into the survivor; the survivor stays put
        let r = p.r;
        st.keep_in_place(&mut p, centre);
        assert!((survivor(&st, &p) - before).length() < 1e-9);
        assert!(
            ((p.r - r).dot(r.normalized()) - 1.0).abs() < 1e-9,
            "{:?}",
            p.r - r
        );
    }

    #[test]
    fn water_drag_acts_at_the_part_mass_centre_instead_of_the_bounds_centre() {
        let (mut craft, defs, res) = crate::structure::test_capsule(false);
        craft.parts.truncate(1);
        craft.stages.clear();
        craft.parts[0].local_position = DVec3::ZERO;
        craft.parts[0].local_rotation = ose_data::craft::Quat {
            w: 1.,
            ..Default::default()
        };
        let mut st = Structure::build(&craft, &defs, &res);
        let (_, mut p, mut body) = fixture(false);
        body.mu = 0.;
        body.ocean = Some(ose_data::Ocean {
            altitude_m: 0.,
            density: 1.,
        });
        let terrain = ose_data::terrain::TerrainMap {
            width: 2,
            height: 2,
            scale_m: 0.,
            offset_m: -100.,
            has_ocean: true,
            body_radius_m: body.radius_m,
            data: vec![0; 4],
            flats: vec![],
            max_m: -100.,
            detail: None,
            overlay: None,
        };
        st.sync(&mut p);
        let mass = st.mass_properties();
        p.r = DVec3::new(0., body.radius_m + mass.centre_m.y, 0.);
        p.v = DVec3::new(5., 0., 0.);
        let mut engine = st.propulsion(&p, Default::default(), 0.02);
        st.configure_surface(&mut p, &body, Some(&terrain), 0., 0.02, &mut engine);
        assert_eq!(
            engine.environment_force_kn,
            DVec3::ZERO,
            "water is prepared after the rigidbody update"
        );
        let mut engine = st.propulsion(&p, Default::default(), 0.02);
        st.configure_surface(&mut p, &body, Some(&terrain), 0.02, 0.02, &mut engine);
        assert!(
            engine.environment_force_kn.x < 0.,
            "water must slow the capsule"
        );
        assert!(
            engine.environment_torque_knm.length() < 1e-10,
            "single-part linear damping cannot add spin: {:?}",
            engine.environment_torque_knm
        );
        assert!(
            (st.part_box(0).0 - mass.centre_m).length() > 0.1,
            "fixture needs separated bounds and mass centres"
        );
    }

    #[test]
    fn buoyancy_float_depth_tracks_density_and_heavy_hulls_sink() {
        let (mut st, mut p, mut body) = fixture(false);
        body.ocean = Some(ose_data::Ocean {
            altitude_m: 4270.0,
            density: 1.0,
        });
        let terrain = ose_data::terrain::TerrainMap {
            width: 2,
            height: 2,
            scale_m: 0.0,
            offset_m: -100.0,
            has_ocean: true,
            body_radius_m: body.radius_m,
            data: vec![0; 4],
            flats: Vec::new(),
            max_m: -100.0,
            detail: None,
            overlay: None,
        };
        // A 2 t hull of 8 m^3, 2 m tall, half under: KSP2's buoyancy is 8 m^3 x 1.2 x the wet half of its
        // height, 4.8 t of water: 48 kN. It floats with 2 / 4.8 of a metre under.
        p.r.y = body.radius_m;
        let mut engine = st.propulsion(&p, Default::default(), 0.02);
        st.configure_surface(&mut p, &body, Some(&terrain), 0.0, 0.02, &mut engine);
        assert_eq!(
            engine.environment_force_kn,
            DVec3::ZERO,
            "first water update prepares the next rigidbody step"
        );
        let mut engine = st.propulsion(&p, Default::default(), 0.02);
        st.configure_surface(&mut p, &body, Some(&terrain), 0.02, 0.02, &mut engine);
        assert!(
            (engine.environment_force_kn.y - 46.88).abs() < 0.001,
            "{engine:?}"
        );
        assert!(
            (st.water_pending[0].force_local.y - 48.).abs() < 0.001,
            "raw buoyancy is 48 kN; force-updated damping reduces the net environmental force"
        );
        assert!(engine.environment_torque_knm.length() < 1e-8);
        for _ in 0..1500 {
            step(&mut st, &mut p, &body, Some(&terrain), 0.02);
        }
        let float = 1.0 - 2.0 / 4.8;
        assert!((p.r.y - body.radius_m - float).abs() < 0.02, "{p:?}");
        assert!(!p.landed && !p.crashed, "water is not solid ground");
        body.ocean.as_mut().unwrap().density = 0.1;
        for _ in 0..250 {
            step(&mut st, &mut p, &body, Some(&terrain), 0.02);
        }
        assert!(
            p.r.y < body.radius_m - 2.0 && p.v.y < 0.0,
            "an over-dense hull sinks"
        );
        assert!(!p.landed);
    }

    #[test]
    fn suspension_compresses_and_arrests_a_drop_before_the_hard_stop() {
        let (mut st, mut p, body) = fixture(false);
        st.gear_defs[0] = Some(ose_data::LandingGear {
            leg: true,
            suspension_m: 1.0,
            retractable: true,
            starts_extended: true,
            extended: None,
            extended_cube: None,
            radius_m: 0.0,
            motor: None,
            brake_torque_knm: 0.0,
            steerable: false,
            dynamics: Default::default(),
            spring: Default::default(),
        });
        st.gear_out[0] = true;
        p.r.y = body.radius_m + 1.2;
        let mut compression = 0.0_f64;
        for _ in 0..500 {
            let out = step(&mut st, &mut p, &body, None, 0.02);
            assert!(!out.crashed);
            compression = compression.max(st.suspension_compression_m[0]);
        }
        assert!(
            compression > 0.2 && compression < 1.0,
            "spring uses its travel: {compression}"
        );
        assert!(p.v.y.abs() < 0.02, "spring/damper settles: {}", p.v.y);
        assert!(p.r.y > body.radius_m && p.r.y < body.radius_m + 0.8);
        st.gear_out[0] = false;
        let mut engine = st.propulsion(&p, Default::default(), 0.02);
        st.configure_surface(&mut p, &body, None, 0.0, 0.02, &mut engine);
        assert_eq!(
            engine.environment_force_kn,
            DVec3::ZERO,
            "stowed gear cannot support the hull"
        );
    }
    #[test]
    fn displaced_volume_and_centre_follow_the_waterline_and_bank() {
        let h = DVec3::new(1.0, 1.0, 1.0);
        let n = DVec3::new(0.0, 1.0, 0.0);
        assert_eq!(submerged_box(h, n, -2.0).0, 0.0);
        let full = submerged_box(h, n, 2.0);
        assert!((full.0 - 8.0).abs() < 1e-10 && full.1.length() < 1e-10);
        assert_eq!(submerged_box(h, n, 1.0), (8.0, DVec3::ZERO));
        assert_eq!(submerged_box(h, n, -1.0), (0.0, DVec3::ZERO));
        let half = submerged_box(h, n, 0.0);
        assert!((half.0 - 4.0).abs() < 1e-10);
        assert!((half.1 - DVec3::new(0.0, -0.5, 0.0)).length() < 1e-10);
        let bank = submerged_box(h, DVec3::new(1.0, 1.0, 0.0).normalized(), 0.0);
        assert!((bank.0 - 4.0).abs() < 1e-10);
        assert!((bank.1.x + 1.0 / 3.0).abs() < 1e-10 && (bank.1.y + 1.0 / 3.0).abs() < 1e-10);
    }
    #[test]
    fn off_centre_impulse_uses_rotational_effective_mass() {
        let mass = crate::dynamics::MassProperties {
            mass_t: 2.0,
            inertia: crate::dynamics::Inertia {
                x: DVec3::new(2.0, 0.0, 0.0),
                y: DVec3::new(0.0, 2.0, 0.0),
                z: DVec3::new(0.0, 0.0, 2.0),
            },
            ..Default::default()
        };
        assert!(
            (inverse_effective_mass(mass, DVec3::new(1.0, 0.0, 0.0), DVec3::new(0.0, 1.0, 0.0))
                - 1.0)
                .abs()
                < 1e-10
        );
    }
    #[test]
    fn suspension_damps_compression_and_cannot_pull_on_ground() {
        let spring = suspension_force(0.5, 0.0, 1.0, 0.5, 2.0, 10.0, 0.02);
        assert!(spring > 0.0 && spring < 20.0);
        assert!(suspension_force(0.5, -2.0, 1.0, 0.5, 2.0, 10.0, 0.02) > spring);
        assert_eq!(suspension_force(0.5, 100.0, 1.0, 0.5, 2.0, 10.0, 0.02), 0.0);
        assert_eq!(suspension_force(0.0, -10.0, 1.0, 0.5, 2.0, 10.0, 0.02), 0.0);
    }
}
