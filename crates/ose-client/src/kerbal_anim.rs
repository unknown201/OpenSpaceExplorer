//! A Kerbal's EVA animation as KSP2's `animtree_kerbal_eva` animator runs it: its states (IDLES, MOVEMENT,
//! ZERO_G, JUMP_START, JUMP_END, LADDER, FLAG_PLANT), the transitions between them and their cross-fade times
//! and exit times, read from the controller in `kerbal_shared_assets_all.bundle`. Each frame gives the clips to
//! blend and their weights; the walk and the run play in step, as the animator's blend tree keeps them.
//!
//! IDLES, MOVEMENT, JUMP_START and JUMP_END blend their clips by `fGravity`, the local gravity over 9.80665
//! (`KerbalBehavior` sets it from `gravityForPos`): the low-gravity ("_log") set at 0.5 and below, so on the Mun
//! and Minmus, the normal set at 1 and the high-gravity ("_hig") set at 1.5 and above. Switching the jetpack on
//! or off (`tToggleJetPack`) plays JP_OPEN / JP_CLOSE, or their _SUSPENDED states in the air, which set
//! `fEVAOn` half a second in; with it on, ZERO_G leans the way the pack pushes (the `fly_*` clips).

/// One of the animator's states we play.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Movement,
    /// ZERO_G: off the ground (falling, floating, between a jump's take-off and landing).
    Air,
    JumpStart,
    JumpEnd,
    Ladder,
    FlagPlant,
    /// JP_OPEN / JP_CLOSE: switching the jetpack on or off standing; JP_OPEN_SUSPENDED / JP_CLOSE_SUSPENDED
    /// in the air.
    JetpackOpen,
    JetpackClose,
    JetpackOpenAir,
    JetpackCloseAir,
    /// Floating in the water (`EVAAnimationState.IsSwimming`): treading water, or the stroke while moving.
    Swim,
}

/// What the animator reads each frame (its parameters, from what the Kerbal does).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Inputs {
    /// fMoveBF: forward (+) or back (-), -1..1.
    pub move_fb: f32,
    /// fMoveLR: right (+) or left (-), -1..1.
    pub move_lr: f32,
    /// fSprint: walk (0) to run (1).
    pub sprint: f32,
    /// fMoveDU on a ladder: climbing up (+) or down (-), -1..1.
    pub climb: f32,
    /// bOnLadder.
    pub on_ladder: bool,
    /// bFalling: not standing on anything.
    pub falling: bool,
    /// tJump: a jump started this frame.
    pub jump: bool,
    /// tPlantFlag: a flag is being planted (from this frame).
    pub plant_flag: bool,
    /// bIsSwimming: floating in the water.
    pub swimming: bool,
    /// fGravity: the local gravity over 9.80665 (1 on Kerbin, 0.17 on the Mun).
    pub gravity: f32,
    /// The jetpack is on (`IsJetpackInUse`, the Kerbal's RCS); a change fires tToggleJetPack.
    pub jetpack: bool,
    /// fMoveLR, fMoveDU, fMoveBF under the jetpack in the air: the push asked for, -1..1 each.
    pub fly: [f32; 3],
}

impl Default for Inputs {
    fn default() -> Self {
        Self {
            move_fb: 0.0,
            move_lr: 0.0,
            sprint: 0.0,
            climb: 0.0,
            on_ladder: false,
            falling: false,
            jump: false,
            plant_flag: false,
            swimming: false,
            gravity: 1.0,
            jetpack: false,
            fly: [0.0; 3],
        }
    }
}

/// The animator's fGravity blend (thresholds 0.5, 1, 1.5): the weights of the low, normal and high-gravity
/// clips.
pub fn gravity_weights(g: f32) -> [f32; 3] {
    let g = if g.is_finite() {
        g.clamp(0.5, 1.5)
    } else {
        1.0
    };
    if g <= 1.0 {
        let a = (g - 0.5) / 0.5;
        [1.0 - a, a, 0.0]
    } else {
        let a = (g - 1.0) / 0.5;
        [0.0, 1.0 - a, a]
    }
}

