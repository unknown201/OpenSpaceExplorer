//! Driving on wheels the way the original does it. Each KSP2 wheel is a VehiclePhysics `Wheel` under a
//! `KSPWheelController` (`Module_WheelBase`, `Module_WheelMotor`, `Module_WheelSteering`,
//! `Module_WheelBrakes`): the motor turns the wheel, the wheel's spin against the ground speed is the tyre
//! slip, and the tyre pushes the craft with a friction force that grows with slip (VPP `TireFriction`,
//! the Smooth curve through the part's peak/limit points scaled by `GeeBias`, with VPP's default adherent
//! slip, as KSP2 leaves it; see `Friction`). The craft moves as one
//! rigid body on the ground plane: speed along and across its drive direction and a yaw rate.
//!
//! Ported behaviour, per wheel and fixed step (50 Hz, 8 wheel substeps as `ActiveSubsteps`):
//! - drive, brake and steering inputs slew at `driveResponse`, `BrakeResponse` and `SteeringResponse`
//!   (`Mathf.MoveTowards` in `KSPWheelController`); full brakes hold with `MaxBrakeTorqueRest`;
//! - motor torque is `torqueCurve` at the wheel's rim speed, rounded to 0.01 kN·m, times the drive state
//!   and the charge delivered; traction control scales the input down by the last step's slip;
//! - the wheel's spin inertia is `mass * r^2 / 2`, never under 0.01 t·m² (`Wheel.RecalculateConstants`),
//!   which is what makes a light rover wheel slow to spin up;
//! - the tyre force is limited by the friction curve and by the impulse that would stop the contact
//!   (`tireAdherentImpulseRatio` of the supported mass per step); below the adherent slip the tyre holds
//!   like static friction (`IsAdherentSlip`, `ComputeAdherentForce*`);
//! - the force on the craft is smoothed at `TireForceSharpness` (`VehicleBase.ApplyTireForce`);
//! - each steering wheel turns toward one turn centre found from the craft's centre of mass
//!   (`Module_WheelSteering.FindTurnCenter`/`UpdateSteering`), within a range that narrows with speed
//!   (`SteeringMaxAngleCurve`).
//!
//! What it leaves out: suspension (loads are the craft's weight shared evenly), the ground's own grip and
//! drag (stock ground is 1 and 0), and the contact's sideways slope hold.

use crate::flight::Drive;
use ose_data::WheelDynamics;
use serde::{Deserialize, Serialize};

/// The original's physics step, s (wheels run in `FixedUpdate`).
pub const WHEEL_DT: f64 = 0.02;
/// `Data_WheelBase.ActiveSubsteps`.
const SUBSTEPS: usize = 8;
/// `TireFriction.maxAdherentSpeed`, m/s: no static grip above it.
const MAX_ADHERENT_SPEED: f64 = 6.388889;
/// `VehicleBase.tireAdherentImpulseRatio`.
const ADHERENT_IMPULSE_RATIO: f64 = 0.5;
/// `Data_WheelBase.TireForceSharpness` (stock parts keep the default).
const TIRE_FORCE_SHARPNESS: f64 = 10.0;
/// `KSPWheelController.MaxBrakeTorqueRest`, kN·m: held brakes.
const MAX_BRAKE_TORQUE_REST: f64 = 1000.0;
/// `Wheel.RecalculateConstants`: the least spin inertia, t·m².
const MIN_WHEEL_INERTIA: f64 = 0.01;
/// Slower than this with the brakes holding, the craft is at rest (VPP lets such a vehicle sleep).
const REST_SPEED_MPS: f64 = 0.05;

/// What one wheel is doing: its spin and the slewed inputs, and the tyre force and contact velocity
/// of the last step (sideways, forward).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WheelState {
    pub spin_rad_s: f64,
    pub drive: f64,
    /// Share of the current steering range (`SteerState`).
    pub steer: f64,
    pub brake: f64,
    pub tire_force_kn: [f64; 2],
    pub velocity_mps: [f64; 2],
}

/// VPP `TireFriction` as KSP2 actually runs it. `KSPWheelController` is added at run time with a fresh
/// `TireFriction`, whose constructor builds the curve object for its default model (Smooth) from VPP's
/// default settings. `Module_WheelBase` then sets `model = Linear` and the part's peak and limit, but never
/// calls `SetupFrictionCurves` again, so the curve stays Smooth: the part's points are read live by
/// `SmoothFriction.EvaluateForce`, while its adherent slip stays the one found from the defaults
/// (adherent friction 0.95, peak (1.5, 1.1)). Replaying KSP2's own wheel inputs (ksp2-strike-roverline-vpp)
/// through this reproduces its tyre forces to within 1%; the Linear curve with the part's adherent
/// friction pushes 45-80% harder.
struct Friction {
    adherent_slip: f64,
    peak: (f64, f64),
    limit: (f64, f64),
}

/// `SmoothFriction`'s adherent slip from VPP's default settings: where `TangentLerp(0, 0, 1.5, 1.1, 0.9, 0, s)`
/// reaches 0.95 (`CurveBase.FindValue`, in single precision).
const SMOOTH_DEFAULT_ADHERENT_SLIP: f64 = 0.800_227_344;

