//! Vehicle Assembly Building: the editor model. A `Craft` part tree built by attaching catalog parts to a
//! selected part on matching attach nodes (stack top/bottom first, surface otherwise), subtree removal,
//! staging, and full tanks on placement. Pure data, unit-tested natively; `lib.rs` owns the screen.

use ose_data::craft::{Craft, CraftPart, Quat, StoredResource};
use ose_math::DVec3;
use std::collections::HashMap;

/// One part of GET /parts.json as the editor needs it.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct PartSpec {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub size_category: String,
    /// The original's part family, "0040-Methalox": the picker groups by it, in that order.
    #[serde(default)]
    pub family: String,
    #[serde(default)]
    pub mass_t: f64,
    #[serde(default)]
    pub crew_capacity: u32,
    #[serde(default)]
    pub stage_type: String,
    #[serde(default)]
    pub size_m: Option<DVec3>,
    #[serde(default)]
    pub center_m: Option<DVec3>,
    #[serde(default)]
    pub attach_nodes: Vec<NodeSpec>,
    #[serde(default)]
    pub has_engine: bool,
    #[serde(default)]
    pub is_decoupler: bool,
    /// Fuel flows through the part (decouplers and separators: never, whatever the craft says).
    #[serde(default = "yes")]
    pub fuel_cross_feed: bool,
    /// Its crossfeed can be switched (decouplers, separators, docking ports): the craft's value decides.
    #[serde(default)]
    pub crossfeed_toggle: bool,
    /// `(resource, capacity_units)`; filled to capacity when the part is placed.
    #[serde(default)]
    pub resource_containers: Vec<ContainerSpec>,
    /// Engine modes (thrust and specific impulse), for the part tooltip.
    #[serde(default)]
    pub engines: Vec<EngineSpec>,
    /// A parachute's defaults (opening pressure, full-deploy height), for its part window.
    #[serde(default)]
    pub parachute: Option<ChuteSpec>,
    /// A two-anchor part: "fuel_line" or "strut" (placed on one part, then run to another); empty otherwise.
    #[serde(default)]
    pub compound: String,
    /// Authored port geometry and capture limits; shared with the simulation through /parts.json.
    #[serde(default)]
    pub docking: Option<ose_data::DockingPort>,
    #[serde(default)]
    pub rcs_thrust_kn: f64,
    /// KSP2's modules on the part, without the `PartComponentModule_` prefix ("Command", "Parachute").
    #[serde(default)]
    pub modules: Vec<String>,
    /// It draws electric charge / makes it (see the server's `PartInfo`).
    #[serde(default)]
    pub uses_charge: bool,
    #[serde(default)]
    pub makes_charge: bool,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct ChuteSpec {
    pub min_pressure_atm: f64,
    pub deploy_altitude_m: f64,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct EngineSpec {
    /// The mode's id, which for the stock multi-mode engines is its display name ("Air Breathing", "Wet").
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub max_thrust_kn: f64,
    #[serde(default)]
    pub isp_vacuum_s: f64,
    #[serde(default)]
    pub isp_sea_level_s: f64,
    #[serde(default)]
    pub propellant_mixture: String,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct NodeSpec {
    pub id: String,
    #[serde(default)]
    pub node_type: String,
    #[serde(default)]
    pub position: DVec3,
    #[serde(default)]
    pub orientation: DVec3,
    #[serde(default)]
    pub size: i32,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct ContainerSpec {
    pub resource: String,
    #[serde(default)]
    pub capacity_units: f64,
}

fn yes() -> bool {
    true
}

impl PartSpec {
    pub fn is_stack_node(n: &NodeSpec) -> bool {
        n.node_type.eq_ignore_ascii_case("stack")
    }
    pub fn size(&self) -> DVec3 {
        self.size_m.unwrap_or(DVec3::new(
            crate::thumb::DEFAULT_SIZE_M,
            crate::thumb::DEFAULT_SIZE_M,
            crate::thumb::DEFAULT_SIZE_M,
        ))
    }
    pub fn centre(&self) -> DVec3 {
        self.center_m.unwrap_or(DVec3::ZERO)
    }
    /// Parts that take part in staging (engines, decouplers, parachutes).
    pub fn is_stageable(&self) -> bool {
        !(self.stage_type.is_empty() || self.stage_type == "None")
    }
    /// A fuel line or strut: placed on one part, then its far end on another.
    pub fn is_compound(&self) -> bool {
        !self.compound.is_empty()
    }
    pub fn has_module(&self, name: &str) -> bool {
        self.modules.iter().any(|m| m == name)
    }
    pub fn display_title(&self) -> &str {
        if self.title.is_empty() || self.title.starts_with('#') {
            &self.id
        } else {
            &self.title
        }
    }
}

pub type Catalog = HashMap<String, PartSpec>;

const IDENTITY: Quat = Quat {
    x: 0.0,
    y: 0.0,
    z: 0.0,
    w: 1.0,
};

/// Rotate `v` by the unit quaternion `q`.
fn quat_rotate(q: Quat, v: DVec3) -> DVec3 {
    let u = DVec3::new(q.x, q.y, q.z);
    let t = u.cross(v) * 2.0;
    v + t * q.w + u.cross(t)
}

/// The craft under construction plus the selection.
#[derive(Clone, Debug)]
pub struct Editor {
    pub craft: Craft,
    pub selected: Option<usize>,
    /// A new craft starts as a plane (its first part lying along the floor).
    pub plane_new: bool,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new("Untitled craft")
    }
}

impl Editor {
    pub fn new(name: &str) -> Editor {
        Editor {
            craft: Craft {
                colors: None,
                loose: Vec::new(),
                name: name.into(),
                description: String::new(),
                parts: Vec::new(),
                stages: Vec::new(),
            },
            selected: None,
            plane_new: false,
        }
    }

    pub fn from_craft(mut craft: Craft) -> Editor {
        craft.dedupe_guids();
        let selected = if craft.parts.is_empty() {
            None
        } else {
            Some(0)
        };
        let mut e = Editor {
            craft,
            selected,
            plane_new: false,
        };
        e.plane_new = e.is_plane();
        if e.craft.parts.iter().all(|p| p.symmetry == 0) {
            e.infer_symmetry();
        }
        e
    }

    pub fn is_empty(&self) -> bool {
        self.craft.parts.is_empty()
    }

    /// Attach node ids already used on part `i`: the one linking to its parent plus those its children hang on.
    fn used_nodes(&self, i: usize) -> Vec<String> {
        let mut used: Vec<String> = Vec::new();
        if let Some(own) = &self.craft.parts[i].own_node {
            used.push(own.clone());
        }
        for p in &self.craft.parts {
            if p.parent == Some(i) {
                if let Some(n) = &p.parent_node {
                    used.push(n.clone());
                }
            }
        }
        used
    }

    /// Add `spec` to the craft. The first part becomes the root; later parts attach to the selected part
    /// (or the last part) on the first free stack node pair, else on the surface. Returns the new index.
    pub fn add_part(&mut self, spec: &PartSpec, catalog: &Catalog) -> Result<usize, String> {
        self.add_part_with(spec, catalog, None)
    }

    /// Add `spec` on part `target`, preferring the parent node `node` (a drop on that node in the 3D VAB).
    pub fn add_part_on(
        &mut self,
        spec: &PartSpec,
        catalog: &Catalog,
        target: usize,
        node: &str,
    ) -> Result<usize, String> {
        if target < self.craft.parts.len() {
            self.selected = Some(target);
        }
        self.add_part_with(spec, catalog, Some(node))
    }

    /// Free stack attach nodes of the craft: (part index, node id, craft-frame position, outward direction),
    /// in the craft's stored (Unity) frame. The drop targets of the 3D VAB.
    pub fn free_nodes(&self, catalog: &Catalog) -> Vec<(usize, String, DVec3, DVec3)> {
        let mut out = Vec::new();
        for (i, p) in self.craft.parts.iter().enumerate() {
            let Some(spec) = catalog.get(&p.part_id) else {
                continue;
            };
            let used = self.used_nodes(i);
            for n in &spec.attach_nodes {
                if !PartSpec::is_stack_node(n) || used.contains(&n.id) {
                    continue;
                }
                let q = p.local_rotation;
                out.push((
                    i,
                    n.id.clone(),
                    p.local_position + quat_rotate(q, n.position),
                    quat_rotate(q, n.orientation),
                ));
            }
        }
        out
    }

    fn add_part_with(
        &mut self,
        spec: &PartSpec,
        catalog: &Catalog,
        prefer: Option<&str>,
    ) -> Result<usize, String> {
        let resources = spec
            .resource_containers
            .iter()
            .map(|c| StoredResource {
                resource: c.resource.clone(),
                stored_units: c.capacity_units,
                capacity_units: c.capacity_units,
            })
            .collect();
        let stage_index = if spec.is_stageable() {
            self.next_stage_index()
        } else {
            0
        };
        if self.craft.parts.is_empty() {
            self.craft.parts.push(CraftPart {
                shroud_shields: None,
                chute: None,
                control: None,
                shape: None,
                fairing: None,
                symmetry: 0,
                actions: Vec::new(),
                flight: None,
                colors: None,
                guid: format!("p{}", 1),
                part_id: spec.id.clone(),
                parent: None,
                own_node: None,
                parent_node: None,
                local_position: DVec3::ZERO,
                local_rotation: if self.plane_new {
                    axis_turn(0, PLANE_TURN_DEG)
                } else {
                    IDENTITY
                },
                stage_index,
                fuel_crossfeed: spec.fuel_cross_feed,
                resources,
                fuel_line_target: None,
            });
            self.selected = Some(0);
            self.rebuild_stages(catalog);
            return Ok(0);
        }
        let target = self.selected.unwrap_or(self.craft.parts.len() - 1);
        let target_spec = catalog
            .get(&self.craft.parts[target].part_id)
            .ok_or_else(|| format!("unknown part {}", self.craft.parts[target].part_id))?;
        let used = self.used_nodes(target);
        let free_stack: Vec<&NodeSpec> = target_spec
            .attach_nodes
            .iter()
            .filter(|n| PartSpec::is_stack_node(n) && !used.contains(&n.id))
            .collect();
        let new_stack: Vec<&NodeSpec> = spec
            .attach_nodes
            .iter()
            .filter(|n| PartSpec::is_stack_node(n))
            .collect();
        // Prefer the requested node, then the parent's bottom node (building downwards), then its top, then
        // anything.
        let mut pairs: Vec<(&NodeSpec, &NodeSpec)> = Vec::new();
        for pref in prefer.into_iter().chain(["bottom", "top"]) {
            for tn in free_stack.iter().filter(|n| n.id == pref) {
                if let Some(nn) = new_stack
                    .iter()
                    .find(|n| n.orientation.dot(tn.orientation) < -0.5)
                {
                    pairs.push((tn, nn));
                }
            }
        }
        if pairs.is_empty() {
            for tn in &free_stack {
                if let Some(nn) = new_stack
                    .iter()
                    .find(|n| n.orientation.dot(tn.orientation) < -0.5)
                {
                    pairs.push((tn, nn));
                }
            }
        }
        let (own_node, parent_node, local_position) = if let Some((tn, nn)) = pairs.first() {
            (
                Some(nn.id.clone()),
                Some(tn.id.clone()),
                tn.position - nn.position,
            )
        } else {
            // Surface attach on the parent's +x side, centred on the parent.
            let surface = spec
                .attach_nodes
                .iter()
                .find(|n| !PartSpec::is_stack_node(n))
                .map(|n| n.id.clone())
                .unwrap_or_else(|| "srfAttach".into());
            let dx = target_spec.centre().x + target_spec.size().x * 0.5 - spec.centre().x
                + spec.size().x * 0.5;
            (
                Some(surface),
                None,
                DVec3::new(dx, target_spec.centre().y - spec.centre().y, 0.0),
            )
        };
        // Positions are stored relative to the craft root, as KSP2 assemblies (and the stock crafts) store
        // `partState.localPosition`; the new part takes its parent's rotation (a plane's parts lie along it, a
        // part under a radial decoupler hangs off its side), its node offset turned with it.
        let pq = unit_or_identity(self.craft.parts[target].local_rotation);
        let local_position =
            self.craft.parts[target].local_position + quat_rotate(pq, local_position);
        let idx = self.craft.parts.len();
        let guid = self.next_guid();
        self.craft.parts.push(CraftPart {
            shroud_shields: None,
            chute: None,
            control: None,
            shape: None,
            fairing: None,
            symmetry: 0,
            actions: Vec::new(),
            flight: None,
            colors: None,
            guid: format!("p{guid}"),
            part_id: spec.id.clone(),
            parent: Some(target),
            own_node,
            parent_node,
            local_position,
            local_rotation: pq,
            stage_index,
            fuel_crossfeed: spec.fuel_cross_feed,
            resources,
            fuel_line_target: None,
        });
        self.selected = Some(idx);
        self.rebuild_stages(catalog);
        Ok(idx)
    }

    /// Stage for a newly placed stageable part: after the current last stage.
    fn next_stage_index(&self) -> i32 {
        self.craft
            .parts
            .iter()
            .filter(|p| p.stage_index > 0)
            .map(|p| p.stage_index)
            .max()
            .map(|m| m + 1)
            .unwrap_or(1)
    }

    /// Remove the selected part and everything attached to it; the selection moves to its parent.
    pub fn remove_selected(&mut self, catalog: &Catalog) -> Option<usize> {
        let sel = self.selected?;
        // The rest of its symmetry set goes with it, as in the original.
        let mut doomed = self.subtree(sel);
        for c in self.counterparts(sel) {
            for (k, d) in self.subtree(c).into_iter().enumerate() {
                doomed[k] |= d;
            }
        }
        let doomed = self.with_partners(&doomed);
        let parent = self.craft.parts[sel].parent;
        let removed = doomed.iter().filter(|d| **d).count();
        let remap = self.remove_mask(&doomed);
        self.selected = parent
            .and_then(|pi| remap[pi])
            .or(if self.craft.parts.is_empty() {
                None
            } else {
                Some(0)
            });
        self.rebuild_stages(catalog);
        Some(removed)
    }

    /// Move the selected stageable part to a higher stage (`+1`, fires earlier: the highest stage fires
    /// first, as `ose_data::staging` runs them) or a lower one (`-1`, later).
    pub fn shift_stage(&mut self, delta: i32, catalog: &Catalog) {
        let Some(sel) = self.selected else {
            return;
        };
        let stageable = catalog
            .get(&self.craft.parts[sel].part_id)
            .is_some_and(|s| s.is_stageable());
        if !stageable {
            return;
        }
        let p = &mut self.craft.parts[sel];
        p.stage_index = (p.stage_index + delta).max(1);
        self.rebuild_stages(catalog);
    }

    /// Put stageable part `i` into the stage at `stages` index `stage` (the drop of a part on a stage card).
    pub fn move_to_stage(&mut self, i: usize, stage: usize, catalog: &Catalog) {
        let stageable = self
            .craft
            .parts
            .get(i)
            .and_then(|p| catalog.get(&p.part_id))
            .is_some_and(|s| s.is_stageable());
        if !stageable {
            return;
        }
        // After rebuild_stages the stage at index n has stage_index n + 1.
        self.craft.parts[i].stage_index = stage as i32 + 1;
        self.rebuild_stages(catalog);
    }

    /// Put stageable parts `parts` into the stage at `stages` index `stage` (a group of icons dropped on a
    /// stage card).
    pub fn move_parts_to_stage(&mut self, parts: &[usize], stage: usize, catalog: &Catalog) {
        for &i in parts {
            if self.stageable(i, catalog) {
                self.craft.parts[i].stage_index = stage as i32 + 1;
            }
        }
        self.rebuild_stages(catalog);
    }

    /// Put stageable parts `parts` into a new stage of their own at `stages` index `at` (0 on top, fires last;
    /// `stages.len()` at the bottom, fires first): the drop between two stage cards.
    pub fn insert_stage(&mut self, parts: &[usize], at: usize, catalog: &Catalog) {
        let at = at as i32 + 1;
        for (i, p) in self.craft.parts.iter_mut().enumerate() {
            if !parts.contains(&i) && p.stage_index >= at {
                p.stage_index += 1;
            }
        }
        for &i in parts {
            if self.stageable(i, catalog) {
                self.craft.parts[i].stage_index = at;
            }
        }
        self.rebuild_stages(catalog);
    }

    /// Move the whole stage at index `from` to the gap `to` (the original's stage drag); an empty stage
    /// left behind closes up.
    pub fn move_stage(&mut self, from: usize, to: usize, catalog: &Catalog) {
        let Some(parts) = self.craft.stages.get(from).cloned() else {
            return;
        };
        self.insert_stage(&parts, to, catalog);
    }

    fn stageable(&self, i: usize, catalog: &Catalog) -> bool {
        self.craft
            .parts
            .get(i)
            .and_then(|p| catalog.get(&p.part_id))
            .is_some_and(|s| s.is_stageable())
    }

    /// `Craft::stages`: stageable parts grouped by `stage_index`, lowest first, renumbered densely. The last
    /// stage (highest index) fires first.
    pub fn rebuild_stages(&mut self, catalog: &Catalog) {
        let mut by_stage: Vec<(i32, usize)> = self
            .craft
            .parts
            .iter()
            .enumerate()
            .filter(|(_, p)| catalog.get(&p.part_id).is_some_and(|s| s.is_stageable()))
            .map(|(i, p)| (p.stage_index, i))
            .collect();
        by_stage.sort();
        let mut stages: Vec<Vec<usize>> = Vec::new();
        let mut last = None;
        for (s, i) in by_stage {
            if last != Some(s) {
                stages.push(Vec::new());
                last = Some(s);
            }
            stages.last_mut().unwrap().push(i);
        }
        // Dense renumbering so the indices are 1..=n.
        for (n, stage) in stages.iter().enumerate() {
            for &i in stage {
                self.craft.parts[i].stage_index = n as i32 + 1;
            }
        }
        self.craft.stages = stages;
    }

    /// Dry mass from the catalog, tonnes; unknown parts count as zero.
    pub fn dry_mass_t(&self, catalog: &Catalog) -> f64 {
        self.craft
            .parts
            .iter()
            .map(|p| {
                // A shaped procedural wing weighs what its shape does.
                p.shape
                    .as_ref()
                    .filter(|_| ose_data::procedural::is_procedural_wing(&p.part_id))
                    .and_then(|sh| {
                        ose_data::procedural::evaluate_cached(&p.part_id, sh, false)
                            .map(|r| r.mass_t)
                    })
                    .or_else(|| catalog.get(&p.part_id).map(|s| s.mass_t))
                    .unwrap_or(0.0)
            })
            .sum()
    }
}

/// A part and everything attached below it, lifted off the craft (the original's grab in the VAB). `parts[0]` is
/// the fragment's root; parents index into `parts`; positions are relative to the root.
#[derive(Clone, Debug)]
pub struct Fragment {
    pub parts: Vec<CraftPart>,
    /// How many copies go back on the craft: a part lifted from a symmetry set takes its whole set along.
    pub symmetry: u32,
}

impl Fragment {
    pub fn root_id(&self) -> &str {
        &self.parts[0].part_id
    }
}

/// Undo and redo for the editor (`ObjectyAssemblyBuilderHistorian`): whole-craft snapshots, newest last.
#[derive(Default)]
pub struct History {
    undo: Vec<(Craft, Option<usize>)>,
    redo: Vec<(Craft, Option<usize>)>,
}

impl History {
    const DEPTH: usize = 100;

    /// Remember the editor as it is before a change; a new change forgets the redo list.
    pub fn record(&mut self, e: &Editor) {
        self.undo.push((e.craft.clone(), e.selected));
        if self.undo.len() > Self::DEPTH {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    pub fn undo(&mut self, e: &mut Editor) -> bool {
        let Some((craft, sel)) = self.undo.pop() else {
            return false;
        };
        let now = std::mem::replace(&mut e.craft, craft);
        self.redo.push((now, e.selected));
        e.selected = sel;
        true
    }

    pub fn redo(&mut self, e: &mut Editor) -> bool {
        let Some((craft, sel)) = self.redo.pop() else {
            return false;
        };
        let now = std::mem::replace(&mut e.craft, craft);
        self.undo.push((now, e.selected));
        e.selected = sel;
        true
    }

    /// How many steps can be undone (what an action stamps on things it leaves outside the craft).
    pub fn depth(&self) -> usize {
        self.undo.len()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }
}

impl Editor {
    /// Parts in the subtree under `i` (itself included), as a mask.
    fn subtree(&self, i: usize) -> Vec<bool> {
        let mut inside = vec![false; self.craft.parts.len()];
        inside[i] = true;
        loop {
            let mut changed = false;
            for (k, p) in self.craft.parts.iter().enumerate() {
                if !inside[k] && p.parent.is_some_and(|pi| inside[pi]) {
                    inside[k] = true;
                    changed = true;
                }
            }
            if !changed {
                return inside;
            }
        }
    }

    /// The offset tool: move part `i` and everything under it by `delta` (craft frame, metres). The root
    /// stays put (moving it would move the whole craft).
    pub fn offset(&mut self, i: usize, delta: DVec3) -> bool {
        if self.craft.parts.get(i).is_none_or(|p| p.parent.is_none()) {
            return false;
        }
        // The rest of its symmetry set moves the same way, turned or mirrored with it.
        let moves: Vec<(usize, DVec3)> = std::iter::once((i, delta))
            .chain(
                self.symmetry_maps(i)
                    .into_iter()
                    .map(|(c, m)| (c, m.dir(delta))),
            )
            .collect();
        for (j, d) in moves {
            let inside = self.subtree(j);
            for (k, p) in self.craft.parts.iter_mut().enumerate() {
                if inside[k] {
                    p.local_position = p.local_position + d;
                }
            }
        }
        true
    }

    /// The rotate gizmo: turn part `i` and everything under it by `angle` (radians) about craft axis `axis`
    /// through the part's own origin; the rest of its symmetry set turns alike (the other way round for a
    /// mirror pair).
    pub fn rotate(&mut self, i: usize, axis: DVec3, angle: f64) -> bool {
        if i >= self.craft.parts.len() || angle == 0.0 {
            return false;
        }
        let jobs: Vec<(usize, DVec3, f64)> = std::iter::once((i, axis, angle))
            .chain(self.symmetry_maps(i).into_iter().map(|(c, m)| match m {
                SymMap::Rigid { .. } => (c, m.dir(axis), angle),
                SymMap::Mirror { .. } => (c, m.dir(axis), -angle),
            }))
            .collect();
        for (j, ax, an) in jobs {
            let len = ax.length();
            if len < 1e-12 {
                continue;
            }
            let ax = ax * (1.0 / len);
            let (s, c) = (an * 0.5).sin_cos();
            let q = Quat {
                x: ax.x * s,
                y: ax.y * s,
                z: ax.z * s,
                w: c,
            };
            let pivot = self.craft.parts[j].local_position;
            let inside = self.subtree(j);
            for (k, p) in self.craft.parts.iter_mut().enumerate() {
                if inside[k] {
                    p.local_position = pivot + quat_rotate(q, p.local_position - pivot);
                    p.local_rotation = unit_or_identity(quat_mul(q, p.local_rotation));
                }
            }
        }
        true
    }

    /// Lift part `i` and everything under it off the craft. Grabbing the root lifts the whole craft.
    pub fn detach(&mut self, i: usize, catalog: &Catalog) -> Option<Fragment> {
        if i >= self.craft.parts.len() {
            return None;
        }
        // A part of a symmetry set comes off with the whole set: the others go, and the fragment keeps how
        // many to put back.
        let others = self.counterparts(i);
        let symmetry = others.len() as u32 + 1;
        let i = if others.is_empty() {
            i
        } else {
            let guid = self.craft.parts[i].guid.clone();
            let mut doomed = vec![false; self.craft.parts.len()];
            for c in others {
                for (k, d) in self.subtree(c).into_iter().enumerate() {
                    doomed[k] |= d;
                }
            }
            self.remove_mask(&doomed);
            self.craft.parts.iter().position(|p| p.guid == guid)?
        };
        // A fuel line or strut from what is lifted to what stays comes off (both its anchors), as nothing can
        // reach between the craft and the part in hand.
        let i = {
            let inside = self.subtree(i);
            let cut: Vec<bool> = self.links_across(&inside);
            if cut.iter().any(|c| *c) {
                let guid = self.craft.parts[i].guid.clone();
                self.remove_mask(&cut);
                self.craft.parts.iter().position(|p| p.guid == guid)?
            } else {
                i
            }
        };
        let inside = self.subtree(i);
        let origin = self.craft.parts[i].local_position;
        // Fragment order: the grabbed part first, then the rest in craft order.
        let order: Vec<usize> = std::iter::once(i)
            .chain((0..self.craft.parts.len()).filter(|&k| inside[k] && k != i))
            .collect();
        let mut to_frag = vec![None; self.craft.parts.len()];
        for (n, &k) in order.iter().enumerate() {
            to_frag[k] = Some(n);
        }
        let mut parts: Vec<CraftPart> = order
            .iter()
            .map(|&k| {
                let mut p = self.craft.parts[k].clone();
                if k == i {
                    p.parent = None;
                    p.parent_node = None;
                } else {
                    p.parent = p.parent.and_then(|pi| to_frag[pi]);
                }
                p.local_position = p.local_position - origin;
                p.fuel_line_target = p.fuel_line_target.and_then(|t| to_frag[t]);
                p
            })
            .collect();
        let mut remap = vec![None; self.craft.parts.len()];
        let mut kept = Vec::new();
        for (k, p) in self.craft.parts.iter().enumerate() {
            if !inside[k] {
                remap[k] = Some(kept.len());
                kept.push(p.clone());
            }
        }
        for p in &mut kept {
            p.parent = p.parent.and_then(|pi| remap[pi]);
            p.fuel_line_target = p.fuel_line_target.and_then(|t| remap[t]);
        }
        let parent = self.craft.parts[i].parent.and_then(|pi| remap[pi]);
        self.craft.parts = kept;
        // A set split between the fragment and the craft is a set no longer.
        for p in &mut parts {
            if p.symmetry != 0 && self.craft.parts.iter().any(|q| q.symmetry == p.symmetry) {
                p.symmetry = 0;
            }
        }
        tidy_symmetry(&mut parts);
        tidy_symmetry(&mut self.craft.parts);
        self.selected = parent;
        self.rebuild_stages(catalog);
        Some(Fragment { parts, symmetry })
    }

    /// Turn a stack-attached part by `q` about its own attach node, so it stays on the node it hangs from.
    pub fn turn_on_own_node(&mut self, i: usize, q: Quat, catalog: &Catalog) {
        let Some(p) = self.craft.parts.get(i) else {
            return;
        };
        let own = catalog.get(&p.part_id).and_then(|s| {
            s.attach_nodes
                .iter()
                .find(|n| Some(&n.id) == p.own_node.as_ref())
                .map(|n| n.position)
        });
        let n = own.unwrap_or_default();
        let p = &mut self.craft.parts[i];
        p.local_position = p.local_position + n - quat_rotate(q, n);
        p.local_rotation = q;
    }

    /// A copy of part `i` and everything under it, the craft left as it is (Ctrl+C).
    pub fn copy(&self, i: usize, catalog: &Catalog) -> Option<Fragment> {
        let mut e = self.clone();
        for c in e.counterparts(i) {
            e.craft.parts[c].symmetry = 0;
        }
        tidy_symmetry(&mut e.craft.parts);
        e.detach(i, catalog)
    }

    fn next_guid(&self) -> usize {
        self.craft
            .parts
            .iter()
            .filter_map(|p| {
                p.guid
                    .strip_prefix('p')
                    .and_then(|n| n.parse::<usize>().ok())
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    /// Put a lifted fragment back: on `target`'s node (as a picker drop), or as the whole craft when the craft
    /// is empty. Keeps the fragment's stages, resources and shape. Returns the new root's index.
    pub fn attach(
        &mut self,
        frag: &Fragment,
        catalog: &Catalog,
        target: Option<(usize, &str)>,
    ) -> Result<usize, String> {
        let spec = catalog
            .get(frag.root_id())
            .ok_or_else(|| format!("unknown part {}", frag.root_id()))?;
        let root = match target {
            Some((t, node)) => self.add_part_on(spec, catalog, t, node)?,
            None if self.is_empty() => self.add_part(spec, catalog)?,
            None => return Err("drop the part on a green attach point".into()),
        };
        // The placed root keeps the fragment's state; only the link to its new parent is new.
        let placed = self.craft.parts[root].clone();
        let mut guid = self.next_guid();
        let mut r = frag.parts[0].clone();
        r.parent = placed.parent;
        r.own_node = placed.own_node;
        r.parent_node = placed.parent_node;
        r.local_position = placed.local_position;
        r.guid = format!("p{guid}");
        guid += 1;
        self.craft.parts[root] = r;
        let base = self.craft.parts.len();
        let origin = self.craft.parts[root].local_position;
        // Fragment index n >= 1 lands at base + n - 1; the fragment root is `root`.
        let at = |n: usize| if n == 0 { root } else { base + n - 1 };
        for p in &frag.parts[1..] {
            let mut p = p.clone();
            p.parent = p.parent.map(at);
            p.fuel_line_target = p.fuel_line_target.map(at);
            p.local_position = p.local_position + origin;
            p.guid = format!("p{guid}");
            guid += 1;
            self.craft.parts.push(p);
        }
        self.replicate(root, catalog);
        self.selected = Some(root);
        self.rebuild_stages(catalog);
        Ok(root)
    }

    /// A new `spec` in hand (a picker click): full tanks, the next stage if it stages, the hall's symmetry
    /// (`symmetry` 0) when it goes on.
    pub fn new_part(&self, spec: &PartSpec) -> Fragment {
        let stage_index = if spec.is_stageable() {
            self.next_stage_index()
        } else {
            0
        };
        let mut p = CraftPart {
            shroud_shields: None,
            chute: None,
            control: None,
            shape: None,
            fairing: None,
            symmetry: 0,
            actions: Vec::new(),
            flight: None,
            colors: None,
            guid: "p0".into(),
            part_id: spec.id.clone(),
            parent: None,
            own_node: None,
            parent_node: None,
            local_position: DVec3::default(),
            local_rotation: IDENTITY,
            stage_index,
            fuel_crossfeed: spec.fuel_cross_feed,
            resources: Vec::new(),
            fuel_line_target: None,
        };
        p.resources = spec
            .resource_containers
            .iter()
            .map(|c| StoredResource {
                resource: c.resource.clone(),
                stored_units: c.capacity_units,
                capacity_units: c.capacity_units,
            })
            .collect();
        Fragment {
            parts: vec![p],
            symmetry: 0,
        }
    }

    /// The other parts of part `i`'s symmetry set.
    pub fn counterparts(&self, i: usize) -> Vec<usize> {
        let Some(s) = self
            .craft
            .parts
            .get(i)
            .map(|p| p.symmetry)
            .filter(|s| *s != 0)
        else {
            return Vec::new();
        };
        (0..self.craft.parts.len())
            .filter(|&k| k != i && self.craft.parts[k].symmetry == s)
            .collect()
    }

    fn fresh_symmetry(&self) -> u32 {
        self.craft
            .parts
            .iter()
            .map(|p| p.symmetry)
            .max()
            .unwrap_or(0)
            + 1
    }

    /// How part `i` maps onto each other part of its set: a mirror pair (one drawn mirrored) reflects across
    /// the plane's middle, any other set turns about the axis it was spread around.
    pub fn symmetry_maps(&self, i: usize) -> Vec<(usize, SymMap)> {
        let others = self.counterparts(i);
        let mirrored = |k: usize| {
            self.craft.parts[k]
                .flight
                .as_ref()
                .is_some_and(|f| f.mirrored)
        };
        if let [c] = others[..] {
            if mirrored(c) != mirrored(i) {
                let (centre, normal) = self.mirror_plane();
                return vec![(c, SymMap::Mirror { centre, normal })];
            }
        }
        let p = &self.craft.parts[i];
        let qi = quat_conj(unit_or_identity(p.local_rotation));
        others
            .into_iter()
            .map(|c| {
                let q = &self.craft.parts[c];
                let turn = unit_or_identity(quat_mul(unit_or_identity(q.local_rotation), qi));
                (
                    c,
                    SymMap::Rigid {
                        from: p.local_position,
                        turn,
                        to: q.local_position,
                    },
                )
            })
            .collect()
    }

    /// Drop the parts marked in `doomed`, and the other anchor of any fuel line or strut losing one; returns
    /// where each old index went.
    fn remove_mask(&mut self, doomed: &[bool]) -> Vec<Option<usize>> {
        let doomed = self.with_partners(doomed);
        let mut remap: Vec<Option<usize>> = Vec::with_capacity(self.craft.parts.len());
        let mut kept = Vec::new();
        for (i, p) in self.craft.parts.iter().enumerate() {
            if doomed[i] {
                remap.push(None);
            } else {
                remap.push(Some(kept.len()));
                kept.push(p.clone());
            }
        }
        for p in &mut kept {
            p.parent = p.parent.and_then(|pi| remap[pi]);
            p.fuel_line_target = p.fuel_line_target.and_then(|t| remap[t]);
        }
        self.craft.parts = kept;
        tidy_symmetry(&mut self.craft.parts);
        remap
    }

    /// Copy part `root` and everything under it once per `(parent, map)`: hung on `parent`, posed by `map`.
    /// Each part of the tree forms one set with its copies, except a set wholly inside the tree (fins on a
    /// booster), which stays a set within each copy. Returns the copies' roots.
    fn clone_subtree(
        &mut self,
        root: usize,
        copies: &[(usize, SymMap)],
        catalog: &Catalog,
    ) -> Vec<usize> {
        if copies.is_empty() || root >= self.craft.parts.len() {
            return Vec::new();
        }
        let inside = self.subtree(root);
        let members: Vec<usize> = std::iter::once(root)
            .chain((0..self.craft.parts.len()).filter(|&k| inside[k] && k != root))
            .collect();
        let inner: Vec<u32> = members
            .iter()
            .map(|&m| self.craft.parts[m].symmetry)
            .filter(|&s| {
                s != 0
                    && self
                        .craft
                        .parts
                        .iter()
                        .enumerate()
                        .all(|(k, p)| p.symmetry != s || inside[k])
            })
            .collect();
        let mut next = self.fresh_symmetry();
        for &m in &members {
            if !inner.contains(&self.craft.parts[m].symmetry) {
                self.craft.parts[m].symmetry = next;
                next += 1;
            }
        }
        let mut guid = self.next_guid();
        let mut roots = Vec::new();
        for &(parent, map) in copies {
            let base = self.craft.parts.len();
            let mut to_new = vec![None; base];
            for (n, &m) in members.iter().enumerate() {
                to_new[m] = Some(base + n);
            }
            let mut renumber: HashMap<u32, u32> = HashMap::new();
            for &m in &members {
                let mut p = self.craft.parts[m].clone();
                let own = mirror_own(catalog.get(&p.part_id));
                (p.local_position, p.local_rotation) =
                    map.pose(p.local_position, p.local_rotation, own);
                p.parent = if m == root {
                    Some(parent)
                } else {
                    p.parent.and_then(|k| to_new[k])
                };
                p.fuel_line_target = p
                    .fuel_line_target
                    .and_then(|k| to_new.get(k).copied().flatten());
                if inner.contains(&p.symmetry) {
                    p.symmetry = *renumber.entry(p.symmetry).or_insert_with(|| {
                        next += 1;
                        next - 1
                    });
                }
                if matches!(map, SymMap::Mirror { .. }) {
                    let id = p.part_id.clone();
                    let f = p
                        .flight
                        .get_or_insert_with(|| ose_data::flight_geometry::PartFlight {
                            part_id: id,
                            ..Default::default()
                        });
                    f.mirrored = !f.mirrored;
                }
                p.guid = format!("p{guid}");
                guid += 1;
                self.craft.parts.push(p);
            }
            roots.push(base);
        }
        roots
    }

    /// Put copies of the tree just placed at `root` on the rest of the set of the part it hangs on (the
    /// original places a part on a symmetric part's whole set). Returns the copies' roots.
    pub fn replicate(&mut self, root: usize, catalog: &Catalog) -> Vec<usize> {
        let Some(parent) = self.craft.parts.get(root).and_then(|p| p.parent) else {
            return Vec::new();
        };
        let maps = self.symmetry_maps(parent);
        let out = self.clone_subtree(root, &maps, catalog);
        if !out.is_empty() {
            self.rebuild_stages(catalog);
        }
        out
    }

    /// `n` in all of the tree at `root` spread around the part it hangs on (a lifted set put back on a part
    /// of no set); a plane's pair is mirrored across its middle.
    pub fn replicate_around(&mut self, root: usize, n: u32, catalog: &Catalog) -> Vec<usize> {
        let Some(t) = self.craft.parts.get(root).and_then(|p| p.parent) else {
            return Vec::new();
        };
        if n < 2 {
            return Vec::new();
        }
        let copies: Vec<(usize, SymMap)> = if n == 2 && self.is_plane() {
            let (centre, normal) = self.mirror_plane();
            vec![(t, SymMap::Mirror { centre, normal })]
        } else {
            let tp = &self.craft.parts[t];
            let pq = unit_or_identity(tp.local_rotation);
            let c = catalog
                .get(&tp.part_id)
                .map(|s| s.centre())
                .unwrap_or_default();
            let axis = tp.local_position + quat_rotate(pq, DVec3::new(c.x, 0.0, c.z));
            (1..n)
                .map(|k| {
                    let th = std::f64::consts::TAU * k as f64 / n as f64;
                    let ry = Quat {
                        x: 0.0,
                        y: (th * 0.5).sin(),
                        z: 0.0,
                        w: (th * 0.5).cos(),
                    };
                    let turn = quat_mul(quat_mul(pq, ry), quat_conj(pq));
                    (
                        t,
                        SymMap::Rigid {
                            from: axis,
                            turn,
                            to: axis,
                        },
                    )
                })
                .collect()
        };
        let out = self.clone_subtree(root, &copies, catalog);
        self.rebuild_stages(catalog);
        out
    }

    /// Carry part `i`'s settings (tank fill, crossfeed, action groups, paint) over to the rest of its set,
    /// as the original keeps a set alike.
    pub fn sync_symmetry(&mut self, i: usize) {
        let Some(src) = self.craft.parts.get(i).cloned() else {
            return;
        };
        for c in self.counterparts(i) {
            let p = &mut self.craft.parts[c];
            if p.part_id == src.part_id {
                p.resources = src.resources.clone();
                p.fuel_crossfeed = src.fuel_crossfeed;
                p.actions = src.actions.clone();
                p.colors = src.colors;
                p.chute = src.chute;
                p.shape = src.shape.clone();
                p.fairing = src.fairing.clone();
            }
        }
    }

    /// Find the symmetry sets of a craft saved without them (the stock crafts): parts of one kind on one
    /// part's side, alike in stage, height and distance from its axis; then, set by set, what hangs alike on
    /// each of its parts.
    fn infer_symmetry(&mut self) {
        const NEAR: f64 = 0.02;
        let n = self.craft.parts.len();
        let mut next = 1;
        let mut sets: Vec<u32> = Vec::new();
        for i in 0..n {
            let a = &self.craft.parts[i];
            if a.symmetry != 0 || a.parent_node.is_some() {
                continue;
            }
            let Some(t) = a.parent else { continue };
            let tp = &self.craft.parts[t];
            let inv = quat_conj(unit_or_identity(tp.local_rotation));
            let rel = |p: &CraftPart| {
                let r = quat_rotate(inv, p.local_position - tp.local_position);
                (r.y, (r.x * r.x + r.z * r.z).sqrt())
            };
            let (h, r) = rel(a);
            if r < NEAR {
                continue;
            }
            let alike: Vec<usize> = (i + 1..n)
                .filter(|&k| {
                    let b = &self.craft.parts[k];
                    let (hb, rb) = rel(b);
                    b.symmetry == 0
                        && b.parent == Some(t)
                        && b.parent_node.is_none()
                        && b.part_id == a.part_id
                        && b.stage_index == a.stage_index
                        && (hb - h).abs() < NEAR
                        && (rb - r).abs() < NEAR
                })
                .collect();
            if alike.is_empty() {
                continue;
            }
            for k in std::iter::once(i).chain(alike) {
                self.craft.parts[k].symmetry = next;
            }
            sets.push(next);
            next += 1;
        }
        // What hangs alike on every part of a set is a set too.
        while let Some(s) = sets.pop() {
            let Some(first) = self.craft.parts.iter().position(|p| p.symmetry == s) else {
                continue;
            };
            let maps = self.symmetry_maps(first);
            let children: Vec<usize> = (0..n)
                .filter(|&k| self.craft.parts[k].parent == Some(first))
                .collect();
            for ch in children {
                let c = &self.craft.parts[ch];
                if c.symmetry != 0 {
                    continue;
                }
                let mut found = vec![ch];
                for (other, map) in &maps {
                    let (pos, _) = map.pose(
                        c.local_position,
                        c.local_rotation,
                        DVec3::new(0.0, 0.0, 1.0),
                    );
                    let hit = (0..n).find(|&k| {
                        let b = &self.craft.parts[k];
                        b.parent == Some(*other)
                            && b.symmetry == 0
                            && b.part_id == c.part_id
                            && (b.local_position - pos).length() < NEAR
                    });
                    match hit {
                        Some(k) => found.push(k),
                        None => break,
                    }
                }
                if found.len() == maps.len() + 1 {
                    for k in found {
                        self.craft.parts[k].symmetry = next;
                    }
                    sets.push(next);
                    next += 1;
                }
            }
        }
    }
}

/// Clear set ids that only one part still has.
fn tidy_symmetry(parts: &mut [CraftPart]) {
    let mut count: HashMap<u32, usize> = HashMap::new();
    for p in parts.iter() {
        *count.entry(p.symmetry).or_default() += 1;
    }
    for p in parts.iter_mut() {
        if count.get(&p.symmetry) == Some(&1) {
            p.symmetry = 0;
        }
    }
}

/// How one part of a symmetry set maps onto another (the original's `SymmetrySetPositionerRadial` and
/// `SymmetrySetPositionerMirror`): a turn about the axis the set is spread around, or a reflection across a
/// plane's middle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SymMap {
    Rigid { from: DVec3, turn: Quat, to: DVec3 },
    Mirror { centre: DVec3, normal: DVec3 },
}

impl SymMap {
    /// A pose (craft frame) carried over; `own` is the part's face a mirror image keeps (`mirror_own`).
    pub fn pose(&self, pos: DVec3, q: Quat, own: DVec3) -> (DVec3, Quat) {
        match *self {
            SymMap::Rigid { from, turn, to } => (
                to + quat_rotate(turn, pos - from),
                unit_or_identity(quat_mul(turn, q)),
            ),
            SymMap::Mirror { centre, normal } => mirror_pose(pos, q, centre, normal, own),
        }
    }

    /// An offset carried over.
    pub fn dir(&self, v: DVec3) -> DVec3 {
        match *self {
            SymMap::Rigid { turn, .. } => quat_rotate(turn, v),
            SymMap::Mirror { normal, .. } => v - normal * (2.0 * v.dot(normal)),
        }
    }
}

/// The face of a part its mirror image keeps. The original turns a mirror twin by
/// `SymmetrySet.ReflectRotation`: the part's forward (+Z) and up (+Y) reflected, +X rebuilt from them, so the
/// part is taken alike across its +X. A procedural wing's twin also bakes its meshes flipped across +X (its
/// thickness), which makes it the exact mirror image; landing gear (node along +Y, rolling along +Z) and
/// parts that stand out along +Z (radial tanks) keep that. A part hung by a node along +X (a booster, a
/// decoupler, a light) would face away from what it hangs on that way, so its twin is taken alike across +Z.
pub fn mirror_own(spec: Option<&PartSpec>) -> DVec3 {
    if spec.is_some_and(|s| ose_data::procedural::is_procedural_wing(&s.id)) {
        return DVec3::new(1.0, 0.0, 0.0);
    }
    let d = spec
        .and_then(surface_node)
        .map(|n| n.orientation)
        .unwrap_or_default();
    if d.x.abs() >= d.y.abs().max(d.z.abs()) {
        DVec3::new(0.0, 0.0, 1.0)
    } else {
        DVec3::new(1.0, 0.0, 0.0)
    }
}

/// A spot on a part's side for surface attachment: the part, the angle around its vertical axis (radians,
/// 0 = +X, towards +Z) and the height in the craft frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceSpot {
    pub target: usize,
    pub azimuth: f64,
    pub height: f64,
    /// The held part's own turn (W/A/S/D/Q/E in the original), applied after it is turned to face the side.
    pub turn: Quat,
    /// Where the cursor met the part's drawn shape: the point and the outward surface normal, both in the
    /// target's own frame. The part goes flat on that face, as the original's surface attachment; `None`
    /// puts it on the side of the target's bounding cylinder.
    pub contact: Option<(DVec3, DVec3)>,
}

/// No rotation.
pub const NO_TURN: Quat = IDENTITY;

/// A turn of `deg` degrees about craft axis 0 (X, pitch), 1 (Y, yaw) or 2 (Z, roll).
pub fn axis_turn(axis: usize, deg: f64) -> Quat {
    let h = deg.to_radians() * 0.5;
    let (s, c) = (h.sin(), h.cos());
    match axis {
        0 => Quat {
            x: s,
            y: 0.0,
            z: 0.0,
            w: c,
        },
        1 => Quat {
            x: 0.0,
            y: s,
            z: 0.0,
            w: c,
        },
        _ => Quat {
            x: 0.0,
            y: 0.0,
            z: s,
            w: c,
        },
    }
}

/// `a` then... in quaternion terms `a * b` (apply `b` first, then `a`).
pub fn turn_then(a: Quat, b: Quat) -> Quat {
    quat_mul(a, b)
}

/// `q`, or no rotation for a zero (unset) quaternion.
fn unit_or_identity(q: Quat) -> Quat {
    let n = (q.x * q.x + q.y * q.y + q.z * q.z + q.w * q.w).sqrt();
    if n < 1e-9 {
        IDENTITY
    } else {
        Quat {
            x: q.x / n,
            y: q.y / n,
            z: q.z / n,
            w: q.w / n,
        }
    }
}

/// `v` turned by `q` (an unset quaternion turns nothing).
pub fn rotate_by(q: Quat, v: DVec3) -> DVec3 {
    quat_rotate(unit_or_identity(q), v)
}

/// The turn that lays a rocket-built craft down as a plane: its +Y (the nose) to +Z, along the hangar floor.
pub const PLANE_TURN_DEG: f64 = 90.0;

impl Editor {
    /// Whether the craft is laid out as a plane (its root's +Y along the floor), as the server tells planes.
    pub fn is_plane(&self) -> bool {
        self.craft
            .parts
            .iter()
            .find(|p| p.parent.is_none())
            .map(|p| {
                quat_rotate(
                    unit_or_identity(p.local_rotation),
                    DVec3::new(0.0, 1.0, 0.0),
                )
                .y
                .abs()
                    < 0.5
            })
            .unwrap_or(false)
    }

    /// Turn the whole craft about its root between standing (a rocket) and lying along the floor (a plane),
    /// the original's VAB orientation switch.
    pub fn set_plane(&mut self, plane: bool) {
        if plane == self.is_plane() || self.craft.parts.is_empty() {
            self.plane_new = plane;
            return;
        }
        self.plane_new = plane;
        let r = axis_turn(
            0,
            if plane {
                PLANE_TURN_DEG
            } else {
                -PLANE_TURN_DEG
            },
        );
        let origin = self
            .craft
            .parts
            .iter()
            .find(|p| p.parent.is_none())
            .map(|p| p.local_position)
            .unwrap_or_default();
        for p in &mut self.craft.parts {
            p.local_position = origin + quat_rotate(r, p.local_position - origin);
            p.local_rotation = quat_mul(r, unit_or_identity(p.local_rotation));
        }
    }
}

/// Symmetry counts the original offers (`BuilderSymmetryMode` X1..X8), in X-key order.
pub const SYMMETRY: [u32; 6] = [1, 2, 3, 4, 6, 8];

/// The angle between neighbouring parts of a radial set of `count`, times `k` (KSP2's
/// `SymmetrySetPositionerRadial`).
pub fn radial_angle_radians(k: u32, count: u32) -> f64 {
    std::f64::consts::TAU * k as f64 / count.max(1) as f64
}

/// The part's surface attach node, if it can go on another part's side.
pub fn surface_node(spec: &PartSpec) -> Option<&NodeSpec> {
    spec.attach_nodes
        .iter()
        .find(|n| !PartSpec::is_stack_node(n))
}

fn quat_mul(a: Quat, b: Quat) -> Quat {
    Quat {
        w: a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z,
        x: a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y,
        y: a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x,
        z: a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w,
    }
}

fn quat_conj(q: Quat) -> Quat {
    Quat {
        x: -q.x,
        y: -q.y,
        z: -q.z,
        w: q.w,
    }
}

/// The mirror image of a pose across the plane through `centre` with unit `normal`: the position reflected,
/// and the rotation that reflects every part axis but `own` (a unit axis of the part's frame across which the
/// part looks the same); a rotation cannot flip handedness, so that one turns the other way. As reflections
/// are a half turn and an inversion, that is a half turn about the normal after the part's own rotation and a
/// half turn about `own` before it.
fn mirror_pose(pos: DVec3, q: Quat, centre: DVec3, normal: DVec3, own: DVec3) -> (DVec3, Quat) {
    let d = (pos - centre).dot(normal);
    let half_n = Quat {
        x: normal.x,
        y: normal.y,
        z: normal.z,
        w: 0.0,
    };
    let half_own = Quat {
        x: own.x,
        y: own.y,
        z: own.z,
        w: 0.0,
    };
    (
        pos - normal * (2.0 * d),
        quat_mul(quat_mul(half_n, q), half_own),
    )
}

/// Rotation about the craft's vertical axis that turns a part's +X (where surface nodes face, toward what
/// they hang on) to point inward from the outward direction at `azimuth`.
fn facing_in(azimuth: f64) -> Quat {
    let phi = std::f64::consts::PI - azimuth;
    Quat {
        x: 0.0,
        y: (phi * 0.5).sin(),
        z: 0.0,
        w: (phi * 0.5).cos(),
    }
}

/// Unity's `Quaternion.LookRotation(forward, Vector3.up)`: +Z to `forward`, +Y as near up as it allows.
/// Looking straight up or down (no up left) it turns about +X alone, as Unity does.
fn look_rotation(forward: DVec3) -> Quat {
    let z = forward.normalized();
    let up = DVec3::new(0.0, 1.0, 0.0);
    let mut y = up - z * up.dot(z);
    if y.length() < 1e-6 {
        y = DVec3::new(0.0, 0.0, -z.y.signum());
    }
    let y = y.normalized();
    quat_from_basis(y.cross(z), y, z)
}

/// A turn of `angle` radians about +Y, the same way round as an azimuth (from +X towards +Z).
fn about_y(angle: f64) -> Quat {
    let h = -angle * 0.5;
    Quat {
        x: 0.0,
        y: h.sin(),
        z: 0.0,
        w: h.cos(),
    }
}

/// The turn that points a part's +X (its surface node's way) into a face with outward normal `n`, its +Y
/// kept as near the target's +Y as the face allows (straight out from the axis, `radial`, on a face that is
/// level). On an upright side this is `facing_in`.
fn facing_into(n: DVec3, radial: DVec3) -> Quat {
    let x = (n * -1.0).normalized();
    let up = DVec3::new(0.0, 1.0, 0.0);
    let mut y = up - x * up.dot(x);
    if y.length() < 1e-3 {
        y = DVec3::new(radial.x, 0.0, radial.z);
        y = y - x * y.dot(x);
        if y.length() < 1e-3 {
            y = DVec3::new(1.0, 0.0, 0.0);
            y = y - x * y.dot(x);
        }
    }
    let y = y.normalized();
    let z = x.cross(y);
    quat_from_basis(x, y, z)
}

/// The rotation that takes +X, +Y, +Z to `x`, `y`, `z` (orthonormal, right-handed).
fn quat_from_basis(x: DVec3, y: DVec3, z: DVec3) -> Quat {
    // Columns x, y, z of the rotation matrix.
    let (m00, m01, m02) = (x.x, y.x, z.x);
    let (m10, m11, m12) = (x.y, y.y, z.y);
    let (m20, m21, m22) = (x.z, y.z, z.z);
    let tr = m00 + m11 + m22;
    let q = if tr > 0.0 {
        let s = (tr + 1.0).sqrt() * 2.0;
        Quat {
            w: 0.25 * s,
            x: (m21 - m12) / s,
            y: (m02 - m20) / s,
            z: (m10 - m01) / s,
        }
    } else if m00 > m11 && m00 > m22 {
        let s = (1.0 + m00 - m11 - m22).sqrt() * 2.0;
        Quat {
            w: (m21 - m12) / s,
            x: 0.25 * s,
            y: (m01 + m10) / s,
            z: (m02 + m20) / s,
        }
    } else if m11 > m22 {
        let s = (1.0 + m11 - m00 - m22).sqrt() * 2.0;
        Quat {
            w: (m02 - m20) / s,
            x: (m01 + m10) / s,
            y: 0.25 * s,
            z: (m12 + m21) / s,
        }
    } else {
        let s = (1.0 + m22 - m00 - m11).sqrt() * 2.0;
        Quat {
            w: (m10 - m01) / s,
            x: (m02 + m20) / s,
            y: (m12 + m21) / s,
            z: 0.25 * s,
        }
    };
    unit_or_identity(q)
}

impl Editor {
    /// Where a surface attachment at craft-frame point `hit` on part `target` goes: the angle around the
    /// part's axis (snapped to `snap_deg` steps when given) and the height of the hit.
    pub fn surface_spot(
        &self,
        target: usize,
        hit: DVec3,
        catalog: &Catalog,
        snap_deg: Option<f64>,
    ) -> Option<SurfaceSpot> {
        self.surface_spot_on(target, hit, None, catalog, snap_deg)
    }

    /// `surface_spot` on the drawn shape: `normal` (craft frame) is the face the cursor is on at `hit`.
    pub fn surface_spot_on(
        &self,
        target: usize,
        hit: DVec3,
        normal: Option<DVec3>,
        catalog: &Catalog,
        snap_deg: Option<f64>,
    ) -> Option<SurfaceSpot> {
        let p = self.craft.parts.get(target)?;
        let spec = catalog.get(&p.part_id)?;
        // In the part's own frame, where its long axis is +Y (a plane's fuselage lies along the floor).
        let pq = unit_or_identity(p.local_rotation);
        let h = quat_rotate(quat_conj(pq), hit - p.local_position);
        let axis = spec.centre();
        let raw = (h.z - axis.z).atan2(h.x - axis.x);
        let mut azimuth = raw;
        if let Some(step) = snap_deg.filter(|s| *s > 0.0) {
            let s = step.to_radians();
            azimuth = (azimuth / s).round() * s;
        }
        // A snapped angle carries the contact round the axis with it.
        let contact = normal
            .map(|n| quat_rotate(quat_conj(pq), n))
            .filter(|n| n.length() > 1e-9)
            .map(|n| {
                let turn = about_y(azimuth - raw);
                let c = DVec3::new(axis.x, 0.0, axis.z);
                (
                    c + quat_rotate(turn, h - c),
                    quat_rotate(turn, n.normalized()),
                )
            });
        Some(SurfaceSpot {
            target,
            azimuth,
            height: h.y,
            turn: IDENTITY,
            contact,
        })
    }

    /// Poses (craft frame) of `spec` placed at `spot` and its symmetry copies around the target's axis.
    pub fn surface_poses(
        &self,
        spec: &PartSpec,
        catalog: &Catalog,
        spot: SurfaceSpot,
        symmetry: u32,
    ) -> Vec<(DVec3, Quat)> {
        let Some(p) = self.craft.parts.get(spot.target) else {
            return Vec::new();
        };
        let Some(tspec) = catalog.get(&p.part_id) else {
            return Vec::new();
        };
        let node = surface_node(spec).map(|n| n.position).unwrap_or_default();
        // The original turns a part by the face's frame (its +Z out of the face, +Y along the target's +Y),
        // then by `LookRotation(node orientation, up)` (`SurfaceAttachmentRotationOffset`): a node along +X (a
        // booster, a decoupler) puts the part's +X into the face, one along +Z (a wing) sends the part's +Z,
        // the way it spans, straight out of it, and one along +Y (landing gear) puts the part's +Y into the
        // face, so the leg hangs from it. The placement below turns the part's +X into the face, a quarter
        // turn about +Y from the original's face frame, so that turn is taken back first.
        let o = surface_node(spec)
            .map(|n| n.orientation)
            .unwrap_or_default();
        let align = if o.length() > 1e-9 {
            quat_mul(about_y(std::f64::consts::FRAC_PI_2), look_rotation(o))
        } else {
            IDENTITY
        };
        // Worked out in the target's own frame (`spot.height` is along its +Y), then turned into the craft's.
        let pq = unit_or_identity(p.local_rotation);
        let axis = tspec.centre();
        let radius = tspec.size().x.min(tspec.size().z) * 0.5;
        // A plane's pair is a mirror image across its vertical middle (the original's mirror symmetry), not a
        // copy turned half way round the part it hangs on.
        if symmetry == 2 && self.is_plane() {
            let one = self.surface_poses(spec, catalog, spot, 1);
            let Some(&(pos, q)) = one.first() else {
                return one;
            };
            let (centre, normal) = self.mirror_plane();
            let own = mirror_own(Some(spec));
            return vec![(pos, q), mirror_pose(pos, q, centre, normal, own)];
        }
        (0..symmetry.max(1))
            .map(|k| {
                let step = std::f64::consts::TAU * k as f64 / symmetry.max(1) as f64;
                let az = spot.azimuth + step;
                let (contact, face) = match spot.contact {
                    // On the drawn face: turned round the axis for each copy, the part's node facing into it.
                    Some((at, n)) => {
                        let turn = about_y(step);
                        let c = DVec3::new(axis.x, 0.0, axis.z);
                        let at = c + quat_rotate(turn, at - c);
                        (at, facing_into(quat_rotate(turn, n), at - c))
                    }
                    None => {
                        let out = DVec3::new(az.cos(), 0.0, az.sin());
                        (
                            DVec3::new(axis.x, spot.height, axis.z) + out * radius,
                            facing_in(az),
                        )
                    }
                };
                let q = quat_mul(quat_mul(face, spot.turn), align);
                let local = contact - quat_rotate(q, node);
                (p.local_position + quat_rotate(pq, local), quat_mul(pq, q))
            })
            .collect()
    }

    /// Whether `spec` put at craft-frame `pos` on part `target` is drawn mirrored: a procedural wing on a
    /// plane on the +X side of the part it hangs on (`PerformMirrorSymmetryAdjustment`, in the plane
    /// orientation only). Other parts are only mirrored as the twin of a mirror pair.
    pub fn mirrored_on(&self, spec: &PartSpec, target: usize, pos: DVec3) -> bool {
        if !ose_data::procedural::is_procedural_wing(&spec.id) || !self.is_plane() {
            return false;
        }
        let Some(t) = self.craft.parts.get(target) else {
            return false;
        };
        quat_rotate(
            quat_conj(unit_or_identity(t.local_rotation)),
            pos - t.local_position,
        )
        .x > 1e-6
    }

    /// A plane's middle: a point on it (the root part) and its normal, across both the nose and the craft's up.
    fn mirror_plane(&self) -> (DVec3, DVec3) {
        let root = self.craft.parts.iter().find(|p| p.parent.is_none());
        let centre = root.map(|p| p.local_position).unwrap_or_default();
        let nose = root
            .map(|p| {
                quat_rotate(
                    unit_or_identity(p.local_rotation),
                    DVec3::new(0.0, 1.0, 0.0),
                )
            })
            .unwrap_or(DVec3::new(0.0, 0.0, 1.0));
        let n = DVec3::new(0.0, 1.0, 0.0).cross(nose);
        let n = if n.length() > 1e-9 {
            n * (1.0 / n.length())
        } else {
            DVec3::new(1.0, 0.0, 0.0)
        };
        (centre, n)
    }

    /// Put `spec` on the side of `spot.target`, with `symmetry` copies around it sharing one stage. Returns
    /// the new parts' indices.
    pub fn add_surface(
        &mut self,
        spec: &PartSpec,
        catalog: &Catalog,
        spot: SurfaceSpot,
        symmetry: u32,
    ) -> Result<Vec<usize>, String> {
        self.place_surface(spec, catalog, spot, symmetry, true)
    }

    /// `add_surface`; `spread` false leaves a symmetric target's other parts bare (the caller copies more).
    fn place_surface(
        &mut self,
        spec: &PartSpec,
        catalog: &Catalog,
        spot: SurfaceSpot,
        symmetry: u32,
        spread: bool,
    ) -> Result<Vec<usize>, String> {
        let node = surface_node(spec)
            .ok_or_else(|| format!("{} cannot go on another part's side", spec.display_title()))?
            .id
            .clone();
        // On a part of a symmetry set the part goes on the whole set instead (the set's symmetry wins).
        let on_set = !self.counterparts(spot.target).is_empty();
        let symmetry = if on_set { 1 } else { symmetry };
        let poses = self.surface_poses(spec, catalog, spot, symmetry);
        if poses.is_empty() {
            return Err("no part to attach to there".into());
        }
        let stage_index = if spec.is_stageable() {
            self.next_stage_index()
        } else {
            0
        };
        let mirrored_pair = symmetry == 2 && self.is_plane();
        // A procedural wing on a plane is baked mirrored when it sits on the +X side of the part it goes on
        // (`PerformMirrorSymmetryAdjustment`), so its top faces up on both sides; its twin is the other way.
        let first_mirrored = poses
            .first()
            .is_some_and(|&(pos, _)| self.mirrored_on(spec, spot.target, pos));
        let mut out = Vec::new();
        for (guid, (pos, q)) in (self.next_guid()..).zip(poses) {
            let resources = spec
                .resource_containers
                .iter()
                .map(|c| StoredResource {
                    resource: c.resource.clone(),
                    stored_units: c.capacity_units,
                    capacity_units: c.capacity_units,
                })
                .collect();
            let twin = mirrored_pair && out.len() == 1;
            let mirrored = if ose_data::procedural::is_procedural_wing(&spec.id) {
                first_mirrored != twin
            } else {
                twin
            };
            out.push(self.craft.parts.len());
            self.craft.parts.push(CraftPart {
                shroud_shields: None,
                chute: None,
                control: None,
                shape: None,
                fairing: None,
                symmetry: 0,
                actions: Vec::new(),
                flight: mirrored.then(|| ose_data::flight_geometry::PartFlight {
                    part_id: spec.id.clone(),
                    mirrored: true,
                    ..Default::default()
                }),
                colors: None,
                guid: format!("p{guid}"),
                part_id: spec.id.clone(),
                parent: Some(spot.target),
                own_node: Some(node.clone()),
                parent_node: None,
                local_position: pos,
                local_rotation: q,
                stage_index,
                fuel_crossfeed: spec.fuel_cross_feed,
                resources,
                fuel_line_target: None,
            });
        }
        if out.len() > 1 {
            let s = self.fresh_symmetry();
            for &k in &out {
                self.craft.parts[k].symmetry = s;
            }
        }
        if on_set && spread {
            let copies = self.replicate(out[0], catalog);
            out.extend(copies);
        }
        self.selected = out.first().copied();
        self.rebuild_stages(catalog);
        Ok(out)
    }

    /// Put a lifted fragment on the side of `spot.target` (no symmetry): the fragment turns with its root.
    pub fn attach_surface(
        &mut self,
        frag: &Fragment,
        catalog: &Catalog,
        spot: SurfaceSpot,
    ) -> Result<usize, String> {
        let spec = catalog
            .get(frag.root_id())
            .ok_or_else(|| format!("unknown part {}", frag.root_id()))?;
        let root = *self
            .place_surface(spec, catalog, spot, 1, false)?
            .first()
            .ok_or("nothing placed")?;
        let placed = self.craft.parts[root].clone();
        let turn = quat_mul(
            placed.local_rotation,
            quat_conj(frag.parts[0].local_rotation),
        );
        let mut r = frag.parts[0].clone();
        r.parent = placed.parent;
        r.own_node = placed.own_node;
        r.parent_node = None;
        r.local_position = placed.local_position;
        r.local_rotation = placed.local_rotation;
        r.guid = placed.guid;
        // A wing moved to the other side of a plane bakes the other way round.
        if ose_data::procedural::is_procedural_wing(&r.part_id) && self.is_plane() {
            let m = placed.flight.as_ref().is_some_and(|f| f.mirrored);
            let id = r.part_id.clone();
            r.flight
                .get_or_insert_with(|| ose_data::flight_geometry::PartFlight {
                    part_id: id,
                    ..Default::default()
                })
                .mirrored = m;
        }
        self.craft.parts[root] = r;
        let base = self.craft.parts.len();
        let at = |n: usize| if n == 0 { root } else { base + n - 1 };
        for (guid, p) in (self.next_guid()..).zip(&frag.parts[1..]) {
            let mut p = p.clone();
            p.parent = p.parent.map(at);
            p.fuel_line_target = p.fuel_line_target.map(at);
            p.local_position = placed.local_position + quat_rotate(turn, p.local_position);
            p.local_rotation = quat_mul(turn, p.local_rotation);
            p.guid = format!("p{guid}");
            self.craft.parts.push(p);
        }
        if self.replicate(root, catalog).is_empty() {
            self.replicate_around(root, frag.symmetry, catalog);
        }
        self.selected = Some(root);
        self.rebuild_stages(catalog);
        Ok(root)
    }
}

/// Fuel lines and struts: two-anchor parts, as the original's `ObjectAssemblyCompoundPartTool`. The first
/// anchor goes on like any surface part; the next click puts the far anchor (the same part) on another part,
/// and `CraftPart::fuel_line_target` on the first names it.
impl Editor {
    /// Fuel line or strut anchors whose far end is still to be placed: first anchors naming nothing that no
    /// other anchor names either.
    pub fn unlinked(&self, catalog: &Catalog) -> Vec<usize> {
        (0..self.craft.parts.len())
            .filter(|&i| {
                let p = &self.craft.parts[i];
                p.fuel_line_target.is_none()
                    && catalog.get(&p.part_id).is_some_and(|s| s.is_compound())
                    && !self
                        .craft
                        .parts
                        .iter()
                        .any(|q| q.fuel_line_target == Some(i))
            })
            .collect()
    }

    /// `doomed` plus the other anchor of every fuel line or strut with one anchor in it.
    fn with_partners(&self, doomed: &[bool]) -> Vec<bool> {
        let mut out = doomed.to_vec();
        loop {
            let mut changed = false;
            for (i, p) in self.craft.parts.iter().enumerate() {
                let Some(t) = p.fuel_line_target.filter(|t| *t < out.len()) else {
                    continue;
                };
                if out[i] != out[t] {
                    out[i] = true;
                    out[t] = true;
                    changed = true;
                }
            }
            if !changed {
                return out;
            }
        }
    }

    /// Fuel lines and struts with one anchor in `inside` and the other outside: both anchors marked.
    fn links_across(&self, inside: &[bool]) -> Vec<bool> {
        let mut cut = vec![false; self.craft.parts.len()];
        for (i, p) in self.craft.parts.iter().enumerate() {
            if let Some(t) = p.fuel_line_target.filter(|t| *t < cut.len()) {
                if inside[i] != inside[t] {
                    cut[i] = true;
                    cut[t] = true;
                }
            }
        }
        cut
    }

    /// Run the fuel line or strut whose first anchor is `first` to part `target`: its far anchor goes on
    /// `target` at craft-frame point `hit`, on the face with outward `normal` when known. The rest of the
    /// anchor's symmetry set runs to the matching parts (the same part when `target` is in no set, as
    /// asparagus lines all run to one core). Returns the far anchors.
    pub fn link(
        &mut self,
        first: usize,
        target: usize,
        hit: DVec3,
        normal: Option<DVec3>,
        catalog: &Catalog,
    ) -> Result<Vec<usize>, String> {
        let p = self.craft.parts.get(first).ok_or("no such part")?;
        let spec = catalog
            .get(&p.part_id)
            .filter(|s| s.is_compound())
            .ok_or("only a fuel line or strut runs to another part")?;
        if p.fuel_line_target.is_some() {
            return Err("that one already runs to a part".into());
        }
        let what = if spec.compound == "strut" {
            "strut"
        } else {
            "fuel line"
        };
        let bad_target = |e: &Editor, f: usize, t: usize| {
            t >= e.craft.parts.len()
                || t == f
                || Some(t) == e.craft.parts[f].parent
                || catalog
                    .get(&e.craft.parts[t].part_id)
                    .is_some_and(|s| s.is_compound())
        };
        if bad_target(self, first, target) {
            return Err(format!("run the {what} to another part"));
        }
        // The same run for each anchor of the set, carried over by the set's own symmetry.
        let mut jobs = vec![(first, target, hit, normal)];
        let targets_set: Vec<usize> = std::iter::once(target)
            .chain(self.counterparts(target))
            .collect();
        for (c, map) in self.symmetry_maps(first) {
            let h = map.pose(hit, IDENTITY, DVec3::new(0.0, 0.0, 1.0)).0;
            let want = map
                .pose(
                    self.craft.parts[target].local_position,
                    IDENTITY,
                    DVec3::new(0.0, 0.0, 1.0),
                )
                .0;
            let t = targets_set
                .iter()
                .copied()
                .min_by(|a, b| {
                    let da = (self.craft.parts[*a].local_position - want).length();
                    let db = (self.craft.parts[*b].local_position - want).length();
                    da.total_cmp(&db)
                })
                .unwrap_or(target);
            if self.craft.parts[c].fuel_line_target.is_none() && !bad_target(self, c, t) {
                jobs.push((c, t, h, normal.map(|n| map.dir(n))));
            }
        }
        // Validate the whole symmetry set before placing any second anchors.
        if spec.compound == "strut" {
            for &(f, t, h, n) in &jobs {
                let spot = self
                    .surface_spot_on(t, h, n, catalog, None)
                    .ok_or("the strut cannot reach there")?;
                let end = self
                    .surface_poses(spec, catalog, spot, 1)
                    .first()
                    .ok_or("the strut cannot reach there")?
                    .0;
                let length = (end - self.craft.parts[f].local_position).length();
                if !length.is_finite()
                    || !(ose_data::craft::STRUT_MIN_LENGTH_M..=ose_data::craft::STRUT_MAX_LENGTH_M)
                        .contains(&length)
                {
                    return Err("struts must be between 0.01 and 10 metres long".into());
                }
            }
        }
        let mut ends = Vec::new();
        for (f, t, h, n) in jobs {
            let spot = self
                .surface_spot_on(t, h, n, catalog, None)
                .ok_or_else(|| format!("the {what} cannot reach there"))?;
            let e = *self
                .place_surface(spec, catalog, spot, 1, false)?
                .first()
                .ok_or("nothing placed")?;
            self.craft.parts[e].stage_index = self.craft.parts[f].stage_index;
            self.craft.parts[f].fuel_line_target = Some(e);
            ends.push(e);
        }
        if ends.len() > 1 {
            let s = self.fresh_symmetry();
            for &e in &ends {
                self.craft.parts[e].symmetry = s;
            }
        }
        self.selected = Some(first);
        self.rebuild_stages(catalog);
        Ok(ends)
    }

    /// Where each placed fuel line or strut runs, craft frame: from its first anchor to its far anchor.
    pub fn links(&self) -> Vec<(usize, DVec3, DVec3)> {
        link_spans(&self.craft)
    }
}

/// The stretchy middle of the two-anchor parts' models (the original stacks its linker pieces between the
/// anchors, `StackObjectsBetweenTwoPoints`): left out of the anchor drawn at each end, the span drawn on its own.
pub const LINKER_MESHES: [(&str, &[&str]); 2] = [
    (
        "fuelline_0v_external",
        &[
            "FTX_2_External_Fuel_Duct_obj_line_pivot",
            "FTX_2_External_Fuel_Duct_obj_line_pivot_end",
            "FTX_2_External_Fuel_Duct_obj_line_pivot_medium",
            "FTX_2_External_Fuel_Duct_obj_line_pivot_small",
        ],
    ),
    (
        "strut_1v_extensible",
        &["EAS-4 Strut Connector_obj_strut_pivot"],
    ),
];

/// Fuel lines and struts of `craft` as (first anchor, from, to): their two anchors' origins, craft frame.
pub fn link_spans(craft: &Craft) -> Vec<(usize, DVec3, DVec3)> {
    craft
        .parts
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let far = craft.parts.get(p.fuel_line_target?)?;
            Some((i, p.local_position, far.local_position))
        })
        .collect()
}

/// One finding of the engineer's report (`ObjectAssemblyEngineerReport`): severity 2 is KSP2's Critical, 1
/// its Minimal, 0 the "no problems" line.
#[derive(Clone, Debug, PartialEq)]
pub struct Flaw {
    pub severity: u8,
    pub text: String,
}

/// The command pods KSP2 wants a heat shield under (`EngineeringReportFlawListCheckData.json`).
pub const PODS_NEEDING_HEAT_SHIELD: [&str; 9] = [
    "pod_1v_conical_crew",
    "pod_1v_lander_crew",
    "pod_2v_conical_crew",
    "pod_2v_cupola_crew",
    "pod_2v_lander_crew",
    "pod_3v_conical_crew",
    "pod_3v_lander_crew",
    "pod_4v_interstellar_crew",
    "pod_5v_interstellar_crew",
];

/// KSP2's engineer's report (`OAB.prefab`'s `EngineeringReportFlawListSetup`, dumped from
/// `oab_assets_all.bundle`): its checkers in their order, with their English titles and severities, most
/// severe first. Left out: the VAB size and colony resource checks (OSE's VAB has no size limit and the KSC
/// pays nothing), the radiator check (the catalog has no engine heat curves) and the Founder's Module check.
/// `stage_twr` and `stage_dv` are the server's readout per `Craft::stages` index (empty before it arrives).
pub fn engineer_report(
    craft: &Craft,
    catalog: &Catalog,
    stage_twr: &[(usize, f64)],
    stage_dv: &[(usize, f64)],
) -> Vec<Flaw> {
    let mut out = Vec::new();
    if craft.parts.is_empty() {
        return out;
    }
    let specs: Vec<&PartSpec> = craft
        .parts
        .iter()
        .filter_map(|p| catalog.get(&p.part_id))
        .collect();
    let has = |f: &dyn Fn(&PartSpec) -> bool| specs.iter().any(|s| f(s));
    let mut flaw = |severity: u8, text: &str| {
        out.push(Flaw {
            severity,
            text: text.to_string(),
        })
    };
    // AssemblyCheckerContainsPartCategory (Pods)
    if !has(&|s| s.category == "Pods") {
        flaw(
            2,
            "Vessel has no command part and will not be controllable on launch.",
        );
    }
    // AssemblyCheckerCommandPodWithNoParachute: a crewed command module (not a probe's remote control)
    if has(&|s| s.has_module("Command") && s.crew_capacity > 0)
        && !has(&|s| s.has_module("Parachute"))
    {
        flaw(
            1,
            "Vessel has a command pod and no parachute. Command pod may not survive Kerbin landing.",
        );
    }
    // AssemblyCheckerMissingHeatShield
    if has(&|s| PODS_NEEDING_HEAT_SHIELD.contains(&s.id.as_str()))
        && !has(&|s| s.has_module("Heatshield"))
    {
        flaw(
            1,
            "Command pod is missing a heat shield. Command pod may not survive Kerbin re-entry.",
        );
    }
    // AssemblyCheckMissingRCS: docking ports or landing gear/legs (part names containing "landinggear" or
    // "landingleg") with no RCS thruster
    let lands_or_docks = has(&|s| {
        s.has_module("DockingNode") || s.id.contains("landinggear") || s.id.contains("landingleg")
    });
    if lands_or_docks && !has(&|s| s.has_module("RCS")) {
        flaw(
            1,
            "Vessel is missing RCS. Precision maneuvering for docking will be difficult.",
        );
    }
    // AssemblyCheckMissingDataTransmitter
    if !has(&|s| s.has_module("DataTransmitter")) {
        flaw(
            1,
            "Vessel has no communication antenna and may lose control flying beyond Duna.",
        );
    }
    // AssemblyCheckNotEnoughThrust: the sea-level TWR of the first stage with an engine
    // (`DeltaVExtensions.LastStageWithEngine`), once the craft has an engine at all.
    let engine_in = |stage: &Vec<usize>| {
        stage.iter().any(|&p| {
            craft
                .parts
                .get(p)
                .and_then(|p| catalog.get(&p.part_id))
                .is_some_and(|s| s.has_engine)
        })
    };
    if has(&|s| s.category == "Engine") {
        let first = (0..craft.stages.len())
            .rev()
            .find(|&i| engine_in(&craft.stages[i]));
        if let Some((_, twr)) = first.and_then(|i| stage_twr.iter().find(|(k, _)| *k == i)) {
            if *twr < 1.0 {
                flaw(
                    2,
                    "Thrust to Weight Ratio is less than 1.0. Vessel will not leave the launchpad.",
                );
            }
        }
    }
    // AssemblyCheckEnginesNecessaryFuels: a staged engine whose stage can reach no propellant.
    let dry =
        craft.stages.iter().enumerate().any(|(i, stage)| {
            engine_in(stage) && stage_dv.iter().any(|(k, dv)| *k == i && *dv <= 0.5)
        });
    if dry {
        flaw(2, "Engine is missing necessary fuel to run.");
    }
    // AssemblyCheckMissingResource (ElectricCharge), as a producer and as a container
    if has(&|s| s.uses_charge) {
        if !has(&|s| s.makes_charge) {
            flaw(
                1,
                "Parts on the vessel consume electricity but there is no way to generate it. Consider adding solar panels.",
            );
        }
        let stores = |s: &PartSpec| {
            s.resource_containers.iter().any(|c| {
                c.resource.eq_ignore_ascii_case("ElectricCharge") && c.capacity_units > 0.0
            })
        };
        if !has(&stores) {
            flaw(1, "Electric-using part has no battery");
        }
    }
    // `UpdateActiveConcerns` sorts the most severe first.
    out.sort_by_key(|f| std::cmp::Reverse(f.severity));
    if out.is_empty() {
        out.push(Flaw {
            severity: 0,
            text: "No problems found.".into(),
        });
    }
    out
}

/// The engineer's report's Assembly Statistics (`EngineeringReportStats`, filled by
/// `ObjectAssemblyEngineerReport.UpdateStats`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AssemblyStats {
    /// The sea-level thrust-to-weight of the first stage with an engine (`LastStageWithEngine`).
    pub twr: f64,
    pub parts: usize,
    pub mass_t: f64,
    pub dry_mass_t: f64,
    /// The size of the craft's bounding box (`GetBoundingBox().size`): y up, x across, z front to back.
    pub height_m: f64,
    pub width_m: f64,
    pub length_m: f64,
}

/// Work out the engineer report's statistics. `stage_twr` and `stage_mass` are the server's staging readout
/// (sea-level TWR and start mass per stage); with no readout yet the total mass is the dry mass.
pub fn assembly_stats(
    craft: &Craft,
    catalog: &Catalog,
    dry_mass_t: f64,
    stage_twr: &[(usize, f64)],
    stage_mass: &[(usize, f64)],
) -> AssemblyStats {
    if craft.parts.is_empty() {
        return AssemblyStats::default();
    }
    let has_engine = |stage: &Vec<usize>| {
        stage.iter().any(|&p| {
            craft
                .parts
                .get(p)
                .and_then(|p| catalog.get(&p.part_id))
                .is_some_and(|s| s.has_engine)
        })
    };
    let twr = (0..craft.stages.len())
        .rev()
        .find(|&i| has_engine(&craft.stages[i]))
        .and_then(|i| stage_twr.iter().find(|(k, _)| *k == i))
        .map(|(_, t)| t.max(0.0))
        .unwrap_or(0.0);
    let mass_t = stage_mass
        .iter()
        .map(|(_, m)| *m)
        .fold(dry_mass_t, f64::max);
    let (inf, ninf) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut lo, mut hi) = (DVec3::new(inf, inf, inf), DVec3::new(ninf, ninf, ninf));
    for p in &craft.parts {
        let Some(spec) = catalog.get(&p.part_id) else {
            continue;
        };
        let (c, h) = (spec.centre(), spec.size() * 0.5);
        let q = unit_or_identity(p.local_rotation);
        for k in 0..8 {
            let corner = DVec3::new(
                if k & 1 == 0 { -h.x } else { h.x },
                if k & 2 == 0 { -h.y } else { h.y },
                if k & 4 == 0 { -h.z } else { h.z },
            );
            let w = p.local_position + quat_rotate(q, c + corner);
            lo = DVec3::new(lo.x.min(w.x), lo.y.min(w.y), lo.z.min(w.z));
            hi = DVec3::new(hi.x.max(w.x), hi.y.max(w.y), hi.z.max(w.z));
        }
    }
    let size = if lo.x.is_finite() {
        hi - lo
    } else {
        DVec3::ZERO
    };
    AssemblyStats {
        twr,
        parts: craft.parts.len(),
        mass_t,
        dry_mass_t,
        height_m: size.y,
        width_m: size.x,
        length_m: size.z,
    }
}

/// The Assembly Statistics rows (`VAB/EngineersReport/Stats/*`).
pub fn assembly_stats_html(s: &AssemblyStats) -> String {
    [
        ("Thrust/Weight:", format!("{:.2}", s.twr)),
        ("Parts:", s.parts.to_string()),
        ("Total Mass:", format!("{:.2} t", s.mass_t)),
        ("Dry Mass:", format!("{:.2} t", s.dry_mass_t)),
        ("Height:", format!("{:.1} m", s.height_m)),
        ("Width:", format!("{:.1} m", s.width_m)),
        ("Length:", format!("{:.1} m", s.length_m)),
    ]
    .iter()
    .map(|(k, v)| format!("<tr><td>{k}</td><td>{v}</td></tr>"))
    .collect()
}

/// The part manager window for one part (`PartsManagerCore`, right click in the VAB): its name, stage,
/// crossfeed switch and a fill slider per resource.
pub fn pam_html(craft: &Craft, i: usize, catalog: &Catalog) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('"', "&quot;")
    };
    let Some(p) = craft.parts.get(i) else {
        return String::new();
    };
    let spec = catalog.get(&p.part_id);
    let title = spec.map(|s| s.display_title()).unwrap_or(&p.part_id);
    let stage = craft
        .stages
        .iter()
        .position(|s| s.contains(&i))
        .map(|n| {
            format!(
                "<div class=\"pam-sub\">Stage {}</div>",
                craft.stages.len() - n
            )
        })
        .unwrap_or_default();
    let mut rows = String::new();
    for (k, r) in p.resources.iter().enumerate() {
        if r.capacity_units <= 0.0 {
            continue;
        }
        rows.push_str(&format!(
            "<label class=\"pam-row\"><span>{name}</span><input type=\"range\" data-res=\"{k}\" min=\"0\" max=\"{cap}\" step=\"any\" value=\"{v}\" /><b>{v:.0} / {cap:.0}</b></label>",
            name = esc(&r.resource),
            cap = r.capacity_units,
            v = r.stored_units,
        ));
    }
    let kinds = spec.map(part_action_kinds).unwrap_or_default();
    // A decoupler, separator or docking port passes fuel only with its crossfeed switched on (off as built);
    // a part with crossfeed off in its definition and no switch never does: only a fuel line feeds across it.
    let crossfeed = if spec.is_some_and(|s| !s.fuel_cross_feed && !s.crossfeed_toggle) {
        "<label class=\"pam-row\" title=\"A decoupler never passes fuel: add a fuel line to feed across it\">\
         <span>Fuel crossfeed</span><input type=\"checkbox\" id=\"pam-crossfeed\" disabled /><b>blocked</b></label>"
            .to_string()
    } else {
        format!(
            "<label class=\"pam-row\"><span>Fuel crossfeed</span><input type=\"checkbox\" id=\"pam-crossfeed\"{} /></label>",
            if p.fuel_crossfeed { " checked" } else { "" }
        )
    };
    let chute = chute_settings_of(p, spec)
        .map(|s| chute_settings_html(s, true, true))
        .unwrap_or_default();
    format!(
        "<div class=\"pam-head\"><b>{title}</b><button id=\"pam-close\" title=\"Close (Esc)\">&#10005;</button></div>{stage}\
         {wing}{fairing}{crossfeed}{rows}{chute}{groups}",
        title = esc(title),
        wing = wing_shape_html(p),
        fairing = fairing_html(p),
        groups = action_groups_html(&p.actions, &kinds),
    )
}

