//! Converts a KSP2 workspace / stock assembly file into an `ose_data::craft::Craft`.
//!
//! Shape: `{ Metadata: {...}, Assemblies: [{ Assembly: { parts: [...], stagingState: {...}, ... } }] }`.
//! Each part carries `partState.attachNodeStates[]` naming the part attached at each node; the tree is built
//! by walking from the first listed part (the root pod).

use ose_data::craft::{Craft, CraftPart, Quat, StoredResource};
use ose_math::DVec3;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};

fn f(v: &Value, key: &str) -> f64 {
    v[key].as_f64().unwrap_or(0.0)
}
fn s(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or("").to_string()
}
fn guid(v: &Value) -> String {
    v["Guid"].as_str().unwrap_or("").to_string()
}
const NIL: &str = "00000000-0000-0000-0000-000000000000";

/// A part's paint (`Data_Color` Base and Accent), sRGB bytes.
fn part_colors(v: &Value) -> Option<ose_data::craft::Paint> {
    fn find(v: &Value) -> Option<&Value> {
        match v {
            Value::Object(m) => {
                if m.get("Name").and_then(|n| n.as_str()) == Some("Data_Color") {
                    return m.get("DataObject");
                }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    let d = find(v)?;
    let rgb = |k: &str| -> Option<[u8; 3]> {
        let c = &d[k]["storedValue"];
        let b = |x: &str| Some((c[x].as_f64()?.clamp(0.0, 1.0) * 255.0).round() as u8);
        Some([b("r")?, b("g")?, b("b")?])
    };
    Some((rgb("Base")?, rgb("Accent")?))
}

/// A procedural wing's saved shape (`Data_ProceduralPart`: mesh option, slider and toggle values).
fn part_shape(v: &Value) -> Option<ose_data::procedural::WingShape> {
    fn find(v: &Value) -> Option<&Value> {
        match v {
            Value::Object(m) => {
                if m.get("Name").and_then(|n| n.as_str()) == Some("Data_ProceduralPart") {
                    return m.get("DataObject");
                }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    let d = find(v)?;
    let mut sliders: Vec<(String, f64)> = d["sliderData"]
        .as_object()?
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), v.as_f64()?.clamp(0.0, 1.0))))
        .collect();
    sliders.sort_by(|a, b| a.0.cmp(&b.0));
    let mut toggles: Vec<(String, bool)> = d["toggleData"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_bool()?)))
        .collect();
    toggles.sort_by(|a, b| a.0.cmp(&b.0));
    Some(ose_data::procedural::WingShape {
        option: d["meshOptionIndex"].as_u64().unwrap_or(0) as u32,
        sliders,
        toggles,
    })
}

