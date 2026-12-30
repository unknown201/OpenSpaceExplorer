//! Combined progression regression. Coordinates are controlled scenario fixtures;
//! this does not certify a flown ascent, Mun transfer, landing, or browser journey.
use super::*;
use bevy_ecs::entity::Entity;
use ose_data::craft::{Craft, CraftPart};
use ose_math::DVec3;
use serde_json::json;

const PILOT: u64 = 1;

fn room() -> AppState {
    let parts: Vec<ose_data::PartDef> = serde_json::from_str(EMBEDDED_PARTS).unwrap();
    let setup = campaigns::WorldSetup {
        bodies: serde_json::from_str(EMBEDDED_BODIES).unwrap(),
        science: serde_json::from_str(EMBEDDED_SCIENCE).unwrap(),
        regions: EMBEDDED_REGIONS.to_vec(),
        parts: parts.clone(),
        resources: serde_json::from_str(EMBEDDED_RESOURCES).unwrap(),
        kerbal_experiments: parts
            .iter()
            .find(|p| p.id == "eva_kerbal")
            .unwrap()
            .experiments
            .clone(),
        ..Default::default()
    };
    let s = Arc::new(Shared {
        universe: Mutex::new(setup.universe()),
        streams: Default::default(),
        pending: Default::default(),
        science: Arc::new(science::ScienceData {
            tech: serde_json::from_str(EMBEDDED_TECH_TREE).unwrap(),
            missions: serde_json::from_str(EMBEDDED_MISSIONS).unwrap(),
        }),
        catalog: Arc::new(catalog_from(&setup.bodies)),
        spins: Arc::new(vec![]),
        parts: Arc::new(parts),
        resources: Arc::new(setup.resources.clone()),
        accounts: Arc::new(Mutex::new(
            accounts::Accounts::open(std::path::Path::new(":memory:")).unwrap(),
        )),
        vessels: Default::default(),
        campaign: Default::default(),
        difficulty: difficulty_message().unwrap(),
        stock_crafts: Arc::new(vec![]),
        crafts: Default::default(),
        names: Default::default(),
        warp_requests: Default::default(),
        connections: Default::default(),
        setup: Arc::new(setup),
        shelf: Default::default(),
        playing: Default::default(),
        revert: Default::default(),
        kerbals: Arc::new(serde_json::from_str(EMBEDDED_KERBALS).unwrap()),
        last_roster: Default::default(),
        flying: Default::default(),
        test_probe: false,
        steps: Default::default(),
        recorder: Default::default(),
        rooms: Default::default(),
        closed: Default::default(),
        diagnostics: Default::default(),
        otp: Arc::new(otp::Otp::from_env().unwrap()),
        save_path: None,
        save_lock: Default::default(),
        world_changed_at: Mutex::new(crate::streaming::mark()),
        next_vessel_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        route_pilots: Default::default(),
        viewing: Default::default(),
        near_node_told: Default::default(),
        allow_guest_accounts: false,
        turn: Default::default(),
    });
    s.rooms.set_primary(s.clone());
    campaigns::switch(
        &s,
        PILOT,
        campaigns::Target::New(campaigns::NewCampaign {
            name: "Exploration journey regression".into(),
            mode: ose_net::SessionMode::Exploration,
            difficulty: vec![],
        }),
    )
    .unwrap();
    campaign_state(&s, PILOT, Some(&"Journey pilot".into()));
    s
}

fn craft(s: &Shared, ids: &[&str]) -> Craft {
    let mut value =
        serde_json::json!({"name":"Journey", "description":"", "parts":[], "stages":[[]]});
    for (i, id) in ids.iter().enumerate() {
        let part: CraftPart = serde_json::from_value(json!({
            "guid":format!("journey-{i}"), "part_id":id,
            "parent":if i == 0 { None } else { Some(0) },
            "own_node":null,"parent_node":null,
            "local_position":{"x":i as f64 * 0.7,"y":0.,"z":0.},
            "local_rotation":{"x":0.,"y":0.,"z":0.,"w":1.},
            "stage_index":0,"fuel_crossfeed":true,"resources":[],"fuel_line_target":null
        }))
        .unwrap();
        value["parts"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::to_value(part).unwrap());
    }
    let mut c: Craft = serde_json::from_value(value).unwrap();
    fill_default_resources(s, &mut c);
    c
}