/// A parachute part's deploy settings: the craft's own, else the part's defaults in SAFE mode; `None` for
/// any other part.
pub fn chute_settings_of(
    p: &ose_data::craft::CraftPart,
    spec: Option<&PartSpec>,
) -> Option<ose_data::craft::ChuteSettings> {
    let d = spec?.parachute.as_ref()?;
    Some(p.chute.unwrap_or(ose_data::craft::ChuteSettings {
        mode: ose_data::craft::ChuteMode::Safe,
        min_pressure_atm: d.min_pressure_atm as f32,
        deploy_altitude_m: d.deploy_altitude_m as f32,
    }))
}

/// The original's parachute deploy settings in a part window (`Data_Parachute`, "Deploy Settings"): the deploy
/// mode (SAFE opens only when it will not burn, RISKY also when it may, IMMEDIATE at once), the air pressure
/// it opens partly in and the height it opens fully at. `data-chute-mode` and `data-chute` name the controls.
/// As the original, the settings fold away behind their heading (`IsDeploySettingsShown`, toggled by
/// `data-chute-toggle`; `open` shows them) and the mode goes once the canopy is fully open (`show_mode`).
pub fn chute_settings_html(
    set: ose_data::craft::ChuteSettings,
    show_mode: bool,
    open: bool,
) -> String {
    use ose_data::craft::ChuteMode as M;
    let chip = |m: M, label: &str, tip: &str| {
        format!(
            "<button class=\"ag-chip{on}\" data-chute-mode=\"{m:?}\" title=\"{tip}\">{label}</button>",
            on = if set.mode == m { " on" } else { "" },
        )
    };
    let head = format!(
        "<button class=\"pam-sub ag-title pam-fold\" data-chute-toggle=\"1\" title=\"show or hide the deploy settings\">{} Deploy settings</button>",
        if open { "&#9662;" } else { "&#9656;" }
    );
    if !open {
        return head;
    }
    let mode = if show_mode {
        format!(
            "<div class=\"ag-row\"><span>Deploy mode</span><div class=\"ag-chips\">{}{}{}</div></div>",
            chip(M::Safe, "Safe", "opens only when it will not overheat"),
            chip(M::Risky, "Risky", "also opens when it may overheat within two seconds"),
            chip(M::Immediate, "Immediate", "opens as soon as it is armed, whatever the air and speed"),
        )
    } else {
        String::new()
    };
    format!(
        "{head}{mode}\
         <label class=\"pam-row\"><span>Min pressure</span><input type=\"range\" data-chute=\"pressure\" min=\"0.01\" max=\"0.75\" step=\"0.01\" value=\"{p:.2}\" /><b>{p:.2} atm</b></label>\
         <label class=\"pam-row\"><span>Deploy altitude</span><input type=\"range\" data-chute=\"altitude\" min=\"50\" max=\"5000\" step=\"50\" value=\"{a:.0}\" /><b>{a:.0} m</b></label>",
        p = set.min_pressure_atm,
        a = set.deploy_altitude_m,
    )
}

