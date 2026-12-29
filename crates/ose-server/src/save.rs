//! Universe save file: universal time, warp, and every vessel's orbit, owner and scheduled burn.
//!
//! Written as JSON periodically and on shutdown; loaded at startup when present. Bodies are not saved (they
//! come from the embedded catalog), only what players changed.

use ose_data::Tick;
use ose_math::Elements;
use ose_sim::vessels::ScheduledBurn;
use ose_sim::Universe;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const SAVE_VERSION: u32 = 2;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedVessel {
    pub id: u64,
    pub name: String,
    pub owner: Option<u64>,
    #[serde(default)]
    pub debris: bool,
    pub body: String,
    pub elements: Elements,
    pub burn: Option<SavedBurn>,
    /// The burns chained after it (maneuver nodes), in time order.
    #[serde(default)]
    pub later_burns: Vec<SavedBurn>,
    #[serde(default)]
    pub flight: Option<ose_sim::flight::Powered>,
    /// Flight state kept while on rails (stage, propellant), restored as dormant.
    #[serde(default)]
    pub dormant: Option<ose_sim::flight::Powered>,
    /// Science reports the vessel carries.
    #[serde(default)]
    pub science: Vec<ose_data::science::ResearchReport>,
    /// Experiments still running.
    #[serde(default)]
    pub experiments: Vec<ose_sim::science::Run>,
    #[serde(default)]
    pub transmission: Option<ose_sim::science::Transmission>,
    #[serde(default)]
    pub pending_transmitted: Vec<ose_data::science::ResearchReport>,
    /// The vessel's parts as they are (lost parts left out, tanks as they were), its crew and docked joints,
    /// so a restored vessel gets its structure back.
    #[serde(default)]
    pub craft: Option<ose_data::craft::Craft>,
    /// The parts as launched with which are still on and what each is doing (crew and docked joints count
    /// in its indices). Older saves have only `craft`.
    #[serde(default)]
    pub parts: Option<ose_sim::docking::SavedParts>,
    #[serde(default)]
    pub crew: Vec<(usize, String)>,
    /// Mission facts that must survive a reload between ascent and touchdown.
    #[serde(default)]
    pub flight_log: Option<ose_sim::missions::FlightLog>,
    #[serde(default)]
    pub docked: Vec<(usize, usize)>,
    /// A Kerbal on EVA (their name) or a planted flag (who planted it).
    #[serde(default)]
    pub eva: Option<String>,
    #[serde(default = "default_flag_carried")]
    pub eva_carrying_flag: bool,
    /// Supporting vessel registry id, original part index, and distance along its ladder.
    #[serde(default)]
    pub eva_ladder: Option<(u64, usize, f64)>,
    #[serde(default)]
    pub flag: Option<String>,
    /// The player's own time it is in (`SaveFile::timelines`).
    #[serde(default)]
    pub timeline: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedBurn {
    pub ut: f64,
    pub prograde_mps: f64,
    pub normal_mps: f64,
    pub radial_mps: f64,
}

fn default_flag_carried() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CampaignMember {
    pub player_id: u64,
    pub display_name: String,
    pub joined_tick: Tick,
    #[serde(default)]
    pub agency: Option<ose_net::Agency>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Campaign {
    /// The campaign's id in the session list (the first campaign of a server is "shared").
    #[serde(default = "shared_id")]
    pub id: String,
    pub name: String,
    pub started_tick: Tick,
    pub members: Vec<CampaignMember>,
    #[serde(default)]
    pub owner: Option<u64>,
    /// Persistent game invitation; independent of account credentials.
    #[serde(default)]
    pub share_code: Option<String>,
    #[serde(default = "default_mode")]
    pub mode: ose_net::SessionMode,
    #[serde(default)]
    pub difficulty: Vec<ose_net::DifficultyOption>,
    #[serde(default)]
    pub last_played_unix: u64,
    /// The agency's science, tech unlocks and missions.
    #[serde(default)]
    pub science: crate::science::ScienceProgress,
    /// The astronauts the campaign has hired, in order, with when they joined (universal time, s).
    #[serde(default)]
    pub roster: Vec<(String, f64)>,
    /// The campaign's quicksave (F5).
    #[serde(default)]
    pub quicksave: Option<Box<SaveFile>>,
    /// Delivery routes: depots and proving flights (`routes.rs`).
    #[serde(default)]
    pub routes: ose_routes::Routes,
    /// Colonies: sites whose landed vessels are their stock and residents (`colonies.rs`).
    #[serde(default)]
    pub colonies: ose_colonies::Colonies,
}

fn shared_id() -> String {
    crate::SHARED_SESSION_ID.into()
}

fn default_mode() -> ose_net::SessionMode {
    ose_net::SessionMode::Exploration
}

impl Default for Campaign {
    fn default() -> Self {
        Campaign {
            id: shared_id(),
            name: "Shared campaign".into(),
            started_tick: Tick(0),
            members: Vec::new(),
            owner: None,
            share_code: None,
            mode: default_mode(),
            difficulty: Vec::new(),
            last_played_unix: 0,
            science: Default::default(),
            roster: Vec::new(),
            quicksave: None,
            routes: Default::default(),
            colonies: Default::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedCraft {
    pub id: u64,
    pub owner: u64,
    pub craft: ose_data::craft::Craft,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SaveFile {
    pub version: u32,
    pub tick: Tick,
    pub warp: u32,
    pub vessels: Vec<SavedVessel>,
    #[serde(default)]
    pub campaign: Campaign,
    #[serde(default)]
    pub crafts: Vec<SavedCraft>,
    /// The campaigns not being played, each as its own save.
    #[serde(default)]
    pub shelf: Vec<ShelvedCampaign>,
    /// Players' own times, once they have warped apart (`timelines.rs`): `tick` and `warp` are the time shown
    /// when saved.
    #[serde(default)]
    pub timelines: Option<ose_sim::timelines::SavedTimelines>,
    /// A destroyed craft may still satisfy the current mission's return branch.
    #[serde(default)]
    pub last_destroyed: ose_sim::missions::LastDestroyed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShelvedCampaign {
    pub id: String,
    pub save: SaveFile,
}

/// Vessel registry entry as the server keeps it: entity, vessel id, owner.
pub type VesselEntry = (bevy_ecs::entity::Entity, u64, Option<u64>);

pub fn capture(
    u: &Universe,
    vessels: &[VesselEntry],
    campaign: &Campaign,
    crafts: &[SavedCraft],
) -> SaveFile {
    let saved = vessels
        .iter()
        .filter_map(|&(e, id, owner)| {
            let (v, body, orbit) = u.vessel(e)?;
            Some(SavedVessel {
                id,
                name: v.name.clone(),
                owner,
                debris: u.world.get::<ose_sim::vessels::Debris>(e).is_some(),
                body: u.body_id(body)?.to_string(),
                elements: orbit.elements,
                flight: u.powered(e).cloned(),
                dormant: u.dormant(e).cloned(),
                science: u.science_carried(e),
                experiments: u.running_experiments(e),
                transmission: u.world.get::<ose_sim::science::Transmission>(e).cloned(),
                pending_transmitted: u
                    .world
                    .get_resource::<ose_sim::science::Transmitted>()
                    .map(|t| {
                        t.0.iter()
                            .filter(|(v, _)| *v == e)
                            .map(|(_, r)| r.clone())
                            .collect()
                    })
                    .unwrap_or_default(),
                craft: u.current_craft(e),
                parts: u.saved_parts(e),
                crew: u.crew(e),
                flight_log: u.flight_log(e).cloned(),
                docked: u.docked_links(e),
                eva: u.eva_kerbal(e).map(|k| k.name.clone()),
                eva_carrying_flag: u.eva_kerbal(e).is_none_or(|k| k.carrying_flag),
                eva_ladder: u.saved_ladder(e).and_then(|(target, part, along)| {
                    let id = vessels.iter().find(|v| v.0 == target)?.1;
                    Some((id, part, along))
                }),
                flag: u.flag_planter(e),
                timeline: if u.timelines_enabled() {
                    u.timeline_of(e)
                } else {
                    0
                },
                later_burns: u
                    .scheduled_burns(e)
                    .iter()
                    .skip(1)
                    .map(|b| SavedBurn {
                        ut: b.ut,
                        prograde_mps: b.prograde_mps,
                        normal_mps: b.normal_mps,
                        radial_mps: b.radial_mps,
                    })
                    .collect(),
                burn: u.scheduled_burn(e).map(|b| SavedBurn {
                    ut: b.ut,
                    prograde_mps: b.prograde_mps,
                    normal_mps: b.normal_mps,
                    radial_mps: b.radial_mps,
                }),
            })
        })
        .collect();
    SaveFile {
        version: SAVE_VERSION,
        tick: u.tick(),
        warp: u.warp(),
        vessels: saved,
        campaign: campaign.clone(),
        crafts: crafts.to_vec(),
        shelf: Vec::new(),
        timelines: u.saved_timelines(),
        last_destroyed: u.last_destroyed(),
    }
}

fn migrate_stock_geometry(craft: &mut ose_data::craft::Craft) {
    static STOCK: std::sync::LazyLock<Vec<ose_data::craft::Craft>> =
        std::sync::LazyLock::new(|| {
            serde_json::from_str(include_str!("../../../assets/own/stock-craft.json"))
                .expect("stock craft")
        });
    for part in &mut craft.parts {
        if part.flight.is_none() {
            if let Some(template) = STOCK
                .iter()
                .flat_map(|c| &c.parts)
                .find(|p| p.guid == part.guid && p.part_id == part.part_id)
            {
                part.flight = template.flight.clone();
            }
        }
    }
}

/// Restore a save into a fresh universe (bodies already spawned). Returns the vessel registry.
pub fn restore(
    u: &mut Universe,
    save: &SaveFile,
    parts: &[ose_data::PartDef],
    resources: &[ose_data::ResourceDef],
) -> Vec<VesselEntry> {
    u.set_tick(save.tick);
    u.set_science_credited(
        save.campaign
            .science
            .submitted
            .iter()
            .map(|r| r.report.clone()),
    );
    u.set_warp(save.warp);
    u.world.insert_resource(save.last_destroyed.clone());
    let mut registry = Vec::new();
    for v in &save.vessels {
        let debris = v.debris
            || v.parts.as_ref().is_some_and(|p| p.debris)
            || (v.craft.is_none() && v.name.ends_with(" debris"));
        let Some(body) = u.body_entity(&v.body) else {
            tracing::warn!(vessel = v.id, body = %v.body, "saved vessel's body is unknown; dropped");
            continue;
        };
        let e = u.spawn_vessel_with_elements(&v.name, body, v.elements);
        if debris {
            u.world.entity_mut(e).insert(ose_sim::vessels::Debris);
        }
        if let Some(log) = &v.flight_log {
            u.world.entity_mut(e).insert(log.clone());
        }
        if let Some(f) = &v.flight {
            u.set_powered(e, f.clone());
        } else if let Some(d) = &v.dormant {
            u.set_dormant(e, d.clone());
        }
        if !v.science.is_empty() {
            u.set_science_carried(e, v.science.clone());
        }
        if !v.experiments.is_empty() {
            u.set_running_experiments(e, v.experiments.clone());
        }
        if let Some(saved) = v.parts.as_ref().filter(|s| !s.craft.parts.is_empty()) {
            u.set_crew(e, v.crew.clone());
            let mut saved = saved.clone();
            migrate_stock_geometry(&mut saved.craft);
            u.restore_parts(e, &saved, parts, resources);
            u.set_docked(e, v.docked.clone());
        } else if let Some(craft) = v.craft.as_ref().filter(|c| !c.parts.is_empty()) {
            let mut craft = craft.clone();
            migrate_stock_geometry(&mut craft);
            u.set_craft(e, craft.clone());
            u.set_crew(e, v.crew.clone());
            u.set_structure(
                e,
                ose_sim::structure::Structure::build(&craft, parts, resources),
            );
            u.set_docked(e, v.docked.clone());
        }
        if let Some(name) = &v.eva {
            u.restore_eva_kerbal(e, name);
            if let Some(mut k) = u.world.get_mut::<ose_sim::crew::EvaKerbal>(e) {
                k.carrying_flag = v.eva_carrying_flag;
            }
        }
        if let Some(t) = &v.transmission {
            u.world.entity_mut(e).insert(t.clone());
        }
        if !v.pending_transmitted.is_empty() {
            u.world
                .get_resource_or_insert_with(ose_sim::science::Transmitted::default)
                .0
                .extend(v.pending_transmitted.iter().cloned().map(|r| (e, r)));
        }
        if let Some(by) = &v.flag {
            u.restore_flag(e, by);
        }
        let burns: Vec<ScheduledBurn> = v
            .burn
            .iter()
            .chain(v.later_burns.iter())
            .map(|b| ScheduledBurn {
                ut: b.ut,
                prograde_mps: b.prograde_mps,
                normal_mps: b.normal_mps,
                radial_mps: b.radial_mps,
            })
            .collect();
        if !burns.is_empty() {
            u.schedule_burns(e, burns);
        }
        if save.timelines.is_some() {
            u.set_timeline(e, v.timeline);
        }
        registry.push((e, v.id, v.owner));
    }
    if let Some(t) = &save.timelines {
        u.restore_timelines(t);
    }
    for v in &save.vessels {
        if let Some((target, part, along)) = v.eva_ladder {
            let kerbal = registry.iter().find(|r| r.1 == v.id).map(|r| r.0);
            let parent = registry.iter().find(|r| r.1 == target).map(|r| r.0);
            if let (Some(kerbal), Some(parent)) = (kerbal, parent) {
                u.restore_ladder(kerbal, parent, part, along);
            }
        }
    }
    registry
}

pub fn write(path: &Path, save: &SaveFile) -> anyhow::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(save)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn read(path: &Path, defs: &[ose_data::PartDef]) -> anyhow::Result<Option<SaveFile>> {
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path)?;
    let mut save: SaveFile = serde_json::from_str(&text)?;
    anyhow::ensure!(
        (1..=SAVE_VERSION).contains(&save.version),
        "save version {} not supported (server writes {SAVE_VERSION})",
        save.version
    );
    migrate(&mut save, defs);
    Ok(Some(save))
}

/// Bring an older save up to `SAVE_VERSION`.
///
/// Version 2: a decoupler's, separator's or docking port's own crossfeed flag decides whether fuel crosses it
/// (the original's crossfeed toggle). Before, the definition always blocked it and the VAB saved every part
/// with crossfeed on, so those parts are switched off as they behaved.
pub fn migrate(save: &mut SaveFile, defs: &[ose_data::PartDef]) {
    if save.version < 2 {
        let off = |c: &mut ose_data::craft::Craft| {
            for p in &mut c.parts {
                if defs
                    .iter()
                    .any(|d| d.id == p.part_id && d.crossfeed_toggle() && !d.fuel_cross_feed)
                {
                    p.fuel_crossfeed = false;
                }
            }
        };
        for c in &mut save.crafts {
            off(&mut c.craft);
        }
        for v in &mut save.vessels {
            if let Some(c) = v.craft.as_mut() {
                off(c);
            }
        }
    }
    save.version = SAVE_VERSION;
    for shelved in &mut save.shelf {
        migrate(&mut shelved.save, defs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ServiceFixture {
        u: Universe,
        vessel: bevy_ecs::entity::Entity,
        bodies: Vec<ose_data::CelestialBody>,
        defs: Vec<ose_data::PartDef>,
        resources: Vec<ose_data::ResourceDef>,
    }
    impl ServiceFixture {
        fn new() -> Self {
            let bodies: Vec<ose_data::CelestialBody> =
                serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json"))
                    .unwrap();
            let defs: Vec<ose_data::PartDef> =
                serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json"))
                    .unwrap();
            let resources: Vec<ose_data::ResourceDef> =
                serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
            let stock: Vec<ose_data::craft::Craft> =
                serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
            let mut craft = stock.into_iter().find(|c| c.name == "Kerbal K1").unwrap();
            craft.parts.truncate(1);
            craft.stages = vec![vec![]];
            craft.loose.clear();
            let mut antenna = craft.parts[0].clone();
            antenna.guid = "services-antenna".into();
            antenna.part_id = "antenna_0v_16".into();
            antenna.parent = Some(0);
            antenna.local_position = ose_math::DVec3::new(1., 0., 0.);
            antenna.resources.clear();
            let mut panel = antenna.clone();
            panel.guid = "services-panel".into();
            panel.part_id = "solararray_1v_shielded_1x6".into();
            panel.local_position.x = -1.;
            craft.parts.extend([antenna, panel]);
            let mut u = Universe::with_bodies(&bodies);
            let body = u.body_entity("Kerbin").unwrap();
            u.set_ground_station(ose_sim::commnet::GroundStation {
                body,
                lat_deg: 0.,
                lon_deg: 0.,
                altitude_m: 0.,
                range_m: ose_sim::commnet::KSC_RANGE_M,
            });
            let vessel = u.spawn_powered_on_surface(
                "Services save",
                body,
                ose_sim::flight::FlightSpec {
                    stages: vec![ose_sim::flight::StageSpec {
                        start_mass_t: 1.,
                        ..Default::default()
                    }],
                    drag_area_m2: 0.,
                    drag_cd: 0.,
                },
                0.,
                0.01,
            );
            u.set_craft(vessel, craft.clone());
            u.set_structure(
                vessel,
                ose_sim::structure::Structure::build(&craft, &defs, &resources),
            );
            u.set_controls(vessel, 0., ose_sim::flight::Attitude::Free);
            u.deploy_antennas(vessel, true);
            u.update_commnet();
            Self {
                u,
                vessel,
                bodies,
                defs,
                resources,
            }
        }
        fn restore(&self, saved: &SaveFile) -> (Universe, Vec<VesselEntry>) {
            let mut u = Universe::with_bodies(&self.bodies);
            let entries = restore(&mut u, saved, &self.defs, &self.resources);
            let body = u.body_entity("Kerbin").unwrap();
            u.set_ground_station(ose_sim::commnet::GroundStation {
                body,
                lat_deg: 0.,
                lon_deg: 0.,
                altitude_m: 0.,
                range_m: ose_sim::commnet::KSC_RANGE_M,
            });
            u.update_commnet();
            (u, entries)
        }
    }

    #[test]
    fn settled_debris_survives_reload_as_untracked_physical_support() {
        let mut f = ServiceFixture::new();
        let e = f.vessel;
        f.u.world.entity_mut(e).insert(ose_sim::vessels::Debris);
        assert!(f.u.is_surface_debris(e));
        let saved = capture(&f.u, &[(e, 42, None)], &Campaign::default(), &[]);
        let saved: SaveFile =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        let (u, entries) = f.restore(&saved);
        assert_eq!(entries.len(), 1);
        let e = entries[0].0;
        assert!(u.structure(e).is_some());
        assert!(u.is_surface_debris(e));
    }

    #[test]
    fn mission_flight_history_survives_save_restore() {
        let mut f = ServiceFixture::new();
        let history = ose_sim::missions::FlightLog {
            max_ground_altitude_m: 100_001.,
            landed_on: vec!["Kerbin".into()],
            activated_parts: vec!["pod_1v_conical_crew".into()],
            events: vec![(
                f.u.tick().0,
                ose_data::missions::MissionEvent::LandedAfterFlight,
            )],
        };
        f.u.world.entity_mut(f.vessel).insert(history.clone());
        let destroyed = ose_sim::missions::LastDestroyed {
            max_ground_altitude_m: 15_000.,
            body: "Kerbin".into(),
        };
        f.u.world.insert_resource(destroyed.clone());
        let saved = capture(&f.u, &[(f.vessel, 42, Some(1))], &Campaign::default(), &[]);
        let saved: SaveFile =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        let (u, entries) = f.restore(&saved);
        assert_eq!(u.flight_log(entries[0].0), Some(&history));
        assert_eq!(u.last_destroyed(), destroyed);
        // Added fields are optional in existing version-2 saves.
        let mut legacy = serde_json::to_value(saved).unwrap();
        legacy.as_object_mut().unwrap().remove("last_destroyed");
        legacy["vessels"][0]
            .as_object_mut()
            .unwrap()
            .remove("flight_log");
        let legacy: SaveFile = serde_json::from_value(legacy).unwrap();
        let (u, entries) = f.restore(&legacy);
        assert_eq!(u.flight_log(entries[0].0), None);
        assert_eq!(u.last_destroyed(), Default::default());
    }

    #[test]
    fn services_save_retains_partial_transmission_and_completed_delivery() {
        let mut f = ServiceFixture::new();
        let e = f.vessel;
        let report = ose_data::science::ResearchReport {
            base_value: 0.0,
            experiment: "MeasuredPacket".into(),
            sample: false,
            location: "Kerbin_Landed".into(),
            value: 8.,
        };
        let mut sample = report.clone();
        sample.sample = true;
        f.u.set_science_carried(e, vec![report, sample]);
        f.u.start_transmission(e).unwrap();
        for _ in 0..50 {
            f.u.step();
        }
        f.u.world
            .get_mut::<ose_sim::structure::Structure>(e)
            .unwrap()
            .solar_angle_deg[2] = 73.25;
        let saved = capture(&f.u, &[(e, 42, Some(1))], &Campaign::default(), &[]);
        let saved: SaveFile =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        let (mut u, entries) = f.restore(&saved);
        let e = entries[0].0;
        assert_eq!(
            u.world.get::<ose_sim::science::Transmission>(e),
            f.u.world.get::<ose_sim::science::Transmission>(f.vessel)
        );
        assert_eq!(u.structure(e).unwrap().solar_angle_deg[2], 73.25);
        for _ in 0..50 {
            u.step();
        }
        // Save between the simulation completion and the server scoring/publication.
        let pending = capture(&u, &[(e, 42, Some(1))], &Campaign::default(), &[]);
        assert_eq!(pending.vessels[0].pending_transmitted.len(), 1);
        let (mut u, entries) = f.restore(&pending);
        assert_eq!(u.take_transmitted().len(), 1);
        assert!(u.take_transmitted().is_empty());
        assert_eq!(u.science_carried(entries[0].0).len(), 1);
        assert!(u.science_carried(entries[0].0)[0].sample);
    }

    #[test]
    fn services_save_retains_consumed_flag_and_native_placement_offset() {
        let mut f = ServiceFixture::new();
        let body = f.u.body_entity("Kerbin").unwrap();
        let eva = f.u.spawn_powered_on_surface(
            "Flag carrier",
            body,
            ose_sim::flight::FlightSpec {
                stages: vec![ose_sim::flight::StageSpec {
                    start_mass_t: 0.07,
                    ..Default::default()
                }],
                drag_area_m2: 0.,
                drag_cd: 0.,
            },
            0.,
            0.02,
        );
        f.u.restore_eva_kerbal(eva, "Flag carrier");
        {
            let mut p = f.u.world.get_mut::<ose_sim::flight::Powered>(eva).unwrap();
            p.r = p.r.normalized() * (p.r.length() + 0.55);
            p.ground_clearance_m = 0.55;
        }
        let flag = f.u.plant_flag(eva, "Saved flag").unwrap();
        let native: serde_json::Value =
            serde_json::from_str(include_str!("../../ose-sim/tests/data/services-live.json"))
                .unwrap();
        let expected = native["flag"]["placement_distance_m"].as_f64().unwrap();
        assert!((f.u.distance_between(eva, flag).unwrap() - expected).abs() < 0.0001);
        let saved = capture(
            &f.u,
            &[(eva, 71, Some(1)), (flag, 72, Some(1))],
            &Campaign::default(),
            &[],
        );
        let saved: SaveFile =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        let (mut u, entries) = f.restore(&saved);
        let eva = entries[0].0;
        let flag = entries[1].0;
        assert!(!u.eva_kerbal(eva).unwrap().carrying_flag);
        assert!(u.plant_flag(eva, "Duplicate").is_err());
        for _ in 0..50 {
            u.step();
        }
        assert!((u.distance_between(eva, flag).unwrap() - expected).abs() < 0.0001);
        u.take_flag(eva, flag).unwrap();
        assert!(u.eva_kerbal(eva).unwrap().carrying_flag);
        assert!(!u.is_flag(flag));
        assert!(u.plant_flag(eva, "Replanted").is_ok());
        // Legacy files omitted inventory and tracking: they remain readable with documented defaults.
        let mut legacy = serde_json::to_value(&saved).unwrap();
        legacy["vessels"][0]
            .as_object_mut()
            .unwrap()
            .remove("eva_carrying_flag");
        let legacy: SaveFile = serde_json::from_value(legacy).unwrap();
        assert!(legacy.vessels[0].eva_carrying_flag);
    }

    #[test]
    fn an_eva_handhold_survives_save_restore_with_new_entity_ids() {
        let bodies = serde_json::from_str::<Vec<ose_data::CelestialBody>>(include_str!(
            "../../../assets/own/kerbol-system.json"
        ))
        .unwrap();
        let defs = serde_json::from_str::<Vec<ose_data::PartDef>>(include_str!(
            "../../../assets/own/parts-catalog.json"
        ))
        .unwrap();
        let res = serde_json::from_str::<Vec<ose_data::ResourceDef>>(include_str!(
            "../../../assets/own/resources.json"
        ))
        .unwrap();
        let crafts = serde_json::from_str::<Vec<ose_data::craft::Craft>>(include_str!(
            "../../../assets/own/stock-craft.json"
        ))
        .unwrap();
        let craft = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut u = Universe::with_bodies(&bodies);
        let e = u.spawn_vessel_in_circular_orbit(
            "EVA pod",
            u.body_entity("Kerbin").unwrap(),
            100_000.0,
        );
        let (r, v) = u.vessel(e).unwrap().2.state_at(u.ut());
        let report = ose_data::staging::delta_v_by_stage(craft, &defs, &res);
        u.set_powered(
            e,
            ose_sim::flight::Powered::new(
                ose_sim::flight::FlightSpec::from_report(&report, &[], &[], 1.0),
                r,
                v,
                false,
            ),
        );
        u.set_craft(e, craft.clone());
        u.set_structure(e, ose_sim::structure::Structure::build(craft, &defs, &res));
        let jeb = u.go_eva(e, None).unwrap();
        // Put the Kerbal first so restoration must resolve a forward vessel reference.
        let saved = capture(
            &u,
            &[(jeb, 71, Some(1)), (e, 42, Some(1))],
            &Campaign::default(),
            &[],
        );
        let saved: SaveFile =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert_eq!(
            saved.vessels[0].eva_ladder.map(|(id, part, _)| (id, part)),
            Some((42, 0))
        );
        let mut restored = Universe::with_bodies(&bodies);
        let entries = restore(&mut restored, &saved, &defs, &res);
        let jeb = entries.iter().find(|v| v.1 == 71).unwrap().0;
        let pod = entries.iter().find(|v| v.1 == 42).unwrap().0;
        assert_eq!(restored.on_ladder(jeb).unwrap().0, pod);
        for _ in 0..100 {
            restored.step();
        }
        assert!(restored.on_ladder(jeb).is_some());
        restored.board(jeb, pod).unwrap();
    }

    #[test]
    fn version_1_saves_get_decoupler_crossfeed_off_as_it_behaved() {
        let defs: Vec<ose_data::PartDef> =
            serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
        let mut stock: Vec<ose_data::craft::Craft> =
            serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
        let k = stock
            .iter()
            .position(|c| c.parts.iter().any(|p| p.part_id.starts_with("decoupler")))
            .unwrap();
        let mut craft = stock.remove(k);
        let dec = craft
            .parts
            .iter()
            .position(|p| p.part_id.starts_with("decoupler"));
        let Some(dec) = dec else { unreachable!() };
        // the VAB used to save every part with crossfeed on
        for p in &mut craft.parts {
            p.fuel_crossfeed = true;
        }
        let mut save = SaveFile {
            version: 1,
            crafts: vec![SavedCraft {
                id: 1,
                owner: 1,
                craft: craft.clone(),
            }],
            tick: Default::default(),
            warp: 0,
            vessels: Vec::new(),
            campaign: Campaign::default(),
            shelf: Vec::new(),
            timelines: None,
            last_destroyed: Default::default(),
        };
        save.shelf.push(ShelvedCampaign {
            id: "old".into(),
            save: save.clone(),
        });
        migrate(&mut save, &defs);
        assert_eq!(save.version, SAVE_VERSION);
        assert!(!save.crafts[0].craft.parts[dec].fuel_crossfeed);
        assert!(!save.shelf[0].save.crafts[0].craft.parts[dec].fuel_crossfeed);
        assert_eq!(save.shelf[0].save.version, SAVE_VERSION);
        // tanks keep theirs
        let tank = craft
            .parts
            .iter()
            .position(|p| p.part_id.starts_with("fueltank"))
            .unwrap();
        assert!(save.crafts[0].craft.parts[tank].fuel_crossfeed);
        // a version 2 save is left as the player set it
        save.crafts[0].craft.parts[dec].fuel_crossfeed = true;
        migrate(&mut save, &defs);
        assert!(save.crafts[0].craft.parts[dec].fuel_crossfeed);
    }

    #[test]
    fn legacy_stock_geometry_and_occupied_mass_are_restored_together() {
        let bodies: Vec<ose_data::CelestialBody> =
            serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
        let crafts: Vec<ose_data::craft::Craft> =
            serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
        let defs: Vec<ose_data::PartDef> =
            serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
        let res: Vec<ose_data::ResourceDef> =
            serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
        let craft = crafts.iter().find(|c| c.name == "Jumping Flea").unwrap();
        let mut u = Universe::with_bodies(&bodies);
        let body = u.body_entity("Kerbin").unwrap();
        let report = ose_data::staging::delta_v_by_stage(craft, &defs, &res);
        let e = u.spawn_vessel_in_circular_orbit("legacy", body, 100000.);
        let (r, v) = u.vessel(e).unwrap().2.state_at(u.ut());
        u.set_powered(
            e,
            ose_sim::flight::Powered::new(
                ose_sim::flight::FlightSpec::from_report(&report, &[], &[], 1.),
                r,
                v,
                false,
            ),
        );
        u.set_craft(e, craft.clone());
        u.set_structure(e, ose_sim::structure::Structure::build(craft, &defs, &res));
        let expected = u.powered(e).unwrap().mass_t;
        let mut save = capture(&u, &[(e, 7, None)], &Campaign::default(), &[]);
        if let Some(parts) = &mut save.vessels[0].parts {
            for p in &mut parts.craft.parts {
                p.flight = None;
            }
        }
        if let Some(c) = &mut save.vessels[0].craft {
            for p in &mut c.parts {
                p.flight = None;
            }
        }
        let save: SaveFile = serde_json::from_str(&serde_json::to_string(&save).unwrap()).unwrap();
        let mut restored = Universe::with_bodies(&bodies);
        let registry = restore(&mut restored, &save, &defs, &res);
        let e = registry[0].0;
        assert!((restored.powered(e).unwrap().mass_t - expected).abs() < 1e-12);
        assert!((restored.structure(e).unwrap().mass_properties().mass_t - expected).abs() < 1e-12);
        assert_eq!(restored.crew(e).len(), 1);
        assert!(restored
            .current_craft(e)
            .unwrap()
            .parts
            .iter()
            .all(|p| p.flight.is_some()));
    }

    #[test]
    fn a_save_keeps_what_the_parts_are_doing_and_which_are_gone() {
        let bodies: Vec<ose_data::CelestialBody> =
            serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
        let crafts: Vec<ose_data::craft::Craft> =
            serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
        let defs: Vec<ose_data::PartDef> =
            serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
        let res: Vec<ose_data::ResourceDef> =
            serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
        let k1 = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let spec = |c: &ose_data::craft::Craft| {
            let r = ose_data::staging::delta_v_by_stage(c, &defs, &res);
            ose_sim::flight::FlightSpec::from_report(&r, &[], &[], 1.5)
        };
        let mut u = Universe::with_bodies(&bodies);
        let kerbin = u.body_entity("Kerbin").unwrap();
        let v = u.spawn_vessel_in_circular_orbit("K1", kerbin, 100_000.0);
        let (r, vel) = u.vessel(v).unwrap().2.state_at(u.ut());
        let mut p = ose_sim::flight::Powered::new(spec(k1), r, vel, false);
        p.throttle = 0.001;
        p.facing = r.normalized();
        u.set_powered(v, p);
        u.set_craft(v, k1.clone());
        u.set_structure(v, ose_sim::structure::Structure::build(k1, &defs, &res));
        u.step();
        u.stage(v);
        u.stage(v);
        let mut list = vec![(v, 1, None)];
        for (_, d) in u.take_broken_off() {
            list.push((d, list.len() as u64 + 1, None));
        }
        let before = u.saved_parts(v).unwrap();
        let lost = before.present.iter().filter(|x| !**x).count();
        assert!(lost > 0, "the boosters are gone");
        let file = capture(&u, &list, &Campaign::default(), &[]);
        let file: SaveFile = serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        let mut nu = Universe::with_bodies(&bodies);
        let reg = restore(&mut nu, &file, &defs, &res);
        let e = reg.iter().find(|x| x.1 == 1).unwrap().0;
        let after = nu.saved_parts(e).unwrap();
        assert_eq!(after.present, before.present);
        assert_eq!(after.deployed, before.deployed);
        assert_eq!(
            nu.current_craft(e).unwrap().parts.len(),
            u.current_craft(v).unwrap().parts.len()
        );
        assert_eq!(
            nu.powered(e).map(|p| p.stage),
            u.powered(v).map(|p| p.stage),
            "same stage"
        );
        let debris = reg.iter().find(|x| x.1 == 2).unwrap().0;
        assert!(
            nu.saved_parts(debris).unwrap().debris,
            "debris stays debris"
        );
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;

    #[test]
    fn ownership_survives_saves_and_legacy_campaigns_remain_unowned() {
        let campaign = Campaign {
            owner: Some(42),
            ..Default::default()
        };
        let json = serde_json::to_value(&campaign).unwrap();
        assert_eq!(
            serde_json::from_value::<Campaign>(json.clone())
                .unwrap()
                .owner,
            Some(42)
        );
        let mut legacy = json;
        legacy.as_object_mut().unwrap().remove("owner");
        assert_eq!(
            serde_json::from_value::<Campaign>(legacy).unwrap().owner,
            None
        );
    }
}

#[cfg(test)]
mod control_settings_tests {
    use super::*;
    #[test]
    fn part_settings_and_control_point_survive_json_save_restore() {
        use ose_data::flight_geometry::PartControl;
        let bodies: Vec<ose_data::CelestialBody> =
            serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
        let crafts: Vec<ose_data::craft::Craft> =
            serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
        let defs: Vec<ose_data::PartDef> =
            serde_json::from_str(include_str!("../../../assets/own/parts-catalog.json")).unwrap();
        let res: Vec<ose_data::ResourceDef> =
            serde_json::from_str(include_str!("../../../assets/own/resources.json")).unwrap();
        let craft = crafts.iter().find(|c| c.name == "Kerbal K1").unwrap();
        let mut u = Universe::with_bodies(&bodies);
        let e = u.spawn_vessel_in_circular_orbit(
            "configured K1",
            u.body_entity("Kerbin").unwrap(),
            100_000.,
        );
        let (r, v) = u.vessel(e).unwrap().2.state_at(u.ut());
        let report = ose_data::staging::delta_v_by_stage(craft, &defs, &res);
        u.set_powered(
            e,
            ose_sim::flight::Powered::new(
                ose_sim::flight::FlightSpec::from_report(&report, &[], &[], 1.),
                r,
                v,
                false,
            ),
        );
        u.set_craft(e, craft.clone());
        u.set_structure(e, ose_sim::structure::Structure::build(craft, &defs, &res));
        let command = (0..craft.parts.len())
            .find(|i| u.structure(e).unwrap().can_control_from(*i))
            .unwrap() as u16;
        let settings = PartControl {
            wheel_authority: 0.25,
            gimbal_limiter: 0.4,
            surface_invert: true,
            rcs_axes: [false, true, true, false, true, true],
            ..Default::default()
        };
        assert!(u.configure_part(e, command, settings));
        assert!(!u.configure_part(e, u16::MAX, settings));
        assert!(!u.configure_part(
            e,
            command,
            PartControl {
                wheel_authority: f64::NAN,
                ..settings
            }
        ));
        let before = u.powered(e).unwrap().clone();
        assert!(u.set_control_point(e, command));
        assert!(u.set_precision(e, true));
        assert!(u.set_raw_rotation(e, ose_math::DVec3::new(1., -1., 0.5)));
        assert_eq!(u.powered(e).unwrap().r, before.r);
        assert_eq!(u.powered(e).unwrap().v, before.v);
        let saved = capture(&u, &[(e, 42, Some(1))], &Campaign::default(), &[]);
        let saved: SaveFile =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        let mut restored = Universe::with_bodies(&bodies);
        let entry = restore(&mut restored, &saved, &defs, &res)[0];
        let p = restored.powered(entry.0).unwrap();
        assert_eq!(p.part_control(command as usize), settings);
        assert_eq!(p.control_point, Some(command));
        assert!(p.rcs.precision);
        assert_eq!(
            p.raw_rotation_input,
            Some(ose_math::DVec3::new(1., -1., 0.5))
        );
        assert_eq!(p.control_rotation, u.powered(e).unwrap().control_rotation);
    }
    #[test]
    fn empty_saved_craft_keeps_flight_state_without_building_an_empty_structure() {
        let bodies: Vec<ose_data::CelestialBody> =
            serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
        let mut u = Universe::with_bodies(&bodies);
        let body = u.body_entity("Kerbin").unwrap();
        let e = u.spawn_vessel_in_circular_orbit("legacy probe", body, 100_000.0);
        let (_, _, orbit) = u.vessel(e).unwrap();
        let (r, v) = orbit.state_at(u.ut());
        u.set_powered(
            e,
            ose_sim::flight::Powered::new(
                ose_sim::flight::FlightSpec {
                    stages: vec![],
                    drag_area_m2: 0.0,
                    drag_cd: 0.0,
                },
                r,
                v,
                false,
            ),
        );
        u.set_craft(
            e,
            ose_data::craft::Craft {
                name: "legacy probe".into(),
                description: String::new(),
                parts: vec![],
                stages: vec![],
                colors: Default::default(),
                loose: Vec::new(),
            },
        );
        let file = capture(&u, &[(e, 42, Some(1))], &Campaign::default(), &[]);
        let mut restored = Universe::with_bodies(&bodies);
        let entries = restore(&mut restored, &file, &[], &[]);
        assert_eq!(entries.len(), 1);
        assert!(restored.powered(entries[0].0).is_some());
        assert!(restored.structure(entries[0].0).is_none());
    }

    #[test]
    fn players_times_survive_a_save() {
        let bodies: Vec<ose_data::CelestialBody> =
            serde_json::from_str(include_str!("../../../assets/own/kerbol-system.json")).unwrap();
        let mut u = Universe::with_bodies(&bodies);
        let kerbin = u.body_entity("Kerbin").unwrap();
        let a = u.spawn_vessel_in_circular_orbit("a", kerbin, 100_000.0);
        let b = u.spawn_vessel_in_circular_orbit("b", kerbin, 150_000.0);
        u.enable_timelines();
        let t = u.split().unwrap();
        u.move_to_timeline(&[b], t);
        u.set_member_timeline(7, t);
        u.set_timeline_warp(t, 1000);
        for _ in 0..5 {
            u.step();
        }
        let list = vec![(a, 1, None), (b, 2, None)];
        let file = capture(&u, &list, &Campaign::default(), &[]);
        let file: SaveFile = serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        let mut nu = Universe::with_bodies(&bodies);
        let reg = restore(&mut nu, &file, &[], &[]);
        let nb = reg.iter().find(|x| x.1 == 2).unwrap().0;
        assert_eq!(nu.timeline_of(nb), t);
        assert_eq!(nu.member_timeline(7), Some(t));
        assert_eq!(nu.tick(), u.tick());
        assert_eq!(nu.timeline_tick(t), u.timeline_tick(t));
        assert_eq!(nu.timeline_clock(t).unwrap().warp, 1000);
    }
}