fn launch(s: &Shared, c: &Craft) -> u64 {
    match launch_on_pad_now(s, PILOT, c, None, None) {
        ServerMessage::CraftLaunched {
            vessel: Some(id),
            reason: None,
            ..
        } => id,
        other => panic!("launch: {other:?}"),
    }
}
fn entity(s: &Shared, id: u64) -> Entity {
    s.vessels
        .lock()
        .unwrap()
        .iter()
        .find(|v| v.1 == id)
        .unwrap()
        .0
}
fn request(s: &Shared, msg: ClientMessage) -> Vec<ServerMessage> {
    science_request(s, PILOT, msg)
}
fn points(s: &Shared) -> (u32, u32) {
    let c = s.campaign.lock().unwrap();
    (s.science.capacity(&c), s.science.allocated(&c.science))
}
fn checkpoint(s: &Shared, ledger: &mut Vec<serde_json::Value>, name: &str) {
    let c = s.campaign.lock().unwrap();
    ledger.push(json!({"checkpoint":name,"capacity":s.science.capacity(&c),
        "allocated":s.science.allocated(&c.science),"submitted":c.science.submitted,
        "missions":s.science.missions_info(&c.science),"unlocked":c.science.unlocked}));
    drop(c);
    let out =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.cache/exploration-evidence");
    std::fs::create_dir_all(&out).unwrap();
    save::write(&out.join(format!("{name}.json")), &campaigns::snapshot(s)).unwrap();
}
fn mission(s: &Shared, id: &str, complete: bool) {
    for _ in 0..4 {
        science::evaluate_missions(s);
    }
    let c = s.campaign.lock().unwrap();
    let info = s.science.missions_info(&c.science);
    assert!(
        info.iter().any(|m| m.id == id && m.complete == complete),
        "{id}: {info:?}"
    );
}
fn accept(s: &Shared, id: &str) {
    assert!(matches!(
        request(s, ClientMessage::AcceptMission { id: id.into() })[0],
        ServerMessage::MissionAck { accepted: true, .. }
    ));
}
fn turn_in(s: &Shared, id: &str, reward: f64) {
    let before = points(s).0;
    assert!(
        matches!(request(s, ClientMessage::TurnInMission { id:id.into() })[0],
        ServerMessage::MissionAck { accepted:true, science, .. } if science == reward)
    );
    assert_eq!(points(s).0, before + reward as u32);
    assert!(matches!(
        request(s, ClientMessage::TurnInMission { id: id.into() })[0],
        ServerMessage::MissionAck {
            accepted: false,
            ..
        }
    ));
    assert_eq!(points(s).0, before + reward as u32);
}
fn unlock(s: &Shared, id: &str) {
    assert!(matches!(
        request(s, ClientMessage::UnlockTechNode { id: id.into() })[0],
        ServerMessage::TechUnlock { accepted: true, .. }
    ));
}

/// Preserve all science/mission state and stable vessel ids, changing only the scenario coordinates.
fn place(s: &Shared, id: u64, body: &str, altitude: f64, landed: bool, lon: f64) {
    let mut file = campaigns::snapshot(s);
    let v = file.vessels.iter_mut().find(|v| v.id == id).unwrap();
    v.body = body.into();
    let mut u = s.setup.universe();
    u.set_tick(file.tick);
    let b = u
        .world
        .get::<ose_sim::bodies::Body>(u.body_entity(body).unwrap())
        .unwrap();
    let p = v.flight.as_mut().unwrap();
    let (r, velocity) = ose_sim::flight::surface_state_at(b, 0., lon, altitude, u.ut());
    p.r = r;
    p.v = velocity;
    p.landed = landed;
    p.splashed = false;
    p.crashed = false;
    p.throttle = 0.;
    p.ignited = false;
    p.facing = r.normalized();
    p.own_top = DVec3::new(0., 0., 1.);
    p.angvel = DVec3::ZERO;
    p.roll_rate = 0.;
    p.tipped = false;
    p.attitude = ose_sim::flight::Attitude::Free;
    v.elements = ose_math::Elements {
        semi_major_axis: b.radius_m + altitude.max(100_000.),
        eccentricity: 0.,
        inclination_deg: 0.,
        longitude_of_ascending_node_deg: 0.,
        argument_of_periapsis_deg: 0.,
        mean_anomaly_at_epoch: 0.,
        epoch: u.ut(),
    };
    campaigns::reload(s, PILOT, &file).unwrap();
}
fn roundtrip(s: &Shared) {
    assert!(matches!(
        save_request(s, PILOT, &ClientMessage::QuickSave),
        ServerMessage::SaveAck { accepted: true, .. }
    ));
    // Disk-format round trip, followed by the real F9 reload path.
    let mut c = s.campaign.lock().unwrap();
    c.quicksave = Some(
        serde_json::from_slice(&serde_json::to_vec(&c.quicksave.as_ref().unwrap()).unwrap())
            .unwrap(),
    );
    drop(c);
    assert!(matches!(
        save_request(s, PILOT, &ClientMessage::QuickLoad),
        ServerMessage::SaveAck { accepted: true, .. }
    ));
}
fn tick(s: &Shared, n: usize) {
    for _ in 0..n {
        s.universe.lock().unwrap().step();
        deliver_transmitted(s);
    }
}
fn charge(s: &Shared, id: u64, amount: f64) {
    let e = entity(s, id);
    let mut u = s.universe.lock().unwrap();
    let mut st = u.world.get_mut::<ose_sim::structure::Structure>(e).unwrap();
    let ec = st.net.resource("ElectricCharge").unwrap();
    for t in &mut st.net.tanks {
        if t.resource == ec {
            t.stored = amount.min(t.capacity);
        }
    }
}
fn run(s: &Shared, id: u64) -> Vec<ServerMessage> {
    request(s, ClientMessage::RunExperiments { vessel: id })
}