/// Parse a `data-chute-mode` value.
pub fn chute_mode(name: &str) -> Option<ose_data::craft::ChuteMode> {
    use ose_data::craft::ChuteMode as M;
    match name {
        "Safe" => Some(M::Safe),
        "Risky" => Some(M::Risky),
        "Immediate" => Some(M::Immediate),
        _ => None,
    }
}

/// A procedural wing's shape controls (`ProceduralPartUI`): the control surface switch where the part has a
/// mesh option without one, then each slider under its group (Wing, Wing Root, Wing Tip, Control Surface)
/// with what it measures, and the mass and lift that follow.
pub fn wing_shape_html(p: &CraftPart) -> String {
    use ose_data::procedural as pw;
    let Some(rig) = pw::rig(&p.part_id) else {
        return String::new();
    };
    let shape = p.shape.clone().unwrap_or(pw::WingShape {
        option: rig.options.len().saturating_sub(1) as u32,
        ..Default::default()
    });
    let Some(option) = rig.options.get(shape.option as usize) else {
        return String::new();
    };
    let mirrored = p.flight.as_ref().is_some_and(|f| f.mirrored);
    let result = pw::evaluate_cached(&p.part_id, &shape, mirrored);
    let mut html = String::from("<div class=\"pam-sub pam-wing-head\">Wing Shape</div>");
    // The options differ by their `ControlSurface` attribute (`_0e` none, `_1e` one).
    if rig.options.len() > 1 {
        let has = option
            .attributes
            .get("ControlSurface")
            .is_some_and(|v| v != "0");
        html.push_str(&format!(
            "<label class=\"pam-row\"><span>Control Surface</span><input type=\"checkbox\" id=\"pam-wing-ctrl\"{} /></label>",
            if has { " checked" } else { "" }
        ));
    }
    // Grouped as the original's panel lists them: each group once, in order of first appearance.
    let mut groups: Vec<&str> = Vec::new();
    for s in &option.sliders {
        if !groups.contains(&s.group.as_str()) {
            groups.push(&s.group);
        }
    }
    let mut ordered: Vec<&pw::Slider> = Vec::new();
    for g in &groups {
        ordered.extend(option.sliders.iter().filter(|s| s.group == *g));
    }
    let mut group = String::new();
    for s in ordered {
        if s.group != group {
            group.clone_from(&s.group);
            html.push_str(&format!(
                "<div class=\"pam-sub\">{}</div>",
                pw::label(&s.group)
            ));
        }
        let v = shape.slider(&s.name).unwrap_or(s.start);
        let shown = result
            .as_ref()
            .and_then(|r| r.measurements.iter().find(|(n, _)| *n == s.name))
            .map(|(_, m)| *m)
            .filter(|m| *m > 0.0)
            .map_or_else(|| format!("{:.0}%", v * 100.0), |m| format!("{m:.2} m"));
        html.push_str(&format!(
            "<label class=\"pam-row\"><span>{label}</span><input type=\"range\" data-wing=\"{name}\" min=\"0\" max=\"1\" step=\"0.005\" value=\"{v}\" /><b>{shown}</b></label>",
            label = pw::label(&s.label),
            name = s.name,
        ));
    }
    if let Some(r) = &result {
        html.push_str(&format!(
            "<div class=\"pam-sub\" id=\"pam-wing-stats\">{:.3} t \u{b7} lift {:.2} \u{b7} control {:.2}</div>",
            r.mass_t, r.fixed_lift_coeff, r.moving_lift_coeff
        ));
    }
    html
}