/// A gravity-blended clip's low (0), normal (1) or high (2) gravity variant.
fn variant(base: &'static str, k: usize) -> &'static str {
    match (base, k) {
        ("idle", 0) => "idle_log",
        ("idle", 2) => "idle_hig",
        ("walk", 0) => "walk_log",
        ("walk", 2) => "walk_hig",
        ("walk_back", 0) => "walk_back_log",
        ("walk_back", 2) => "walk_back_hig",
        ("walk_l", 0) => "walk_l_log",
        ("walk_l", 2) => "walk_l_hig",
        ("walk_r", 0) => "walk_r_log",
        ("walk_r", 2) => "walk_r_hig",
        ("run", 0) => "run_log",
        ("run", 2) => "run_hig",
        ("jump_start", 0) => "jump_start_log",
        ("jump_start", 2) => "jump_start_hig",
        ("jump_end", 0) => "jump_end_log",
        ("jump_end", 2) => "jump_end_hig",
        _ => base,
    }
}

/// The clip a gravity variant stands in for ("walk_log" -> "walk"), for a model exported without it.
pub fn gravity_base(clip: &str) -> Option<&'static str> {
    let base = clip
        .strip_suffix("_log")
        .or_else(|| clip.strip_suffix("_hig"))?;
    [
        "idle",
        "walk",
        "walk_back",
        "walk_l",
        "walk_r",
        "run",
        "jump_start",
        "jump_end",
    ]
    .into_iter()
    .find(|b| *b == base)
}

/// The cross-fade (seconds) and, for a transition that waits for its clip, the share of the clip it waits for.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Transition {
    to: State,
    fade_s: f32,
}

/// The animator: the state, when it was entered, and the state it is fading from.
#[derive(Clone, Debug)]
pub struct Machine {
    state: State,
    since: f64,
    from: Option<(State, f64)>,
    fade_start: f64,
    fade_s: f32,
    /// The walk-run cycle's phase (0..1), shared by the clips of the MOVEMENT blend tree.
    phase: f32,
    last: Option<f64>,
    /// fEVAOn: 0 with the jetpack off, 1 on; set half a second into JP_OPEN / JP_CLOSE.
    eva_on: f32,
    eva_set: Option<(f64, f32)>,
    /// The jetpack as the animator last switched it (None before the first frame).
    jetpack: Option<bool>,
}

/// Clip lengths, s (the exported clips; fallbacks if a model lacks one).
pub trait Durations {
    fn duration(&self, clip: &str) -> f32;
}

impl<F: Fn(&str) -> f32> Durations for F {
    fn duration(&self, clip: &str) -> f32 {
        self(clip)
    }
}

/// KSP2's EVA animator times (animtree_kerbal_eva).
pub mod timing {
    /// IDLES -> MOVEMENT when |fMoveBF| or |fMoveLR| > 0.1.
    pub const IDLE_TO_MOVE_S: f32 = 0.05;
    /// MOVEMENT -> IDLES once both are within 0.01 of zero.
    pub const MOVE_TO_IDLE_S: f32 = 0.5;
    /// IDLES -> JUMP_START (MOVEMENT: 0.05 s).
    pub const IDLE_TO_JUMP_S: f32 = 0.0;
    pub const MOVE_TO_JUMP_S: f32 = 0.05;
    /// JUMP_START -> ZERO_G at 0.59 of the take-off clip, fading 0.21 s.
    pub const JUMP_START_EXIT: f32 = 0.59;
    pub const JUMP_START_TO_AIR_S: f32 = 0.21;
    /// Any state -> ZERO_G when it starts falling (tStartFloating).
    pub const START_FLOATING_S: f32 = 0.10;
    /// ZERO_G -> JUMP_END when it stops falling.
    pub const AIR_TO_LAND_S: f32 = 0.05;
    /// JUMP_END -> IDLES at 0.56 of the landing clip, or -> MOVEMENT at once when moving; 0.25 s either way.
    pub const LAND_EXIT: f32 = 0.56;
    pub const LAND_TO_NEXT_S: f32 = 0.25;
    /// Any state -> LADDER on grabbing one; LADDER -> IDLES on letting go.
    pub const LADDER_S: f32 = 0.25;
    /// Any state -> FLAG_PLANT; FLAG_PLANT -> IDLES at 0.97 of the clip, fading 0.02 s.
    pub const TO_FLAG_S: f32 = 0.05;
    pub const FLAG_EXIT: f32 = 0.97;
    pub const FLAG_TO_IDLE_S: f32 = 0.02;
    /// Into and out of the water. Ours: the swim states' transitions were not in the dumped set.
    pub const SWIM_S: f32 = 0.25;
    /// tToggleJetPack: IDLES -> JP_OPEN / JP_CLOSE 0.05 s; MOVEMENT (once still) -> JP_OPEN 0.25 s, JP_CLOSE
    /// 0.1 s; ZERO_G -> JP_OPEN_SUSPENDED / JP_CLOSE_SUSPENDED 0.25 s.
    pub const IDLE_TO_JETPACK_S: f32 = 0.05;
    pub const MOVE_TO_JETPACK_OPEN_S: f32 = 0.25;
    pub const MOVE_TO_JETPACK_CLOSE_S: f32 = 0.10;
    pub const AIR_TO_JETPACK_S: f32 = 0.25;
    /// Out of them at 0.99 of the clip, fading 0.01 s, to IDLES (ZERO_G from the _SUSPENDED ones).
    pub const JETPACK_EXIT: f32 = 0.99;
    pub const JETPACK_OUT_S: f32 = 0.01;
    /// Their `AnimationBehaviour_SetFloat` sets fEVAOn this long after entering.
    pub const EVA_ON_DELAY_S: f64 = 0.5;
}