/// An engine shroud's `AerodynamicallyShieldContents` as saved (`Data_Fairing` with `IsShroud`). KSP2's older
/// saves leave the field out, and it then reads as its class default, on (the stock K1's Terrier).
fn part_shroud_shields(v: &Value) -> Option<bool> {
    fn find(v: &Value) -> Option<&Value> {
        match v {
            Value::Object(m) => {
                if m.get("Name").and_then(|n| n.as_str()) == Some("Data_Fairing") {
                    return m.get("DataObject");
                }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    let d = find(v)?;
    d["IsShroud"].as_bool().filter(|s| *s)?;
    let shield = &d["AerodynamicallyShieldContents"];
    Some(
        shield
            .get("storedValue")
            .unwrap_or(shield)
            .as_bool()
            .unwrap_or(true),
    )
}

/// A custom fairing's wall (`Data_Fairing.CrossSections` of a CUSTOM construction).
fn part_fairing(v: &Value) -> Option<ose_data::fairing::FairingShape> {
    fn find(v: &Value) -> Option<&Value> {
        match v {
            Value::Object(m) => {
                if m.get("Name").and_then(|n| n.as_str()) == Some("Data_Fairing") {
                    return m.get("DataObject");
                }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    let d = find(v)?;
    let stored = |k: &str| d[k].get("storedValue").unwrap_or(&d[k]).clone();
    let sections: Vec<(f64, f64)> = d["CrossSections"]
        .as_array()?
        .iter()
        .filter_map(|c| Some((c["Height"].as_f64()?, c["Radius"].as_f64()?)))
        .collect();
    if sections.len() < 2 {
        return None;
    }
    let pieces = match stored("DeployType").as_str() {
        Some("Clamshellx2") => 2,
        Some("Clamshellx3") => 3,
        Some("Shroud") => 0,
        _ => 4,
    };
    Some(ose_data::fairing::FairingShape {
        sections,
        capped: d["IsCapped"].as_bool().unwrap_or(false),
        pieces,
        ejection_force: stored("EjectionForce").as_f64().unwrap_or(100.0),
    })
}

/// A control surface's settings as built (`Data_ControlSurface`): the authority limit, in degrees of its
/// range, the axes it answers, inversion and deployment; and a wheel's steering (`part_wheel_steering`).
fn part_control(v: &Value) -> Option<ose_data::flight_geometry::PartControl> {
    fn find(v: &Value) -> Option<&Value> {
        match v {
            Value::Object(m) => {
                if m.get("Name").and_then(|n| n.as_str()) == Some("Data_ControlSurface") {
                    return m.get("DataObject");
                }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    let mut c = ose_data::flight_geometry::PartControl::default();
    let mut any = part_wheel_steering(v, &mut c);
    any |= part_wheel_motor(v, &mut c);
    any |= part_wheel_suspension(v, &mut c);
    let Some(d) = find(v) else {
        return any.then_some(c);
    };
    let stored = |k: &str| d[k].get("storedValue").cloned().unwrap_or(Value::Null);
    let flag = |k: &str| stored(k).as_bool();
    let range = d["CtrlSurfaceRange"].as_f64().filter(|r| *r > 0.0);
    if let Some(limit) = stored("AuthorityLimiter")
        .as_f64()
        .filter(|l| l.is_finite())
    {
        // The limit is in degrees of the part's range; a craft file rarely carries the range, so an unresolved
        // limit is kept negative until `resolve_control_limits` reads it from the part definition.
        c.surface_authority = match range {
            Some(range) => (limit / range).clamp(0.0, 1.0),
            None => -limit.max(0.0),
        };
        any = true;
    }
    // PartControl::surface_axes is (pitch, roll, yaw)
    for (k, key) in [(0, "EnablePitch"), (1, "EnableRoll"), (2, "EnableYaw")] {
        if let Some(on) = flag(key) {
            c.surface_axes[k] = on;
            any |= !on;
        }
    }
    if let Some(on) = flag("InvertControl") {
        c.surface_invert = on;
        any |= on;
    }
    if let Some(on) = flag("Deploy") {
        c.surface_deploy = on;
        any |= on;
    }
    any.then_some(c)
}

/// A wheel's steering as built (`Data_WheelSteering`), into `c`; true when it differs from the defaults (the
/// jet's main gear is built with `SteeringEnabled` off, so only its nose wheel steers).
fn part_wheel_steering(v: &Value, c: &mut ose_data::flight_geometry::PartControl) -> bool {
    fn find(v: &Value) -> Option<&Value> {
        match v {
            Value::Object(m) => {
                if m.get("Name").and_then(|n| n.as_str()) == Some("Data_WheelSteering") {
                    return m.get("DataObject");
                }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    let Some(d) = find(v) else {
        return false;
    };
    let stored = |k: &str| d[k].get("storedValue").cloned().unwrap_or(Value::Null);
    let mut any = false;
    if let Some(on) = stored("SteeringEnabled").as_bool() {
        c.wheel_steering = on;
        any |= !on;
    }
    if let Some(on) = stored("SteeringInvert").as_bool() {
        c.wheel_steer_invert = on;
        any |= on;
    }
    if stored("AutoSteeringAdjust").as_bool() == Some(false) {
        let angle = stored("AngleTweakable").as_f64().filter(|a| *a >= 0.0);
        let response = stored("ResponseTweakable").as_f64().filter(|r| *r >= 0.0);
        if let (Some(a), Some(r)) = (angle, response) {
            c.wheel_steer_manual = Some((a, r));
            any = true;
        }
    }
    any
}

/// The data object of module `name` anywhere in a part's JSON.
fn module_data<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => {
            if m.get("Name").and_then(|n| n.as_str()) == Some(name) {
                return m.get("DataObject");
            }
            m.values().find_map(|x| module_data(x, name))
        }
        Value::Array(a) => a.iter().find_map(|x| module_data(x, name)),
        _ => None,
    }
}

/// A wheel's suspension as built (`Data_WheelSuspension`), into `c`: with `autoSpringDamper` off, the spring and
/// damper tweakables it keeps; true when it is off.
fn part_wheel_suspension(v: &Value, c: &mut ose_data::flight_geometry::PartControl) -> bool {
    let Some(m) = module_data(v, "Data_WheelSuspension") else {
        return false;
    };
    let stored = |k: &str| m[k].get("storedValue").cloned().unwrap_or(Value::Null);
    if stored("autoSpringDamper").as_bool() != Some(false) {
        return false;
    }
    let (Some(k), Some(d)) = (
        stored("springTweakable").as_f64(),
        stored("damperTweakable").as_f64(),
    ) else {
        return false;
    };
    c.wheel_suspension_manual = Some((k, d));
    true
}

/// A wheel's motor and brakes as built (`Data_WheelMotor`, `Data_WheelBrakes`), into `c`; true when they
/// differ from the defaults.
fn part_wheel_motor(v: &Value, c: &mut ose_data::flight_geometry::PartControl) -> bool {
    let d = ose_data::flight_geometry::PartControl::default();
    if let Some(m) = module_data(v, "Data_WheelMotor") {
        let stored = |k: &str| m[k].get("storedValue").cloned().unwrap_or(Value::Null);
        if let Some(on) = stored("motorEnabled").as_bool() {
            c.wheel_motor = on;
        }
        if let Some(on) = stored("motorInverted").as_bool() {
            c.wheel_motor_invert = on;
        }
        if let Some(on) = stored("autoTorque").as_bool() {
            c.wheel_auto_torque = on;
        }
        if let Some(l) = stored("driveLimiter").as_f64().filter(|l| l.is_finite()) {
            c.wheel_drive_limiter = (l / 100.0).clamp(0.0, 1.0);
        }
        if let Some(t) = stored("tractionControlScale")
            .as_f64()
            .filter(|t| t.is_finite())
        {
            c.wheel_traction = Some(t.clamp(0.0, 5.0));
        }
    }
    if let Some(b) = module_data(v, "Data_WheelBrakes") {
        if let Some(t) = b["BrakeTweakable"]
            .get("storedValue")
            .and_then(|t| t.as_f64())
            .filter(|t| t.is_finite())
        {
            c.wheel_brake = (t / 100.0).clamp(0.0, 2.0);
        }
    }
    // a stock traction control of 1 is every wheel's own, so it alone is no change
    c.wheel_motor != d.wheel_motor
        || c.wheel_motor_invert != d.wheel_motor_invert
        || c.wheel_auto_torque != d.wheel_auto_torque
        || (!c.wheel_auto_torque && c.wheel_drive_limiter != d.wheel_drive_limiter)
        || c.wheel_traction.is_some_and(|t| t != 1.0)
        || c.wheel_brake != d.wheel_brake
}

/// Turn the authority limits `part_control` left in degrees into fractions of each part's range
/// (`PartDef::ctrl_range_deg`, `Data_ControlSurface.CtrlSurfaceRange`).
pub fn resolve_control_limits(craft: &mut Craft, parts: &[ose_data::PartDef]) {
    for p in &mut craft.parts {
        let Some(c) = p.control.as_mut() else {
            continue;
        };
        if c.surface_authority < 0.0 {
            let range = parts
                .iter()
                .find(|d| d.id == p.part_id)
                .map(|d| d.ctrl_range_deg)
                .filter(|r| *r > 0.0);
            c.surface_authority = range.map_or(1.0, |r| (-c.surface_authority / r).clamp(0.0, 1.0));
        }
    }
}

/// The part at the far end of a two-anchor part (fuel line, strut): `Data_CompoundPart.OtherEndAnchor`.
fn compound_other_end(v: &Value) -> Option<String> {
    match v {
        Value::Object(m) => {
            if m.get("Name").and_then(|n| n.as_str()) == Some("Data_CompoundPart") {
                let g = guid(&m.get("DataObject")?["OtherEndAnchor"]);
                return (!g.is_empty() && g != NIL).then_some(g);
            }
            m.values().find_map(compound_other_end)
        }
        Value::Array(a) => a.iter().find_map(compound_other_end),
        _ => None,
    }
}

/// Whether a two-anchor part is the first of its pair (`Data_CompoundPart.IsFirstAnchor`): the half that
/// names the far anchor. Saves without the flag count as first anchors.
fn compound_first_anchor(v: &Value) -> bool {
    fn find(v: &Value) -> Option<bool> {
        match v {
            Value::Object(m) => {
                if m.get("Name").and_then(|n| n.as_str()) == Some("Data_CompoundPart") {
                    return Some(
                        m.get("DataObject")?["IsFirstAnchor"]
                            .as_bool()
                            .unwrap_or(true),
                    );
                }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    find(v).unwrap_or(true)
}

pub fn craft_from_value(v: &Value) -> anyhow::Result<Craft> {
    let meta = &v["Metadata"];
    let name = meta["VehicleName"]
        .as_str()
        .or_else(|| meta["Name"].as_str())
        .unwrap_or("Unnamed")
        .to_string();
    let description = s(meta, "Description");
    let asm = v["Assemblies"]
        .as_array()
        .and_then(|a| a.first())
        .map(|a| &a["Assembly"])
        .ok_or_else(|| anyhow::anyhow!("craft has no assembly"))?;
    let raw: Vec<&Value> = asm["parts"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    anyhow::ensure!(!raw.is_empty(), "craft lists no parts");

    // index by guid
    let guids: Vec<String> = raw.iter().map(|p| guid(&p["PartGuid"])).collect();
    let index: HashMap<&str, usize> = guids
        .iter()
        .enumerate()
        .map(|(i, g)| (g.as_str(), i))
        .collect();

    // adjacency: (node on this part, other part index, node on the other part)
    let mut links: Vec<Vec<(String, usize, String)>> = vec![Vec::new(); raw.len()];
    for (i, p) in raw.iter().enumerate() {
        for n in p["partState"]["attachNodeStates"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let other = guid(&n["AttachedPartGuid"]);
            if other.is_empty() || other == NIL {
                continue;
            }
            if let Some(&j) = index.get(other.as_str()) {
                // links are listed on one side only (e.g. a surface-attached child names its parent, the
                // parent does not name the child), so record both directions
                let own = s(n, "nodeId");
                let theirs = s(n, "attachedPartNodeID");
                links[i].push((own.clone(), j, theirs.clone()));
                if !links[j].iter().any(|(_, back, _)| *back == i) {
                    links[j].push((theirs, i, own));
                }
            }
        }
    }

    // BFS from the first part to orient the tree
    let mut parent: Vec<Option<(usize, String, String)>> = vec![None; raw.len()];
    let mut seen = vec![false; raw.len()];
    let mut q = VecDeque::new();
    seen[0] = true;
    q.push_back(0usize);
    while let Some(i) = q.pop_front() {
        for (own_node, j, other_node) in &links[i] {
            if !seen[*j] {
                seen[*j] = true;
                // the child's own node is the node on j that points back at i, if listed
                let child_node = links[*j]
                    .iter()
                    .find(|(_, back, _)| *back == i)
                    .map(|(n, _, _)| n.clone())
                    .unwrap_or_else(|| other_node.clone());
                parent[*j] = Some((i, child_node, own_node.clone()));
                q.push_back(*j);
            }
        }
    }

    let mut parts = Vec::with_capacity(raw.len());
    for (i, p) in raw.iter().enumerate() {
        let ps = &p["partState"];
        let lp = &ps["localPosition"];
        let lr = &ps["localRotation"];
        let resources = ps["resources"]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, r)| StoredResource {
                        resource: r["name"].as_str().unwrap_or(k).to_string(),
                        stored_units: f(r, "storedUnits"),
                        capacity_units: f(r, "capacityUnits"),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (par, own_node, parent_node) = match &parent[i] {
            Some((pi, own, pn)) => (Some(*pi), Some(own.clone()), Some(pn.clone())),
            None => (None, None, None),
        };
        parts.push(CraftPart {
            shape: part_shape(p).filter(|sh| sh.valid_for(&s(p, "partName"))),
            fairing: part_fairing(p).filter(|f| f.valid_for(&s(p, "partName"))),
            shroud_shields: part_shroud_shields(p),
            control: part_control(p),
            chute: None,
            symmetry: 0,
            actions: Vec::new(),
            flight: ps["isMirrored"].as_bool().unwrap_or(false).then(|| {
                ose_data::flight_geometry::PartFlight {
                    part_id: s(p, "partName"),
                    mirrored: true,
                    ..Default::default()
                }
            }),
            colors: part_colors(p),
            guid: guids[i].clone(),
            part_id: s(p, "partName"),
            parent: par,
            own_node,
            parent_node,
            local_position: DVec3::new(f(lp, "x"), f(lp, "y"), f(lp, "z")),
            local_rotation: Quat {
                x: f(lr, "x"),
                y: f(lr, "y"),
                z: f(lr, "z"),
                w: f(lr, "w"),
            },
            stage_index: ps["StageIndex"].as_i64().unwrap_or(-1) as i32,
            fuel_crossfeed: ps["FuelCrossfeed"].as_bool().unwrap_or(true),
            resources,
            // a fuel line or strut: its first anchor names the far anchor (the flow graph and the joint
            // solver tell the two kinds apart by the part's modules)
            fuel_line_target: if compound_first_anchor(p) {
                compound_other_end(p).and_then(|g| index.get(g.as_str()).copied())
            } else {
                None
            },
        });
    }
    // parts not reached from the root become roots of their own; report rather than hide
    let unreached: Vec<&str> = seen
        .iter()
        .enumerate()
        .filter(|(_, s)| !**s)
        .map(|(i, _)| guids[i].as_str())
        .collect();
    anyhow::ensure!(
        unreached.is_empty(),
        "{} parts not attached to the root: {unreached:?}",
        unreached.len()
    );

    let mut stages: Vec<(i64, Vec<usize>)> = Vec::new();
    for st in asm["stagingState"]["availableStages"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let id = st["StageID"].as_i64().unwrap_or(0);
        let members = st["PartIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| index.get(guid(g).as_str()).copied())
            .collect();
        stages.push((id, members));
    }
    stages.sort_by_key(|(id, _)| *id);
    // the craft's paint is the one most parts wear; parts keep theirs only where it differs
    let mut counts: Vec<(ose_data::craft::Paint, usize)> = Vec::new();
    for c in parts.iter().filter_map(|p| p.colors) {
        match counts.iter_mut().find(|x| x.0 == c) {
            Some(x) => x.1 += 1,
            None => counts.push((c, 1)),
        }
    }
    let colors = counts.iter().max_by_key(|x| x.1).map(|x| x.0);
    for p in &mut parts {
        if p.colors == colors {
            p.colors = None;
        }
    }
    Ok(Craft {
        colors,
        loose: Vec::new(),
        name,
        description,
        parts,
        stages: stages.into_iter().map(|(_, m)| m).collect(),
    })
}

/// Reapply curated measurements only to the exact stock assembly they were captured from.
pub fn apply_stock_flight_geometry(craft: &mut Craft, source: &[u8]) -> anyhow::Result<()> {
    let values: Value = serde_json::from_str(include_str!(
        "../../../assets/own/stock-flight-geometry.json"
    ))?;
    let Some(entry) = values.get(&craft.name) else {
        return Ok(());
    };
    let hash = source.iter().fold(0xcbf29ce484222325_u64, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x100000001b3)
    });
    anyhow::ensure!(
        entry["source_fnv1a64"].as_str() == Some(&format!("{hash:016x}")),
        "stock flight geometry requires a fresh capture for {}",
        craft.name
    );
    for row in entry["parts"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("flight geometry parts"))?
    {
        let part = craft
            .parts
            .iter_mut()
            .find(|p| {
                p.guid == row["guid"].as_str().unwrap_or("")
                    && p.part_id == row["part_id"].as_str().unwrap_or("")
            })
            .ok_or_else(|| anyhow::anyhow!("captured part does not match stock craft"))?;
        let flight: ose_data::flight_geometry::PartFlight =
            serde_json::from_value(row["flight"].clone())?;
        anyhow::ensure!(flight.valid(), "invalid captured part geometry");
        part.flight = Some(flight);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wheel_motor_and_brake_settings_come_from_the_craft_file() {
        let wheel = |motor: Value, brakes: Value| {
            json!({"PartModulesState": [
                {"Name": "PartComponentModule_WheelMotor", "ModuleData": [
                    {"Name": "Data_WheelMotor", "DataObject": motor}]},
                {"Name": "PartComponentModule_WheelBrakes", "ModuleData": [
                    {"Name": "Data_WheelBrakes", "DataObject": brakes}]},
            ]})
        };
        let stock = wheel(
            json!({"motorEnabled": {"storedValue": true}, "motorInverted": {"storedValue": false},
                   "driveLimiter": {"storedValue": 100.0}, "tractionControlScale": {"storedValue": 1.0},
                   "autoTorque": {"storedValue": true}}),
            json!({"BrakeTweakable": {"storedValue": 100.0}}),
        );
        assert_eq!(
            part_control(&stock),
            None,
            "the stock rover's settings change nothing"
        );
        let tuned = wheel(
            json!({"motorEnabled": {"storedValue": true}, "motorInverted": {"storedValue": true},
                   "driveLimiter": {"storedValue": 40.0}, "tractionControlScale": {"storedValue": 2.5},
                   "autoTorque": {"storedValue": false}}),
            json!({"BrakeTweakable": {"storedValue": 150.0}}),
        );
        let c = part_control(&tuned).expect("tuned wheel");
        assert!(c.wheel_motor && c.wheel_motor_invert && !c.wheel_auto_torque);
        assert_eq!(c.wheel_drive_limiter, 0.4);
        assert_eq!(c.wheel_traction, Some(2.5));
        assert_eq!(c.wheel_brake, 1.5);
        assert!(c.valid());
        let off = wheel(json!({"motorEnabled": {"storedValue": false}}), json!({}));
        assert!(!part_control(&off).expect("motor off").wheel_motor);
    }

    #[test]
    fn stock_measurements_require_the_original_assembly_bytes() {
        let mut craft = Craft {
            name: "Jumping Flea".into(),
            ..Default::default()
        };
        assert!(apply_stock_flight_geometry(&mut craft, b"modified stock assembly").is_err());
        craft.name = "Custom craft".into();
        assert!(apply_stock_flight_geometry(&mut craft, b"custom").is_ok());
    }

    #[test]
    fn two_part_craft_builds_a_tree_with_resources_and_stages() {
        let v = json!({
            "Metadata": {"VehicleName": "Tiny", "Description": "d"},
            "Assemblies": [{"Assembly": {
                "parts": [
                    {"partName": "pod", "PartGuid": {"Guid": "a"}, "partState": {
                        "attachNodeStates": [{"nodeId": "bottom", "AttachedPartGuid": {"Guid": "b"}, "attachedPartNodeID": "top"}],
                        "resources": {"ElectricCharge": {"name": "ElectricCharge", "storedUnits": 150.0, "capacityUnits": 150.0}},
                        "localPosition": {"x": 0, "y": 1, "z": 0}, "localRotation": {"x": 0, "y": 0, "z": 0, "w": 1},
                        "StageIndex": -1, "FuelCrossfeed": true}},
                    {"partName": "engine", "PartGuid": {"Guid": "b"}, "partState": {
                        "attachNodeStates": [{"nodeId": "top", "AttachedPartGuid": {"Guid": "a"}, "attachedPartNodeID": "bottom"}],
                        "resources": null,
                        "localPosition": {"x": 0, "y": 0, "z": 0}, "localRotation": {"x": 0, "y": 0, "z": 0, "w": 1},
                        "StageIndex": 0, "FuelCrossfeed": true}}
                ],
                "stagingState": {"availableStages": [{"PartIds": [{"Guid": "b"}], "StageID": 0}]}
            }}]
        });
        let c = craft_from_value(&v).unwrap();
        assert_eq!(c.name, "Tiny");
        assert_eq!(c.parts.len(), 2);
        assert!(c.is_tree());
        assert_eq!(c.parts[1].parent, Some(0));
        assert_eq!(c.parts[1].own_node.as_deref(), Some("top"));
        assert_eq!(c.parts[1].parent_node.as_deref(), Some("bottom"));
        assert_eq!(c.parts[0].resources[0].stored_units, 150.0);
        assert_eq!(c.stages, vec![vec![1]]);
    }

    #[test]
    fn a_compound_parts_first_anchor_points_at_its_far_anchor() {
        let at = |id: &str, to: &str, node: &str, other: &str| json!({"nodeId": node, "AttachedPartGuid": {"Guid": to}, "attachedPartNodeID": other, "_": id});
        let compound = |to: &str, first: bool| {
            json!([{"ModuleData": [{"Name": "Data_CompoundPart",
                "DataObject": {"OtherEndAnchor": {"Guid": to, "DebugName": "x"}, "IsFirstAnchor": first}}]}])
        };
        let part = |name: &str,
                    g: &str,
                    nodes: Vec<serde_json::Value>,
                    modules: serde_json::Value| {
            json!({"partName": name, "PartGuid": {"Guid": g}, "partState": {
                "attachNodeStates": nodes, "resources": null,
                "localPosition": {"x": 0, "y": 0, "z": 0}, "localRotation": {"x": 0, "y": 0, "z": 0, "w": 1},
                "StageIndex": -1, "FuelCrossfeed": true, "PartModulesState": modules}})
        };
        let v = json!({
            "Metadata": {"VehicleName": "Lined"},
            "Assemblies": [{"Assembly": {"parts": [
                part("tank", "a", vec![at("a", "b", "bottom", "top"), at("a", "c", "srfAttach", "srfAttach"),
                    at("a", "d", "srfAttach2", "srfAttach")], json!(null)),
                part("tank", "b", vec![at("b", "a", "top", "bottom"), at("b", "e", "srfAttach", "srfAttach"),
                    at("b", "f", "srfAttach2", "srfAttach")], json!(null)),
                // KSP2 saves each fuel line and strut as two parts, one anchor on each end
                part("fuelline_0v_external", "c", vec![at("c", "a", "srfAttach", "srfAttach")], compound("e", true)),
                part("strut_1v_extensible", "d", vec![at("d", "a", "srfAttach", "srfAttach2")], compound("f", true)),
                part("fuelline_0v_external", "e", vec![at("e", "b", "srfAttach", "srfAttach")], compound("c", false)),
                part("strut_1v_extensible", "f", vec![at("f", "b", "srfAttach", "srfAttach2")], compound("d", false)),
            ]}}]
        });
        let c = craft_from_value(&v).unwrap();
        assert!(c.is_tree());
        assert_eq!(c.parts[2].parent, Some(0));
        assert_eq!(c.parts[2].fuel_line_target, Some(4));
        assert_eq!(c.parts[3].fuel_line_target, Some(5));
        // the far anchors name nothing, so the line feeds one way
        assert_eq!(c.parts[4].fuel_line_target, None);
        assert_eq!(c.parts[5].fuel_line_target, None);
        assert_eq!(c.compound_ends(2), Some((0, 1)));
        assert_eq!(c.compound_ends(3), Some((0, 1)));
    }
}