/// A procedural fairing's wall editor (`ProceduralFairingEditUI`): how it comes apart and how hard, whether it
/// is capped, and each wall section's rise and radius above the base, with the panels' mass. Without a wall of
/// its own the fairing wraps whatever stands on it.
pub fn fairing_html(p: &CraftPart) -> String {
    let Some(def) = ose_data::fairing::def(&p.part_id) else {
        return String::new();
    };
    let mut html = String::from("<div class=\"pam-sub pam-wing-head\">Fairing</div>");
    let Some(f) = p.fairing.as_ref() else {
        html.push_str(
            "<div class=\"pam-row\"><span>Wall</span><span>automatic</span>\
             <button data-fair-act=\"make\">Shape</button></div>",
        );
        return html;
    };
    let kinds = [(2u8, "2"), (3, "3"), (4, "4"), (0, "Shroud")];
    let buttons: String = kinds
        .iter()
        .map(|(n, label)| {
            format!(
                "<button data-fair-act=\"pieces:{n}\"{}>{label}</button>",
                if f.pieces == *n { " class=\"on\"" } else { "" }
            )
        })
        .collect();
    html.push_str(&format!(
        "<div class=\"pam-row\"><span>Deploy</span><span class=\"pam-fair-kinds\">{buttons}</span><b></b></div>"
    ));
    html.push_str(&format!(
        "<label class=\"pam-row\"><span>Ejection force</span><input type=\"range\" id=\"pam-fair-eject\" min=\"0\" max=\"1000\" step=\"10\" value=\"{v}\" /><b>{v:.0}</b></label>",
        v = f.ejection_force
    ));
    html.push_str(&format!(
        "<label class=\"pam-row\"><span>Capped</span><input type=\"checkbox\" id=\"pam-fair-cap\"{} /></label>",
        if f.capped { " checked" } else { "" }
    ));
    for k in 0..f.sections.len() {
        let (h, r) = f.sections[k];
        if k > 0 {
            let rise = h - f.sections[k - 1].0;
            html.push_str(&format!(
                "<label class=\"pam-row\"><span>Section {k} rise</span><input type=\"range\" data-fair=\"h{k}\" min=\"{lo}\" max=\"{hi}\" step=\"{st}\" value=\"{rise}\" /><b>{rise:.2} m</b></label>",
                lo = def.height_min,
                hi = def.height_max,
                st = def.length_snap,
            ));
        }
        html.push_str(&format!(
            "<label class=\"pam-row\"><span>{label} radius</span><input type=\"range\" data-fair=\"r{k}\" min=\"0\" max=\"{max}\" step=\"{st}\" value=\"{r}\" /><b>{r:.2} m</b></label>",
            label = if k == 0 { "Base".to_string() } else { format!("Section {k}") },
            max = def.max_radius,
            st = def.radius_snap,
        ));
    }
    html.push_str(&format!(
        "<div class=\"pam-row\"><span></span><span><button data-fair-act=\"add\">Add section</button> \
         <button data-fair-act=\"remove\">Remove top</button> <button data-fair-act=\"auto\">Automatic</button></span><b></b></div>\
         <div class=\"pam-sub\" id=\"pam-fair-stats\">panels {:.3} t \u{b7} {:.1} m\u{b2} \u{b7} {:.1} m/s off</div>",
        f.panel_mass_t(def),
        f.area_m2(),
        f.ejection_speed_mps(),
    ));
    html
}