#[test]
fn advanced_experiment_power_and_own_part_crew_pauses_survive_reload() {
    let s = room();
    // Separate advanced-hardware fixture; these parts are deliberately not granted to
    // the fresh Exploration agency in the journey below.
    s.campaign.lock().unwrap().mode = ose_net::SessionMode::Sandbox;
    let c = craft(
        &s,
        &[
            "pod_1v_conical_crew",
            "lab_2v_science_orbital",
            "collector_0v_science_radiation",
            "storage_0v_battery_electricity_radial",
            "pod_1v_conical_crew",
        ],
    );
    let id = launch(&s, &c);
    place(&s, id, "Kerbin", 100_000., false, 0.);
    let e = entity(&s, id);
    s.universe.lock().unwrap().set_crew(
        e,
        vec![
            (0, "Jebediah Kerman".into()),
            (1, "Bill Kerman".into()),
            (1, "Bob Kerman".into()),
        ],
    );
    run(&s, id);
    s.universe.lock().unwrap().advance_experiments(3.);
    charge(&s, id, 0.);
    s.universe.lock().unwrap().advance_experiments(1.);
    let runs = s.universe.lock().unwrap().running_experiments(e);
    let radiation = runs
        .iter()
        .find(|r| r.experiment == "RadiationReport")
        .unwrap();
    assert_eq!(radiation.remaining_s, 57.);
    assert_eq!(radiation.paused.as_deref(), Some("out of electric charge"));
    roundtrip(&s);
    let e = entity(&s, id);
    assert_eq!(s.universe.lock().unwrap().running_experiments(e), runs);
    charge(&s, id, 1000.);
    // Total crew stays three, but the lab now holds only one of its required two.
    s.universe.lock().unwrap().set_crew(
        e,
        vec![
            (0, "Jebediah Kerman".into()),
            (1, "Bill Kerman".into()),
            (4, "Bob Kerman".into()),
        ],
    );
    s.universe.lock().unwrap().advance_experiments(1.);
    let paused = s.universe.lock().unwrap().running_experiments(e);
    let orbital = paused
        .iter()
        .find(|r| r.experiment == "OrbitalSurvey")
        .unwrap();
    assert_eq!(orbital.paused.as_deref(), Some("needs 2 crew in its part"));
    let remaining = orbital.remaining_s;
    roundtrip(&s);
    let e = entity(&s, id);
    s.universe.lock().unwrap().advance_experiments(1.);
    assert_eq!(
        s.universe
            .lock()
            .unwrap()
            .running_experiments(e)
            .iter()
            .find(|r| r.experiment == "OrbitalSurvey")
            .unwrap()
            .remaining_s,
        remaining
    );
    s.universe.lock().unwrap().set_crew(
        e,
        vec![
            (0, "Jebediah Kerman".into()),
            (1, "Bill Kerman".into()),
            (1, "Bob Kerman".into()),
        ],
    );
    s.universe.lock().unwrap().advance_experiments(1.);
    assert_eq!(
        s.universe
            .lock()
            .unwrap()
            .running_experiments(e)
            .iter()
            .find(|r| r.experiment == "OrbitalSurvey")
            .unwrap()
            .remaining_s,
        remaining - 1.
    );
}