/// `MathUtility.TangentLerp`.
fn tangent_lerp(x0: f64, y0: f64, x1: f64, y1: f64, a: f64, b: f64, x: f64) -> f64 {
    let n = y1 - y0;
    let t = (x - x0) / (x1 - x0);
    let (t2, t3) = (t * t, t * t * t);
    y0 * (2.0 * t3 - 3.0 * t2 + 1.0)
        + y1 * (-2.0 * t3 + 3.0 * t2)
        + 3.0 * n * a * (t3 - 2.0 * t2 + t)
        + 3.0 * n * b * (t3 - t2)
}

/// `MathUtility.CubicLerp`.
fn cubic_lerp(x0: f64, y0: f64, x1: f64, y1: f64, x: f64) -> f64 {
    let t = (x - x0) / (x1 - x0);
    let (t2, t3) = (t * t, t * t * t);
    y0 * (2.0 * t3 - 3.0 * t2 + 1.0) + y1 * (-2.0 * t3 + 3.0 * t2)
}

impl Friction {
    fn new(d: &WheelDynamics, gee: f64) -> Self {
        // Module_WheelBase.ApplyGeeBias/UpdateFriction on the live settings
        let multiplier = (gee * d.gee_bias + 0.4).clamp(0.4, 10.0);
        // TireFriction.Settings.ApplyAPLConstraints
        let peak_x = d.peak_slip_mps.max(0.01);
        let peak = (peak_x, (d.friction_peak * multiplier).max(0.0));
        let limit = (
            d.limit_slip_mps.max(peak_x),
            (d.friction_limit * multiplier).max(0.0),
        );
        Friction {
            adherent_slip: SMOOTH_DEFAULT_ADHERENT_SLIP,
            peak,
            limit,
        }
    }

    /// `SmoothFriction.EvaluateForce`: the force at slip speed `s`, kN.
    fn force(&self, s: f64, load: f64) -> f64 {
        let (px, py) = self.peak;
        let (lx, ly) = self.limit;
        load * if s < px {
            tangent_lerp(0.0, 0.0, px, py, 0.9, 0.0, s)
        } else if s < lx {
            cubic_lerp(px, py, lx, ly, s)
        } else {
            ly
        }
    }

    /// `TireFriction.GetAdherentSlip`: static grip fades out with the contact's speed.
    fn adherent(&self, speed: f64) -> f64 {
        self.adherent_slip * (1.0 - speed / MAX_ADHERENT_SPEED).clamp(0.0, 1.0)
    }
}

fn move_towards(from: f64, to: f64, step: f64) -> f64 {
    if (to - from).abs() <= step {
        to
    } else {
        from + (to - from).signum() * step
    }
}

/// `Module_WheelSteering.UpdateSteering`: the angle, degrees (positive turns the wheel right), that points
/// a wheel at `at` (forward, right of the centre of mass, m) at the turn centre for steering input `steer`
/// (positive right) over a steering range of `range` degrees.
pub fn steer_target_deg(at: [f64; 2], steer: f64, range: f64) -> f64 {
    let angle = range * steer.abs().min(1.0);
    if angle <= 0.0 || steer == 0.0 {
        return 0.0;
    }
    let side = steer.signum();
    // FindTurnCenter: from the point the wheel's distance ahead of (or behind) the centre of mass, along
    // the lateral axis turned by the steering angle, `len / tan(angle)` out
    let (s, c) = angle.to_radians().sin_cos();
    let len = at[0].abs();
    let centre = [len * (1.0 - c), side * len * c * c / s];
    let d = [centre[0] - at[0], centre[1] - at[1]];
    let n = (d[0] * d[0] + d[1] * d[1]).sqrt();
    if n < 1e-9 {
        return 0.0;
    }
    let off = (d[1].abs() / n).clamp(0.0, 1.0).acos().to_degrees();
    // wheels ahead of the centre of mass turn into the turn, those behind it away
    if at[0] > 0.0 {
        off * side
    } else {
        -off * side
    }
}

/// `Math.Round(x * 100) / 100` (banker's rounding, as .NET's).
fn round_cents(x: f64) -> f64 {
    (x * 100.0).round_ties_even() / 100.0
}

/// One wheel against the ground for a step: VPP `Wheel.ComputeStateUpstream`/`EvaluateTorqueDownstream`
/// under its Euler solver, the contact velocity held for the step.
struct Tyre<'a> {
    friction: &'a Friction,
    load: f64,
    radius: f64,
    inertia: f64,
    /// Contact velocity (sideways, forward), m/s, and the force that would stop it, kN.
    velocity: [f64; 2],
    external: [f64; 2],
}

/// Solve the 3x3 system `m x = b` (Cramer's rule); `None` when it is singular.
fn solve3(m: [[f64; 3]; 3], b: [f64; 3]) -> Option<[f64; 3]> {
    let det = |a: [[f64; 3]; 3]| {
        a[0][0] * (a[1][1] * a[2][2] - a[1][2] * a[2][1])
            - a[0][1] * (a[1][0] * a[2][2] - a[1][2] * a[2][0])
            + a[0][2] * (a[1][0] * a[2][1] - a[1][1] * a[2][0])
    };
    let d = det(m);
    if d.abs() < 1e-12 {
        return None;
    }
    let mut x = [0.0; 3];
    for (k, xk) in x.iter_mut().enumerate() {
        let mut a = m;
        for (row, bi) in a.iter_mut().zip(b) {
            row[k] = bi;
        }
        *xk = det(a) / d;
    }
    Some(x)
}