/// One fairing editor action on part `p` (see `fairing_html`): `make`, `auto`, `add`, `remove`,
/// `pieces:<n>`, `cap:<0|1>`, `eject:<kN>`, `h<k>:<rise>`, `r<k>:<radius>`. Returns whether the wall changed.
pub fn edit_fairing(p: &mut CraftPart, action: &str) -> bool {
    let Some(def) = ose_data::fairing::def(&p.part_id) else {
        return false;
    };
    let before = p.fairing.clone();
    let (key, value) = action.split_once(':').unwrap_or((action, ""));
    let num = value.parse::<f64>().ok();
    match key {
        "make" => p.fairing = Some(ose_data::fairing::FairingShape::cylinder(def, 2.0)),
        "auto" => p.fairing = None,
        _ => {}
    }
    let Some(f) = p.fairing.as_mut() else {
        return before != p.fairing;
    };
    match (key, num) {
        ("add", _) if f.sections.len() < 32 => {
            let (h, r) = *f.sections.last().expect("sections");
            f.sections.push((
                h + def
                    .height_min
                    .max(def.length_snap)
                    .max(0.5)
                    .min(def.height_max),
                r,
            ));
        }
        ("remove", _) if f.sections.len() > 2 => {
            f.sections.pop();
        }
        ("pieces", Some(n)) if matches!(n as u8, 0 | 2 | 3 | 4) => f.pieces = n as u8,
        ("cap", Some(v)) => f.capped = v > 0.5,
        ("eject", Some(v)) => f.ejection_force = v.clamp(0.0, 1000.0),
        (k, Some(v)) if k.starts_with('h') => {
            if let Some(i) = k[1..]
                .parse::<usize>()
                .ok()
                .filter(|i| *i >= 1 && *i < f.sections.len())
            {
                let rise = v.clamp(def.height_min, def.height_max);
                let shift = f.sections[i - 1].0 + rise - f.sections[i].0;
                for s in &mut f.sections[i..] {
                    s.0 += shift;
                }
            }
        }
        (k, Some(v)) if k.starts_with('r') => {
            if let Some(i) = k[1..]
                .parse::<usize>()
                .ok()
                .filter(|i| *i < f.sections.len())
            {
                f.sections[i].1 = v.clamp(0.0, def.max_radius);
            }
        }
        _ => {}
    }
    before != p.fairing
}

/// Action groups a part action can be bound to (`KSPActionGroup` bits, protocol 57), as the original's
/// Action Groups list names them.
pub const ACTION_GROUPS: [(u32, &str); 17] = [
    (0x2, "Gear"),
    (0x4, "Lights"),
    (0x20, "Brakes"),
    (0x40, "Abort"),
    (0x80, "Solar"),
    (0x100, "Radiators"),
    (0x200, "Science"),
    (0x10000, "1"),
    (0x20000, "2"),
    (0x40000, "3"),
    (0x80000, "4"),
    (0x100000, "5"),
    (0x200000, "6"),
    (0x400000, "7"),
    (0x800000, "8"),
    (0x1000000, "9"),
    (0x2000000, "10"),
];

/// The part actions (`ose_data::craft::ACTIONS`) a part has, from what it is.
pub fn part_action_kinds(spec: &PartSpec) -> Vec<&'static str> {
    let id = spec.id.to_ascii_lowercase();
    let mut kinds = Vec::new();
    if spec.has_engine {
        kinds.push("engine");
    }
    if [
        "solar", "antenna", "dish", "gear", "leg", "bay", "radiator", "wheel",
    ]
    .iter()
    .any(|k| id.contains(k))
    {
        kinds.push("deploy");
    }
    if spec.stage_type.contains("Parachute") || id.contains("parachute") || id.contains("chute") {
        kinds.push("chute");
    }
    if id.contains("isru")
        || id.contains("converter")
        || ose_data::colony::MINING.iter().any(|m| m.id == spec.id)
    {
        kinds.push("converter");
    }
    if id.starts_with("fairing") {
        kinds.push("fairing");
    }
    if spec.crossfeed_toggle {
        kinds.push("crossfeed");
    }
    kinds
}

/// The original's part picker Group By options (`AssemblyPartFilterType`: Type, Size, Mass), as the sort select's values.
pub const GROUP_BY: [&str; 3] = ["Type", "Size", "Mass"];

/// Size order, smallest first (`AssemblySizeFilterType`); an unknown size goes last.
pub fn size_rank(size: &str) -> usize {
    ["XS", "S", "M", "L", "XL", "XXL"]
        .iter()
        .position(|x| *x == size)
        .unwrap_or(9)
}

/// A Group By: Size heading, as the original's `VAB/Size/*` (XSMALL, SMALL, ...).
pub fn size_heading(size: &str) -> String {
    match size {
        "XS" => "XSMALL".into(),
        "S" => "SMALL".into(),
        "M" => "MEDIUM".into(),
        "L" => "LARGE".into(),
        "XL" => "XLARGE".into(),
        "XXL" => "2XLARGE".into(),
        other => other.to_uppercase(),
    }
}

/// The original's mass bands for Group By: Mass (`AssemblyMassFilterType`): a part goes in the first band whose
/// upper bound (tonnes) it is under.
pub const MASS_BANDS: [(f64, &str); 8] = [
    (0.1, "0 - 0.1"),
    (0.5, "0.1 - 0.5"),
    (1.0, "0.5 - 1"),
    (5.0, "1 - 5"),
    (10.0, "5 - 10"),
    (50.0, "10 - 50"),
    (100.0, "50 - 100"),
    (f64::INFINITY, "100+"),
];

pub fn mass_band(mass_t: f64) -> usize {
    MASS_BANDS
        .iter()
        .position(|(top, _)| mass_t < *top)
        .unwrap_or(MASS_BANDS.len() - 1)
}