#[test]
fn exploration_journey_mun_data_sample_interruptions_reload_reward_research() {
    let s = room();
    let mut ledger = vec![];
    assert_eq!(points(&s), (0, 0));
    mission(&s, "Main_Kerbin_01", false);
    assert_eq!(
        s.science
            .missions_info(&s.campaign.lock().unwrap().science)
            .len(),
        1
    );
    assert!(matches!(
        request(
            &s,
            ClientMessage::AcceptMission {
                id: "Main_Mun_OSS".into()
            }
        )[0],
        ServerMessage::MissionAck {
            accepted: false,
            ..
        }
    ));
    checkpoint(&s, &mut ledger, "fresh");
    let starter = craft(&s, &["pod_1v_conical_crew"]);
    let id = launch(&s, &starter);
    assert!(
        matches!(&request(&s, ClientMessage::ScienceInventory {vessel:id})[0],
        ServerMessage::ScienceReports {new,carried,running,reason:None,..}
        if new.is_empty() && carried.is_empty() && running.is_empty())
    );
    s.campaign
        .lock()
        .unwrap()
        .difficulty
        .push(ose_net::DifficultyOption {
            id: "Shared_Vessel_Control".into(),
            value: ose_net::DifficultyValue::Bool(false),
        });
    assert!(
        matches!(&science_request(&s,PILOT+1,ClientMessage::ScienceInventory {vessel:id})[0],
        ServerMessage::ScienceReports {reason:Some(_),carried,..} if carried.is_empty())
    );
    s.campaign.lock().unwrap().difficulty.clear();
    // A powered craft crosses the altitude objective, then is placed just above the surface;
    // the production integrator generates its touchdown event.
    place(&s, id, "Kerbin", 10_100., false, 0.);
    tick(&s, 1);
    mission(&s, "Main_Kerbin_01", false);
    roundtrip(&s); // Regression: highest altitude used to disappear here.
    place(&s, id, "Kerbin", 0.1, false, 0.);
    tick(&s, 100);
    mission(&s, "Main_Kerbin_01", true);
    turn_in(&s, "Main_Kerbin_01", 25.);
    unlock(&s, "tNode_1v_rockets_01");
    unlock(&s, "tNode_0v_electronics");
    assert_eq!(points(&s), (25, 20));
    accept(&s, "Main_Kerbin_02");
    place(&s, id, "Kerbin", 100_000., false, 0.);
    tick(&s, 1);
    mission(&s, "Main_Kerbin_02", false);
    roundtrip(&s);
    place(&s, id, "Kerbin", 0.1, false, 0.);
    tick(&s, 100);
    mission(&s, "Main_Kerbin_02", true);
    turn_in(&s, "Main_Kerbin_02", 50.);
    accept(&s, "Main_Kerbin_03");
    // Circular-orbit fixture, using the same craft and persisted agency.
    place(&s, id, "Kerbin", 100_000., false, 0.);
    {
        let e = entity(&s, id);
        let mut u = s.universe.lock().unwrap();
        let mu = u
            .world
            .get::<ose_sim::bodies::Body>(u.body_entity("Kerbin").unwrap())
            .unwrap()
            .mu;
        let mut p = u.powered(e).unwrap().clone();
        p.v = DVec3::new(-p.r.y, p.r.x, 0.).normalized() * (mu / p.r.length()).sqrt();
        u.set_powered(e, p);
    }
    mission(&s, "Main_Kerbin_03", true);
    turn_in(&s, "Main_Kerbin_03", 75.);
    checkpoint(&s, &mut ledger, "kerbin_chain_earned_150_allocated_20");
    accept(&s, "Main_MunOrBust_04");
    place(&s, id, "Mun", 100_000., false, 0.);
    {
        let e = entity(&s, id);
        let mut u = s.universe.lock().unwrap();
        let mu = u
            .world
            .get::<ose_sim::bodies::Body>(u.body_entity("Mun").unwrap())
            .unwrap()
            .mu;
        let mut p = u.powered(e).unwrap().clone();
        p.v = DVec3::new(-p.r.y, p.r.x, 0.).normalized() * (mu / p.r.length()).sqrt();
        u.set_powered(e, p);
    }
    mission(&s, "Main_MunOrBust_04", true);
    turn_in(&s, "Main_MunOrBust_04", 150.);
    accept(&s, "Main_Mun_OSS");
    place(&s, id, "Mun", 0.1, false, 0.);
    tick(&s, 100);
    mission(&s, "Main_Mun_OSS", true);
    // No reward until explicit turn-in, even across reload.
    assert_eq!(points(&s), (300, 20));
    roundtrip(&s);
    mission(&s, "Main_Mun_OSS", true);

    // Return the starter and build the researched radio craft through normal launch validation.
    place(&s, id, "Kerbin", 3., true, 0.);
    assert!(matches!(
        request(&s, ClientMessage::RecoverVessel { vessel: id })[0],
        ServerMessage::ScienceSubmitted {
            recovered: true,
            reason: None,
            ..
        }
    ));
    let c = craft(
        &s,
        &[
            "pod_1v_conical_crew",
            "antenna_0v_16",
            "storage_0v_battery_electricity_radial",
        ],
    );
    let id = launch(&s, &c);
    place(&s, id, "Mun", 3., true, 0.);
    let e = entity(&s, id);
    s.universe.lock().unwrap().deploy_antennas(e, true);
    // Insufficient crew in the experiment part, even with crew elsewhere on the craft.
    s.universe
        .lock()
        .unwrap()
        .set_crew(e, vec![(1, "Jebediah Kerman".into())]);
    let reply = run(&s, id);
    assert!(
        matches!(&reply[0],ServerMessage::ScienceReports {skipped,..}
        if skipped.iter().any(|r|r.reason.contains("crew in its part")))
    );
    s.universe
        .lock()
        .unwrap()
        .set_crew(e, vec![(0, "Jebediah Kerman".into())]);
    run(&s, id);
    // Real EVA experiments provide the accessible early-game data/sample pair.
    let eva = s.universe.lock().unwrap().go_eva(e, None).unwrap();
    s.universe.lock().unwrap().release_ladder(eva);
    let eva_id = id + 1;
    s.vessels.lock().unwrap().push((eva, eva_id, Some(PILOT)));
    place(&s, eva_id, "Mun", 1., true, 0.);
    run(&s, eva_id);
    let eva = entity(&s, eva_id);
    s.universe.lock().unwrap().advance_experiments(3.);
    let before = s.universe.lock().unwrap().running_experiments(eva);
    assert_eq!(
        before
            .iter()
            .find(|r| r.experiment == "SurfaceSurvey")
            .unwrap()
            .remaining_s,
        7.
    );
    place(&s, eva_id, "Mun", 100_000., false, 0.);
    s.universe.lock().unwrap().advance_experiments(20.);
    let eva = entity(&s, eva_id);
    assert!(s
        .universe
        .lock()
        .unwrap()
        .running_experiments(eva)
        .iter()
        .all(|r| r.paused.as_deref() == Some("location changed")));
    roundtrip(&s);
    let eva = entity(&s, eva_id);
    assert_eq!(
        s.universe.lock().unwrap().running_experiments(eva)[0].remaining_s,
        7.
    );
    place(&s, eva_id, "Mun", 1., true, 0.);
    s.universe.lock().unwrap().advance_experiments(7.);
    let eva = entity(&s, eva_id);
    let reports = s.universe.lock().unwrap().science_carried(eva);
    let surface: Vec<_> = reports
        .iter()
        .filter(|r| r.experiment == "SurfaceSurvey")
        .collect();
    assert_eq!(surface.len(), 2);
    assert_eq!(surface.iter().find(|r| !r.sample).unwrap().value, 36.);
    assert_eq!(surface.iter().find(|r| r.sample).unwrap().value, 108.);
    let e = entity(&s, id);
    s.universe.lock().unwrap().board(eva, e).unwrap();
    tick(&s, 100);
    s.vessels.lock().unwrap().retain(|v| v.1 != eva_id);
    let all = s.universe.lock().unwrap().science_carried(e);
    assert!(all.iter().any(|r| r.sample));
    assert!(
        matches!(&request(&s,ClientMessage::ScienceInventory {vessel:id})[0],
        ServerMessage::ScienceReports {new,carried,reason:None,..}
        if new.is_empty() && carried.len()==3 && carried.iter().any(|r|r.sample && r.value==108.))
    );
    checkpoint(&s, &mut ledger, "mun_collected_data36_sample108");

    s.universe.lock().unwrap().update_commnet();
    request(&s, ClientMessage::TransmitScience { vessel: id });
    tick(&s, 25);
    charge(&s, id, 0.);
    tick(&s, 1);
    let stopped_power = s
        .universe
        .lock()
        .unwrap()
        .world
        .get::<ose_sim::science::Transmission>(e)
        .unwrap()
        .stopped[0]
        .clone();
    assert_eq!(
        s.universe.lock().unwrap().transmission(e).unwrap().3,
        Some("out of electric charge")
    );
    roundtrip(&s);
    let e = entity(&s, id);
    charge(&s, id, 1000.);
    tick(&s, 50);
    assert!(s
        .universe
        .lock()
        .unwrap()
        .world
        .get::<ose_sim::science::Transmission>(e)
        .unwrap()
        .stopped
        .contains(&stopped_power));
    request(&s, ClientMessage::TransmitScience { vessel: id });
    tick(&s, 10);
    // Radio loss and restoration stop the active report; restoration alone never restarts it.
    s.universe.lock().unwrap().deploy_antennas(e, false);
    s.universe.lock().unwrap().update_commnet();
    tick(&s, 1);
    let stopped_link = s
        .universe
        .lock()
        .unwrap()
        .world
        .get::<ose_sim::science::Transmission>(e)
        .unwrap()
        .stopped
        .last()
        .unwrap()
        .clone();
    s.universe.lock().unwrap().deploy_antennas(e, true);
    s.universe.lock().unwrap().update_commnet();
    tick(&s, 50);
    assert!(s
        .universe
        .lock()
        .unwrap()
        .world
        .get::<ose_sim::science::Transmission>(e)
        .unwrap()
        .stopped
        .contains(&stopped_link));
    roundtrip(&s);
    let e = entity(&s, id);
    s.universe.lock().unwrap().update_commnet();
    request(&s, ClientMessage::TransmitScience { vessel: id });
    tick(&s, 600);
    let carried = s.universe.lock().unwrap().science_carried(e);
    assert_eq!(carried.len(), 1, "only sample stays aboard: {carried:?}");
    assert!(carried[0].sample);
    assert_eq!(points(&s), (360, 20)); // CrewObservation 24 + SurfaceSurvey data 36.
    assert!(matches!(
        request(&s, ClientMessage::RecoverVessel { vessel: id })[0],
        ServerMessage::ScienceSubmitted {
            recovered: false,
            reason: Some(_),
            ..
        }
    ));
    checkpoint(&s, &mut ledger, "data_transmitted_sample_still_on_mun");
    roundtrip(&s);
    place(&s, id, "Kerbin", 3., true, 0.);
    checkpoint(&s, &mut ledger, "return_geometry_fixture");
    let recovered = request(&s, ClientMessage::RecoverVessel { vessel: id });
    assert!(
        matches!(&recovered[0],ServerMessage::ScienceSubmitted {earned,recovered:true,reason:None,..} if *earned==108.)
    );
    assert_eq!(points(&s), (468, 20));
    turn_in(&s, "Main_Mun_OSS", 300.);
    assert_eq!(points(&s), (768, 20));
    unlock(&s, "tNode_0v_utility");
    assert_eq!(points(&s), (768, 35));
    roundtrip(&s);
    assert_eq!(points(&s), (768, 35));
    assert!(matches!(
        request(
            &s,
            ClientMessage::TurnInMission {
                id: "Main_Mun_OSS".into()
            }
        )[0],
        ServerMessage::MissionAck {
            accepted: false,
            ..
        }
    ));
    assert!(matches!(
        request(
            &s,
            ClientMessage::UnlockTechNode {
                id: "tNode_0v_utility".into()
            }
        )[0],
        ServerMessage::TechUnlock {
            accepted: false,
            ..
        }
    ));
    assert_eq!(points(&s), (768, 35));
    checkpoint(
        &s,
        &mut ledger,
        "sample_recovered_reward300_researched15_reload",
    );
    let out =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.cache/exploration-evidence");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(
        out.join("journey-ledger.json"),
        serde_json::to_string_pretty(&ledger).unwrap(),
    )
    .unwrap();
}