fn moving(i: &Inputs) -> bool {
    i.move_fb.abs() > 0.1 || i.move_lr.abs() > 0.1
}

fn still(i: &Inputs) -> bool {
    i.move_fb.abs() < 0.01 && i.move_lr.abs() < 0.01
}

/// A gravity-blended clip's length: its variants' lengths by their weights.
fn blended_length(base: &'static str, g: f32, d: &dyn Durations) -> f32 {
    let w = gravity_weights(g);
    (0..3).map(|k| w[k] * d.duration(variant(base, k))).sum()
}

/// The one-shot clip of the jetpack states.
fn state_clip(s: State) -> &'static str {
    match s {
        State::JetpackOpen => "jetpack_open",
        State::JetpackClose => "jetpack_close",
        State::JetpackOpenAir => "jetpack_open_air",
        State::JetpackCloseAir => "jetpack_close_air",
        _ => "idle",
    }
}

/// ZERO_G with the jetpack on: fMoveDU blends down (-1), level (0) and up (1); level is a 2D blend of fMoveLR
/// and fMoveBF over back, forward, left, right and still. Ours shares the level weight out by the size of
/// each push (KSP2's 2D simple-directional blend agrees with it on the axes and in the middle).
fn fly_clips(t: f32, fly: [f32; 3]) -> Vec<(&'static str, f32, bool, f32)> {
    let [lr, du, bf] = fly.map(|v| {
        if v.is_finite() {
            v.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    });
    let level = 1.0 - du.abs();
    let (x, y) = (lr.abs(), bf.abs());
    let push = x.max(y);
    let (wx, wy) = if x + y > 0.0 {
        (push * x / (x + y), push * y / (x + y))
    } else {
        (0.0, 0.0)
    };
    let mut out = vec![
        (if du > 0.0 { "fly_u" } else { "fly_d" }, t, true, du.abs()),
        ("air_jp", t, true, level * (1.0 - push)),
        (
            if lr > 0.0 { "fly_r" } else { "fly_l" },
            t,
            true,
            level * wx,
        ),
        (
            if bf > 0.0 { "fly_f" } else { "fly_b" },
            t,
            true,
            level * wy,
        ),
    ];
    out.retain(|c| c.3 > 0.0);
    out
}

impl Machine {
    pub fn new(now: f64) -> Self {
        Self {
            state: State::Idle,
            since: now,
            from: None,
            fade_start: now,
            fade_s: 0.0,
            phase: 0.0,
            last: None,
            eva_on: 0.0,
            eva_set: None,
            jetpack: None,
        }
    }

    /// fEVAOn: whether the animator plays the jetpack-on set.
    pub fn eva_on(&self) -> f32 {
        self.eva_on
    }

    pub fn state(&self) -> State {
        self.state
    }

    fn go(&mut self, now: f64, t: Transition) {
        if t.to == self.state {
            return;
        }
        self.from = Some((self.state, self.since));
        self.fade_start = now;
        self.fade_s = t.fade_s;
        self.state = t.to;
        self.since = now;
    }

    /// Normalized time of the current state's one-shot clip.
    fn progress(&self, now: f64, clip: &str, d: &dyn Durations) -> f32 {
        ((now - self.since) as f32 / d.duration(clip).max(1e-3)).max(0.0)
    }

    /// Normalized time of a gravity-blended one-shot: its clips play in step over their blended length.
    fn progress_by_gravity(&self, now: f64, base: &'static str, g: f32, d: &dyn Durations) -> f32 {
        ((now - self.since) as f32 / blended_length(base, g, d).max(1e-3)).max(0.0)
    }

    /// Advance to `now`: take the transitions the inputs and clip times call for.
    pub fn update(&mut self, now: f64, i: &Inputs, d: &dyn Durations) {
        use timing::*;
        let dt = self.last.map_or(0.0, |l| (now - l).max(0.0)) as f32;
        self.last = Some(now);
        // the walk-run cycle runs at the blended clip length
        let walk = blended_length("walk", i.gravity, d);
        let cycle = walk + (blended_length("run", i.gravity, d) - walk) * i.sprint.clamp(0.0, 1.0);
        // fEVAOn follows the jetpack half a second into JP_OPEN / JP_CLOSE
        if let Some((_, v)) = self.eva_set.filter(|(at, _)| now >= *at) {
            self.eva_on = v;
            self.eva_set = None;
        }
        let switched = match self.jetpack {
            Some(j) => j,
            None => {
                // as the Kerbal first shows up: no switching animation
                self.eva_on = if i.jetpack { 1.0 } else { 0.0 };
                self.jetpack = Some(i.jetpack);
                i.jetpack
            }
        };
        // tToggleJetPack, held until a state takes it
        let toggle = i.jetpack != switched;
        self.phase = (self.phase + dt / cycle.max(1e-3)).fract();
        // any-state transitions
        if i.on_ladder {
            self.go(
                now,
                Transition {
                    to: State::Ladder,
                    fade_s: LADDER_S,
                },
            );
            return;
        }
        if i.swimming {
            self.go(
                now,
                Transition {
                    to: State::Swim,
                    fade_s: SWIM_S,
                },
            );
            return;
        }
        if i.plant_flag && self.state != State::FlagPlant {
            self.go(
                now,
                Transition {
                    to: State::FlagPlant,
                    fade_s: TO_FLAG_S,
                },
            );
            return;
        }
        let t = match self.state {
            State::Ladder => Some(Transition {
                to: State::Idle,
                fade_s: LADDER_S,
            }),
            // out of the water: onto the bed (or a craft), or into the air under the pack
            State::Swim => Some(Transition {
                to: if i.falling { State::Air } else { State::Idle },
                fade_s: SWIM_S,
            }),
            State::Idle if i.jump => Some(Transition {
                to: State::JumpStart,
                fade_s: IDLE_TO_JUMP_S,
            }),
            State::Movement if i.jump => Some(Transition {
                to: State::JumpStart,
                fade_s: MOVE_TO_JUMP_S,
            }),
            State::Idle | State::Movement | State::JumpEnd | State::FlagPlant if i.falling => {
                Some(Transition {
                    to: State::Air,
                    fade_s: START_FLOATING_S,
                })
            }
            State::Idle if moving(i) => Some(Transition {
                to: State::Movement,
                fade_s: IDLE_TO_MOVE_S,
            }),
            State::Movement if still(i) => Some(Transition {
                to: State::Idle,
                fade_s: MOVE_TO_IDLE_S,
            }),
            State::Idle if toggle => Some(Transition {
                to: if i.jetpack {
                    State::JetpackOpen
                } else {
                    State::JetpackClose
                },
                fade_s: IDLE_TO_JETPACK_S,
            }),
            State::Movement if toggle && still(i) => Some(if i.jetpack {
                Transition {
                    to: State::JetpackOpen,
                    fade_s: MOVE_TO_JETPACK_OPEN_S,
                }
            } else {
                Transition {
                    to: State::JetpackClose,
                    fade_s: MOVE_TO_JETPACK_CLOSE_S,
                }
            }),
            State::Air if toggle => Some(Transition {
                to: if i.jetpack {
                    State::JetpackOpenAir
                } else {
                    State::JetpackCloseAir
                },
                fade_s: AIR_TO_JETPACK_S,
            }),
            State::JetpackOpen | State::JetpackClose
                if self.progress(now, state_clip(self.state), d) >= JETPACK_EXIT =>
            {
                Some(Transition {
                    to: State::Idle,
                    fade_s: JETPACK_OUT_S,
                })
            }
            State::JetpackOpenAir | State::JetpackCloseAir
                if self.progress(now, state_clip(self.state), d) >= JETPACK_EXIT =>
            {
                Some(Transition {
                    to: State::Air,
                    fade_s: JETPACK_OUT_S,
                })
            }
            State::JumpStart
                if self.progress_by_gravity(now, "jump_start", i.gravity, d) >= JUMP_START_EXIT =>
            {
                Some(Transition {
                    to: State::Air,
                    fade_s: JUMP_START_TO_AIR_S,
                })
            }
            State::Air if !i.falling => Some(Transition {
                to: State::JumpEnd,
                fade_s: AIR_TO_LAND_S,
            }),
            State::JumpEnd if !still(i) => Some(Transition {
                to: State::Movement,
                fade_s: LAND_TO_NEXT_S,
            }),
            State::JumpEnd
                if self.progress_by_gravity(now, "jump_end", i.gravity, d) >= LAND_EXIT =>
            {
                Some(Transition {
                    to: State::Idle,
                    fade_s: LAND_TO_NEXT_S,
                })
            }
            State::FlagPlant if self.progress(now, "flag_plant", d) >= FLAG_EXIT => {
                Some(Transition {
                    to: State::Idle,
                    fade_s: FLAG_TO_IDLE_S,
                })
            }
            _ => None,
        };
        if let Some(t) = t {
            if matches!(
                t.to,
                State::JetpackOpen
                    | State::JetpackClose
                    | State::JetpackOpenAir
                    | State::JetpackCloseAir
            ) {
                self.jetpack = Some(i.jetpack);
                let on = matches!(t.to, State::JetpackOpen | State::JetpackOpenAir);
                self.eva_set = Some((now + EVA_ON_DELAY_S, if on { 1.0 } else { 0.0 }));
            }
            self.go(now, t);
        }
    }

    /// The clips a state plays: (clip, time s, looping, weight within the state).
    fn state_clips(
        &self,
        s: State,
        since: f64,
        now: f64,
        i: &Inputs,
        d: &dyn Durations,
    ) -> Vec<(&'static str, f32, bool, f32)> {
        let t = (now - since).max(0.0) as f32;
        let g = gravity_weights(i.gravity);
        // a gravity-blended one-shot: every clip at the same share of its length
        let one_shot = |base: &'static str| -> Vec<(&'static str, f32, bool, f32)> {
            let p = t / blended_length(base, i.gravity, d).max(1e-3);
            (0..3)
                .filter(|k| g[*k] > 0.0)
                .map(|k| {
                    let c = variant(base, k);
                    (c, p * d.duration(c), false, g[k])
                })
                .collect()
        };
        match s {
            State::Idle => (0..3)
                .filter(|k| g[*k] > 0.0)
                .map(|k| (variant("idle", k), t, true, g[k]))
                .collect(),
            State::Air if self.eva_on > 0.0 => fly_clips(t, i.fly),
            State::Air => vec![("air", t, true, 1.0)],
            State::JumpStart => one_shot("jump_start"),
            State::JumpEnd => one_shot("jump_end"),
            State::FlagPlant => vec![("flag_plant", t, false, 1.0)],
            State::JetpackOpen
            | State::JetpackClose
            | State::JetpackOpenAir
            | State::JetpackCloseAir => vec![(state_clip(s), t, false, 1.0)],
            State::Swim => {
                // the stroke as fast as it swims (`NormalToSprintBlend`), treading water when still
                let m = (i.move_fb.abs().max(i.move_lr.abs())).clamp(0.0, 1.0);
                vec![("swim_idle", t, true, 1.0 - m), ("swim", t, true, m)]
            }
            State::Ladder => {
                let c = i.climb.clamp(-1.0, 1.0);
                vec![
                    ("ladder_up", t, true, c.max(0.0)),
                    ("ladder_idle", t, true, 1.0 - c.abs()),
                    ("ladder_down", t, true, (-c).max(0.0)),
                ]
            }
            State::Movement => {
                // in step: every clip at the shared phase, each blended by the gravity
                let at = |clip: &'static str| self.phase * d.duration(clip);
                let base: Vec<(&'static str, f32)> = if i.move_lr.abs() > i.move_fb.abs() {
                    let side = if i.move_lr > 0.0 { "walk_r" } else { "walk_l" };
                    vec![(side, 1.0)]
                } else if i.move_fb < -0.01 {
                    vec![("walk_back", 1.0)]
                } else {
                    let s = i.sprint.clamp(0.0, 1.0);
                    vec![("walk", 1.0 - s), ("run", s)]
                };
                let mut out = Vec::new();
                for (c, w) in base {
                    for (k, gk) in g.iter().enumerate() {
                        if *gk > 0.0 && w > 0.0 {
                            let v = variant(c, k);
                            out.push((v, at(v), true, w * gk));
                        }
                    }
                }
                out
            }
        }
    }

    /// The clips to blend now and their weights (summing to 1): the state faded in over the one it left.
    pub fn clips(
        &self,
        now: f64,
        i: &Inputs,
        d: &dyn Durations,
    ) -> Vec<(&'static str, f32, bool, f32)> {
        let a = if self.fade_s > 0.0 {
            (((now - self.fade_start) as f32) / self.fade_s).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let mut out: Vec<_> = self
            .state_clips(self.state, self.since, now, i, d)
            .into_iter()
            .map(|(c, t, l, w)| (c, t, l, w * a))
            .collect();
        if let Some((s, since)) = self.from.filter(|_| a < 1.0) {
            out.extend(
                self.state_clips(s, since, now, i, d)
                    .into_iter()
                    .map(|(c, t, l, w)| (c, t, l, w * (1.0 - a))),
            );
        }
        out.retain(|c| c.3 > 1e-4);
        out
    }

    /// The share the current state has of the pose (1 once its cross-fade is over).
    pub fn fade_in(&self, now: f64) -> f32 {
        if self.fade_s > 0.0 {
            (((now - self.fade_start) as f32) / self.fade_s).clamp(0.0, 1.0)
        } else {
            1.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(clip: &str) -> f32 {
        // the exported clips' lengths (tools/export_kerbal_anim.py)
        match gravity_base(clip).unwrap_or(clip) {
            _ if clip == "run_log" => 1.10,
            _ if clip == "idle_log" => 12.0,
            "walk" | "walk_back" | "walk_l" | "walk_r" => 0.83,
            "run" => 0.53,
            "jump_start" => 0.50,
            "jump_end" => 0.57,
            "jetpack_open" | "jetpack_close" | "jetpack_open_air" | "jetpack_close_air" => 1.5,
            "flag_plant" => 8.13,
            "ladder_up" | "ladder_down" => 2.0,
            _ => 6.0,
        }
    }

    fn run(m: &mut Machine, from: f64, to: f64, i: &Inputs) {
        let mut t = from;
        while t < to - 1e-9 {
            t += 0.02;
            m.update(t, i, &d);
        }
    }

    #[test]
    fn walking_fades_in_over_a_twentieth_of_a_second_and_out_over_half_a_second() {
        let mut m = Machine::new(0.0);
        let walk = Inputs {
            move_fb: 1.0,
            ..Default::default()
        };
        m.update(0.02, &walk, &d);
        assert_eq!(m.state(), State::Movement);
        assert!(
            (m.fade_in(0.02 + 0.025) - 0.5).abs() < 1e-3,
            "half way at 25 ms"
        );
        assert_eq!(m.fade_in(0.02 + 0.05), 1.0);
        run(&mut m, 0.02, 1.0, &walk);
        let stop = Inputs::default();
        m.update(1.02, &stop, &d);
        assert_eq!(m.state(), State::Idle);
        assert!(
            (m.fade_in(1.02 + 0.25) - 0.5).abs() < 1e-3,
            "MOVEMENT -> IDLES takes 0.5 s"
        );
        // the walk still shows half way through the fade
        let clips = m.clips(1.27, &stop, &d);
        let w = |n: &str| clips.iter().filter(|c| c.0 == n).map(|c| c.3).sum::<f32>();
        assert!(
            (w("idle") - 0.5).abs() < 1e-3 && (w("walk") - 0.5).abs() < 1e-3,
            "{clips:?}"
        );
    }

    #[test]
    fn a_jump_takes_off_flies_and_lands_on_the_animator_s_times() {
        let mut m = Machine::new(0.0);
        let jump = Inputs {
            jump: true,
            falling: true,
            ..Default::default()
        };
        m.update(0.02, &jump, &d);
        assert_eq!(m.state(), State::JumpStart);
        let air = Inputs {
            falling: true,
            ..Default::default()
        };
        // JUMP_START -> ZERO_G at 0.59 of the 0.5 s take-off
        run(&mut m, 0.02, 0.30, &air);
        assert_eq!(m.state(), State::JumpStart);
        run(&mut m, 0.30, 0.34, &air);
        assert_eq!(m.state(), State::Air);
        run(&mut m, 0.34, 1.2, &air);
        let down = Inputs::default();
        m.update(1.22, &down, &d);
        assert_eq!(m.state(), State::JumpEnd);
        // JUMP_END -> IDLES at 0.56 of the 0.57 s landing
        run(&mut m, 1.22, 1.50, &down);
        assert_eq!(m.state(), State::JumpEnd);
        run(&mut m, 1.50, 1.56, &down);
        assert_eq!(m.state(), State::Idle);
        // walking out of a landing goes straight to MOVEMENT
        let mut m2 = m.clone();
        let fall = Inputs {
            falling: true,
            ..Default::default()
        };
        m2.update(2.0, &fall, &d);
        assert_eq!(
            m2.state(),
            State::Air,
            "walking off an edge floats (tStartFloating)"
        );
        m2.update(2.5, &down, &d);
        m2.update(
            2.52,
            &Inputs {
                move_fb: 1.0,
                ..Default::default()
            },
            &d,
        );
        assert_eq!(m2.state(), State::Movement);
    }

    #[test]
    fn ladder_and_flag_are_entered_from_anywhere_and_left_as_the_animator_does() {
        let mut m = Machine::new(0.0);
        let ladder = Inputs {
            on_ladder: true,
            climb: 1.0,
            ..Default::default()
        };
        m.update(0.02, &ladder, &d);
        assert_eq!(m.state(), State::Ladder);
        let clips = m.clips(0.5, &ladder, &d);
        assert_eq!(
            clips.iter().find(|c| c.0 == "ladder_up").map(|c| c.3),
            Some(1.0)
        );
        m.update(
            0.6,
            &Inputs {
                falling: true,
                ..Default::default()
            },
            &d,
        );
        assert_eq!(m.state(), State::Idle, "LADDER -> IDLES on letting go");
        m.update(
            0.62,
            &Inputs {
                falling: true,
                ..Default::default()
            },
            &d,
        );
        assert_eq!(m.state(), State::Air, "then floats while it falls");
        m.update(2.0, &Inputs::default(), &d);
        let flag = Inputs {
            plant_flag: true,
            ..Default::default()
        };
        m.update(3.0, &flag, &d);
        assert_eq!(m.state(), State::FlagPlant);
        run(&mut m, 3.0, 3.0 + 8.13 * 0.96, &Inputs::default());
        assert_eq!(m.state(), State::FlagPlant);
        run(
            &mut m,
            3.0 + 8.13 * 0.96,
            3.0 + 8.13 * 0.98,
            &Inputs::default(),
        );
        assert_eq!(m.state(), State::Idle);
    }

    #[test]
    fn the_walk_and_the_run_blend_in_step_by_the_sprint() {
        let mut m = Machine::new(0.0);
        let half = Inputs {
            move_fb: 1.0,
            sprint: 0.5,
            ..Default::default()
        };
        run(&mut m, 0.0, 2.0, &half);
        let clips = m.clips(2.0, &half, &d);
        let walk = clips.iter().find(|c| c.0 == "walk").unwrap();
        let run_c = clips.iter().find(|c| c.0 == "run").unwrap();
        assert!((walk.3 - 0.5).abs() < 1e-3 && (run_c.3 - 0.5).abs() < 1e-3);
        assert!(
            (walk.1 / 0.83 - run_c.1 / 0.53).abs() < 1e-4,
            "same phase: {walk:?} {run_c:?}"
        );
    }

    #[test]
    fn a_kerbal_in_the_water_treads_water_strokes_while_it_swims_and_climbs_out_onto_the_bed() {
        let mut m = Machine::new(0.0);
        let still = Inputs {
            swimming: true,
            falling: true,
            ..Default::default()
        };
        m.update(0.02, &still, &d);
        assert_eq!(m.state(), State::Swim, "into the water from anywhere");
        let clips = m.clips(1.0, &still, &d);
        assert_eq!(
            clips.iter().find(|c| c.0 == "swim_idle").map(|c| c.3),
            Some(1.0)
        );
        let stroke = Inputs {
            move_fb: 1.0,
            ..still
        };
        m.update(1.1, &stroke, &d);
        let clips = m.clips(1.1, &stroke, &d);
        assert_eq!(clips.iter().find(|c| c.0 == "swim").map(|c| c.3), Some(1.0));
        // a jump asked for in the water does nothing
        m.update(
            1.2,
            &Inputs {
                jump: true,
                ..stroke
            },
            &d,
        );
        assert_eq!(m.state(), State::Swim);
        // standing on the bed in the shallows
        m.update(2.0, &Inputs::default(), &d);
        assert_eq!(m.state(), State::Idle);
    }

    /// Weight of a clip in the blend.
    fn w(clips: &[(&'static str, f32, bool, f32)], n: &str) -> f32 {
        clips.iter().filter(|c| c.0 == n).map(|c| c.3).sum()
    }

    #[test]
    fn the_mun_and_minmus_play_the_low_gravity_set_and_kerbin_the_normal_one() {
        // fGravity = g / 9.80665: the Mun 1.63, Minmus 0.491, Kerbin 9.81, a world at 1.25 g
        assert_eq!(gravity_weights(1.63 / 9.80665), [1.0, 0.0, 0.0]);
        assert_eq!(gravity_weights(0.491 / 9.80665), [1.0, 0.0, 0.0]);
        assert_eq!(gravity_weights(1.0), [0.0, 1.0, 0.0]);
        assert_eq!(gravity_weights(0.75), [0.5, 0.5, 0.0]);
        assert_eq!(gravity_weights(1.25), [0.0, 0.5, 0.5]);
        assert_eq!(gravity_weights(3.0), [0.0, 0.0, 1.0]);

        let mun = 1.63 / 9.80665;
        let mut m = Machine::new(0.0);
        let stand = Inputs {
            gravity: mun,
            ..Default::default()
        };
        m.update(0.5, &stand, &d);
        assert_eq!(w(&m.clips(0.5, &stand, &d), "idle_log"), 1.0);
        // walking and running on the Mun: the low-gravity walk and run, in step at their own lengths
        let run_half = Inputs {
            move_fb: 1.0,
            sprint: 0.5,
            ..stand
        };
        run(&mut m, 0.5, 2.0, &run_half);
        let clips = m.clips(2.0, &run_half, &d);
        assert!((w(&clips, "walk_log") - 0.5).abs() < 1e-4, "{clips:?}");
        assert!((w(&clips, "run_log") - 0.5).abs() < 1e-4, "{clips:?}");
        assert_eq!(w(&clips, "walk") + w(&clips, "run"), 0.0);
        let walk = clips.iter().find(|c| c.0 == "walk_log").unwrap();
        let run_c = clips.iter().find(|c| c.0 == "run_log").unwrap();
        assert!((walk.1 / 0.83 - run_c.1 / 1.10).abs() < 1e-4);

        // a jump on the Mun takes off and lands on the low-gravity clips, on the same exit times
        let mut m = Machine::new(0.0);
        let jump = Inputs {
            jump: true,
            falling: true,
            gravity: mun,
            ..Default::default()
        };
        m.update(0.02, &jump, &d);
        assert_eq!(m.state(), State::JumpStart);
        assert_eq!(w(&m.clips(0.1, &jump, &d), "jump_start_log"), 1.0);
        let air = Inputs {
            jump: false,
            ..jump
        };
        run(&mut m, 0.02, 0.30, &air);
        assert_eq!(m.state(), State::JumpStart);
        run(&mut m, 0.30, 0.34, &air);
        assert_eq!(m.state(), State::Air);
        let down = Inputs {
            gravity: mun,
            ..Default::default()
        };
        m.update(3.0, &down, &d);
        assert_eq!(m.state(), State::JumpEnd);
        assert_eq!(w(&m.clips(3.1, &down, &d), "jump_end_log"), 1.0);
    }

    #[test]
    fn switching_the_jetpack_on_and_off_plays_its_open_and_close_and_flies_on_the_pack() {
        let mut m = Machine::new(0.0);
        let off = Inputs::default();
        m.update(0.02, &off, &d);
        assert_eq!(m.eva_on(), 0.0);
        let on = Inputs {
            jetpack: true,
            ..off
        };
        m.update(1.0, &on, &d);
        assert_eq!(m.state(), State::JetpackOpen);
        assert_eq!(w(&m.clips(1.5, &on, &d), "jetpack_open"), 1.0);
        // fEVAOn half a second in
        run(&mut m, 1.0, 1.48, &on);
        assert_eq!(m.eva_on(), 0.0);
        run(&mut m, 1.48, 1.52, &on);
        assert_eq!(m.eva_on(), 1.0);
        // back to IDLES at 0.99 of the 1.5 s clip
        run(&mut m, 1.52, 2.46, &on);
        assert_eq!(m.state(), State::JetpackOpen);
        run(&mut m, 2.46, 2.52, &on);
        assert_eq!(m.state(), State::Idle);

        // off the ground on the pack: it leans the way it is pushed
        let flying = Inputs {
            falling: true,
            fly: [0.0, 0.0, 1.0],
            ..on
        };
        m.update(3.0, &flying, &d);
        assert_eq!(m.state(), State::Air);
        let clips = m.clips(4.0, &flying, &d);
        assert_eq!(w(&clips, "fly_f"), 1.0, "{clips:?}");
        let up = Inputs {
            fly: [0.0, 0.5, 0.0],
            ..flying
        };
        let clips = m.clips(4.0, &up, &d);
        assert!(
            (w(&clips, "fly_u") - 0.5).abs() < 1e-4 && (w(&clips, "air_jp") - 0.5).abs() < 1e-4
        );
        let corner = Inputs {
            fly: [-1.0, 0.0, 1.0],
            ..flying
        };
        let clips = m.clips(4.0, &corner, &d);
        assert!((w(&clips, "fly_l") - 0.5).abs() < 1e-4 && (w(&clips, "fly_f") - 0.5).abs() < 1e-4);

        // switched off in the air: JP_CLOSE_SUSPENDED, then the jetpack-off float
        let falling_off = Inputs {
            falling: true,
            ..off
        };
        m.update(5.0, &falling_off, &d);
        assert_eq!(m.state(), State::JetpackCloseAir);
        run(&mut m, 5.0, 6.6, &falling_off);
        assert_eq!(m.state(), State::Air);
        assert_eq!(m.eva_on(), 0.0);
        assert_eq!(w(&m.clips(7.0, &falling_off, &d), "air"), 1.0);

        // walking when it is switched: it opens once the Kerbal stands still
        let mut m = Machine::new(0.0);
        let walk = Inputs {
            move_fb: 1.0,
            ..off
        };
        m.update(0.02, &walk, &d);
        let walk_on = Inputs {
            jetpack: true,
            ..walk
        };
        run(&mut m, 0.02, 1.0, &walk_on);
        assert_eq!(m.state(), State::Movement);
        m.update(1.02, &on, &d);
        m.update(1.04, &on, &d);
        assert_eq!(m.state(), State::JetpackOpen);
    }

    #[test]
    fn a_kerbal_that_shows_up_with_its_jetpack_on_does_not_switch_it_again() {
        let mut m = Machine::new(0.0);
        let flying = Inputs {
            falling: true,
            jetpack: true,
            ..Default::default()
        };
        m.update(0.02, &flying, &d);
        assert_eq!(m.eva_on(), 1.0);
        run(&mut m, 0.02, 1.0, &flying);
        assert_eq!(m.state(), State::Air);
        assert_eq!(w(&m.clips(1.0, &flying, &d), "air_jp"), 1.0);
    }
}