/// The picker's order: grouped as `group_by` asks (0 Type, 1 Size, 2 Mass), each group under its heading. The
/// original's arrow turns the whole order round (`_isSortOrderAscending`: the groups and the parts in each).
/// Returns (heading, part) pairs in display order.
pub fn picker_order<'a>(
    parts: &[&'a PartSpec],
    group_by: u8,
    descending: bool,
) -> Vec<(String, &'a PartSpec)> {
    let key = |p: &PartSpec| -> (usize, String) {
        match group_by {
            1 => (size_rank(&p.size_category), String::new()),
            2 => (mass_band(p.mass_t), String::new()),
            _ => (part_group(&p.family).1 as usize, p.family.clone()),
        }
    };
    let mut v: Vec<&PartSpec> = parts.to_vec();
    v.sort_by(|a, b| {
        key(a)
            .cmp(&key(b))
            .then_with(|| match group_by {
                2 => std::cmp::Ordering::Equal,
                _ => part_group(&a.family)
                    .1
                    .cmp(&part_group(&b.family).1)
                    .then_with(|| a.family.cmp(&b.family)),
            })
            .then(size_rank(&a.size_category).cmp(&size_rank(&b.size_category)))
            .then(a.mass_t.total_cmp(&b.mass_t))
            .then_with(|| a.display_title().cmp(b.display_title()))
    });
    if descending {
        v.reverse();
    }
    v.into_iter()
        .map(|p| {
            let heading = match group_by {
                1 => size_heading(&p.size_category),
                2 => MASS_BANDS[mass_band(p.mass_t)].1.to_string(),
                _ => part_group(&p.family).0,
            };
            (heading, p)
        })
        .collect()
}

/// What each part action does, for the group rows, in the player's language (the game's PAM action names).
pub fn action_label(kind: &str) -> String {
    let (term, own) = match kind {
        "engine" => ("PartModules/Engine/ToggleEngine", "Engine on / off"),
        "deploy" => (
            "PartModules/Deployable/ToggleExtended/Toggle",
            "Extend / retract",
        ),
        "chute" => ("PartModules/Parachute/Armed/Enable", "Arm parachute"),
        "converter" => (
            "PartModules/ResourceConverter/ToggleConverter",
            "Converter on / off",
        ),
        "fairing" => ("", "Deploy fairing"),
        "crossfeed" => (
            "PartModules/Resources/ToggleCrossFeed",
            "Crossfeed on / off",
        ),
        _ => ("", "Action"),
    };
    crate::i18n::t(term, own)
}

/// An action group's name on its chip, in the player's language (`ActionGroups/GroupNames/*`).
pub fn group_label(name: &str) -> String {
    let term = match name {
        "Gear" | "Lights" | "Brakes" | "Abort" => format!("ActionGroups/GroupNames/{name}"),
        "Solar" => "ActionGroups/GroupNames/SolarPanels".into(),
        "Radiators" => "ActionGroups/GroupNames/RadiatorPanels".into(),
        _ => return name.to_string(),
    };
    crate::i18n::t(&term, name)
}

/// The part's action-group bindings: one row per action with a chip per group, lit when bound; a click
/// binds or unbinds (`data-agbit`, `data-agkind`).
pub fn action_groups_html(actions: &[(String, u32)], kinds: &[&str]) -> String {
    if kinds.is_empty() {
        return String::new();
    }
    let mut html = String::from("<div class=\"pam-sub ag-title\">Action groups</div>");
    for kind in kinds {
        let bits = actions
            .iter()
            .filter(|(a, _)| a == kind)
            .fold(0u32, |m, (_, b)| m | b);
        html.push_str(&format!(
            "<div class=\"ag-row\"><span>{}</span><div class=\"ag-chips\">",
            action_label(kind)
        ));
        for (bit, name) in ACTION_GROUPS {
            let name = group_label(name);
            html.push_str(&format!(
                "<button class=\"ag-chip{on}\" data-agkind=\"{kind}\" data-agbit=\"{bit}\" title=\"bind to {name}\">{name}</button>",
                on = if bits & bit != 0 { " on" } else { "" },
            ));
        }
        html.push_str("</div></div>");
    }
    html
}

/// `actions` with `bit` toggled for `kind`: bound, or unbound when it was.
pub fn toggle_action(actions: &mut Vec<(String, u32)>, kind: &str, bit: u32) {
    let bits = actions
        .iter()
        .filter(|(a, _)| a == kind)
        .fold(0u32, |m, (_, b)| m | b)
        ^ bit;
    actions.retain(|(a, _)| a != kind);
    if bits != 0 {
        actions.push((kind.to_string(), bits));
    }
}

/// Categories in the order the original's picker shows them; anything else goes at the end.
pub const CATEGORY_ORDER: [&str; 13] = [
    "Pods",
    "FuelTank",
    "Engine",
    "Coupling",
    "Structural",
    "Aero",
    "Ground",
    "Thermal",
    "Electrical",
    "Communication",
    "Science",
    "Utility",
    "Payload",
];

pub fn categories(catalog: &Catalog) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for c in CATEGORY_ORDER {
        if catalog.values().any(|p| p.category == c) {
            seen.push(c.to_string());
        }
    }
    let mut extra: Vec<String> = catalog
        .values()
        .map(|p| p.category.clone())
        .filter(|c| !seen.contains(c) && c != "none")
        .collect();
    extra.sort();
    extra.dedup();
    seen.extend(extra);
    seen
}

/// Surface pressure of the bodies with an atmosphere, atm (the original's: Kerbin 1, Eve 5, Duna 0.0666,
/// Laythe 0.6); every other surface is vacuum.
pub fn surface_pressure_atm(body: &str) -> f64 {
    match body {
        "Kerbin" => 1.0,
        "Eve" => 5.0,
        "Duna" => 0.0666,
        "Laythe" => 0.6,
        _ => 0.0,
    }
}

/// A part's group in the picker (the original's Group By: Type): its family's name and place in the
/// order, `("Methalox", 40)` for "0040-Methalox"; families without a number go last.
pub fn part_group(family: &str) -> (String, u32) {
    match family.split_once('-') {
        Some((n, name)) if n.chars().all(|c| c.is_ascii_digit()) => {
            (name.to_string(), n.parse().unwrap_or(u32::MAX))
        }
        _ if family.is_empty() => ("Other".to_string(), u32::MAX),
        _ => (family.to_string(), u32::MAX - 1),
    }
}

/// The paint palette (the original's Colors swatches, as sRGB): whites and greys, then colours.
pub const PAINT_SWATCHES: [[u8; 3]; 14] = [
    [0xf2, 0xf2, 0xf2],
    [0xb4, 0xb8, 0xbe],
    [0x6c, 0x70, 0x78],
    [0x2a, 0x2c, 0x30],
    [0x0d, 0x0d, 0x0f],
    [0xd6, 0x3a, 0x2f],
    [0xf2, 0x8a, 0x1e],
    [0xf2, 0xc9, 0x1e],
    [0x5f, 0xa8, 0x3a],
    [0x1f, 0x7a, 0x5a],
    [0x2f, 0x8f, 0xe0],
    [0x1d, 0x3f, 0x8f],
    [0x7a, 0x3f, 0xb0],
    [0xd9, 0xc8, 0xa0],
];

/// `#rrggbb` for a colour, and back.
pub fn hex(c: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

pub fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let s = s.strip_prefix('#')?;
    if s.len() != 6 {
        return None;
    }
    let b = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).ok();
    Some([b(0)?, b(2)?, b(4)?])
}

/// The Colors pop-over: whether it paints one part (`part`: one is selected, `on_part`: it is the target),
/// and the base and accent in effect, with whether they are the vehicle's own or the agency's.
pub fn paint_html(part: bool, on_part: bool, base: [u8; 3], accent: [u8; 3], own: bool) -> String {
    let row = |label: &str, key: &str, cur: [u8; 3]| {
        let mut h = format!("<div class=\"pt-row\"><span>{label}</span>");
        for c in PAINT_SWATCHES {
            h.push_str(&format!(
                "<button class=\"pt-sw{on}\" data-paint-{key}=\"{x}\" title=\"{x}\" style=\"background:{x}\"></button>",
                on = if c == cur { " on" } else { "" },
                x = hex(c),
            ));
        }
        h.push_str(&format!(
            "<input type=\"color\" data-paint-input=\"{key}\" value=\"{}\" title=\"Any colour\" /></div>",
            hex(cur)
        ));
        h
    };
    format!(
        "<div class=\"pt-tabs\"><button data-paint-target=\"craft\" class=\"{v}\">Vehicle</button>\
         <button data-paint-target=\"part\" class=\"{p}\"{dis}>Selected part</button></div>{base}{accent}\
         <button class=\"pt-reset\" data-paint-reset=\"1\">{reset}</button>",
        v = if on_part { "" } else { "on" },
        p = if on_part { "on" } else { "" },
        dis = if part { "" } else { " disabled title=\"select a part first\"" },
        base = row("Base", "base", base),
        accent = row("Accent", "accent", accent),
        reset = match (on_part, own) {
            (true, _) => "Use the vehicle's colours",
            (false, true) => "Use the agency's colours",
            (false, false) => "Agency colours in use",
        },
    )
}

/// A stage's delta-v and thrust-to-weight in a situation (the delta-v tool): thrust and Isp move from their
/// vacuum to their sea-level values with the pressure (`p_atm`, on past 1 atm), and the propellant flow
/// stays the same, so delta-v scales with the thrust. `g` is the surface gravity, m/s^2.
pub fn stage_in_situation(
    dv_vacuum_mps: f64,
    thrust_vacuum_kn: f64,
    thrust_asl_kn: f64,
    start_mass_t: f64,
    g: f64,
    p_atm: f64,
) -> (f64, f64) {
    let thrust = (thrust_vacuum_kn + (thrust_asl_kn - thrust_vacuum_kn) * p_atm).max(0.0);
    let dv = if thrust_vacuum_kn > 0.0 {
        dv_vacuum_mps * thrust / thrust_vacuum_kn
    } else {
        dv_vacuum_mps
    };
    let twr = if start_mass_t > 0.0 && g > 0.0 {
        thrust / (start_mass_t * g)
    } else {
        0.0
    };
    (dv.max(0.0) + 0.0, twr)
}

/// An engine's status line (`Data_Engine.StatusString`): an ignited engine reads "Flameout" while flamed
/// out, else "Nominal" with the thrust it delivers (`PartComponentModule_Engine.UpdateStatus`); one not
/// ignited reads "Occluded" while shielded from the airstream, else "Off" (`Module_Engine.ThrustUpdate`).
pub fn engine_status(ignited_kn: Option<f32>, flameout: bool, shielded: bool) -> String {
    match ignited_kn {
        Some(_) if flameout => "Flameout".into(),
        Some(kn) => format!("Nominal {kn:.2} kN"),
        None if shielded => "Occluded".into(),
        None => "Off".into(),
    }
}

/// The original's engine status and mode controls in a flight part window (`Data_Engine`): the status line
/// ([`engine_status`]), and for an engine with more than one mode the mode it runs in
/// (or is changing to, while it waits out the change) with a button for the other mode (`data-act`
/// "fh-act-mode") and the Auto Switch toggle (`EngineAutoSwitchMode`, "fh-act-automode"). `mode` is the
/// readout's (part, mode, changing_to, auto) entry.
pub fn engine_status_html(
    modes: &[EngineSpec],
    mode: Option<(u16, u8, Option<u8>, bool)>,
    status: &str,
) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let mut html = format!(
        "<div class=\"pam-acts\"><span>Status: <b data-engine-status>{status}</b></span></div>"
    );
    let Some((_, now, to, auto)) = mode.filter(|_| modes.len() > 1) else {
        return html;
    };
    let name = |m: u8| {
        modes
            .get(m as usize)
            .map(|e| e.id.as_str())
            .filter(|n| !n.is_empty())
            .map_or_else(|| format!("Mode {}", m + 1), esc)
    };
    let target = to.unwrap_or(now);
    let other = u8::from(target == 0);
    let shown = match to {
        Some(t) if t != now => format!("{} &rarr; {}", name(now), name(t)),
        _ => name(now),
    };
    html.push_str(&format!(
        "<div class=\"pam-acts\"><span>Mode: <b data-engine-mode>{shown}</b></span>\
         <button data-act=\"fh-act-mode\">{}</button></div>\
         <div class=\"pam-acts\"><span>Auto Switch: <b>{}</b></span>\
         <button data-act=\"fh-act-automode\">{}</button></div>",
        name(other),
        if auto { "on" } else { "off" },
        if auto { "Turn off" } else { "Turn on" },
    ));
    html
}