/// Rounded to single precision, as the original's `float` wheel state.
fn f32r(x: f64) -> f64 {
    x as f32 as f64
}

/// `Mathf.InverseLerp`.
fn inverse_lerp(a: f64, b: f64, v: f64) -> f64 {
    if a != b {
        ((v - a) / (b - a)).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// `Mathf.Clamp`: never panics, the lower bound wins when the bounds cross.
fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// `Mathf.Sign`: zero counts as positive.
fn sign(x: f64) -> f64 {
    if x >= 0.0 {
        1.0
    } else {
        -1.0
    }
}

/// `Wheel.SolveSymmetricConstraint`.
fn solve_symmetric(sum: f64, t: f64, max: f64) -> f64 {
    if max == 0.0 || ((sum >= 0.0) == (max >= 0.0) && sum.abs() > max.abs()) {
        let k = inverse_lerp(0.0, sum * 0.5, t);
        sum + (max - sum) * k
    } else {
        sum
    }
}

impl Tyre<'_> {
    /// Run the wheel's substeps from spin `spin` (rad/s) with drive and brake torques (kN·m) over `dt`:
    /// the mean force on the craft (sideways, forward), kN, and the spin at the end.
    fn frame(&self, spin: f64, drive: f64, brake: f64, dt: f64) -> ([f64; 2], f64) {
        // VPP keeps the wheel in single precision (`float`), doing only the slips in double: rounding at
        // the same places matters, because a wheel rolling with the ground sits at zero slip, where the
        // adherent tyre's force flips sign
        let h = f32r(dt / SUBSTEPS as f64);
        let (r, inertia) = (f32r(self.radius), f32r(self.inertia));
        let inv_inertia = f32r(1.0 / inertia);
        let [vx, vy] = self.velocity.map(f32r);
        let speed = vx.hypot(vy);
        let adherent_slip = self.friction.adherent(speed);
        let per = if adherent_slip > 0.0 {
            self.friction.force(adherent_slip, self.load) / adherent_slip
        } else {
            0.0
        };
        let mut l = f32r(spin * inertia);
        let mut impulse = [0.0, 0.0];
        for _ in 0..SUBSTEPS {
            let w = f32r(l * inv_inertia);
            // ComputeStateUpstream
            let forward_slip = f32r(w * r - vy);
            let slip = vx.hypot(forward_slip);
            let adherent = slip < adherent_slip;
            let (mut tyre_x, tyre_y, adherent_y) = if adherent {
                // ComputeAdherentForceForward
                let y = if vx.abs() < adherent_slip {
                    (adherent_slip * adherent_slip - vx * vx).sqrt()
                } else {
                    0.0
                } * sign(forward_slip);
                (0.0, -per * y, y)
            } else if slip < 1e-6 {
                (0.0, 0.0, 0.0)
            } else {
                let f = self.friction.force(slip, self.load) / slip;
                (-f * vx, -f * forward_slip, 0.0)
            };
            // EvaluateTorqueDownstream (DirectDrive passes the motor torque straight through)
            let tyre_torque = tyre_y * r;
            let brake_torque = brake * sign(-l);
            let stop = f32r(-l / h);
            let sync = f32r(f32r(f32r(vy / r - w) * inertia) / h);
            let mut sum = drive + tyre_torque + brake_torque;
            if stop.abs() < sync.abs() || (sync.abs() - stop.abs()).abs() < 1e-6 {
                sum = solve_symmetric(sum, brake_torque, stop);
                sum = solve_symmetric(sum, tyre_torque, sync);
            } else {
                sum = solve_symmetric(sum, tyre_torque, sync);
                sum = solve_symmetric(sum, brake_torque, stop);
            }
            let mut pushed = clamp(self.external[1] * r - drive, -brake, brake) + drive;
            let along = if sync <= 0.0 {
                let bound = tyre_torque.max(sync);
                if pushed < 0.0 {
                    let least = tyre_torque * inverse_lerp(adherent_y, 0.0, forward_slip);
                    if pushed < least {
                        pushed = least;
                    }
                    pushed - bound
                } else {
                    clamp(pushed, -bound, -tyre_torque)
                }
            } else {
                let bound = tyre_torque.min(sync);
                if pushed > 0.0 {
                    let most = tyre_torque * inverse_lerp(adherent_y, 0.0, forward_slip);
                    if pushed > most {
                        pushed = most;
                    }
                    pushed - bound
                } else {
                    clamp(pushed, -tyre_torque, -bound)
                }
            };
            let fy = along / r;
            if adherent {
                // ComputeAdherentForceSideways, with the forward slip scaled to the force taken
                let y = if tyre_y != 0.0 {
                    adherent_y * fy / tyre_y
                } else {
                    0.0
                };
                let x = if y.abs() < adherent_slip {
                    (adherent_slip * adherent_slip - y * y).sqrt()
                } else {
                    0.0
                };
                tyre_x = -per * x;
            }
            let fx = clamp(self.external[0], -tyre_x.abs(), tyre_x.abs());
            l = f32r(l + f32r(sum * h));
            impulse[0] += fx * h;
            impulse[1] += fy * h;
        }
        ([impulse[0] / dt, impulse[1] / dt], l / inertia)
    }
}

/// What a wheel's tyre works against this step: the craft's drive inputs, gravity, the body's surface
/// gravity in standard gravities (the tyre grip and brakes, `gravityASL`) and gravity along the ground,
/// craft axes (forward, right), m/s^2.
pub struct TyreGround {
    pub throttle: f64,
    pub steer: f64,
    pub brakes: bool,
    pub g: f64,
    pub gee: f64,
    pub slope_acc: [f64; 2],
}

impl crate::flight::DriveWheel {
    /// One wheel's step (VehiclePhysics' `Wheel` under its `KSPWheelController`): steering, motor and
    /// brakes slewed, the tyre's substeps against its contact velocity `vb` (craft axes: forward, right,
    /// m/s) under `share_t` of the craft, its spin updated, and its smoothed force on the craft (craft
    /// axes, kN), with whether its brakes hold it still.
    pub fn tyre_step(
        &mut self,
        ground: &TyreGround,
        vb: [f64; 2],
        share_t: f64,
        h: f64,
    ) -> ([f64; 2], bool) {
        let d = &self.dynamics;
        let st = &mut self.state;
        let radius = self.radius_m.max(0.01);
        let inertia = (0.5 * d.mass_t * radius * radius).max(MIN_WHEEL_INERTIA);
        // steering: toward the turn centre, within a range that narrows with the wheel's speed
        let mut delta = 0.0;
        if self.steers {
            let range = d
                .steering_curve
                .keys
                .iter()
                .map(|k| k.v)
                .fold(f64::MIN, f64::max)
                .max(0.01);
            let speed = st.velocity_mps[1].abs();
            let (max_angle, response) = if let Some((angle, response)) = self.steer_manual {
                // AutoSteeringAdjust off: the angle as set and the response scaled as set, at any speed
                (angle, d.steering_response * response)
            } else if d.steering_curve.keys.is_empty() {
                (range, d.steering_response * d.steering_response)
            } else {
                let share = if d.steering_max_angle_curve.keys.is_empty() {
                    1.0
                } else {
                    d.steering_max_angle_curve.evaluate(speed).clamp(0.0, 1.0)
                };
                (
                    round_cents(range * share),
                    d.steering_response * d.steering_curve.evaluate(speed) / range,
                )
            };
            let steer = if self.steer_invert {
                -ground.steer
            } else {
                ground.steer
            };
            let input = if max_angle > 0.0 {
                (steer_target_deg(self.at_m, steer, range) / max_angle).clamp(-1.0, 1.0)
            } else {
                0.0
            };
            st.steer = move_towards(st.steer, input, response.max(0.0) * h);
            delta = (st.steer * max_angle).to_radians();
        }
        let (sd, cd) = delta.sin_cos();
        let ahead = [cd, sd];
        let side = [-sd, cd];
        // the contact's velocity in wheel (sideways, forward) axes
        let vx = vb[0] * side[0] + vb[1] * side[1];
        let vy = vb[0] * ahead[0] + vb[1] * ahead[1];
        let speed = (vx * vx + vy * vy).sqrt();
        // motor: the curve at the rim speed, scaled by the slewed input and the charge delivered
        let mut drive_torque = 0.0;
        if let Some(curve) = &self.torque_knm {
            let slip = (st.spin_rad_s * radius - vy) * h;
            // Module_WheelMotor.OnModuleFixedUpdate: reversed or off as set, less the slip under traction
            // control, times the drive limit, which with traction control on is gravity's share of a g
            // (a rover on the Mun drives at 83%)
            let sign = match (self.motor_off, self.motor_invert) {
                (true, _) => 0.0,
                (false, false) => 1.0,
                (false, true) => -1.0,
            };
            let mut input = (ground.throttle * sign).clamp(-1.0, 1.0);
            let limiter = match self.drive_limit {
                Some(limit) => limit,
                None => {
                    input *= 1.0 - (slip * d.traction_control).abs();
                    1.0 + (ground.gee - 1.0) * (d.traction_control / 5.0).clamp(0.0, 1.0)
                }
            };
            let input = (input * limiter).clamp(-1.0, 1.0);
            st.drive = move_towards(st.drive, input, d.drive_response.max(0.0) * h);
            let max = round_cents(curve.evaluate((st.spin_rad_s * radius).abs()).max(0.0));
            drive_torque = st.drive * max;
        }
        // brakes: slewed in, released at once; fully on they hold the wheel
        let mut brake_torque = 0.0;
        if self.brake_knm > 0.0 {
            let input = if ground.brakes {
                (1.0 + (ground.gee - 1.0) * st.spin_rad_s.abs().clamp(0.0, 1.0)).min(1.0)
                    * self.brake_share.unwrap_or(1.0)
            } else {
                0.0
            };
            let response = if input != 0.0 {
                d.brake_response
            } else {
                100.0
            };
            st.brake = move_towards(st.brake, input, response.max(0.0) * h);
            brake_torque = if st.brake >= 1.0 {
                st.brake * MAX_BRAKE_TORQUE_REST
            } else {
                st.brake * self.brake_knm
            };
        } else {
            st.brake = 0.0;
        }
        let load = (share_t * ground.g).max(d.min_downforce_kn);
        let friction = Friction::new(d, ground.gee);
        // VehicleBase.CalculateLocalFrame: the impulse that would stop the contact (half of it per step
        // up to the adherent speed), plus the hold against the slope at a crawl
        let ratio = if speed <= MAX_ADHERENT_SPEED {
            ADHERENT_IMPULSE_RATIO
        } else if speed >= MAX_ADHERENT_SPEED * 1.1 {
            1.0
        } else {
            ADHERENT_IMPULSE_RATIO
                + (1.0 - ADHERENT_IMPULSE_RATIO) * (speed - MAX_ADHERENT_SPEED)
                    / (0.1 * MAX_ADHERENT_SPEED)
        };
        let crawl = ((1.0 - speed * speed) / 0.75).clamp(0.0, 1.0);
        let external = [
            -ratio * share_t * vx / h
                - (ground.slope_acc[0] * side[0] + ground.slope_acc[1] * side[1]) * share_t * crawl,
            -ratio * share_t * vy / h
                - (ground.slope_acc[0] * ahead[0] + ground.slope_acc[1] * ahead[1])
                    * share_t
                    * crawl,
        ];
        let tyre = Tyre {
            friction: &friction,
            load,
            radius,
            inertia,
            velocity: [vx, vy],
            external,
        };
        let (sum, spin) = tyre.frame(st.spin_rad_s, drive_torque, brake_torque, h);
        st.spin_rad_s = spin;
        let locked = brake_torque > 0.0 && spin.abs() < REST_SPEED_MPS / radius;

        // VehicleBase.ApplyTireForce smooths what reaches the craft
        let k = (TIRE_FORCE_SHARPNESS * h).clamp(0.0, 1.0);
        for (j, f) in sum.iter().enumerate() {
            st.tire_force_kn[j] += (f - st.tire_force_kn[j]) * k;
        }
        st.velocity_mps = [vx, vy];
        let [tx, ty] = st.tire_force_kn;
        (
            [ahead[0] * ty + side[0] * tx, ahead[1] * ty + side[1] * tx],
            locked,
        )
    }
}

impl Drive {
    /// One step on the ground for a vessel of `mass_t` under gravity `g` on a body whose surface gravity
    /// is `gee` standard gravities (`gravityASL`, which sets the tyre grip and the brakes): gravity along
    /// the ground `slope_acc` and other pushes `acc` (forward, right), m/s². Updates speed, sideways speed,
    /// yaw rate and heading; returns how far it went (forward, right of its heading at the start of the
    /// step), m.
    pub fn step(
        &mut self,
        mass_t: f64,
        g: f64,
        gee: f64,
        slope_acc: [f64; 2],
        acc: [f64; 2],
        dt: f64,
    ) -> [f64; 2] {
        self.step_turning(mass_t, g, gee, slope_acc, acc, 0.0, dt)
    }

    /// `step` with a torque about the vertical from outside the wheels (the airflow on fins and wings),
    /// kN·m, positive turning right: a rolling plane's tail straightens it into the wind as KSP2's
    /// rigidbody does.
    #[allow(clippy::too_many_arguments)]
    pub fn step_turning(
        &mut self,
        mass_t: f64,
        g: f64,
        gee: f64,
        slope_acc: [f64; 2],
        acc: [f64; 2],
        yaw_torque_knm: f64,
        dt: f64,
    ) -> [f64; 2] {
        if self.wheels.is_empty() || mass_t <= 0.0 || dt <= 0.0 {
            self.speed_mps = 0.0;
            self.lateral_mps = 0.0;
            self.yaw_rate_rad_s = 0.0;
            return [0.0, 0.0];
        }
        let frames = ((dt / WHEEL_DT) - 1e-9).ceil().max(1.0) as usize;
        let h = dt / frames as f64;
        let mut moved = [0.0, 0.0];
        let mut turned = 0.0_f64;
        for _ in 0..frames {
            let (fwd, right) = (self.speed_mps, self.lateral_mps);
            let (s, c) = turned.sin_cos();
            moved[0] += (fwd * c - right * s) * h;
            moved[1] += (fwd * s + right * c) * h;
            self.frame(mass_t, g, gee, slope_acc, acc, yaw_torque_knm, h);
            turned += self.yaw_rate_rad_s * h;
        }
        self.heading_rad = (self.heading_rad + turned).rem_euclid(std::f64::consts::TAU);
        moved
    }

    /// The mass each wheel carries, t: the craft's weight over its wheels with no net moment about the
    /// centre of mass, the least-squares split for three or more wheels, shifted toward the outside of a
    /// turn and the back under acceleration by `cg_height_m` (Σ N·x = -m·a_x·h, Σ N·y = -m·a_y·h). A wheel
    /// that would lift carries nothing. Pitched nose up or down, the centre of mass leans over the wheels.
    pub fn load_shares(&self, mass_t: f64, g: f64) -> Vec<f64> {
        let n = self.wheels.len();
        let even = vec![mass_t / n.max(1) as f64; n];
        if n < 2 || g <= 0.0 {
            return even;
        }
        let tilt = self.cg_height_m / g;
        let b = [
            mass_t,
            -mass_t * self.acceleration_mps2[0] * tilt,
            -mass_t * self.acceleration_mps2[1] * tilt,
        ];
        // rows: 1, x, y; minimum-norm solution m = Aᵀ (A Aᵀ)⁻¹ b, with a little regularisation for wheels
        // in a line (no lateral or longitudinal moment arm)
        // a craft standing nose down has its centre of mass, high over the wheels, that much further forward
        // over them (KSP2's jet at 2.7°: 14.5% of its weight on the nose wheel, where level it would be 12.5%)
        let lean = self.cg_height_m * self.pitch_rad.sin();
        let rows: Vec<[f64; 3]> = self
            .wheels
            .iter()
            .map(|w| [1.0, w.at_m[0] + lean, w.at_m[1]])
            .collect();
        let mut m = [[0.0; 3]; 3];
        for row in &rows {
            for i in 0..3 {
                for j in 0..3 {
                    m[i][j] += row[i] * row[j];
                }
            }
        }
        for (i, row) in m.iter_mut().enumerate() {
            row[i] += 1e-6;
        }
        let Some(lambda) = solve3(m, b) else {
            return even;
        };
        let mut shares: Vec<f64> = rows
            .iter()
            .map(|row| (row[0] * lambda[0] + row[1] * lambda[1] + row[2] * lambda[2]).max(0.0))
            .collect();
        let total: f64 = shares.iter().sum();
        if total <= 0.0 {
            return even;
        }
        for s in &mut shares {
            *s *= mass_t / total;
        }
        shares
    }

    /// The yaw moment of inertia used on the ground, t·m²: the craft's own, or its mass spread over its
    /// wheels when it has none.
    pub fn yaw_inertia(&self, mass_t: f64) -> f64 {
        if self.yaw_inertia_tm2 > 0.0 {
            return self.yaw_inertia_tm2;
        }
        let n = self.wheels.len().max(1) as f64;
        let spread = self
            .wheels
            .iter()
            .map(|w| w.at_m[0] * w.at_m[0] + w.at_m[1] * w.at_m[1])
            .sum::<f64>()
            / n;
        mass_t * spread.max(0.25)
    }

    #[allow(clippy::too_many_arguments)]
    fn frame(
        &mut self,
        mass_t: f64,
        g: f64,
        gee: f64,
        slope_acc: [f64; 2],
        acc: [f64; 2],
        yaw_torque_knm: f64,
        h: f64,
    ) {
        let shares = self.load_shares(mass_t, g);
        let throttle = self.throttle.clamp(-1.0, 1.0) * self.powered.clamp(0.0, 1.0);
        let (u, w, r) = (self.speed_mps, self.lateral_mps, self.yaw_rate_rad_s);
        let mut force = [0.0, 0.0];
        let mut torque = 0.0;
        let mut held = true;
        let ground = TyreGround {
            throttle,
            steer: self.steer,
            brakes: self.brakes,
            g,
            gee,
            slope_acc,
        };
        for (wheel, &share_t) in self.wheels.iter_mut().zip(&shares) {
            let [px, py] = wheel.at_m;
            // the contact's velocity, craft axes (forward, right)
            let vb = [u - r * py, w + r * px];
            let (f, locked) = wheel.tyre_step(&ground, vb, share_t, h);
            held &= locked;
            force[0] += f[0];
            force[1] += f[1];
            torque += px * f[1] - py * f[0];
        }
        // the craft: a rigid body on the ground plane, in axes that turn with it
        let ax = force[0] / mass_t + slope_acc[0] + acc[0];
        let ay = force[1] / mass_t + slope_acc[1] + acc[1];
        // what the wheels feel next step: the change of velocity in the turning frame plus the turn's
        // centripetal pull (to the right while turning right)
        self.acceleration_mps2 = [ax - w * r, ay + u * r];
        let nr = r + (torque + yaw_torque_knm) / self.yaw_inertia(mass_t) * h;
        let (s, c) = (r * h).sin_cos();
        let (nu, nw) = (u + ax * h, w + ay * h);
        self.speed_mps = nu * c + nw * s;
        self.lateral_mps = -nu * s + nw * c;
        self.yaw_rate_rad_s = nr;
        if self.brakes
            && held
            && self.speed_mps.hypot(self.lateral_mps) < REST_SPEED_MPS
            && self.yaw_rate_rad_s.abs() < REST_SPEED_MPS
        {
            // held by its brakes: at rest
            self.speed_mps = 0.0;
            self.lateral_mps = 0.0;
            self.yaw_rate_rad_s = 0.0;
            for wheel in &mut self.wheels {
                wheel.state.tire_force_kn = [0.0, 0.0];
                wheel.state.spin_rad_s = 0.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steering_points_front_and_rear_wheels_at_one_centre() {
        // KSP2's construction: the front wheel at the range itself, the rear one turned the other way
        let front = steer_target_deg([1.0, 0.0], 1.0, 40.0);
        assert!((front - 40.0).abs() < 1e-9, "{front}");
        let rear = steer_target_deg([-1.0, 0.0], 1.0, 40.0);
        assert!(rear < -40.0, "{rear}");
        assert_eq!(steer_target_deg([0.0, 0.7], 1.0, 40.0), 0.0);
        assert_eq!(steer_target_deg([1.0, 0.5], 0.0, 40.0), 0.0);
        let left = steer_target_deg([1.0, 0.5], -1.0, 40.0);
        let right = steer_target_deg([1.0, -0.5], 1.0, 40.0);
        assert!((left + right).abs() < 1e-9, "mirrored: {left} {right}");
    }

    #[test]
    fn rover_tyre_friction_follows_ksp2s_smooth_curve_scaled_for_kerbin() {
        let d = WheelDynamics {
            friction_adherent: 0.3,
            peak_slip_mps: 3.0,
            friction_peak: 1.5,
            limit_slip_mps: 6.0,
            friction_limit: 1.3,
            ..Default::default()
        };
        let f = Friction::new(&d, 1.0);
        // GeeBias 1.6 at 1 g doubles the coefficients: the peak and the limit are the part's
        assert!((f.force(3.0, 1.0) - 3.0).abs() < 1e-12);
        assert!((f.force(10.0, 1.0) - 2.6).abs() < 1e-12);
        // the Smooth curve leaves zero at 0.9 of the straight line's slope and flattens into the peak, so
        // halfway there it is well above the line's 1.5
        assert!(
            (f.force(1.5, 1.0) - 2.5125).abs() < 1e-9,
            "{}",
            f.force(1.5, 1.0)
        );
        // and eases from the peak to the limit
        assert!(
            (f.force(4.5, 1.0) - 2.8).abs() < 1e-9,
            "{}",
            f.force(4.5, 1.0)
        );
        // the adherent slip is VPP's default one, whatever the part's adherent friction
        assert!((f.adherent_slip - 0.8002).abs() < 1e-3);
        assert_eq!(f.adherent(MAX_ADHERENT_SPEED), 0.0);
    }

    /// One step from rest with the motor's slew so fast that the drive reaches its input at once.
    fn first_drive(wheel: &mut crate::flight::DriveWheel, gee: f64, brakes: bool) -> (f64, f64) {
        let ground = TyreGround {
            throttle: 1.0,
            steer: 0.0,
            brakes,
            g: 9.81 * gee,
            gee,
            slope_acc: [0.0, 0.0],
        };
        wheel.state = Default::default();
        wheel.tyre_step(&ground, [0.0, 0.0], 0.5, 0.02);
        (wheel.state.drive, wheel.state.brake)
    }

    #[test]
    fn wheel_motor_follows_its_settings_and_gravity_as_in_ksp2() {
        let mut wheel = crate::flight::DriveWheel {
            radius_m: 0.3,
            torque_knm: Some(ose_data::Curve {
                keys: vec![ose_data::CurveKey {
                    t: 0.0,
                    v: 1.0,
                    ..Default::default()
                }],
            }),
            brake_knm: 1.0,
            dynamics: WheelDynamics {
                drive_response: 1e9,
                brake_response: 1e9,
                traction_control: 1.0,
                mass_t: 0.05,
                ..Default::default()
            },
            ..Default::default()
        };
        // traction control on: full drive on Kerbin, lerp(1, 0.166 g, 1/5) = 83% on the Mun
        assert!((first_drive(&mut wheel, 1.0, false).0 - 1.0).abs() < 1e-9);
        let mun = first_drive(&mut wheel, 0.166, false).0;
        assert!((mun - 0.8332).abs() < 1e-9, "{mun}");
        // stronger traction control, gravity's share only
        wheel.dynamics.traction_control = 5.0;
        assert!((first_drive(&mut wheel, 0.166, false).0 - 0.166).abs() < 1e-9);
        // traction control off: the limiter as set, whatever the gravity
        wheel.drive_limit = Some(0.4);
        assert!((first_drive(&mut wheel, 0.166, false).0 - 0.4).abs() < 1e-9);
        wheel.motor_invert = true;
        assert!((first_drive(&mut wheel, 1.0, false).0 + 0.4).abs() < 1e-9);
        wheel.motor_off = true;
        assert_eq!(first_drive(&mut wheel, 1.0, false).0, 0.0);
        // brakes at half strength
        wheel.brake_share = Some(0.5);
        assert!((first_drive(&mut wheel, 1.0, true).1 - 0.5).abs() < 1e-9);
    }

    /// KSP2's own wheel inputs, every half second of the Inquisitive Rover's straight run at half throttle
    /// (reference ksp2-strike-roverline-vpp, the `Vpp` columns of taxi-wheels.csv, wheels 6 and 12 ahead
    /// and 8 behind): rear (1) or not (0), the spin at the start of the step, rad/s, the contact velocity
    /// (sideways, forward), m/s, the load, kN, the drive torque, kN·m, and the forward tyre force KSP2
    /// applied (smoothed), kN.
    const KSP2_ROVER_WHEEL_STEPS: [(u8, f64, f64, f64, f64, f64, f64); 36] = [
        (0, 8.37249, 0.00079, 1.35633, 1.2527, 0.06500, 0.13587),
        (1, 8.37254, -0.00111, 1.35634, 2.5930, 0.06500, 0.08400),
        (0, 8.37779, 0.00282, 1.35717, 0.9677, 0.06500, 0.13569),
        (0, 10.84005, 0.00070, 1.74977, 1.3031, 0.06000, 0.12383),
        (1, 10.84005, -0.00127, 1.74978, 2.5272, 0.06000, 0.07685),
        (0, 10.84548, 0.00279, 1.75063, 1.0336, 0.06000, 0.12389),
        (0, 13.06886, 0.00043, 2.10513, 1.2367, 0.05500, 0.11065),
        (1, 13.06873, -0.00145, 2.10514, 2.4034, 0.05500, 0.06762),
        (0, 13.07412, 0.00245, 2.10595, 1.0483, 0.05000, 0.10372),
        (0, 15.10396, 0.00018, 2.42978, 1.2717, 0.05000, 0.09824),
        (1, 15.10416, -0.00162, 2.42978, 2.2512, 0.05000, 0.05916),
        (0, 15.10896, 0.00209, 2.43060, 1.1579, 0.05000, 0.09810),
        (0, 17.12599, 0.00016, 2.75330, 1.2409, 0.05000, 0.09863),
        (1, 17.12606, -0.00163, 2.75329, 2.2522, 0.05000, 0.05961),
        (0, 17.13069, 0.00207, 2.75410, 1.1487, 0.05000, 0.09858),
        (0, 19.14365, 0.00027, 3.07566, 1.2368, 0.05000, 0.10055),
        (1, 19.14347, -0.00154, 3.07571, 2.3110, 0.05000, 0.06125),
        (0, 19.14805, 0.00218, 3.07655, 1.0614, 0.05000, 0.10009),
        (0, 21.15212, 0.00004, 3.39739, 1.2420, 0.05000, 0.10021),
        (1, 21.15213, -0.00176, 3.39744, 2.3082, 0.05000, 0.06099),
        (0, 21.15749, 0.00196, 3.39824, 1.0869, 0.05000, 0.10006),
        (0, 23.17058, -0.00020, 3.72036, 1.1867, 0.05000, 0.09723),
        (1, 23.17066, -0.00209, 3.72037, 2.3267, 0.05000, 0.06977),
        (0, 23.17585, 0.00183, 3.72120, 1.0865, 0.05000, 0.09802),
        (0, 25.07979, 0.00001, 4.02468, 1.2206, 0.04500, 0.08562),
        (1, 25.08014, -0.00209, 4.02467, 2.3483, 0.04500, 0.06445),
        (0, 25.08561, 0.00226, 4.02561, 1.0973, 0.04500, 0.08694),
        (0, 27.01420, -0.00014, 4.33483, 1.2083, 0.04500, 0.07978),
        (1, 27.01422, -0.00287, 4.33475, 2.2876, 0.04500, 0.07008),
        (0, 27.02169, 0.00277, 4.33597, 1.0264, 0.04500, 0.10157),
        (0, 29.01784, -0.00043, 4.65593, 1.2127, 0.04500, 0.09826),
        (1, 29.01793, -0.00308, 4.65584, 2.2626, 0.04500, 0.06444),
        (0, 29.02588, 0.00241, 4.65701, 1.0984, 0.04500, 0.09982),
        (0, 30.94317, -0.00019, 4.96240, 1.2689, 0.04000, 0.08946),
        (1, 30.94362, -0.00253, 4.96238, 2.3268, 0.04000, 0.05811),
        (0, 30.95028, 0.00230, 4.96352, 1.0888, 0.04000, 0.08939),
    ];

    #[test]
    fn rover_tyres_push_as_hard_as_ksp2s_from_the_same_wheel_inputs() {
        // the friction KSP2 really uses: with the Linear curve and the part's adherent friction these wheels
        // pushed 0.15 kN ahead and 0.12 kN behind, against KSP2's 0.10 and 0.065
        let d = WheelDynamics {
            mass_t: 0.04,
            friction_adherent: 0.3,
            peak_slip_mps: 3.0,
            friction_peak: 1.5,
            limit_slip_mps: 6.0,
            friction_limit: 1.3,
            gee_bias: 1.6,
            ..Default::default()
        };
        let friction = Friction::new(&d, 1.0);
        let mut sums = [[0.0; 2]; 2];
        for (rear, spin, vx, vy, load, drive, ksp2) in KSP2_ROVER_WHEEL_STEPS {
            let tyre = Tyre {
                friction: &friction,
                load,
                radius: 0.16,
                inertia: MIN_WHEEL_INERTIA,
                velocity: [vx, vy],
                // VehicleBase.CalculateLocalFrame: half the stopping impulse of the wheel's load
                external: [
                    -0.5 * load / 9.81 * vx / WHEEL_DT,
                    -0.5 * load / 9.81 * vy / WHEEL_DT,
                ],
            };
            let (force, after) = tyre.frame(spin, drive, 0.0, WHEEL_DT);
            // the wheel rolls with the ground, as KSP2's did
            assert!((after * 0.16 - vy).abs() < 0.01, "{after} {vy}");
            sums[rear as usize][0] += force[1];
            sums[rear as usize][1] += ksp2;
        }
        for [ours, ksp2] in sums {
            assert!(
                (ours / ksp2 - 1.0).abs() < 0.05,
                "{ours} against KSP2's {ksp2}"
            );
        }
    }
}