#[cfg(test)]
mod tests {
    #[test]
    fn picker_groups_by_type_size_and_mass_and_the_arrow_turns_it_round() {
        use super::*;
        let part = |id: &str, family: &str, size: &str, mass_t: f64| PartSpec {
            id: id.into(),
            title: id.into(),
            family: family.into(),
            size_category: size.into(),
            mass_t,
            ..Default::default()
        };
        let pod = part("pod", "0000-Pod", "S", 0.8);
        let tank = part("tank", "0040-Methalox", "M", 2.25);
        let probe = part("probe", "0010-Probe", "XS", 0.05);
        let all = [&tank, &pod, &probe];
        let ids = |v: &[(String, &PartSpec)]| {
            v.iter()
                .map(|(h, p)| format!("{h}:{}", p.id))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&picker_order(&all, 0, false)),
            ["Pod:pod", "Probe:probe", "Methalox:tank"]
        );
        assert_eq!(
            ids(&picker_order(&all, 1, false)),
            ["XSMALL:probe", "SMALL:pod", "MEDIUM:tank"]
        );
        assert_eq!(
            ids(&picker_order(&all, 2, false)),
            ["0 - 0.1:probe", "0.5 - 1:pod", "1 - 5:tank"]
        );
        assert_eq!(
            ids(&picker_order(&all, 2, true)),
            ["1 - 5:tank", "0.5 - 1:pod", "0 - 0.1:probe"]
        );
        assert_eq!(mass_band(0.1), 1);
        assert_eq!(mass_band(250.0), 7);
    }

    #[test]
    fn action_bindings_toggle_per_group() {
        let mut a = Vec::new();
        toggle_action(&mut a, "engine", 0x10000);
        toggle_action(&mut a, "engine", 0x4);
        assert_eq!(a, vec![("engine".to_string(), 0x10004)]);
        toggle_action(&mut a, "deploy", 0x80);
        toggle_action(&mut a, "engine", 0x10000);
        assert_eq!(
            a,
            vec![("deploy".to_string(), 0x80), ("engine".to_string(), 0x4)]
        );
        toggle_action(&mut a, "engine", 0x4);
        assert_eq!(a, vec![("deploy".to_string(), 0x80)]);
        let h = action_groups_html(&a, &["deploy"]);
        assert!(
            h.contains("ag-chip on\" data-agkind=\"deploy\" data-agbit=\"128\""),
            "{h}"
        );
    }

    #[test]
    fn paint_swatches_and_hex() {
        assert_eq!(parse_hex("#d63a2f"), Some([0xd6, 0x3a, 0x2f]));
        assert_eq!(parse_hex("d63a2f"), None);
        assert_eq!(hex([0xd6, 0x3a, 0x2f]), "#d63a2f");
        let h = paint_html(false, false, PAINT_SWATCHES[5], PAINT_SWATCHES[0], true);
        // the red base and white accent swatches are lit; no part selected, so the part tab is off
        assert!(h.contains("pt-sw on\" data-paint-base=\"#d63a2f\""), "{h}");
        assert!(
            h.contains("pt-sw on\" data-paint-accent=\"#f2f2f2\""),
            "{h}"
        );
        assert!(h.contains("data-paint-target=\"part\" class=\"\" disabled"));
        assert!(h.contains("Use the agency's colours"));
    }

    use super::*;

    #[test]
    fn delta_v_at_sea_level_and_in_vacuum() {
        // An engine with 215 kN in vacuum and 168 kN at sea level.
        let (dv, twr) = stage_in_situation(3000.0, 215.0, 168.0, 10.0, 9.81, 1.0);
        assert!((dv - 3000.0 * 168.0 / 215.0).abs() < 1e-9);
        assert!((twr - 168.0 / 98.1).abs() < 1e-9);
        let (dv, _) = stage_in_situation(3000.0, 215.0, 168.0, 10.0, 1.63, 0.0);
        assert_eq!(dv, 3000.0);
        // Eve's 5 atm takes more than sea level does.
        let (eve, _) = stage_in_situation(3000.0, 215.0, 168.0, 10.0, 16.7, 5.0);
        assert!(eve < 3000.0 * 168.0 / 215.0);
        assert_eq!(surface_pressure_atm("Mun"), 0.0);
    }

    fn node(id: &str, y: f64, dir: f64) -> NodeSpec {
        NodeSpec {
            id: id.into(),
            node_type: "Stack".into(),
            position: DVec3::new(0.0, y, 0.0),
            orientation: DVec3::new(0.0, dir, 0.0),
            size: 1,
        }
    }

    fn catalog() -> Catalog {
        let mut c = Catalog::new();
        c.insert(
            "pod".into(),
            PartSpec {
                id: "pod".into(),
                title: "Pod".into(),
                category: "Pods".into(),
                mass_t: 0.8,
                attach_nodes: vec![node("top", 0.6, 1.0), node("bottom", -0.6, -1.0)],
                ..Default::default()
            },
        );
        c.insert(
            "tank".into(),
            PartSpec {
                id: "tank".into(),
                category: "FuelTank".into(),
                mass_t: 0.5,
                size_m: Some(DVec3::new(1.25, 2.0, 1.25)),
                attach_nodes: vec![node("top", 1.0, 1.0), node("bottom", -1.0, -1.0)],
                resource_containers: vec![ContainerSpec {
                    resource: "Methane".into(),
                    capacity_units: 100.0,
                }],
                ..Default::default()
            },
        );
        c.insert(
            "engine".into(),
            PartSpec {
                id: "engine".into(),
                category: "Engine".into(),
                mass_t: 0.45,
                stage_type: "LiquidEngine".into(),
                has_engine: true,
                attach_nodes: vec![node("top", 0.9, 1.0), node("bottom", -1.0, -1.0)],
                ..Default::default()
            },
        );
        c.insert(
            "decoupler".into(),
            PartSpec {
                id: "decoupler".into(),
                category: "Coupling".into(),
                mass_t: 0.05,
                stage_type: "DecouplerVertical".into(),
                is_decoupler: true,
                attach_nodes: vec![node("top", 0.1, 1.0), node("bottom", -0.1, -1.0)],
                ..Default::default()
            },
        );
        c.insert(
            "light".into(),
            PartSpec {
                id: "light".into(),
                category: "Utility".into(),
                mass_t: 0.01,
                attach_nodes: vec![NodeSpec {
                    id: "srfAttach".into(),
                    node_type: "Surface".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        c
    }

    /// The test catalog plus a fuel line and a strut (surface parts that run to a second part).
    fn linked_catalog() -> Catalog {
        let mut c = catalog();
        for (id, kind) in [("fuelline", "fuel_line"), ("strut", "strut")] {
            c.insert(
                id.into(),
                PartSpec {
                    id: id.into(),
                    mass_t: 0.05,
                    compound: kind.into(),
                    size_m: Some(DVec3::new(0.1, 0.1, 0.1)),
                    attach_nodes: vec![NodeSpec {
                        id: "srfAttach".into(),
                        node_type: "Surface".into(),
                        orientation: DVec3::new(1.0, 0.0, 0.0),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            );
        }
        let mut booster = c["tank"].clone();
        booster.id = "booster".into();
        booster.attach_nodes.push(NodeSpec {
            id: "srfAttach".into(),
            node_type: "Surface".into(),
            position: DVec3::new(0.625, 0.0, 0.0),
            orientation: DVec3::new(1.0, 0.0, 0.0),
            ..Default::default()
        });
        c.insert("booster".into(), booster);
        c
    }

    /// Pod, tank, decoupler, lower tank; returns the editor and the two tanks.
    fn two_tanks(cat: &Catalog) -> (Editor, usize, usize) {
        let mut e = Editor::new("lined");
        e.add_part(&cat["pod"], cat).unwrap();
        let upper = e.add_part(&cat["tank"], cat).unwrap();
        e.add_part(&cat["decoupler"], cat).unwrap();
        let lower = e.add_part(&cat["tank"], cat).unwrap();
        (e, upper, lower)
    }

    fn side_of(e: &Editor, i: usize) -> SurfaceSpot {
        let at = e.craft.parts[i].local_position + DVec3::new(0.625, 0.0, 0.0);
        e.surface_spot_on(
            i,
            at,
            Some(DVec3::new(1.0, 0.0, 0.0)),
            &linked_catalog(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn strut_extent_is_checked_before_creating_any_far_anchor() {
        let cat = linked_catalog();
        let (mut e, upper, lower) = two_tanks(&cat);
        let first = e
            .add_surface(&cat["strut"], &cat, side_of(&e, upper), 1)
            .unwrap()[0];
        e.craft.parts[lower].local_position.x = 30.0;
        let hit = e.craft.parts[lower].local_position + DVec3::new(0.625, 0.0, 0.0);
        let before = e.craft.clone();
        assert!(e
            .link(first, lower, hit, Some(DVec3::new(1.0, 0.0, 0.0)), &cat)
            .is_err());
        assert_eq!(e.craft, before, "failed placement is atomic");
        e.craft.parts[lower].local_position.x = 0.0;
        let hit = e.craft.parts[lower].local_position + DVec3::new(0.625, 0.0, 0.0);
        assert_eq!(
            e.link(first, lower, hit, Some(DVec3::new(1.0, 0.0, 0.0)), &cat)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn a_fuel_line_runs_from_one_tank_to_another_and_is_saved_with_the_craft() {
        let cat = linked_catalog();
        let (mut e, upper, lower) = two_tanks(&cat);
        let spot = side_of(&e, upper);
        let first = e.add_surface(&cat["fuelline"], &cat, spot, 1).unwrap()[0];
        assert_eq!(e.unlinked(&cat), vec![first]);
        // a fuel line cannot run to the tank it hangs on, or to itself
        let at = e.craft.parts[upper].local_position;
        assert!(e.link(first, upper, at, None, &cat).is_err());
        assert!(e.link(first, first, at, None, &cat).is_err());
        let hit = e.craft.parts[lower].local_position + DVec3::new(0.625, 0.5, 0.0);
        let ends = e
            .link(first, lower, hit, Some(DVec3::new(1.0, 0.0, 0.0)), &cat)
            .unwrap();
        assert_eq!(ends.len(), 1);
        let far = ends[0];
        assert_eq!(e.craft.parts[far].part_id, "fuelline");
        assert_eq!(e.craft.parts[far].parent, Some(lower));
        assert_eq!(e.craft.parts[first].fuel_line_target, Some(far));
        assert_eq!(e.craft.compound_ends(first), Some((upper, lower)));
        assert!(e.unlinked(&cat).is_empty());
        assert!(e.craft.is_tree());
        // the far anchor sits where the cursor met the lower tank
        assert!((e.craft.parts[far].local_position.y - hit.y).abs() < 1e-6);
        assert_eq!(
            e.links(),
            vec![(
                first,
                e.craft.parts[first].local_position,
                e.craft.parts[far].local_position
            )]
        );
        // saved: the craft's JSON carries the link
        let json = serde_json::to_string(&e.craft).unwrap();
        let back: Craft = serde_json::from_str(&json).unwrap();
        assert_eq!(back.compound_ends(first), Some((upper, lower)));
    }

    #[test]
    fn removing_either_end_of_a_strut_takes_both_anchors() {
        let cat = linked_catalog();
        let (mut e, upper, lower) = two_tanks(&cat);
        let first = e
            .add_surface(&cat["strut"], &cat, side_of(&e, upper), 1)
            .unwrap()[0];
        let hit = e.craft.parts[lower].local_position + DVec3::new(0.625, 0.0, 0.0);
        e.link(first, lower, hit, None, &cat).unwrap();
        assert_eq!(e.craft.parts.len(), 6);
        // the lower tank goes, and the strut's far anchor with it, so the first anchor goes too
        e.selected = Some(lower);
        assert_eq!(e.remove_selected(&cat), Some(3));
        assert_eq!(e.craft.parts.len(), 3);
        assert!(e.craft.parts.iter().all(|p| p.part_id != "strut"));
        // lifting a part a strut reaches takes the strut off too
        let (mut e, upper, lower) = two_tanks(&cat);
        let first = e
            .add_surface(&cat["strut"], &cat, side_of(&e, upper), 1)
            .unwrap()[0];
        let hit = e.craft.parts[lower].local_position + DVec3::new(0.625, 0.0, 0.0);
        e.link(first, lower, hit, None, &cat).unwrap();
        let frag = e.detach(lower, &cat).unwrap();
        assert_eq!(frag.parts.len(), 1);
        assert!(e.craft.parts.iter().all(|p| p.part_id != "strut"));
        assert!(e.craft.is_tree());
    }

    #[test]
    fn symmetric_fuel_lines_all_run_to_the_core() {
        let cat = linked_catalog();
        let mut e = Editor::new("asparagus");
        let core = e.add_part(&cat["tank"], &cat).unwrap();
        // three boosters round the core, on their own decouplers' stand-in: tanks on the side
        let spot = side_of(&e, core);
        let boosters = e.add_surface(&cat["booster"], &cat, spot, 3).unwrap();
        assert_eq!(boosters.len(), 3);
        let b = boosters[0];
        let on = e.craft.parts[b].local_position + DVec3::new(0.0, 0.0, 0.0);
        let s = e
            .surface_spot_on(b, on + DVec3::new(-0.625, 0.0, 0.0), None, &cat, None)
            .unwrap();
        let firsts = e.add_surface(&cat["fuelline"], &cat, s, 1).unwrap();
        assert_eq!(firsts.len(), 3, "one line per booster");
        let hit = e.craft.parts[core].local_position + DVec3::new(0.625, 0.3, 0.0);
        let ends = e.link(firsts[0], core, hit, None, &cat).unwrap();
        assert_eq!(ends.len(), 3);
        for &f in &firsts {
            let (from, to) = e.craft.compound_ends(f).unwrap();
            assert!(boosters.contains(&from));
            assert_eq!(to, core);
        }
        let s = e.craft.parts[ends[0]].symmetry;
        assert!(s != 0 && ends.iter().all(|&k| e.craft.parts[k].symmetry == s));
    }

    #[test]
    fn stack_builds_downwards_on_matching_nodes() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        let en = e.add_part(&cat["engine"], &cat).unwrap();
        assert_eq!(e.craft.parts[t].parent, Some(0));
        assert_eq!(e.craft.parts[t].parent_node.as_deref(), Some("bottom"));
        assert_eq!(e.craft.parts[t].own_node.as_deref(), Some("top"));
        // pod bottom at -0.6, tank top at +1.0: tank sits 1.6 below the pod
        assert!((e.craft.parts[t].local_position.y + 1.6).abs() < 1e-9);
        // root-relative: the engine sits 1.9 below the tank, 3.5 below the root
        assert!((e.craft.parts[en].local_position.y + 3.5).abs() < 1e-9);
        assert_eq!(e.craft.parts[t].resources[0].stored_units, 100.0);
        assert_eq!(e.craft.stages, vec![vec![en]]);
        assert!((e.dry_mass_t(&cat) - 1.75).abs() < 1e-9);
        assert!(e.craft.is_tree());
    }

    #[test]
    fn a_decoupler_shows_its_crossfeed_blocked() {
        let mut cat = catalog();
        cat.get_mut("tank").unwrap().fuel_cross_feed = true;
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        let d = e.add_part(&cat["decoupler"], &cat).unwrap();
        // a part saves its definition's crossfeed; one with no switch shows it blocked
        assert!(!e.craft.parts[d].fuel_crossfeed);
        let html = pam_html(&e.craft, d, &cat);
        assert!(
            html.contains("disabled") && html.contains("blocked"),
            "{html}"
        );
        let html = pam_html(&e.craft, t, &cat);
        assert!(
            html.contains("checked") && !html.contains("blocked"),
            "{html}"
        );
        // with the original's crossfeed switch: off as built, and the checkbox works
        cat.get_mut("decoupler").unwrap().crossfeed_toggle = true;
        let d2 = e.add_part(&cat["decoupler"], &cat).unwrap();
        assert!(!e.craft.parts[d2].fuel_crossfeed);
        let html = pam_html(&e.craft, d2, &cat);
        assert!(
            !html.contains("disabled") && !html.contains("checked"),
            "{html}"
        );
        assert!(part_action_kinds(&cat["decoupler"]).contains(&"crossfeed"));
    }

    #[test]
    fn drop_on_a_chosen_node_attaches_there() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        // The tank's free nodes include its bottom; the pod has its top free.
        let free = e.free_nodes(&cat);
        assert!(free.iter().any(|(i, n, ..)| *i == t && n == "bottom"));
        assert!(free.iter().any(|(i, n, ..)| *i == 0 && n == "top"));
        // Dropping a tank on the pod's top node puts it above the root.
        let up = e.add_part_on(&cat["tank"], &cat, 0, "top").unwrap();
        assert_eq!(e.craft.parts[up].parent, Some(0));
        assert_eq!(e.craft.parts[up].parent_node.as_deref(), Some("top"));
        assert!(e.craft.parts[up].local_position.y > 0.0);
    }

    #[test]
    fn surface_parts_go_on_the_side_and_removal_prunes_subtrees() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        e.add_part(&cat["tank"], &cat).unwrap();
        e.selected = Some(1);
        let l = e.add_part(&cat["light"], &cat).unwrap();
        assert_eq!(e.craft.parts[l].parent_node, None);
        assert!(e.craft.parts[l].local_position.x > 0.6);
        e.selected = Some(1);
        e.add_part(&cat["engine"], &cat).unwrap();
        assert_eq!(e.craft.parts.len(), 4);
        e.selected = Some(1);
        assert_eq!(e.remove_selected(&cat), Some(3)); // tank, light, engine
        assert_eq!(e.craft.parts.len(), 1);
        assert_eq!(e.selected, Some(0));
        assert!(e.craft.stages.is_empty());
    }

    #[test]
    fn engineer_report_flags_what_a_craft_lacks() {
        let mut cat = catalog();
        let mut e = Editor::new("test");
        assert!(engineer_report(&e.craft, &cat, &[], &[]).is_empty());
        // A tank alone: no command part (Critical) and no antenna (Minimal), the Critical first.
        e.add_part(&cat["tank"], &cat).unwrap();
        let r = engineer_report(&e.craft, &cat, &[], &[]);
        assert_eq!(r[0].severity, 2);
        assert!(r[0].text.starts_with("Vessel has no command part"));
        assert!(r
            .iter()
            .any(|f| f.text.starts_with("Vessel has no communication antenna")));

        // KSP2's Mk1 pod: crewed, with a reaction wheel and antenna that draw charge it stores but cannot
        // make, and no parachute or heat shield.
        let pod = PartSpec {
            id: "pod_1v_conical_crew".into(),
            category: "Pods".into(),
            crew_capacity: 1,
            modules: vec![
                "Command".into(),
                "DataTransmitter".into(),
                "ReactionWheel".into(),
            ],
            uses_charge: true,
            resource_containers: vec![ContainerSpec {
                resource: "ElectricCharge".into(),
                capacity_units: 50.0,
            }],
            attach_nodes: vec![node("top", 0.6, 1.0), node("bottom", -0.6, -1.0)],
            ..Default::default()
        };
        cat.insert(pod.id.clone(), pod.clone());
        let mut e = Editor::new("test");
        e.add_part(&pod, &cat).unwrap();
        let texts = |r: &[Flaw]| r.iter().map(|f| f.text.clone()).collect::<Vec<_>>();
        let r = engineer_report(&e.craft, &cat, &[], &[]);
        assert_eq!(
            texts(&r),
            [
                "Vessel has a command pod and no parachute. Command pod may not survive Kerbin landing.",
                "Command pod is missing a heat shield. Command pod may not survive Kerbin re-entry.",
                "Parts on the vessel consume electricity but there is no way to generate it. Consider adding solar panels.",
            ]
        );

        // An engine whose alternator makes charge, on a stage that lifts at TWR 0.6: Critical.
        let mut engine = cat["engine"].clone();
        engine.makes_charge = true;
        cat.insert("engine".into(), engine);
        e.add_part(&cat["tank"], &cat).unwrap();
        let en = e.add_part(&cat["engine"], &cat).unwrap();
        let stage = e.craft.stages.iter().position(|s| s.contains(&en)).unwrap();
        let r = engineer_report(&e.craft, &cat, &[(stage, 0.6)], &[(stage, 900.0)]);
        assert_eq!(
            r[0].text,
            "Thrust to Weight Ratio is less than 1.0. Vessel will not leave the launchpad."
        );
        assert!(!texts(&r)
            .iter()
            .any(|t| t.starts_with("Parts on the vessel consume")));
        let r = engineer_report(&e.craft, &cat, &[(stage, 1.4)], &[(stage, 0.0)]);
        assert_eq!(r[0].text, "Engine is missing necessary fuel to run.");
        assert!(!texts(&r).iter().any(|t| t.starts_with("Thrust to Weight")));
    }

    #[test]
    fn assembly_statistics_measure_the_craft() {
        let cat = catalog();
        let mut e = Editor::new("test");
        assert_eq!(
            assembly_stats(&e.craft, &cat, 0.0, &[], &[]),
            AssemblyStats::default()
        );
        e.add_part(&cat["tank"], &cat).unwrap();
        let s = assembly_stats(&e.craft, &cat, 0.5, &[], &[]);
        assert_eq!((s.parts, s.mass_t, s.twr), (1, 0.5, 0.0));
        assert!((s.height_m - 2.0).abs() < 1e-9 && (s.width_m - 1.25).abs() < 1e-9);
        assert!((s.length_m - 1.25).abs() < 1e-9);
        // a second tank below doubles the height; the readout gives the fuelled mass and the first stage's TWR
        e.add_part(&cat["tank"], &cat).unwrap();
        let en = e.add_part(&cat["engine"], &cat).unwrap();
        let stage = e.craft.stages.iter().position(|s| s.contains(&en)).unwrap();
        let s = assembly_stats(&e.craft, &cat, 1.45, &[(stage, 1.7)], &[(stage, 9.45)]);
        assert_eq!(
            (s.parts, s.mass_t, s.dry_mass_t, s.twr),
            (3, 9.45, 1.45, 1.7)
        );
        assert!(s.height_m >= 4.0 - 1e-9, "{}", s.height_m);
        let html = assembly_stats_html(&s);
        assert!(html.contains("<td>Thrust/Weight:</td><td>1.70</td>"));
        assert!(html.contains("<td>Total Mass:</td><td>9.45 t</td>"));
    }

    #[test]
    fn landing_legs_without_rcs_are_a_flaw() {
        let mut cat = catalog();
        cat.insert(
            "landingleg_1v".into(),
            PartSpec {
                id: "landingleg_1v".into(),
                category: "Ground".into(),
                attach_nodes: vec![node("top", 0.2, 1.0), node("bottom", -0.2, -1.0)],
                ..Default::default()
            },
        );
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        e.add_part(&cat["landingleg_1v"], &cat).unwrap();
        let rcs = "Vessel is missing RCS. Precision maneuvering for docking will be difficult.";
        assert!(engineer_report(&e.craft, &cat, &[], &[])
            .iter()
            .any(|f| f.text == rcs && f.severity == 1));
    }

    #[test]
    fn a_part_moves_onto_another_stage() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        e.add_part(&cat["decoupler"], &cat).unwrap();
        e.add_part(&cat["tank"], &cat).unwrap();
        let en = e.add_part(&cat["engine"], &cat).unwrap();
        assert_eq!(e.craft.stages, vec![vec![1], vec![en]]);
        e.move_to_stage(en, 0, &cat);
        assert_eq!(e.craft.stages, vec![vec![1, en]]);
        e.move_to_stage(0, 0, &cat); // the pod is not stageable: nothing changes
        assert_eq!(e.craft.stages, vec![vec![1, en]]);
    }

    #[test]
    fn grab_and_reattach_a_subtree() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        let en = e.add_part(&cat["engine"], &cat).unwrap();
        let mut h = History::default();
        h.record(&e);
        let frag = e.detach(t, &cat).unwrap();
        assert_eq!(frag.parts.len(), 2);
        assert_eq!(frag.root_id(), "tank");
        assert_eq!(frag.parts[1].parent, Some(0));
        assert_eq!(e.craft.parts.len(), 1);
        assert!(e.craft.stages.is_empty());
        // Hang it on the pod's top instead: the engine comes along, 1.9 m under the tank.
        let r = e.attach(&frag, &cat, Some((0, "top"))).unwrap();
        assert_eq!(e.craft.parts.len(), 3);
        assert_eq!(e.craft.parts[r].parent_node.as_deref(), Some("top"));
        let engine = e
            .craft
            .parts
            .iter()
            .position(|p| p.part_id == "engine")
            .unwrap();
        assert_eq!(e.craft.parts[engine].parent, Some(r));
        let gap = e.craft.parts[r].local_position.y - e.craft.parts[engine].local_position.y;
        assert!((gap - 1.9).abs() < 1e-9);
        assert!(e.craft.is_tree());
        assert_eq!(e.craft.stages.len(), 1);
        let guids: std::collections::HashSet<_> = e.craft.parts.iter().map(|p| &p.guid).collect();
        assert_eq!(guids.len(), 3);
        // Undo brings back the craft as it was before the grab.
        assert!(h.undo(&mut e));
        assert_eq!(e.craft.parts[en].part_id, "engine");
        assert_eq!(e.craft.parts[t].parent_node.as_deref(), Some("bottom"));
        assert!(h.redo(&mut e));
        assert_eq!(e.craft.parts.len(), 3);
    }

    #[test]
    fn held_turns_apply_to_surface_and_stack_parts() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        let mut spot = e
            .surface_spot(t, DVec3::new(1.0, -1.6, 0.0), &cat, None)
            .unwrap();
        spot.turn = axis_turn(2, 90.0);
        let l = e.add_surface(&cat["light"], &cat, spot, 1).unwrap()[0];
        // Turned, but its attach node still touches the tank's side.
        let p = &e.craft.parts[l];
        assert!((p.local_rotation.w - 1.0).abs() > 1e-6);
        let node = p.local_position + quat_rotate(p.local_rotation, DVec3::ZERO);
        let tank_x = e.craft.parts[t].local_position.x;
        assert!(((node.x - tank_x).hypot(node.z) - 0.625).abs() < 1e-9);
        // A stack part yawed about its own top node stays on the node.
        let en = e.add_part(&cat["engine"], &cat).unwrap();
        let before = e.craft.parts[en].local_position;
        e.turn_on_own_node(en, axis_turn(1, 90.0), &cat);
        let after = e.craft.parts[en].local_position;
        assert!((after.y - before.y).abs() < 1e-9 && (after.x - before.x).abs() < 1e-9);
        let w = turn_then(axis_turn(1, 90.0), axis_turn(1, 90.0));
        assert!((quat_rotate(w, DVec3::new(1.0, 0.0, 0.0)).x + 1.0).abs() < 1e-9);
    }

    #[test]
    fn the_offset_tool_moves_a_part_with_what_hangs_on_it() {
        let cat = catalog();
        let mut e = Editor::new("test");
        let pod = e.add_part(&cat["pod"], &cat).unwrap();
        let tank = e.add_part(&cat["tank"], &cat).unwrap();
        let engine = e.add_part(&cat["engine"], &cat).unwrap();
        let (t0, e0) = (
            e.craft.parts[tank].local_position,
            e.craft.parts[engine].local_position,
        );
        assert!(e.offset(tank, DVec3::new(0.1, 0.0, 0.0)));
        assert!((e.craft.parts[tank].local_position.x - t0.x - 0.1).abs() < 1e-12);
        assert!((e.craft.parts[engine].local_position.x - e0.x - 0.1).abs() < 1e-12);
        // The root does not move.
        assert!(!e.offset(pod, DVec3::new(1.0, 0.0, 0.0)));
    }

    #[test]
    fn a_plane_pairs_side_parts_as_mirror_images() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        e.set_plane(true);
        let p = e.craft.parts[t].local_position;
        // A side part a little above the fuselage's middle on its right.
        let spot = e
            .surface_spot(t, DVec3::new(0.5, 0.3, p.z), &cat, None)
            .unwrap();
        let made = e.add_surface(&cat["light"], &cat, spot, 2).unwrap();
        let (a, b) = (&e.craft.parts[made[0]], &e.craft.parts[made[1]]);
        // The pair sits at the same height and along the nose, on opposite sides.
        assert!(
            (a.local_position.y - b.local_position.y).abs() < 1e-9,
            "{a:?} {b:?}"
        );
        assert!((a.local_position.z - b.local_position.z).abs() < 1e-9);
        assert!((a.local_position.x + b.local_position.x).abs() < 1e-9);
        // Each faces the fuselage: the node direction (+X) and the part's up (+Y) mirrored.
        for axis in [DVec3::new(1.0, 0.0, 0.0), DVec3::new(0.0, 1.0, 0.0)] {
            let fa = quat_rotate(a.local_rotation, axis);
            let fb = quat_rotate(b.local_rotation, axis);
            assert!(
                (fa.x + fb.x).abs() < 1e-9
                    && (fa.y - fb.y).abs() < 1e-9
                    && (fa.z - fb.z).abs() < 1e-9,
                "{fa:?} {fb:?}"
            );
        }
        // A rocket keeps turning its pairs round the axis.
        e.set_plane(false);
        assert_eq!(e.mirror_plane().1, DVec3::new(1.0, 0.0, 0.0));
    }

    #[test]
    fn a_plane_lies_along_the_floor_and_its_parts_follow() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        assert!(!e.is_plane());
        let before = e.craft.parts[t].local_position;
        e.set_plane(true);
        assert!(e.is_plane());
        // The tank hung 1.6 m below the pod; now 1.6 m behind it along -Z, turned the same way.
        let p = e.craft.parts[t].local_position;
        assert!(
            (p.y).abs() < 1e-9 && (p.z + before.y.abs()).abs() < 1e-9,
            "{p:?}"
        );
        // A part added under the tank keeps going along the fuselage.
        let en = e.add_part(&cat["engine"], &cat).unwrap();
        let q = e.craft.parts[en].local_position;
        assert!(q.z < p.z - 1.0 && q.y.abs() < 1e-9, "{q:?}");
        // A side part on the fuselage still faces it.
        let spot = e
            .surface_spot(t, DVec3::new(0.625, 0.0, p.z), &cat, Some(15.0))
            .unwrap();
        let l = e.add_surface(&cat["light"], &cat, spot, 1).unwrap()[0];
        let lp = e.craft.parts[l].local_position;
        assert!(
            (lp.x - 0.625).abs() < 1e-6 && (lp.z - p.z).abs() < 1e-6,
            "{lp:?}"
        );
        e.set_plane(false);
        assert!(!e.is_plane());
        assert!((e.craft.parts[t].local_position.y - before.y).abs() < 1e-9);
    }

    #[test]
    fn copy_leaves_the_craft_and_pastes_a_second_set() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        e.add_part(&cat["engine"], &cat).unwrap();
        let frag = e.copy(t, &cat).unwrap();
        assert_eq!(e.craft.parts.len(), 3);
        assert_eq!(frag.parts.len(), 2);
        e.attach(&frag, &cat, Some((0, "top"))).unwrap();
        assert_eq!(e.craft.parts.len(), 5);
        assert!(e.craft.is_tree());
        // The copy keeps its stage: both engines fire together.
        assert_eq!(e.craft.stages.len(), 1);
        assert_eq!(e.craft.stages[0].len(), 2);
    }

    #[test]
    fn grabbing_the_root_lifts_the_craft() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        e.add_part(&cat["tank"], &cat).unwrap();
        let frag = e.detach(0, &cat).unwrap();
        assert!(e.is_empty());
        assert!(e.attach(&frag, &cat, None).is_ok());
        assert_eq!(e.craft.parts.len(), 2);
        assert!(e.craft.is_tree());
    }

    #[test]
    fn surface_parts_face_in_and_copy_around_the_axis() {
        let mut cat = catalog();
        cat.insert(
            "booster".into(),
            PartSpec {
                id: "booster".into(),
                category: "Engine".into(),
                mass_t: 1.0,
                stage_type: "SolidEngine".into(),
                has_engine: true,
                size_m: Some(DVec3::new(0.6, 2.0, 0.6)),
                attach_nodes: vec![NodeSpec {
                    id: "srfAttach".into(),
                    node_type: "Surface".into(),
                    position: DVec3::new(0.3, 0.0, 0.0),
                    orientation: DVec3::new(1.0, 0.0, 0.0),
                    size: 1,
                }],
                ..Default::default()
            },
        );
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        // A hit on the tank's +X side, slightly off: snapped to 15 degree steps it is straight +X.
        let spot = e
            .surface_spot(t, DVec3::new(0.62, -1.5, 0.05), &cat, Some(15.0))
            .unwrap();
        assert!(spot.azimuth.abs() < 1e-9);
        let made = e.add_surface(&cat["booster"], &cat, spot, 4).unwrap();
        assert_eq!(made.len(), 4);
        let tank_x = e.craft.parts[t].local_position.x;
        for (k, &i) in made.iter().enumerate() {
            let p = &e.craft.parts[i];
            assert_eq!(p.parent, Some(t));
            // The node (+X in the part frame) points back at the tank's axis.
            let face = quat_rotate(p.local_rotation, DVec3::new(1.0, 0.0, 0.0));
            let node_world =
                p.local_position + quat_rotate(p.local_rotation, DVec3::new(0.3, 0.0, 0.0));
            let out = DVec3::new(node_world.x - tank_x, 0.0, node_world.z);
            assert!(
                (out.length() - 0.625).abs() < 1e-9,
                "copy {k} touches the tank side"
            );
            assert!(face.dot(out) < -0.6, "copy {k} faces the tank");
        }
        // One stage for the whole symmetry group.
        assert_eq!(e.craft.stages.len(), 1);
        assert_eq!(e.craft.stages[0].len(), 4);
        assert!(e.craft.is_tree());
        // A booster lifted and hung back on the side keeps its kids turned with it.
        let frag = e.detach(made[1], &cat).unwrap();
        let spot = e
            .surface_spot(t, DVec3::new(0.0, -1.0, 0.7), &cat, None)
            .unwrap();
        let r = e.attach_surface(&frag, &cat, spot).unwrap();
        let face = quat_rotate(e.craft.parts[r].local_rotation, DVec3::new(1.0, 0.0, 0.0));
        assert!(face.z < -0.99);
    }

    /// On the drawn shape a part sits on the face the cursor is on, its node into that face: upright sides as
    /// before, a sloped pod side tilted with it, the level top standing the part on its back.
    #[test]
    fn surface_parts_sit_on_the_face_under_the_cursor() {
        // An upright side gives the same turn as the cylinder placement.
        for az in [0.0, 0.7, 2.0, -2.5] {
            let n = DVec3::new(f64::cos(az), 0.0, f64::sin(az));
            let (a, b) = (facing_into(n, n), facing_in(az));
            for v in [DVec3::new(1.0, 0.0, 0.0), DVec3::new(0.0, 0.0, 1.0)] {
                assert!((quat_rotate(a, v) - quat_rotate(b, v)).length() < 1e-9);
            }
        }
        let mut cat = catalog();
        cat.insert(
            "panel".into(),
            PartSpec {
                id: "panel".into(),
                category: "Electrical".into(),
                mass_t: 0.01,
                size_m: Some(DVec3::new(0.05, 0.4, 0.2)),
                attach_nodes: vec![NodeSpec {
                    id: "srfAttach".into(),
                    node_type: "Surface".into(),
                    position: DVec3::new(0.02, 0.0, 0.0),
                    orientation: DVec3::new(1.0, 0.0, 0.0),
                    size: 0,
                }],
                ..Default::default()
            },
        );
        let mut e = Editor::new("test");
        let pod = e.add_part(&cat["pod"], &cat).unwrap();
        let base = e.craft.parts[pod].local_position;
        // A cone side leaning in by 30 degrees, hit a little off +X: snapped onto +X with its slope.
        let slope = 30f64.to_radians();
        let n = DVec3::new(slope.cos(), slope.sin(), 0.0);
        let at = base + DVec3::new(0.4, 0.1, 0.0);
        let turn = about_y(0.05);
        let spot = e
            .surface_spot_on(
                pod,
                quat_rotate(turn, at - base) + base,
                Some(quat_rotate(turn, n)),
                &cat,
                Some(15.0),
            )
            .unwrap();
        let made = e.add_surface(&cat["panel"], &cat, spot, 2).unwrap();
        assert_eq!(made.len(), 2);
        for (k, &i) in made.iter().enumerate() {
            let p = &e.craft.parts[i];
            let into = quat_rotate(p.local_rotation, DVec3::new(1.0, 0.0, 0.0));
            let node = p.local_position + quat_rotate(p.local_rotation, DVec3::new(0.02, 0.0, 0.0));
            let (want_at, want_n) = if k == 0 {
                (at, n)
            } else {
                (
                    base + DVec3::new(-0.4, 0.1, 0.0),
                    DVec3::new(-slope.cos(), slope.sin(), 0.0),
                )
            };
            assert!(
                (node - want_at).length() < 1e-9,
                "copy {k} node on the face"
            );
            assert!(
                (into + want_n).length() < 1e-9,
                "copy {k} faces into the slope"
            );
            // Its +Y leans with the slope instead of standing off the surface.
            let up = quat_rotate(p.local_rotation, DVec3::new(0.0, 1.0, 0.0));
            assert!(up.dot(want_n).abs() < 1e-9 && up.y > 0.8);
        }
        // The level top: the node points down, the part's +Y out from the axis.
        let spot = e
            .surface_spot_on(
                pod,
                base + DVec3::new(0.0, 0.5, 0.2),
                Some(DVec3::new(0.0, 1.0, 0.0)),
                &cat,
                None,
            )
            .unwrap();
        let made = e.add_surface(&cat["panel"], &cat, spot, 1).unwrap();
        let p = &e.craft.parts[made[0]];
        assert!(quat_rotate(p.local_rotation, DVec3::new(1.0, 0.0, 0.0)).y < -0.999);
        assert!(quat_rotate(p.local_rotation, DVec3::new(0.0, 1.0, 0.0)).z > 0.999);
    }

    /// The original's symmetry sets: what is placed with symmetry stays a set; a part put on one part of a
    /// set goes on all of them; the set moves, comes off, goes back and is deleted as one.
    #[test]
    fn symmetry_sets_act_as_one() {
        let mut cat = catalog();
        cat.insert(
            "radial".into(),
            PartSpec {
                id: "radial".into(),
                category: "Coupling".into(),
                mass_t: 0.05,
                stage_type: "DecouplerRadial".into(),
                is_decoupler: true,
                size_m: Some(DVec3::new(0.2, 0.6, 0.2)),
                attach_nodes: vec![
                    NodeSpec {
                        id: "srfAttach".into(),
                        node_type: "Surface".into(),
                        position: DVec3::new(0.1, 0.0, 0.0),
                        orientation: DVec3::new(1.0, 0.0, 0.0),
                        size: 1,
                    },
                    node("top", 0.3, 1.0),
                    node("bottom", -0.3, -1.0),
                ],
                ..Default::default()
            },
        );
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        let spot = e
            .surface_spot(t, DVec3::new(0.62, -1.0, 0.0), &cat, Some(15.0))
            .unwrap();
        let radials = e.add_surface(&cat["radial"], &cat, spot, 3).unwrap();
        assert_eq!(radials.len(), 3);
        assert_eq!(e.counterparts(radials[0]).len(), 2);

        // A tank on one radial's bottom node: a tank under each of them, the three a set of their own.
        let k = e
            .add_part_on(&cat["tank"], &cat, radials[1], "bottom")
            .unwrap();
        let copies = e.replicate(k, &cat);
        assert_eq!(copies.len(), 2);
        assert_eq!(e.craft.parts.len(), 2 + 3 + 3);
        let mut set = e.counterparts(k);
        set.push(k);
        set.sort();
        let mut under: Vec<usize> = set
            .iter()
            .filter_map(|&i| e.craft.parts[i].parent)
            .collect();
        under.sort();
        let mut want = radials.clone();
        want.sort();
        assert_eq!(under, want, "one tank under each radial");
        // Each copy sits where its radial's tank would: the radial's pose carried over.
        for &c in &copies {
            let r = e.craft.parts[c].parent.unwrap();
            let rel = e.craft.parts[c].local_position - e.craft.parts[r].local_position;
            assert!(
                (rel.length() - 1.3).abs() < 1e-6,
                "tank under its radial: {rel:?}"
            );
        }
        // An engine on one of those tanks goes on all three.
        let g = e
            .add_part_on(&cat["engine"], &cat, copies[0], "bottom")
            .unwrap();
        assert_eq!(e.replicate(g, &cat).len(), 2);
        assert_eq!(e.craft.parts.len(), 11);
        assert!(e.craft.is_tree());

        // Tank fill and crossfeed carry across the set.
        e.craft.parts[k].resources[0].stored_units = 40.0;
        e.craft.parts[k].fuel_crossfeed = false;
        e.sync_symmetry(k);
        for c in e.counterparts(k) {
            assert_eq!(e.craft.parts[c].resources[0].stored_units, 40.0);
            assert!(!e.craft.parts[c].fuel_crossfeed);
        }

        // The offset tool moves the set alike: each radial (and what hangs on it) by the same amount
        // outward from the tank's axis.
        let axis_dist = |e: &Editor, i: usize| {
            let p = e.craft.parts[i].local_position - e.craft.parts[t].local_position;
            (p.x * p.x + p.z * p.z).sqrt()
        };
        let before: Vec<f64> = radials.iter().map(|&i| axis_dist(&e, i)).collect();
        let out = e.craft.parts[radials[0]].local_position - e.craft.parts[t].local_position;
        let out = DVec3::new(out.x, 0.0, out.z) * (1.0 / before[0]);
        assert!(e.offset(radials[0], out * 0.2));
        for (n, &i) in radials.iter().enumerate() {
            assert!(
                (axis_dist(&e, i) - before[n] - 0.2).abs() < 1e-6,
                "radial {n} moved out"
            );
        }

        // Grabbing one radial lifts the set; it goes back as three.
        let frag = e.detach(radials[2], &cat).unwrap();
        assert_eq!(frag.symmetry, 3);
        assert_eq!(frag.parts.len(), 3, "a radial with its tank and engine");
        assert_eq!(e.craft.parts.len(), 2);
        let spot = e
            .surface_spot(t, DVec3::new(0.0, -1.0, 0.62), &cat, Some(15.0))
            .unwrap();
        e.attach_surface(&frag, &cat, spot).unwrap();
        assert_eq!(e.craft.parts.len(), 11);
        assert!(e.craft.is_tree());
        let r0 = e
            .craft
            .parts
            .iter()
            .position(|p| p.part_id == "radial")
            .unwrap();
        assert_eq!(e.counterparts(r0).len(), 2);
        let tank0 = e
            .craft
            .parts
            .iter()
            .position(|p| p.part_id == "tank" && p.parent == Some(r0))
            .unwrap();
        assert_eq!(e.counterparts(tank0).len(), 2, "the tanks are a set again");

        // Deleting one deletes the set with everything on it.
        e.selected = Some(tank0);
        assert_eq!(e.remove_selected(&cat), Some(6));
        assert_eq!(e.craft.parts.len(), 5);
        assert!(e.craft.is_tree());

        // A copy is a single part again, and a saved craft without sets gets them back on load.
        let frag = e.copy(r0, &cat).unwrap();
        assert_eq!(frag.symmetry, 1);
        let mut bare = e.craft.clone();
        for p in &mut bare.parts {
            p.symmetry = 0;
        }
        let loaded = Editor::from_craft(bare);
        assert_eq!(loaded.counterparts(r0).len(), 2);
        assert!(loaded.counterparts(t).is_empty());
    }

    /// The rotate gizmo turns a part about its own origin, and the rest of its set turns alike: the set still
    /// maps onto itself by the same turn about the axis it is spread around.
    #[test]
    fn rotate_turns_the_set_alike() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        let t = e.add_part(&cat["tank"], &cat).unwrap();
        let spot = e
            .surface_spot(t, DVec3::new(0.62, -1.0, 0.0), &cat, Some(15.0))
            .unwrap();
        let made = e.add_surface(&cat["light"], &cat, spot, 4).unwrap();
        let before: Vec<Quat> = made
            .iter()
            .map(|&i| e.craft.parts[i].local_rotation)
            .collect();
        let pos: Vec<DVec3> = made
            .iter()
            .map(|&i| e.craft.parts[i].local_position)
            .collect();
        assert!(e.rotate(made[0], DVec3::new(0.0, 0.0, 1.0), 30f64.to_radians()));
        for (n, &i) in made.iter().enumerate() {
            let p = &e.craft.parts[i];
            assert!(
                (p.local_position - pos[n]).length() < 1e-9,
                "turns about its own origin"
            );
            let turned = quat_mul(p.local_rotation, quat_conj(before[n]));
            assert!(
                turned.w.abs() < (10f64.to_radians()).cos(),
                "light {n} turned"
            );
        }
        // Each one turned the same way relative to where it hangs: the set's turn from one to the next holds.
        let rel = |e: &Editor, a: usize, b: usize| {
            quat_mul(
                e.craft.parts[b].local_rotation,
                quat_conj(e.craft.parts[a].local_rotation),
            )
        };
        let r = rel(&e, made[0], made[1]);
        let w0 = Editor {
            craft: Craft {
                parts: made
                    .iter()
                    .zip(&before)
                    .map(|(&i, q)| CraftPart {
                        chute: None,
                        control: None,
                        local_rotation: *q,
                        ..e.craft.parts[i].clone()
                    })
                    .collect(),
                ..e.craft.clone()
            },
            selected: None,
            plane_new: false,
        };
        let r0 = rel(&w0, 0, 1);
        let same = (r.w * r0.w + r.x * r0.x + r.y * r0.y + r.z * r0.z).abs();
        assert!(same > 1.0 - 1e-9, "the set keeps its symmetry");
        // Undo-free reverse turn puts it back.
        assert!(e.rotate(made[0], DVec3::new(0.0, 0.0, 1.0), -30f64.to_radians()));
        let back = quat_mul(e.craft.parts[made[2]].local_rotation, quat_conj(before[2]));
        assert!(back.w.abs() > 1.0 - 1e-9);
    }

    #[test]
    fn stages_group_and_shift() {
        let cat = catalog();
        let mut e = Editor::new("test");
        e.add_part(&cat["pod"], &cat).unwrap();
        e.add_part(&cat["decoupler"], &cat).unwrap();
        e.add_part(&cat["tank"], &cat).unwrap();
        let en = e.add_part(&cat["engine"], &cat).unwrap();
        assert_eq!(e.craft.stages, vec![vec![1], vec![en]]);
        e.selected = Some(en);
        e.shift_stage(-5, &cat);
        assert_eq!(e.craft.stages, vec![vec![1, en]]);
        assert_eq!(
            categories(&cat),
            vec!["Pods", "FuelTank", "Engine", "Coupling", "Utility"]
        );
    }

    #[test]
    fn the_engine_part_window_shows_its_status_mode_switch_and_auto_switch() {
        let modes: Vec<EngineSpec> = ["Air Breathing", "Closed Cycle"]
            .iter()
            .map(|id| EngineSpec {
                id: (*id).into(),
                ..Default::default()
            })
            .collect();
        let one = engine_status_html(&modes[..1], None, "Nominal 12.00 kN");
        assert!(one.contains(">Nominal 12.00 kN<") && !one.contains("fh-act-mode"));
        assert_eq!(engine_status(Some(12.0), false, true), "Nominal 12.00 kN");
        assert_eq!(engine_status(Some(12.0), true, false), "Flameout");
        assert_eq!(engine_status(None, true, false), "Off");
        assert_eq!(engine_status(None, false, true), "Occluded");
        let rapier = engine_status_html(&modes, Some((3, 0, None, true)), "Off");
        assert!(rapier.contains("<b data-engine-mode>Air Breathing</b>"));
        assert!(rapier.contains("<button data-act=\"fh-act-mode\">Closed Cycle</button>"));
        assert!(rapier.contains("Auto Switch: <b>on</b>"));
        // while the change waits, it shows where it is going and offers the way back
        let changing = engine_status_html(&modes, Some((3, 0, Some(1), false)), "Off");
        assert!(changing.contains("Air Breathing &rarr; Closed Cycle"));
        assert!(changing.contains("<button data-act=\"fh-act-mode\">Air Breathing</button>"));
        assert!(changing.contains("Auto Switch: <b>off</b>"));
    }
}
