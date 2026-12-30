//! Spawns the server binary and runs one protocol session: Hello -> Welcome, BodyCatalog, then TimeState and
//! Snapshot frames with every body in the catalog, and RequestWarp changing the streamed warp.

use futures_util::{SinkExt, StreamExt};
use ose_net::{ClientMessage, ServerMessage, PROTOCOL_VERSION, WS_PATH};
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

struct Server(std::process::Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Wait until nothing accepts on `addr` any more (the killed server has released the port).
async fn wait_port_free(addr: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::net::TcpStream::connect(addr).await.is_ok() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "port {addr} never freed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn spawn_server() -> (Server, String) {
    spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await
}

async fn spawn_server_with(extra: &[&str], port: Option<u16>) -> (Server, String) {
    let port = port.unwrap_or_else(|| {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    });
    let addr = format!("127.0.0.1:{port}");
    let child = Command::new(env!("CARGO_BIN_EXE_ose-server"))
        .args(["--listen", &addr, "--allow-guest-accounts"])
        .args(extra)
        .stdout(if std::env::var("OSE_TEST_LOG").is_ok() {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .stderr(if std::env::var("OSE_TEST_LOG").is_ok() {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .spawn()
        .expect("spawn ose-server");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if health_ok(&addr).await {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "server did not start"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    TEST_CAMPAIGNS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .remove(&addr);
    (Server(child), addr)
}

/// True when `GET /health` answers 200 (the listener is bound and the router is serving).
async fn health_ok(addr: &str) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Ok(Ok(mut s)) = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::net::TcpStream::connect(addr),
    )
    .await
    else {
        return false;
    };
    if s.write_all(
        format!(
            "GET /health HTTP/1.0
Host: {addr}

"
        )
        .as_bytes(),
    )
    .await
    .is_err()
    {
        return false;
    }
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_millis(500), s.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).contains(" 200 ")
}

/// Open the protocol WebSocket, retrying briefly: right after a (re)start the first connect can still be
/// refused on some hosts even though `/health` already answered.
async fn connect_ws(addr: &str) -> Ws {
    let url = format!("ws://{addr}{WS_PATH}");
    let mut last = None;
    for _ in 0..50 {
        match tokio_tungstenite::connect_async(&url).await {
            Ok((ws, _)) => return ws,
            Err(e) => {
                last = Some(e);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    panic!("could not connect to {url}: {last:?}");
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[tokio::test]
async fn building_supports_persist_and_clamps_release_in_authoritative_snapshots() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "support pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Support sandbox".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: vec![],
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { created: true, .. }).then_some(())
    })
    .await;
    let mut craft = starter_craft();
    let mut strut = craft.parts[2].clone();
    strut.guid = "brace".into();
    strut.part_id = "strut_1v_extensible".into();
    strut.parent = Some(2);
    strut.own_node = Some("srfAttach".into());
    strut.parent_node = None;
    strut.fuel_line_target = Some(4);
    strut.resources.clear();
    craft.parts.push(strut);
    let mut far = craft.parts[3].clone();
    far.guid = "brace-far".into();
    far.parent = Some(0);
    far.fuel_line_target = None;
    far.local_position = ose_math::DVec3::ZERO;
    craft.parts.push(far);
    let mut clamp = craft.parts[3].clone();
    clamp.guid = "clamp".into();
    clamp.part_id = "launchclamp_3v_ground".into();
    clamp.parent = Some(0);
    clamp.fuel_line_target = None;
    craft.parts.push(clamp);
    craft.stages = vec![vec![5], vec![2]];
    send_msg(
        &mut ws,
        &ClientMessage::SaveCraft {
            craft: craft.clone(),
        },
    )
    .await;
    let id = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftSaved { id, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            id
        }
        _ => None,
    })
    .await;
    send_msg(&mut ws, &ClientMessage::GetCraft { id }).await;
    let saved = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftDocument { craft, .. } => craft,
        _ => None,
    })
    .await;
    assert_eq!(
        saved.parts[3].fuel_line_target,
        craft.parts[3].fuel_line_target
    );
    send_msg(&mut ws, &ClientMessage::LaunchSavedOnPad { id }).await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::SetControls {
            vessel,
            throttle: 1.0,
            attitude: ose_net::AttitudeMode::Up,
        },
    )
    .await;
    send_msg(&mut ws, &ClientMessage::Stage { vessel }).await;
    let held = wait_for(&mut ws, |m| match m {
        ServerMessage::Vessels { vessels, .. } => vessels
            .into_iter()
            .find(|v| v.id == vessel)
            .and_then(|v| v.flight)
            .filter(|f| f.thrust_kn > 0.0 && f.situation == ose_net::FlightSituation::Landed),
        _ => None,
    })
    .await;
    assert!(held.thrust_kn > 0.0);
    send_msg(&mut ws, &ClientMessage::GetVesselCraft { vessel }).await;
    let held_craft = wait_for(&mut ws, |m| match m {
        ServerMessage::VesselCraft { craft, .. } => craft,
        _ => None,
    })
    .await;
    assert!(held_craft.parts.iter().any(|p| p.guid == "clamp"));
    assert_eq!(
        held_craft
            .parts
            .iter()
            .filter(|p| p.part_id.starts_with("strut"))
            .count(),
        2
    );
    send_msg(&mut ws, &ClientMessage::Stage { vessel }).await;
    send_msg(&mut ws, &ClientMessage::GetVesselCraft { vessel }).await;
    let released = wait_for(&mut ws, |m| match m {
        ServerMessage::VesselCraft { craft, .. } => craft,
        _ => None,
    })
    .await;
    assert!(!released.parts.iter().any(|p| p.guid == "clamp"));
    assert_eq!(
        released
            .parts
            .iter()
            .filter(|p| p.part_id.starts_with("strut"))
            .count(),
        2
    );
}

async fn recv(ws: &mut Ws) -> ServerMessage {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timeout")
            .expect("stream")
        {
            Ok(Message::Binary(b)) => return ose_net::decode::<ServerMessage>(&b).expect("decode"),
            Ok(Message::Close(f)) => panic!("closed: {f:?}"),
            Ok(_) => continue,
            Err(e) => panic!("ws error: {e}"),
        }
    }
}

/// Give periodic streams time to arrive regardless of bootstrap/snapshot message volume.
/// Each iteration awaits recv, whose own timeout still fails a silent or disconnected socket.
fn response_window() -> impl Iterator<Item = ()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    std::iter::from_fn(move || (tokio::time::Instant::now() < deadline).then_some(()))
}

#[tokio::test]
async fn a_view_hint_before_hello_does_not_end_the_handshake() {
    // Clients sent `Viewing` as soon as the socket opened, before signing in; the server must keep the
    // connection for the Hello that follows.
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    for msg in [
        ClientMessage::Viewing { vessel: None },
        ClientMessage::Hello {
            protocol: PROTOCOL_VERSION,
            token: None,
            display_name: "early viewer".into(),
        },
    ] {
        ws.send(Message::Binary(ose_net::encode(&msg).unwrap().into()))
            .await
            .unwrap();
    }
    assert!(matches!(recv(&mut ws).await, ServerMessage::Welcome { .. }));
}

#[tokio::test]
async fn hello_catalog_and_snapshots() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    let hello = ClientMessage::Hello {
        protocol: PROTOCOL_VERSION,
        token: None,
        display_name: "test".into(),
    };
    ws.send(Message::Binary(ose_net::encode(&hello).unwrap().into()))
        .await
        .unwrap();

    let ServerMessage::Welcome {
        player_id, token, ..
    } = recv(&mut ws).await
    else {
        panic!("expected Welcome")
    };
    assert_eq!(player_id, 1);
    assert!(!token.is_empty());
    let ServerMessage::BodyCatalog { bodies } = recv(&mut ws).await else {
        panic!("expected BodyCatalog")
    };
    let ServerMessage::BodyRotation { bodies: spins } = recv(&mut ws).await else {
        panic!("expected BodyRotation")
    };
    assert_eq!(spins.len(), bodies.len());
    let k = bodies.iter().position(|b| b.id == "Kerbin").unwrap();
    assert!(
        (spins[k].rotation_period_s - 21_549.425).abs() < 1.0,
        "{:?}",
        spins[k]
    );
    let ServerMessage::DifficultyOptions {
        definitions,
        presets,
    } = recv(&mut ws).await
    else {
        panic!("expected DifficultyOptions")
    };
    assert!(definitions.iter().any(|d| d.id == "InfiniteFuel"));
    assert!(presets.iter().any(|p| p.name == "Normal"));
    let ServerMessage::LaunchSites { sites } = recv(&mut ws).await else {
        panic!("expected LaunchSites")
    };
    assert!(sites.iter().any(|x| x.runway));
    establish_test_campaign(&mut ws, &token, "test").await;
    assert!(bodies.len() >= 17, "catalog has {} bodies", bodies.len());
    let kerbin = bodies
        .iter()
        .position(|b| b.id == "Kerbin")
        .expect("Kerbin in catalog");
    let mun = bodies
        .iter()
        .position(|b| b.id == "Mun")
        .expect("Mun in catalog");
    assert_eq!(bodies[mun].parent, Some(kerbin as u16));
    assert!(bodies[kerbin].has_atmosphere);

    let mut saw_time = None;
    let mut saw_snap = None;
    let mut saw_vessel = false;
    for _ in response_window() {
        match recv(&mut ws).await {
            ServerMessage::TimeState { tick, warp, .. } => saw_time = Some((tick, warp)),
            ServerMessage::Snapshot {
                tick,
                bodies: states,
            } => {
                assert_eq!(states.len(), bodies.len());
                let d = (states[mun].position_m - states[kerbin].position_m).length();
                assert!((d - 12_000_000.0).abs() < 1.0, "Mun distance {d}");
                saw_snap = Some(tick);
            }
            ServerMessage::Vessels { vessels, .. } => {
                // a new world has no craft in it, as in the original: the player launches their own
                assert!(
                    vessels.iter().all(|v| v.owner != Some(player_id)),
                    "nothing of mine yet: {vessels:?}"
                );
                saw_vessel = true;
            }
            // anything else (the roster, science, ...) is pushed whenever it changes, at any time
            _ => {}
        }
        if saw_time.is_some() && saw_snap.is_some() && saw_vessel {
            break;
        }
    }
    assert!(saw_vessel, "no Vessels message");
    let (_, warp) = saw_time.expect("TimeState");
    assert_eq!(warp, 1);
    saw_snap.expect("Snapshot");

    // A craft of our own in a 100 km orbit, then a prograde burn on it: the trajectory shows the maneuver
    // and a 12,000 km apoapsis.
    send_msg(
        &mut ws,
        &ClientMessage::LaunchCraft {
            craft: starter_craft(),
            altitude_m: 100_000.0,
        },
    )
    .await;
    let probe_id = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::ScheduleBurn {
            vessel: probe_id,
            ut: 1.0e6,
            prograde_mps: 841.6,
            normal_mps: 0.0,
            radial_mps: 0.0,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let mut burn_ok = false;
    let mut maneuver_seen = false;
    for _ in response_window() {
        match recv(&mut ws).await {
            ServerMessage::BurnState {
                vessel,
                scheduled,
                reason,
            } => {
                assert_eq!(vessel, probe_id);
                assert!(scheduled, "{reason:?}");
                burn_ok = true;
            }
            ServerMessage::Trajectory {
                vessel, patches, ..
            } if vessel == probe_id && patches.len() >= 2 => {
                assert_eq!(patches[0].end, ose_net::PatchEnd::Maneuver);
                let o = &patches[1].orbit;
                let ap = o.semi_major_axis_m * (1.0 + o.eccentricity);
                assert!((ap - 12_000_000.0).abs() < 100_000.0, "apoapsis {ap}");
                maneuver_seen = true;
            }
            _ => {}
        }
        if burn_ok && maneuver_seen {
            break;
        }
    }
    assert!(
        burn_ok && maneuver_seen,
        "burn {burn_ok} maneuver {maneuver_seen}"
    );

    // Session browser: one shared session; creating configures it before anyone joined; agency is echoed.
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::ListSessions)
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    let mut listed = false;
    for _ in response_window() {
        if let ServerMessage::SessionList { sessions } = recv(&mut ws).await {
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].name, "Shared campaign");
            assert_eq!(sessions[0].players, 0);
            listed = true;
            break;
        }
    }
    assert!(listed, "no SessionList");
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::CreateSession {
            name: "Mun or bust".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: vec![ose_net::DifficultyOption {
                id: "InfiniteFuel".into(),
                value: ose_net::DifficultyValue::Bool(false),
            }],
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let mut created_ok = false;
    for _ in response_window() {
        if let ServerMessage::CampaignState {
            name,
            created,
            mode,
            difficulty,
            you_are_member,
            ..
        } = recv(&mut ws).await
        {
            assert!(created);
            assert_eq!(name, "Mun or bust");
            // sandbox: this flight test launches stock craft without researching their parts (the
            // exploration tech tree has its own test)
            assert_eq!(mode, ose_net::SessionMode::Sandbox);
            assert_eq!(difficulty.len(), 1);
            assert!(you_are_member);
            created_ok = true;
            break;
        }
    }
    assert!(created_ok, "no CampaignState after CreateSession");

    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::SetAgency {
            agency: ose_net::Agency {
                flag_id: "flag_AGY_orbit".into(),
                primary_rgb: [10, 20, 30],
                secondary_rgb: [200, 210, 220],
            },
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let mut agency_ok = false;
    for _ in response_window() {
        if let ServerMessage::CampaignState { members, .. } = recv(&mut ws).await {
            let me = members.iter().find(|m| m.player_id == player_id).unwrap();
            assert_eq!(
                me.agency.as_ref().map(|a| a.flag_id.as_str()),
                Some("flag_AGY_orbit")
            );
            agency_ok = true;
            break;
        }
    }
    assert!(agency_ok, "agency not echoed");

    // Join the shared campaign; the state lists us as a member and is idempotent.
    for _ in 0..2 {
        ws.send(Message::Binary(
            ose_net::encode(&ClientMessage::JoinCampaign)
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
        let mut seen = false;
        for _ in response_window() {
            if let ServerMessage::CampaignState {
                members,
                you_are_member,
                name,
                ..
            } = recv(&mut ws).await
            {
                assert!(you_are_member);
                assert_eq!(members.len(), 1, "{members:?}");
                assert_eq!(members[0].player_id, player_id);
                assert_eq!(members[0].display_name, "test");
                assert!(!name.is_empty());
                seen = true;
                break;
            }
        }
        assert!(seen, "no CampaignState");
    }

    // Launch a tiny craft: a pod with charge and a Terrier; it appears as a second owned vessel.
    let craft = ose_data::craft::Craft {
        colors: None,
        loose: Vec::new(),
        name: "Tiny".into(),
        description: String::new(),
        parts: vec![
            ose_data::craft::CraftPart {
                shroud_shields: None,
                shape: None,
                fairing: None,
                chute: None,
                control: None,
                symmetry: 0,
                actions: Vec::new(),
                flight: None,
                colors: None,
                guid: "a".into(),
                part_id: "pod_1v_conical_crew".into(),
                parent: None,
                own_node: None,
                parent_node: None,
                local_position: ose_math::DVec3::ZERO,
                local_rotation: ose_data::craft::Quat {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                stage_index: -1,
                fuel_crossfeed: true,
                resources: vec![],
                fuel_line_target: None,
            },
            ose_data::craft::CraftPart {
                shroud_shields: None,
                shape: None,
                fairing: None,
                chute: None,
                control: None,
                symmetry: 0,
                actions: Vec::new(),
                flight: None,
                colors: None,
                guid: "b".into(),
                part_id: "engine_1v_methalox_terrier".into(),
                parent: Some(0),
                own_node: Some("top".into()),
                parent_node: Some("bottom".into()),
                local_position: ose_math::DVec3::ZERO,
                local_rotation: ose_data::craft::Quat {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                stage_index: 0,
                fuel_crossfeed: true,
                resources: vec![],
                fuel_line_target: None,
            },
        ],
        stages: vec![vec![1]],
    };
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::LaunchCraft {
            craft: craft.clone(),
            altitude_m: 120_000.0,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let mut launched = None;
    for _ in response_window() {
        if let ServerMessage::CraftLaunched {
            vessel,
            reason,
            parts,
            dry_mass_t,
            ..
        } = recv(&mut ws).await
        {
            assert_eq!(parts, 2);
            assert!(dry_mass_t > 0.5, "dry {dry_mass_t}");
            assert!(reason.is_none(), "{reason:?}");
            launched = vessel;
            break;
        }
    }
    let launched = launched.expect("CraftLaunched");

    // On-rails crafts retain instrument data; the explicit flag distinguishes their motion mode.
    let mut rails_instruments = false;
    for _ in response_window() {
        if let ServerMessage::Vessels { vessels, .. } = recv(&mut ws).await {
            if let Some(v) = vessels.iter().find(|v| v.id == launched) {
                assert!(v.on_rails);
                assert!(v.flight.is_some(), "on-rails craft keeps its instruments");
                rails_instruments = true;
                break;
            }
        }
    }
    assert!(rails_instruments, "orbiting craft was not reported");
    // Throttle up wakes it under power.
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::SetControls {
            vessel: launched,
            throttle: 0.5,
            attitude: ose_net::AttitudeMode::OrbitPrograde,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let mut woke = false;
    for _ in response_window() {
        match recv(&mut ws).await {
            ServerMessage::FlightAck {
                vessel,
                accepted,
                reason,
            } if vessel == launched => {
                assert!(accepted, "{reason:?}");
            }
            ServerMessage::Vessels { vessels, .. } => {
                if let Some(f) = vessels
                    .iter()
                    .find(|v| v.id == launched && !v.on_rails)
                    .and_then(|v| v.flight.as_ref())
                {
                    assert_eq!(f.situation, ose_net::FlightSituation::Orbit);
                    assert_eq!(f.throttle, 0.5);
                    woke = true;
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(woke, "orbiting craft was not woken by SetControls");
    // a vessel that is not ours is refused
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::SetControls {
            vessel: 999,
            throttle: 1.0,
            attitude: ose_net::AttitudeMode::OrbitPrograde,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let mut refused = false;
    for _ in response_window() {
        if let ServerMessage::FlightAck {
            vessel: 999,
            accepted,
            ..
        } = recv(&mut ws).await
        {
            assert!(!accepted);
            refused = true;
            break;
        }
    }
    assert!(refused, "controls for a vessel not ours were not refused");

    // Craft library: stock crafts are listed; saving adds ours; a saved id launches.
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::CraftList).unwrap().into(),
    ))
    .await
    .unwrap();
    let mut stock_count = 0;
    for _ in response_window() {
        if let ServerMessage::CraftList { crafts } = recv(&mut ws).await {
            stock_count = crafts.iter().filter(|c| c.stock).count();
            assert!(
                crafts
                    .iter()
                    .any(|c| c.name.contains("Kerbal") && c.parts >= 40),
                "{crafts:?}"
            );
            break;
        }
    }
    assert!(stock_count >= 5, "stock crafts {stock_count}");
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::SaveCraft {
            craft: craft.clone(),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let mut saved_id = None;
    for _ in response_window() {
        if let ServerMessage::CraftSaved { id, reason, .. } = recv(&mut ws).await {
            assert!(reason.is_none(), "{reason:?}");
            saved_id = id;
            break;
        }
    }
    let saved_id = saved_id.expect("CraftSaved");
    assert!(saved_id >= 1000);
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::LaunchSavedCraft {
            id: saved_id,
            altitude_m: 150_000.0,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let mut launched2 = false;
    for _ in response_window() {
        if let ServerMessage::CraftLaunched { vessel, reason, .. } = recv(&mut ws).await {
            assert!(reason.is_none(), "{reason:?}");
            assert!(vessel.is_some());
            launched2 = true;
            break;
        }
    }
    assert!(launched2, "saved craft did not launch");
    let mut seen_two = false;
    for _ in response_window() {
        if let ServerMessage::Vessels { vessels, .. } = recv(&mut ws).await {
            let mine: Vec<_> = vessels
                .iter()
                .filter(|v| v.owner == Some(player_id))
                .collect();
            if mine.len() >= 2 {
                let tiny = mine
                    .iter()
                    .find(|v| v.id == launched)
                    .expect("launched vessel streamed");
                assert_eq!(tiny.name, "Tiny");
                let alt = tiny.orbit.semi_major_axis_m - bodies[kerbin].radius_m;
                assert!((alt - 120_000.0).abs() < 1.0, "alt {alt}");
                seen_two = true;
                break;
            }
        }
    }
    assert!(seen_two, "launched craft not streamed");

    // Launch pad: a stock craft on the pad is landed; full throttle straight up lifts it off.
    let k2 = {
        ws.send(Message::Binary(
            ose_net::encode(&ClientMessage::CraftList).unwrap().into(),
        ))
        .await
        .unwrap();
        let mut id = None;
        for _ in response_window() {
            if let ServerMessage::CraftList { crafts } = recv(&mut ws).await {
                id = crafts
                    .iter()
                    .find(|c| c.name.contains("Kerbal") && c.stock)
                    .map(|c| c.id);
                break;
            }
        }
        id.expect("a stock Kerbal craft")
    };
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::LaunchSavedOnPad { id: k2 })
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    let mut pad_vessel = None;
    for _ in response_window() {
        if let ServerMessage::CraftLaunched { vessel, reason, .. } = recv(&mut ws).await {
            assert!(reason.is_none(), "{reason:?}");
            pad_vessel = vessel;
            break;
        }
    }
    let pad_vessel = pad_vessel.expect("pad vessel");
    let mut landed_seen = false;
    for _ in response_window() {
        if let ServerMessage::Vessels { vessels, .. } = recv(&mut ws).await {
            // a publication assembled before the launch registered the vessel can still be on its way after
            // `CraftLaunched`: wait for the first one that has it
            let Some(v) = vessels.iter().find(|v| v.id == pad_vessel) else {
                continue;
            };
            let f = v.flight.as_ref().expect("flight readout");
            assert_eq!(f.situation, ose_net::FlightSituation::Landed);
            // KSP2's launch pad 1 deck stands 110.0 m above sea level (its LocalSimObjectsData site's 115.2 m less
            // the 5.2 m KSP2 stands craft below it); the altitude is the craft's centre of mass, which stands above
            // the pad on its lowest part
            assert!(
                f.altitude_m > 110.0 && f.altitude_m < 130.0,
                "pad alt {}",
                f.altitude_m
            );
            assert!(f.twr > 1.0, "twr {}", f.twr);
            // standing on the pad: the axis points up, the roll reference lies across it
            assert!((f.facing.length() - 1.0).abs() < 1e-6, "{:?}", f.facing);
            assert!((f.roll_ref.length() - 1.0).abs() < 1e-6);
            assert!(f.facing.dot(f.roll_ref).abs() < 1e-6);
            assert!(f.has_control);
            assert!(f.joint_stress < 1.0);
            landed_seen = true;
            break;
        }
    }
    assert!(landed_seen, "pad vessel streamed");
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::SetControls {
            vessel: pad_vessel,
            throttle: 1.0,
            attitude: ose_net::AttitudeMode::Up,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    // the first stage press lights the engines (the throttle alone does not, on the pad)
    send_msg(&mut ws, &ClientMessage::Stage { vessel: pad_vessel }).await;
    let mut flying = false;
    for _ in 0..200 {
        match recv(&mut ws).await {
            ServerMessage::FlightAck {
                accepted, reason, ..
            } => assert!(accepted, "{reason:?}"),
            ServerMessage::Vessels { vessels, .. } => {
                let v = vessels.iter().find(|v| v.id == pad_vessel).unwrap();
                let f = v.flight.as_ref().unwrap();
                if f.situation == ose_net::FlightSituation::Flying && f.altitude_m > 140.0 {
                    assert!(f.vertical_speed_mps > 0.0);
                    assert!(f.throttle == 1.0);
                    flying = true;
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(flying, "the craft did not lift off");
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::Stage { vessel: pad_vessel })
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    let mut staged = false;
    let mut debris_seen = false;
    for _ in response_window() {
        match recv(&mut ws).await {
            ServerMessage::FlightAck {
                vessel,
                accepted,
                reason,
            } if vessel == pad_vessel => {
                assert!(accepted, "{reason:?}");
                staged = true;
            }
            ServerMessage::Vessels { vessels, .. }
                if staged
                    && vessels
                        .iter()
                        .any(|v| v.name.ends_with("debris") && v.owner == Some(player_id)) =>
            {
                debris_seen = true;
                break;
            }
            _ => {}
        }
    }
    assert!(
        staged && debris_seen,
        "staged {staged} debris {debris_seen}"
    );

    // Raise warp and see it reflected.
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::RequestWarp { factor: 100 })
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    let mut seen = false;
    for _ in response_window() {
        if let ServerMessage::TimeState { warp, .. } = recv(&mut ws).await {
            // a vessel is under powered flight, so warp is capped at physics warp
            if warp == 4 {
                seen = true;
                break;
            }
        }
    }
    assert!(seen, "physics-warp cap never streamed");

    // A second player who has not asked for warp does not hold it down: warp is each player's own, so the
    // first keeps warping in a time of their own (`timelines.rs`), and nobody is named as the limiter.
    let mut ws2 = connect_ws(&addr).await;
    let hello2 = ClientMessage::Hello {
        protocol: PROTOCOL_VERSION,
        token: None,
        display_name: "second".into(),
    };
    ws2.send(Message::Binary(ose_net::encode(&hello2).unwrap().into()))
        .await
        .unwrap();
    let ServerMessage::Welcome { player_id: p2, .. } = recv(&mut ws2).await else {
        panic!("expected Welcome 2")
    };
    send_msg(&mut ws, &ClientMessage::ListSessions).await;
    let current = wait_for(&mut ws, |m| match m {
        ServerMessage::SessionList { sessions } => Some(sessions[0].id.clone()),
        _ => None,
    })
    .await;
    invite(&mut ws, &mut ws2, &current).await;
    // Browsing the menu must not participate in warp arbitration.
    send_msg(&mut ws2, &ClientMessage::JoinCampaign).await;
    wait_for(&mut ws2, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    let mut second_at_1 = false;
    for _ in response_window() {
        if let ServerMessage::TimeState { warp, .. } = recv(&mut ws2).await {
            if warp == 1 {
                second_at_1 = true;
                break;
            }
        }
    }
    assert!(second_at_1, "the second player's own time runs at 1x");
    let mut kept = false;
    for _ in response_window() {
        if let ServerMessage::TimeState {
            warp,
            warp_limited_by,
            ..
        } = recv(&mut ws).await
        {
            assert_ne!(
                warp_limited_by,
                Some(p2),
                "the second player held warp down"
            );
            if warp == 4 && warp_limited_by.is_none() {
                kept = true;
                break;
            }
        }
    }
    assert!(
        kept,
        "warp did not stay at the physics cap with a second player in"
    );
    drop(ws2);

    // Resume: a new connection with the token is the same player and keeps the same single probe.
    drop(ws);
    let mut ws3 = connect_ws(&addr).await;
    let hello3 = ClientMessage::Hello {
        protocol: PROTOCOL_VERSION,
        token: Some(token),
        display_name: "test again".into(),
    };
    ws3.send(Message::Binary(ose_net::encode(&hello3).unwrap().into()))
        .await
        .unwrap();
    let ServerMessage::Welcome { player_id: p3, .. } = recv(&mut ws3).await else {
        panic!("expected Welcome 3")
    };
    assert_eq!(p3, player_id, "token resumes the same player");
    let mut checked = false;
    for _ in response_window() {
        if let ServerMessage::Vessels { vessels, .. } = recv(&mut ws3).await {
            let mine: Vec<_> = vessels
                .iter()
                .filter(|v| v.owner == Some(p3) && !v.name.ends_with("debris"))
                .collect();
            // two Tiny launches and the pad craft (debris comes and goes); nothing handed out on joining
            assert_eq!(
                mine.len(),
                3,
                "resumed player keeps two Tiny launches and the pad craft: {vessels:?}"
            );
            assert_eq!(mine.iter().filter(|v| v.name.ends_with("probe")).count(), 0);
            checked = true;
            break;
        }
    }
    assert!(checked);
}

/// Put a starter craft of the player's own in a circular orbit (a new world gives nobody a vessel).
async fn launch_to_orbit(ws: &mut Ws, altitude_m: f64) -> u64 {
    send_msg(
        ws,
        &ClientMessage::LaunchCraft {
            craft: starter_craft(),
            altitude_m,
        },
    )
    .await;
    wait_for(ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await
}

async fn send_msg(ws: &mut Ws, m: &ClientMessage) {
    ws.send(Message::Binary(ose_net::encode(m).unwrap().into()))
        .await
        .unwrap();
}

/// Wait for the first message `pick` accepts (other traffic, like snapshots, is skipped).
async fn wait_for<T>(ws: &mut Ws, mut pick: impl FnMut(ServerMessage) -> Option<T>) -> T {
    for _ in 0..400 {
        if let Some(t) = pick(recv(ws).await) {
            return t;
        }
    }
    panic!("expected message never came");
}

fn starter_craft() -> ose_data::craft::Craft {
    // only parts of the free starting tech node: pod, tank, Swivel
    let part = |guid: &str,
                id: &str,
                parent: Option<usize>,
                own: Option<&str>,
                other: Option<&str>,
                y: f64| {
        ose_data::craft::CraftPart {
            shroud_shields: None,
            shape: None,
            fairing: None,
            chute: None,
            control: None,
            symmetry: 0,
            actions: Vec::new(),
            flight: None,
            colors: None,
            guid: guid.into(),
            part_id: id.into(),
            parent,
            own_node: own.map(String::from),
            parent_node: other.map(String::from),
            local_position: ose_math::DVec3::new(0.0, y, 0.0),
            local_rotation: ose_data::craft::Quat {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 1.0,
            },
            stage_index: 0,
            fuel_crossfeed: true,
            resources: vec![],
            fuel_line_target: None,
        }
    };
    ose_data::craft::Craft {
        colors: None,
        loose: Vec::new(),
        name: "Starter".into(),
        description: String::new(),
        parts: vec![
            part("a", "pod_1v_conical_crew", None, None, None, 0.0),
            part(
                "b",
                "fueltank_1v_inline_methalox_1x2",
                Some(0),
                Some("top"),
                Some("bottom"),
                -1.0,
            ),
            part(
                "c",
                "engine_1v_methalox_swivel",
                Some(1),
                Some("top"),
                Some("bottom"),
                -2.2,
            ),
        ],
        stages: vec![vec![2]],
    }
}

#[tokio::test]
async fn exploration_science_tech_tree_and_recovery() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    let (player_id, _) = hello(&mut ws, None, "scientist").await;
    send_msg(&mut ws, &ClientMessage::JoinCampaign).await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;

    // a fresh exploration campaign: the tech tree is on, nothing earned, the first mission offered
    send_msg(&mut ws, &ClientMessage::ScienceInfo).await;
    let (tech_tree, capacity, unlocked, missions) = wait_for(&mut ws, |m| match m {
        ServerMessage::ScienceState {
            tech_tree,
            capacity,
            unlocked,
            missions,
            ..
        } => Some((tech_tree, capacity, unlocked, missions)),
        _ => None,
    })
    .await;
    assert!(tech_tree);
    assert_eq!(capacity, 0);
    assert!(unlocked.contains(&"tNode_1v_start".to_string()));
    assert!(
        missions
            .iter()
            .any(|m| m.id == "Main_Kerbin_01" && !m.complete),
        "{missions:?}"
    );

    // Mission Control: the first mission is taken on already; nothing else is offered until the missions
    // before it in the chain are complete, and nothing can be handed in before it is complete
    assert!(
        missions
            .iter()
            .all(|m| m.id == "Main_Kerbin_01" && m.accepted && !m.turned_in),
        "{missions:?}"
    );
    send_msg(
        &mut ws,
        &ClientMessage::AcceptMission {
            id: "KSP2Mission_Secondary_Kerbin_Rover".into(),
        },
    )
    .await;
    let (ok, reason) = wait_for(&mut ws, |m| match m {
        ServerMessage::MissionAck {
            accepted, reason, ..
        } => Some((accepted, reason)),
        _ => None,
    })
    .await;
    assert!(
        !ok && reason.as_deref() == Some("not offered yet"),
        "{reason:?}"
    );
    send_msg(
        &mut ws,
        &ClientMessage::TurnInMission {
            id: "Main_Kerbin_01".into(),
        },
    )
    .await;
    let (ok, reason) = wait_for(&mut ws, |m| match m {
        ServerMessage::MissionAck {
            accepted, reason, ..
        } => Some((accepted, reason)),
        _ => None,
    })
    .await;
    assert!(
        !ok && reason.as_deref() == Some("not complete yet"),
        "{reason:?}"
    );

    // unresearched parts stay in the VAB
    let mut locked = starter_craft();
    locked.parts[2].part_id = "engine_1v_methalox_terrier".into();
    send_msg(&mut ws, &ClientMessage::LaunchOnPad { craft: locked }).await;
    let reason = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { reason, .. } => Some(reason),
        _ => None,
    })
    .await;
    assert!(reason.unwrap_or_default().contains("not researched"));

    // a starter craft on the pad: the crew observes the KSC
    send_msg(
        &mut ws,
        &ClientMessage::LaunchOnPad {
            craft: starter_craft(),
        },
    )
    .await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    send_msg(&mut ws, &ClientMessage::ScienceInventory { vessel }).await;
    wait_for(&mut ws, |m| match m {
        ServerMessage::ScienceReports {
            new,
            carried,
            running,
            reason,
            ..
        } => {
            assert!(reason.is_none());
            assert!(
                new.is_empty() && carried.is_empty() && running.is_empty(),
                "reading inventory must not run the pod experiment"
            );
            Some(())
        }
        _ => None,
    })
    .await;
    send_msg(&mut ws, &ClientMessage::RunExperiments { vessel }).await;
    let (new, carried) = wait_for(&mut ws, |m| match m {
        ServerMessage::ScienceReports {
            new,
            carried,
            reason,
            ..
        } => {
            assert!(reason.is_none(), "{reason:?}");
            Some((new, carried))
        }
        _ => None,
    })
    .await;
    let obs = new
        .iter()
        .find(|r| r.experiment == "CrewObservation")
        .expect("crew observation");
    assert_eq!(obs.location, "Kerbin_Landed_KerbinKSC");
    assert_eq!(carried.len(), new.len());

    // A newly launched vessel joins the periodically refreshed graph; a transmit command must not
    // force a graph update and bypass the native link-loss/reconnection cadence.
    service_flight(&mut ws, vessel, |f| f.comm_connected).await;

    // transmitting sends the data reports one by one; each scores as it arrives, and the state follows
    send_msg(&mut ws, &ClientMessage::TransmitScience { vessel }).await;
    wait_for(&mut ws, |m| match m {
        ServerMessage::ScienceSubmitted {
            reports, reason, ..
        } => {
            assert!(reason.is_none(), "{reason:?}");
            assert!(reports.is_empty(), "sending, not sent");
            Some(())
        }
        _ => None,
    })
    .await;
    let data = carried.iter().filter(|r| !r.sample).count();
    let mut earned = 0.0;
    let mut sent = 0;
    // each report takes a few packets of seconds each: give it a while, and say why if it stalls
    let mut last = None;
    for _ in 0..20_000 {
        if sent >= data {
            break;
        }
        match recv(&mut ws).await {
            ServerMessage::ScienceSubmitted {
                reports, earned: e, ..
            } if !reports.is_empty() => {
                sent += reports.len();
                earned += e;
            }
            ServerMessage::Vessels { vessels, .. } => {
                if let Some(t) = vessels
                    .iter()
                    .find(|v| v.id == vessel)
                    .and_then(|v| v.flight.as_ref())
                    .and_then(|f| f.transmitting.clone())
                {
                    last = Some(t);
                }
            }
            _ => {}
        }
    }
    assert_eq!(sent, data, "still sending: {last:?}");
    assert!(earned > 0.0);
    let capacity = wait_for(&mut ws, |m| match m {
        ServerMessage::ScienceState { capacity, .. } => Some(capacity),
        _ => None,
    })
    .await;
    assert!(
        (capacity as f64 - earned).abs() < 1e-3,
        "{capacity} vs {earned}"
    );

    // research: a node we cannot afford is refused with the reason
    send_msg(
        &mut ws,
        &ClientMessage::UnlockTechNode {
            id: "tNode_1v_rockets_03".into(),
        },
    )
    .await;
    let (accepted, reason) = wait_for(&mut ws, |m| match m {
        ServerMessage::TechUnlock {
            accepted, reason, ..
        } => Some((accepted, reason)),
        _ => None,
    })
    .await;
    assert!(!accepted && reason.is_some());

    let first_earned = earned;
    // The same subject can be repeated for a reduced reward.
    send_msg(&mut ws, &ClientMessage::RunExperiments { vessel }).await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::ScienceReports { .. }).then_some(())
    })
    .await;
    send_msg(&mut ws, &ClientMessage::RecoverVessel { vessel }).await;
    let (earned, recovered) = wait_for(&mut ws, |m| match m {
        ServerMessage::ScienceSubmitted {
            earned,
            recovered,
            reason,
            ..
        } => {
            assert!(reason.is_none(), "{reason:?}");
            Some((earned, recovered))
        }
        _ => None,
    })
    .await;
    assert!(
        recovered && earned > 0.0 && earned < first_earned,
        "repeat {earned} vs first {first_earned}"
    );
    // the recovered vessel is gone
    for _ in response_window() {
        if let ServerMessage::Vessels { vessels, .. } = recv(&mut ws).await {
            assert!(vessels.iter().all(|v| v.id != vessel));
            break;
        }
    }
    let _ = player_id;
    // the tech tree and missions are served for the R&D and Mission Control screens
    let tree = http_get_json(&addr, "/tech-tree.json").await;
    assert!(tree.as_array().is_some_and(|a| a.len() > 50));
    let missions = http_get_json(&addr, "/missions.json").await;
    assert!(missions.as_array().is_some_and(|a| a.len() > 40));
}

async fn service_flight(
    ws: &mut Ws,
    vessel: u64,
    mut ready: impl FnMut(&ose_net::FlightReadout) -> bool,
) -> ose_net::FlightReadout {
    wait_for(ws, |m| match m {
        ServerMessage::Vessels { vessels, .. } => vessels
            .into_iter()
            .find(|v| v.id == vessel)
            .and_then(|v| v.flight)
            .filter(|f| ready(f)),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn live_services_packet_charge_and_solar_snapshots_over_websocket() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "services pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Live services".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: vec![],
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    let mut craft = starter_craft();
    craft.parts.truncate(1);
    craft.stages = vec![vec![]];
    let mut antenna = craft.parts[0].clone();
    antenna.guid = "measured-antenna".into();
    antenna.part_id = "antenna_0v_16".into();
    antenna.parent = Some(0);
    antenna.local_position.x = 1.;
    craft.parts.push(antenna);
    send_msg(
        &mut ws,
        &ClientMessage::LaunchOnPad {
            craft: craft.clone(),
        },
    )
    .await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::SetControls {
            vessel,
            throttle: 0.,
            attitude: ose_net::AttitudeMode::Free,
        },
    )
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::DeployAntennas {
            vessel,
            deploy: true,
        },
    )
    .await;
    let before = service_flight(&mut ws, vessel, |f| {
        f.comm_connected && f.antennas.iter().any(|a| a.1)
    })
    .await;
    send_msg(&mut ws, &ClientMessage::RunExperiments { vessel }).await;
    wait_for(&mut ws, |m| match m {
        ServerMessage::ScienceReports { new, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            assert_eq!(new.len(), 1);
            assert_eq!(new[0].experiment, "CrewObservation");
            Some(())
        }
        _ => None,
    })
    .await;
    send_msg(&mut ws, &ClientMessage::TransmitScience { vessel }).await;
    wait_for(&mut ws, |m| match m {
        ServerMessage::ScienceSubmitted {
            reports, reason, ..
        } => {
            assert!(reason.is_none(), "{reason:?}");
            (!reports.is_empty()).then_some(())
        }
        _ => None,
    })
    .await;
    let after = service_flight(&mut ws, vessel, |f| f.transmitting.is_none()).await;
    assert!(
        (before.electric_charge - after.electric_charge - 22.).abs() < 0.001,
        "native 5-unit packet costs 22 EC: {} -> {}",
        before.electric_charge,
        after.electric_charge
    );

    // A second, independently launched instance exposes authored solar nodes and authoritative poses
    // to the client, including a late join rather than only a local deployment click.
    send_msg(&mut ws, &ClientMessage::RecoverVessel { vessel }).await;
    wait_for(&mut ws, |m| match m {
        ServerMessage::ScienceSubmitted {
            recovered: true,
            reason,
            ..
        } => {
            assert!(reason.is_none(), "{reason:?}");
            Some(())
        }
        _ => None,
    })
    .await;
    let mut panel = craft.parts[0].clone();
    panel.guid = "tracking-panel".into();
    panel.part_id = "solararray_2v_accordion".into();
    panel.parent = Some(0);
    panel.local_position.x = 3.;
    craft.parts.push(panel);
    send_msg(&mut ws, &ClientMessage::LaunchOnPad { craft }).await;
    let solar_vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::DeployPanels {
            vessel: solar_vessel,
            deploy: true,
        },
    )
    .await;
    let snapshot = service_flight(&mut ws, solar_vessel, |f| {
        f.solar_panels.iter().any(|p| p.angle_deg.abs() > 0.1)
    })
    .await;
    let p = &snapshot.solar_panels[0];
    assert_eq!(p.part, 2);
    assert!(p.pivot_node.as_ref().is_some_and(|s| !s.is_empty()));
    assert!(p.angle_deg.is_finite() && p.incidence.is_finite() && p.flow_ec_per_s.is_finite());
    let mut observer = connect_ws(&addr).await;
    hello(&mut observer, None, "solar observer").await;
    let late = service_flight(&mut observer, solar_vessel, |f| !f.solar_panels.is_empty()).await;
    assert_eq!(late.solar_panels[0].pivot_node, p.pivot_node);
    assert!(late.solar_panels[0].angle_deg.abs() > 0.1);
}

#[tokio::test]
async fn live_flag_inventory_survives_quickload_and_transport_reconnect() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    let (_, token) = hello(&mut ws, None, "flag pilot").await;
    send_msg(&mut ws, &ClientMessage::JoinCampaign).await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::LaunchOnPad {
            craft: starter_craft(),
        },
    )
    .await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    async fn crew_ack(ws: &mut Ws, accepted: bool) -> Option<u64> {
        wait_for(ws, |m| match m {
            ServerMessage::CrewAck {
                accepted: ok,
                reason,
                new_vessel,
                ..
            } => {
                assert_eq!(ok, accepted, "{reason:?}");
                Some(new_vessel)
            }
            _ => None,
        })
        .await
    }
    send_msg(
        &mut ws,
        &ClientMessage::GoEva {
            vessel,
            kerbal: None,
        },
    )
    .await;
    let eva = crew_ack(&mut ws, true).await.unwrap();
    send_msg(
        &mut ws,
        &ClientMessage::EvaControls {
            vessel: eva,
            run: false,
            jump: true,
            grab: false,
            climb: 0.,
        },
    )
    .await;
    service_flight(&mut ws, eva, |f| f.on_ladder.is_none()).await;
    send_msg(
        &mut ws,
        &ClientMessage::EvaControls {
            vessel: eva,
            run: false,
            jump: false,
            grab: false,
            climb: 0.,
        },
    )
    .await;
    service_flight(&mut ws, eva, |f| {
        f.situation == ose_net::FlightSituation::Landed && f.flag_carried
    })
    .await;
    send_msg(&mut ws, &ClientMessage::PlantFlag { vessel: eva }).await;
    let flag = crew_ack(&mut ws, true).await.unwrap();
    service_flight(&mut ws, eva, |f| !f.flag_carried).await;
    send_msg(&mut ws, &ClientMessage::PlantFlag { vessel: eva }).await;
    crew_ack(&mut ws, false).await;
    for command in [ClientMessage::QuickSave, ClientMessage::QuickLoad] {
        send_msg(&mut ws, &command).await;
        wait_for(&mut ws, |m| match m {
            ServerMessage::SaveAck {
                accepted, reason, ..
            } => {
                assert!(accepted, "{reason:?}");
                Some(())
            }
            _ => None,
        })
        .await;
    }
    ws.close(None).await.unwrap();
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, Some(token), "flag pilot").await;
    service_flight(&mut ws, eva, |f| !f.flag_carried).await;
    send_msg(&mut ws, &ClientMessage::PlantFlag { vessel: eva }).await;
    crew_ack(&mut ws, false).await;
    send_msg(&mut ws, &ClientMessage::TakeFlag { vessel: eva, flag }).await;
    crew_ack(&mut ws, true).await;
    service_flight(&mut ws, eva, |f| f.flag_carried).await;
    send_msg(&mut ws, &ClientMessage::PlantFlag { vessel: eva }).await;
    crew_ack(&mut ws, true).await;
}

#[tokio::test]
async fn teammates_see_who_is_online_and_what_they_fly() {
    let (_server, addr) = spawn_server().await;
    let mut mate = connect_ws(&addr).await;
    let (mate_id, _) = hello(&mut mate, None, "teammate").await;
    send_msg(&mut mate, &ClientMessage::JoinCampaign).await;
    wait_for(&mut mate, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    let mut ws = connect_ws(&addr).await;
    let (pilot, _) = hello(&mut ws, None, "pilot").await;
    send_msg(&mut ws, &ClientMessage::JoinCampaign).await;
    // the teammate hears of the arrival without asking
    let members = wait_for(&mut mate, |m| match m {
        ServerMessage::CampaignState { members, .. } if members.len() == 2 => Some(members),
        _ => None,
    })
    .await;
    assert!(members.iter().all(|m| m.online), "{members:?}");
    send_msg(
        &mut ws,
        &ClientMessage::LaunchOnPad {
            craft: starter_craft(),
        },
    )
    .await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, .. } => vessel,
        _ => None,
    })
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::SetRotation {
            vessel,
            pitch: 0.0,
            yaw: 0.0,
            roll: 0.0,
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::FlightAck { .. }).then_some(())
    })
    .await;
    send_msg(&mut mate, &ClientMessage::CampaignInfo).await;
    let members = wait_for(&mut mate, |m| match m {
        ServerMessage::CampaignState { members, .. } => Some(members),
        _ => None,
    })
    .await;
    let p = members.iter().find(|m| m.player_id == pilot).unwrap();
    assert_eq!(p.flying, Some(vessel));
    // the pilot leaves: the teammate sees them go offline
    drop(ws);
    let members = wait_for(&mut mate, |m| match m {
        ServerMessage::CampaignState { members, .. }
            if members.iter().any(|m| m.player_id == pilot && !m.online) =>
        {
            Some(members)
        }
        _ => None,
    })
    .await;
    assert!(members.iter().any(|m| m.player_id == mate_id && m.online));
}

#[tokio::test]
async fn in_a_coop_campaign_a_teammate_can_fly_the_pilots_craft() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    send_msg(&mut ws, &ClientMessage::JoinCampaign).await;
    let vessel = launch_to_orbit(&mut ws, 120_000.0).await;
    let mut mate = connect_ws(&addr).await;
    hello(&mut mate, None, "teammate").await;
    send_msg(&mut mate, &ClientMessage::JoinCampaign).await;
    // Shared_Vessel_Control is on unless the campaign turns it off
    send_msg(
        &mut mate,
        &ClientMessage::SetRotation {
            vessel,
            pitch: 0.5,
            yaw: 0.0,
            roll: 0.0,
        },
    )
    .await;
    let (accepted, reason) = wait_for(&mut mate, |m| match m {
        ServerMessage::FlightAck {
            vessel: v,
            accepted,
            reason,
        } if v == vessel => Some((accepted, reason)),
        _ => None,
    })
    .await;
    assert!(accepted, "{reason:?}");
    // the teammate pilots it now: the first player rides along, and their commands are refused naming the pilot
    send_msg(&mut ws, &ClientMessage::TakeControl { vessel }).await;
    let (accepted, reason) = wait_for(&mut ws, |m| match m {
        ServerMessage::FlightAck {
            vessel: v,
            accepted,
            reason,
        } if v == vessel => Some((accepted, reason)),
        _ => None,
    })
    .await;
    assert!(!accepted);
    assert_eq!(reason.as_deref(), Some("teammate is piloting it"));
    // the pilot lets go: the first player takes it back
    send_msg(&mut mate, &ClientMessage::ReleaseControl).await;
    let freed = |m: ServerMessage| match m {
        ServerMessage::CampaignState { members, .. }
            if members.iter().all(|m| m.flying.is_none()) =>
        {
            Some(())
        }
        _ => None,
    };
    wait_for(&mut ws, freed).await;
    send_msg(&mut ws, &ClientMessage::TakeControl { vessel }).await;
    let (accepted, reason) = wait_for(&mut ws, |m| match m {
        ServerMessage::FlightAck {
            vessel: v,
            accepted,
            reason,
        } if v == vessel => Some((accepted, reason)),
        _ => None,
    })
    .await;
    assert!(accepted, "{reason:?}");
}

#[tokio::test]
async fn the_tracking_station_destroys_only_your_own_vessel() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    send_msg(&mut ws, &ClientMessage::JoinCampaign).await;
    let vessel = launch_to_orbit(&mut ws, 120_000.0).await;
    let mut mate = connect_ws(&addr).await;
    hello(&mut mate, None, "teammate").await;
    send_msg(&mut mate, &ClientMessage::JoinCampaign).await;
    let ack = |m: ServerMessage| match m {
        ServerMessage::FlightAck {
            vessel: v,
            accepted,
            reason,
        } if v == vessel => Some((accepted, reason)),
        _ => None,
    };
    send_msg(&mut mate, &ClientMessage::DestroyVessel { vessel }).await;
    let (accepted, _) = wait_for(&mut mate, ack).await;
    assert!(!accepted, "a teammate destroyed it");
    // (joining the co-op campaign handed the teammate the controls; leaving gives them back)
    drop(mate);
    let mut destroyed = false;
    for _ in 0..20 {
        send_msg(&mut ws, &ClientMessage::DestroyVessel { vessel }).await;
        let (accepted, reason) = wait_for(&mut ws, ack).await;
        if accepted {
            destroyed = true;
            break;
        }
        assert_eq!(reason.as_deref(), Some("teammate is piloting it"));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(destroyed);
    // the vessel lists sent after the destroy leave it out
    wait_for(&mut ws, |m| match m {
        ServerMessage::Vessels { vessels, .. } if vessels.iter().all(|v| v.id != vessel) => {
            Some(())
        }
        _ => None,
    })
    .await;
}

#[tokio::test]
async fn far_vessels_come_in_brief_until_viewed() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    send_msg(&mut ws, &ClientMessage::JoinCampaign).await;
    let vessel = launch_to_orbit(&mut ws, 120_000.0).await;
    let mut mate = connect_ws(&addr).await;
    hello(&mut mate, None, "teammate").await;
    send_msg(&mut mate, &ClientMessage::JoinCampaign).await;
    // a vessel as one player is sent it: (its part resources listed, whether it came in brief)
    let detail = |m: ServerMessage| match m {
        ServerMessage::Vessels { vessels, .. } => vessels
            .into_iter()
            .find(|v| v.id == vessel)
            .map(|v| (v.flight.map(|f| f.part_resources.len()), v.brief.is_some())),
        _ => None,
    };
    // the player who launched it sees it in full
    let (parts, brief) = wait_for(&mut ws, detail).await;
    assert!(parts.is_some_and(|n| n > 0) && !brief, "{parts:?}");
    // a teammate elsewhere gets it in brief: still listed, with its orbit and situation
    let (parts, brief) = wait_for(&mut mate, detail).await;
    assert!(parts.is_none() && brief, "{parts:?}");
    // once their view follows it, in full
    send_msg(
        &mut mate,
        &ClientMessage::Viewing {
            vessel: Some(vessel),
        },
    )
    .await;
    wait_for(&mut mate, |m| {
        detail(m).filter(|d| d.0.is_some_and(|n| n > 0))
    })
    .await;
}

#[tokio::test]
async fn a_pad_launch_lights_while_a_teammate_is_connected() {
    let (_server, addr) = spawn_server().await;
    // a teammate joins the campaign and sits there
    let mut mate = connect_ws(&addr).await;
    hello(&mut mate, None, "teammate").await;
    send_msg(&mut mate, &ClientMessage::JoinCampaign).await;
    wait_for(&mut mate, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    send_msg(&mut ws, &ClientMessage::JoinCampaign).await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::LaunchOnPad {
            craft: starter_craft(),
        },
    )
    .await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    // throttle up, let the server run a moment, then the first stage press
    send_msg(
        &mut ws,
        &ClientMessage::SetControls {
            vessel,
            throttle: 1.0,
            attitude: ose_net::AttitudeMode::Up,
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    send_msg(&mut ws, &ClientMessage::Stage { vessel }).await;
    let mut lifted = false;
    for _ in 0..300 {
        // keep the teammate's socket drained
        while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(1), mate.next()).await {}
        if let ServerMessage::Vessels { vessels, .. } = recv(&mut ws).await {
            // a snapshot sent before the launch landed, or one without the craft's flight readout yet
            // (the stream is a broadcast, not a reply), says nothing: wait for the next
            let Some(f) = vessels
                .iter()
                .find(|v| v.id == vessel)
                .and_then(|v| v.flight.clone())
            else {
                continue;
            };
            assert_eq!(f.stage, 0, "the press must not drop the engine stage");
            eprintln!(
                "TT {:?} alt {:.1} thr {} thrust {:.1} prop {:.2} ctl {}",
                f.situation, f.altitude_m, f.throttle, f.thrust_kn, f.propellant_t, f.has_control
            );
            if f.situation == ose_net::FlightSituation::Flying && f.altitude_m > 130.0 {
                assert!(f.thrust_kn > 0.0);
                lifted = true;
                break;
            }
        }
    }
    assert!(lifted, "the starter rocket did not lift off");
}

#[tokio::test]
async fn crafts_with_nothing_staged_launch() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "driver").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Stock craft sandbox".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: vec![],
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { created: true, .. }).then_some(())
    })
    .await;
    let crafts: Vec<ose_data::craft::Craft> =
        serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
    for (name, site) in [
        ("Inquisitive Rover", "LaunchPad_1"),
        ("KSS Hub", "LaunchPad_2"),
    ] {
        let craft = crafts.iter().find(|c| c.name == name).unwrap().clone();
        send_msg(
            &mut ws,
            &ClientMessage::LaunchAt {
                craft,
                site: Some(site.into()),
                crew: None,
            },
        )
        .await;
        let (vessel, reason) = wait_for(&mut ws, |m| match m {
            ServerMessage::CraftLaunched { vessel, reason, .. } => Some((vessel, reason)),
            _ => None,
        })
        .await;
        assert!(vessel.is_some(), "{name}: {reason:?}");
    }
}

#[tokio::test]
async fn a_craft_launched_into_orbit_lights_nothing_until_staged() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "driver").await;
    let crafts: Vec<ose_data::craft::Craft> =
        serde_json::from_str(include_str!("../../../assets/own/stock-craft.json")).unwrap();
    // the Kerbal K2's first stage is four Thumper solid boosters, which cannot be throttled down
    let craft = crafts
        .iter()
        .find(|c| c.name == "Kerbal K2")
        .unwrap()
        .clone();
    send_msg(
        &mut ws,
        &ClientMessage::LaunchCraft {
            craft,
            altitude_m: 200_000.0,
        },
    )
    .await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    let mut masses = Vec::new();
    for _ in response_window() {
        if let ServerMessage::Vessels { vessels, .. } = recv(&mut ws).await {
            let Some(f) = vessels
                .iter()
                .find(|v| v.id == vessel)
                .and_then(|v| v.flight.as_ref())
            else {
                continue;
            };
            assert_eq!(f.thrust_kn, 0.0, "nothing burns before the first stage");
            assert!(f.firing_engines.is_empty(), "{:?}", f.firing_engines);
            masses.push(f.mass_t);
            if masses.len() >= 5 {
                break;
            }
        }
    }
    assert!(masses.len() >= 5);
    assert!(
        masses.iter().all(|m| (m - masses[0]).abs() < 1e-9),
        "{masses:?}"
    );
}

#[tokio::test]
async fn a_vab_built_rocket_sits_still_on_the_pad_and_lifts_off() {
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Pad".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    // as the editor sends it: the tank lists its mixture (Methalox), the engine is in stage 1
    let mut craft = starter_craft();
    craft.parts[1].resources = vec![ose_data::craft::StoredResource {
        resource: "Methalox".into(),
        stored_units: 1.0,
        capacity_units: 1.0,
    }];
    craft.parts[0].resources = vec![ose_data::craft::StoredResource {
        resource: "ElectricCharge".into(),
        stored_units: 50.0,
        capacity_units: 50.0,
    }];
    craft.parts[2].stage_index = 1;
    send_msg(&mut ws, &ClientMessage::LaunchOnPad { craft }).await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    let flight = |m: ServerMessage| match m {
        ServerMessage::Vessels { vessels, .. } => vessels
            .iter()
            .find(|v| v.id == vessel)
            .and_then(|v| v.flight.clone()),
        _ => None,
    };
    // throttle up (Z): still on the pad, standing still, before the stage press
    send_msg(
        &mut ws,
        &ClientMessage::SetControls {
            vessel,
            throttle: 1.0,
            attitude: ose_net::AttitudeMode::Up,
        },
    )
    .await;
    let first = wait_for(&mut ws, flight).await;
    assert!(
        first.propellant_t > 0.5,
        "the tank is full: {} t",
        first.propellant_t
    );
    // the flight staging stack: the Swivel's stage at the pad, Kerbin gravity and sea-level air
    let st = first
        .stage_list
        .iter()
        .find(|s| s.thrust_kn > 0.0)
        .expect("an engine stage");
    assert!(
        st.twr_now > 1.0 && st.thrust_now_kn < st.thrust_kn,
        "{st:?}"
    );
    assert!(st.delta_v_now_mps > 0.0 && st.delta_v_now_mps < st.delta_v_vacuum_mps);
    assert!(first.delta_v_now_mps > 0.0);
    let (mut lo, mut hi) = (f64::MAX, f64::MIN);
    for _ in 0..20 {
        let f = wait_for(&mut ws, flight).await;
        assert_eq!(f.situation, ose_net::FlightSituation::Landed, "{f:?}");
        lo = lo.min(f.altitude_m);
        hi = hi.max(f.altitude_m);
        assert!(
            f.flex.is_empty() && f.vertical_speed_mps.abs() < 1e-6,
            "{f:?}"
        );
    }
    assert!(
        hi - lo < 0.01,
        "standing still on the pad: {lo:.3}..{hi:.3} m"
    );
    send_msg(&mut ws, &ClientMessage::Stage { vessel }).await;
    let mut lifted = false;
    for _ in 0..300 {
        let f = wait_for(&mut ws, flight).await;
        if f.situation == ose_net::FlightSituation::Flying && f.altitude_m > first.altitude_m + 30.0
        {
            assert!(f.thrust_kn > 0.0);
            lifted = true;
            break;
        }
    }
    assert!(lifted, "the rocket did not lift off");
}

#[tokio::test]
async fn quicksave_quickload_and_revert_put_the_campaign_back() {
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    let mut ws = connect_ws(&addr).await;
    let (me, _) = hello(&mut ws, None, "pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Saves".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    let ack = |m: ServerMessage| match m {
        ServerMessage::SaveAck {
            action,
            accepted,
            reason,
            craft,
        } => Some((action, accepted, reason, craft)),
        _ => None,
    };
    let launched = |m: ServerMessage| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    };
    // Vessels snapshots until `pick` holds for the player's vessels
    async fn until(ws: &mut Ws, me: u64, pick: impl Fn(&[ose_net::VesselState]) -> bool) {
        wait_for(ws, |m| match m {
            ServerMessage::Vessels { vessels, .. } => {
                let mine: Vec<_> = vessels
                    .into_iter()
                    .filter(|v| v.owner == Some(me))
                    .collect();
                pick(&mine).then_some(())
            }
            _ => None,
        })
        .await
    }
    let on_pad = |vs: &[ose_net::VesselState]| vs.iter().any(|v| v.name == "Starter");
    // nothing to revert to yet
    send_msg(&mut ws, &ClientMessage::RevertToLaunch).await;
    let (_, ok, reason, _) = wait_for(&mut ws, ack).await;
    assert!(!ok && reason.is_some());
    // quicksave with only the probe, launch, quickload: the rocket is gone
    send_msg(&mut ws, &ClientMessage::QuickSave).await;
    assert!(wait_for(&mut ws, ack).await.1);
    send_msg(
        &mut ws,
        &ClientMessage::LaunchOnPad {
            craft: starter_craft(),
        },
    )
    .await;
    let rocket = wait_for(&mut ws, launched).await;
    until(&mut ws, me, on_pad).await;
    send_msg(&mut ws, &ClientMessage::QuickLoad).await;
    let (action, ok, reason, _) = wait_for(&mut ws, ack).await;
    assert!(ok, "{reason:?}");
    assert_eq!(action, ose_net::SaveAction::QuickLoad);
    until(&mut ws, me, |vs| !on_pad(vs)).await;
    // launch and fly: revert to launch puts it back on the pad, unlit
    send_msg(
        &mut ws,
        &ClientMessage::LaunchOnPad {
            craft: starter_craft(),
        },
    )
    .await;
    let rocket2 = wait_for(&mut ws, launched).await;
    let _ = rocket;
    send_msg(
        &mut ws,
        &ClientMessage::SetControls {
            vessel: rocket2,
            throttle: 1.0,
            attitude: ose_net::AttitudeMode::Up,
        },
    )
    .await;
    send_msg(&mut ws, &ClientMessage::Stage { vessel: rocket2 }).await;
    until(&mut ws, me, |vs| {
        vs.iter()
            .any(|v| v.id == rocket2 && v.flight.as_ref().is_some_and(|f| f.altitude_m > 200.0))
    })
    .await;
    send_msg(&mut ws, &ClientMessage::RevertToLaunch).await;
    let (_, ok, reason, _) = wait_for(&mut ws, ack).await;
    assert!(ok, "{reason:?}");
    until(&mut ws, me, |vs| {
        vs.iter().any(|v| {
            v.id == rocket2
                && v.flight.as_ref().is_some_and(|f| {
                    f.situation == ose_net::FlightSituation::Landed && f.thrust_kn == 0.0
                })
        })
    })
    .await;
    // revert to the editor: the rocket is gone and its craft comes back
    send_msg(&mut ws, &ClientMessage::RevertToEditor).await;
    let (_, ok, reason, craft) = wait_for(&mut ws, ack).await;
    assert!(ok, "{reason:?}");
    assert_eq!(craft.map(|c| c.name), Some("Starter".into()));
    until(&mut ws, me, |vs| !on_pad(vs)).await;
}

#[tokio::test]
async fn the_editor_gets_a_stage_report_with_sea_level_twr() {
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "builder").await;
    send_msg(
        &mut ws,
        &ClientMessage::StageReport {
            craft: starter_craft(),
        },
    )
    .await;
    let (stages, dv, com, cot, dir) = wait_for(&mut ws, |m| match m {
        ServerMessage::StageReport {
            stages,
            delta_v_vacuum_mps,
            com_m,
            cot_m,
            thrust_dir,
            col_m,
        } => {
            assert_eq!(
                col_m,
                ose_math::DVec3::ZERO,
                "no wings on the starter rocket"
            );
            Some((stages, delta_v_vacuum_mps, com_m, cot_m, thrust_dir))
        }
        _ => None,
    })
    .await;
    // the stack hangs below the pod: mass between pod and engine, thrust at the engine pushing up
    assert!(com.y < 0.0 && com.y > -2.2, "{com:?}");
    assert!((cot.y + 2.2).abs() < 1e-6, "{cot:?}");
    assert!(dir.y > 0.99, "{dir:?}");
    assert!(dv > 500.0, "{dv} m/s");
    let s = stages
        .iter()
        .find(|s| s.thrust_kn > 0.0)
        .expect("an engine stage");
    // the Swivel loses some thrust at sea level, and lifts the starter rocket
    assert!(
        s.thrust_asl_kn > 0.5 * s.thrust_kn && s.thrust_asl_kn < s.thrust_kn,
        "{s:?}"
    );
    assert!(s.twr_asl > 1.0, "{s:?}");
}

#[tokio::test]
async fn resuming_the_shared_campaign_brings_back_its_mode_and_tech_tree() {
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    // someone starts a sandbox straight away (nobody ever joined the shared campaign) and leaves
    let mut a = connect_ws(&addr).await;
    let (_, original_token) = hello(&mut a, None, "a").await;
    send_msg(
        &mut a,
        &ClientMessage::CreateSession {
            name: "Box".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut a, |m| {
        matches!(m, ServerMessage::CampaignState { created: true, .. }).then_some(())
    })
    .await;
    drop(a);
    tokio::time::sleep(Duration::from_millis(300)).await;
    // a new page resumes the shared campaign and asks for its science
    let mut b = connect_ws(&addr).await;
    hello(&mut b, Some(original_token), "a").await;
    send_msg(&mut b, &ClientMessage::ListSessions).await;
    let list = wait_for(&mut b, |m| match m {
        ServerMessage::SessionList { sessions } => Some(sessions),
        _ => None,
    })
    .await;
    let shared = list
        .iter()
        .find(|x| x.name == "Shared campaign")
        .expect("listed")
        .id
        .clone();
    send_msg(&mut b, &ClientMessage::SelectSession { id: shared }).await;
    let mode = wait_for(&mut b, |m| match m {
        ServerMessage::CampaignState { mode, .. } => Some(mode),
        ServerMessage::Rejected { reason } => panic!("{reason}"),
        _ => None,
    })
    .await;
    assert_eq!(mode, ose_net::SessionMode::Exploration);
    send_msg(&mut b, &ClientMessage::ScienceInfo).await;
    let tree = wait_for(&mut b, |m| match m {
        ServerMessage::ScienceState { tech_tree, .. } => Some(tech_tree),
        _ => None,
    })
    .await;
    assert!(tree, "an exploration campaign has its tech tree");
}

#[tokio::test]
async fn a_plane_launched_on_the_runway_lies_level_facing_down_it() {
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    let sites = wait_for(&mut ws, |m| match m {
        ServerMessage::LaunchSites { sites } => Some(sites),
        _ => None,
    })
    .await;
    let ids: Vec<&str> = sites.iter().map(|x| x.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "LaunchPad_1",
            "LaunchPad_2",
            "LaunchPad_3",
            "LaunchPad_4",
            "Runway_1"
        ]
    );
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Planes".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    send_msg(&mut ws, &ClientMessage::CraftList).await;
    let jet = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftList { crafts } => crafts
            .iter()
            .find(|c| c.name == "Stock04_Jet")
            .map(|c| c.id),
        _ => None,
    })
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::LaunchSavedAt {
            id: jet,
            site: Some("Runway_1".into()),
            crew: None,
        },
    )
    .await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    let sites = wait_for(&mut ws, |m| match m {
        ServerMessage::LaunchSites { sites } if sites.iter().any(|s| s.occupied_by.is_some()) => {
            Some(sites)
        }
        _ => None,
    })
    .await;
    let runway = sites.iter().find(|s| s.id == "Runway_1").unwrap();
    assert_eq!(runway.occupied_by.as_deref(), Some("pilot"));
    // the vessel standing there, so its owner can fly it again or recover it from the launch dialog
    assert_eq!(runway.occupant, Some(vessel));
    assert!(runway
        .occupant_name
        .as_deref()
        .is_some_and(|n| !n.is_empty()));
    assert!(sites
        .iter()
        .filter(|s| !s.runway)
        .all(|s| s.occupied_by.is_none()));
    // A second connection cannot roll another craft onto the occupied spawn.
    let mut other = connect_ws(&addr).await;
    hello(&mut other, None, "other pilot").await;
    send_msg(
        &mut other,
        &ClientMessage::LaunchSavedAt {
            id: jet,
            site: Some("Runway_1".into()),
            crew: None,
        },
    )
    .await;
    wait_for(&mut other, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(vessel.is_none());
            assert!(reason.unwrap().contains("in use by pilot"));
            Some(())
        }
        _ => None,
    })
    .await;
    // body positions from the snapshot, then the vessel from the vessels list sent with it
    let mut bodies = Vec::new();
    let (f, up) = wait_for(&mut ws, |m| match m {
        ServerMessage::Snapshot { bodies: b, .. } => {
            bodies = b;
            None
        }
        ServerMessage::Vessels { vessels, .. } if !bodies.is_empty() => {
            vessels.iter().find(|v| v.id == vessel).and_then(|v| {
                let body = bodies[v.reference_body as usize].position_m;
                v.flight
                    .clone()
                    .map(|f| (f, (v.position_m - body).normalized()))
            })
        }
        _ => None,
    })
    .await;
    assert_eq!(f.situation, ose_net::FlightSituation::Landed);
    assert!(
        f.facing.dot(up).abs() < 0.05,
        "nose level: {:?} up {up:?}",
        f.facing
    );
    assert!(f.roll_ref.dot(up) < -0.95, "belly down: {:?}", f.roll_ref);
    // standing, the nose would be the local up; lying level its belly (+Z, the roll reference) points
    // straight down and the nose across it
    assert!(
        f.facing.dot(f.roll_ref).abs() < 0.05,
        "nose level: {:?} roll {:?}",
        f.facing,
        f.roll_ref
    );
    assert!(!f.tipped);
    assert!(f.jet);
    // a bad site is refused
    send_msg(
        &mut ws,
        &ClientMessage::LaunchSavedAt {
            id: jet,
            site: Some("Moon".into()),
            crew: None,
        },
    )
    .await;
    let reason = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { reason, .. } => reason,
        _ => None,
    })
    .await;
    assert!(reason.contains("no launch site"), "{reason}");
}

#[tokio::test]
async fn every_launch_site_stands_the_craft_on_the_drawn_campus() {
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Sites".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    // where the client draws each spawn (ksc_pose over the KSC scene), metres above sea level: a flat
    // campus on a round world stands higher off the sphere further from pad 1
    for (site, deck) in [
        ("LaunchPad_1", 110.0),
        ("LaunchPad_2", 115.35),
        ("LaunchPad_3", 119.15),
        ("LaunchPad_4", 133.95),
        ("Runway_1", 126.28),
    ] {
        send_msg(
            &mut ws,
            &ClientMessage::LaunchAt {
                craft: starter_craft(),
                site: Some(site.into()),
                crew: None,
            },
        )
        .await;
        let vessel = wait_for(&mut ws, |m| match m {
            ServerMessage::CraftLaunched { vessel, reason, .. } => {
                assert!(reason.is_none(), "{reason:?}");
                vessel
            }
            _ => None,
        })
        .await;
        let f = wait_for(&mut ws, |m| match m {
            ServerMessage::Vessels { vessels, .. } => vessels
                .iter()
                .find(|v| v.id == vessel)
                .and_then(|v| v.flight.clone()),
            _ => None,
        })
        .await;
        // the starter rocket's centre of mass stands a couple of metres over the deck
        let above = f.altitude_m - deck;
        assert!(
            (0.5..6.0).contains(&above),
            "{site}: centre of mass {above:.2} m over the deck ({} m)",
            f.altitude_m
        );
    }
}

#[tokio::test]
async fn the_roster_lists_the_astronauts_and_a_launch_takes_the_chosen_crew() {
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Crew".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    let roster = |m: ServerMessage| match m {
        ServerMessage::KerbalRoster { kerbals } => Some(kerbals),
        _ => None,
    };
    send_msg(&mut ws, &ClientMessage::KerbalRoster).await;
    let kerbals = wait_for(&mut ws, roster).await;
    assert_eq!(kerbals.len(), 8, "a new campaign hires eight");
    assert_eq!(kerbals[0].name, "Jebediah Kerman");
    assert!(kerbals[0].veteran && kerbals[3].veteran && !kerbals[4].veteran);
    assert!(kerbals
        .iter()
        .all(|k| k.status == ose_net::KerbalStatus::Available));
    assert!(kerbals[0]
        .looks
        .iter()
        .any(|(k, v)| k == "HAIRSTYLE" && v == "HAIR_JEB"));
    let launch = |crew: Option<Vec<String>>| ClientMessage::LaunchAt {
        craft: starter_craft(),
        site: Some("LaunchPad_2".into()),
        crew,
    };
    let launched = |m: ServerMessage| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => Some((vessel, reason)),
        _ => None,
    };
    // Bill flies the pod
    send_msg(
        &mut ws,
        &ClientMessage::LaunchAt {
            craft: starter_craft(),
            site: Some("LaunchPad_1".into()),
            crew: Some(vec!["Bill Kerman".into()]),
        },
    )
    .await;
    let (vessel, reason) = wait_for(&mut ws, launched).await;
    assert!(reason.is_none(), "{reason:?}");
    let vessel = vessel.unwrap();
    // the roster comes by itself once it changes
    let kerbals = wait_for(&mut ws, |m| {
        roster(m).filter(|ks| {
            ks.iter().any(|k| {
                k.name == "Bill Kerman" && k.status == ose_net::KerbalStatus::Assigned { vessel }
            })
        })
    })
    .await;
    assert!(kerbals
        .iter()
        .filter(|k| k.name != "Bill Kerman")
        .all(|k| k.status == ose_net::KerbalStatus::Available));
    // he cannot fly two rockets, and strangers are not on the roster
    send_msg(&mut ws, &launch(Some(vec!["Bill Kerman".into()]))).await;
    let (_, reason) = wait_for(&mut ws, launched).await;
    assert!(reason.unwrap().contains("not available"));
    send_msg(&mut ws, &launch(Some(vec!["Nobody Kerman".into()]))).await;
    let (_, reason) = wait_for(&mut ws, launched).await;
    assert!(reason.unwrap().contains("not on the roster"));
    // nobody chosen: the first free one in roster order
    send_msg(&mut ws, &launch(None)).await;
    let (second, _) = wait_for(&mut ws, launched).await;
    let second = second.unwrap();
    wait_for(&mut ws, |m| {
        roster(m).filter(|ks| {
            ks.iter().any(|k| {
                k.name == "Jebediah Kerman"
                    && k.status == ose_net::KerbalStatus::Assigned { vessel: second }
            })
        })
    })
    .await;
}

async fn http_get_json(addr: &str, path: &str) -> serde_json::Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n").expect("http response");
    assert!(
        head.starts_with("HTTP/1.0 200") || head.starts_with("HTTP/1.1 200"),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase().contains("application/json"),
        "{head}"
    );
    serde_json::from_str(body).expect("json body")
}

async fn http_get_raw(addr: &str, path: &str) -> (String, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).to_string();
    match text.split_once("\r\n\r\n") {
        Some((h, b)) => (h.to_string(), b.to_string()),
        None => (text, String::new()),
    }
}

#[tokio::test]
async fn assets_dir_is_served_with_long_cache() {
    let dir = std::env::temp_dir().join(format!("ose-assets-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("parts")).unwrap();
    std::fs::write(dir.join("parts/pod.glb"), b"glTF-binary-bytes").unwrap();
    let dir_s = dir.to_str().unwrap().to_string();
    let args = ["--db", ":memory:", "--save", "none", "--assets-dir", &dir_s];
    let (_server, addr) = spawn_server_with(&args, None).await;
    let (head, body) = http_get_raw(&addr, "/assets/parts/pod.glb").await;
    assert!(head.contains(" 200 "), "{head}");
    assert!(
        head.to_ascii_lowercase().contains("max-age=86400"),
        "{head}"
    );
    assert_eq!(body, "glTF-binary-bytes");
    let (head, _) = http_get_raw(&addr, "/assets/parts/missing.glb").await;
    assert!(head.contains(" 404 "), "{head}");
    let (head, _) = http_get_raw(&addr, "/assets/").await;
    assert!(
        !head.contains(" 200 ") || head.contains(" 404 "),
        "no index fallback: {head}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn parts_catalog_route_serves_geometry() {
    let (_server, addr) = spawn_server().await;
    let parts = http_get_json(&addr, "/parts.json").await;
    let arr = parts.as_array().expect("array");
    assert!(arr.len() >= 400, "parts {}", arr.len());
    let terrier = arr
        .iter()
        .find(|p| p["id"] == "engine_1v_methalox_terrier")
        .expect("terrier");
    assert_eq!(terrier["has_engine"], true);
    assert_eq!(terrier["is_decoupler"], false);
    assert!(terrier["size_m"]["x"].as_f64().unwrap() > 0.5, "{terrier}");
    assert!(terrier["attach_nodes"].as_array().unwrap().len() >= 2);
    assert_eq!(terrier["engines"][0]["max_thrust_kn"], 60.0);
    assert_eq!(terrier["engines"][0]["isp_vacuum_s"], 335.0);
    assert_eq!(terrier["attach_rules"]["stack"], true);
    let tank = arr
        .iter()
        .find(|p| {
            !p["resource_containers"].as_array().unwrap().is_empty() && p["category"] == "FuelTank"
        })
        .expect("a fuel tank with containers");
    assert!(
        tank["resource_containers"][0]["capacity_units"]
            .as_f64()
            .unwrap()
            > 0.0
    );
    assert!(arr.iter().any(|p| p["is_decoupler"] == true));
    let res = http_get_json(&addr, "/resources.json").await;
    assert!(res
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["id"] == "Methalox"));
}

#[tokio::test]
async fn stale_guests_are_swept_but_members_stay() {
    let args = [
        "--db",
        ":memory:",
        "--save",
        "none",
        "--guest-ttl-s",
        "1",
        "--guest-sweep-s",
        "0.3",
    ];
    let (_server, addr) = spawn_server_with(&args, None).await;
    let mut g = connect_ws(&addr).await;
    let (guest_id, guest_token) = raw_hello(&mut g, None, "e2e pilot").await;
    // leave properly and wait for the server to let go: it marks the guest seen when the session ends, and a
    // late end would restart the guest's time to live after the sweep below is due
    let _ = g.close(None).await;
    while let Some(Ok(_)) = g.next().await {}
    drop(g);
    let t0 = std::time::Instant::now();
    let mut m = connect_ws(&addr).await;
    let (member_id, _) = hello(&mut m, None, "josh").await;
    m.send(Message::Binary(
        ose_net::encode(&ClientMessage::JoinCampaign)
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    launch_to_orbit(&mut m, 110_000.0).await;
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let mut checked = false;
    for _ in response_window() {
        if let ServerMessage::Vessels { vessels, .. } = recv(&mut m).await {
            if vessels.iter().all(|v| v.owner != Some(guest_id)) {
                assert!(vessels.iter().any(|v| v.owner == Some(member_id)));
                checked = true;
                break;
            }
        }
    }
    assert!(checked, "member craft must remain");
    let mut expired = connect_ws(&addr).await;
    send_msg(
        &mut expired,
        &ClientMessage::Hello {
            protocol: PROTOCOL_VERSION,
            token: Some(guest_token),
            display_name: "expired".into(),
        },
    )
    .await;
    let got = recv(&mut expired).await;
    assert!(
        matches!(got, ServerMessage::Rejected { .. }),
        "{got:?} after {:?}",
        t0.elapsed()
    );
}

#[tokio::test]
async fn campaigns_can_be_left_resumed_and_started_again() {
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    let mut ws = connect_ws(&addr).await;
    let (me, _) = hello(&mut ws, None, "josh").await;
    let create = |name: &str| ClientMessage::CreateSession {
        name: name.into(),
        mode: ose_net::SessionMode::Sandbox,
        difficulty: Vec::new(),
    };
    let state = |m: ServerMessage| match m {
        ServerMessage::CampaignState {
            id,
            name,
            created,
            you_are_member,
            ..
        } => Some((id, name, created, you_are_member)),
        ServerMessage::Rejected { reason } => panic!("rejected: {reason}"),
        _ => None,
    };
    let listed = |m: ServerMessage| match m {
        ServerMessage::SessionList { sessions } => Some(sessions),
        _ => None,
    };
    // start one, leave it: it stays on the list
    send_msg(&mut ws, &create("Alpha")).await;
    let (alpha, name, created, member) = wait_for(&mut ws, state).await;
    assert!(created && member && name == "Alpha");
    send_msg(&mut ws, &ClientMessage::LeaveSession).await;
    let list = wait_for(&mut ws, listed).await;
    assert!(list
        .iter()
        .any(|x| x.id == alpha && x.name == "Alpha" && x.players == 0));
    // start another: both are listed, the new one first
    send_msg(&mut ws, &create("Beta")).await;
    let (beta, name, created, member) = wait_for(&mut ws, state).await;
    assert!(created && member && name == "Beta" && beta != alpha);
    send_msg(&mut ws, &ClientMessage::ListSessions).await;
    let list = wait_for(&mut ws, listed).await;
    let names: Vec<&str> = list.iter().map(|x| x.name.as_str()).collect();
    assert_eq!(names[0], "Beta", "{names:?}");
    assert!(names.contains(&"Alpha"), "{names:?}");
    // resume the first: its own state comes back
    send_msg(&mut ws, &ClientMessage::SelectSession { id: alpha.clone() }).await;
    let (id, name, _, member) = wait_for(&mut ws, state).await;
    assert_eq!((id.as_str(), name.as_str()), (alpha.as_str(), "Alpha"));
    assert!(member);
    // a teammate who never played Alpha resumes it with nothing handed out, and flies their own craft there
    let mut late = connect_ws(&addr).await;
    let (late_id, _) = hello(&mut late, None, "bob").await;
    send_msg(
        &mut late,
        &ClientMessage::SelectSession { id: alpha.clone() },
    )
    .await;
    let (id, _, _, _) = wait_for(&mut late, state).await;
    assert_eq!(id, alpha, "every CampaignState carries the campaign id");
    launch_to_orbit(&mut late, 100_000.0).await;
    wait_for(&mut late, |m| match m {
        ServerMessage::Vessels { vessels, .. } => vessels
            .iter()
            .any(|v| v.owner == Some(late_id))
            .then_some(()),
        _ => None,
    })
    .await;
    drop(late);
    // starting another campaign while a teammate plays this one opens a second room: both run at once
    let mut mate = connect_ws(&addr).await;
    hello(&mut mate, None, "val").await;
    send_msg(&mut mate, &ClientMessage::JoinCampaign).await;
    wait_for(&mut mate, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    send_msg(&mut ws, &create("Gamma")).await;
    // (skipping the Alpha state pushed when val joined)
    let (gamma, name, created, member) = wait_for(&mut ws, |m| state(m).filter(|s| s.2)).await;
    assert!(created && member && name == "Gamma" && gamma != alpha);
    send_msg(&mut mate, &ClientMessage::ListSessions).await;
    let list = wait_for(&mut mate, listed).await;
    let players = |id: &str| list.iter().find(|x| x.id == id).map(|x| x.players);
    assert_eq!(players(&alpha), Some(1), "val still plays Alpha: {list:?}");
    assert_eq!(
        players(&gamma),
        None,
        "val cannot see the unshared Gamma campaign: {list:?}"
    );
    // val's campaign is untouched
    send_msg(&mut mate, &ClientMessage::CampaignInfo).await;
    let (id, _, _, member) = wait_for(&mut mate, state).await;
    assert_eq!(id, alpha);
    assert!(member);
    let _ = me;
}

#[tokio::test]
async fn two_players_play_two_campaigns_at_once() {
    let (_server, addr) = spawn_server().await;
    let state = |m: ServerMessage| match m {
        ServerMessage::CampaignState { id, name, .. } => Some((id, name)),
        ServerMessage::Rejected { reason } => panic!("rejected: {reason}"),
        _ => None,
    };
    let create = |name: &str| ClientMessage::CreateSession {
        name: name.into(),
        mode: ose_net::SessionMode::Sandbox,
        difficulty: Vec::new(),
    };
    // a bot plays the server's campaign
    let mut bot = connect_ws(&addr).await;
    let (bot_id, _) = hello(&mut bot, None, "bot").await;
    send_msg(&mut bot, &ClientMessage::JoinCampaign).await;
    let (shared, _) = wait_for(&mut bot, state).await;
    // josh starts his own while the bot plays
    let mut josh = connect_ws(&addr).await;
    let (josh_id, _) = hello(&mut josh, None, "josh").await;
    send_msg(&mut josh, &create("Josh's")).await;
    let (mine, name) = wait_for(&mut josh, state).await;
    assert_eq!(name, "Josh's");
    assert_ne!(mine, shared);
    // each flies in their own universe: neither sees the other's craft
    let josh_vessel = launch_to_orbit(&mut josh, 100_000.0).await;
    let bot_vessel = launch_to_orbit(&mut bot, 120_000.0).await;
    for (ws, own, other) in [(&mut josh, josh_id, bot_id), (&mut bot, bot_id, josh_id)] {
        let owners = wait_for(ws, |m| match m {
            ServerMessage::Vessels { vessels, .. }
                if vessels.iter().any(|v| v.owner == Some(own)) =>
            {
                Some(vessels.iter().map(|v| v.owner).collect::<Vec<_>>())
            }
            _ => None,
        })
        .await;
        assert!(!owners.contains(&Some(other)), "{owners:?}");
    }
    let _ = (josh_vessel, bot_vessel);
    // the bot can come over to josh's campaign
    invite(&mut josh, &mut bot, &mine).await;
    send_msg(&mut bot, &ClientMessage::SelectSession { id: mine.clone() }).await;
    let (id, _) = wait_for(&mut bot, state).await;
    assert_eq!(id, mine);
    wait_for(&mut bot, |m| match m {
        ServerMessage::Vessels { vessels, .. } => vessels
            .iter()
            .any(|v| v.owner == Some(josh_id))
            .then_some(()),
        _ => None,
    })
    .await;
    // and the campaign it left goes back on the shelf, still listed
    send_msg(&mut josh, &ClientMessage::ListSessions).await;
    let list = wait_for(&mut josh, |m| match m {
        ServerMessage::SessionList { sessions } => Some(sessions),
        _ => None,
    })
    .await;
    let players = |id: &str| list.iter().find(|x| x.id == id).map(|x| x.players);
    assert_eq!(players(&mine), Some(2), "{list:?}");
    assert!(players(&shared).is_some(), "{list:?}");
}

async fn raw_hello(ws: &mut Ws, token: Option<String>, name: &str) -> (u64, String) {
    let hello = ClientMessage::Hello {
        protocol: PROTOCOL_VERSION,
        token,
        display_name: name.into(),
    };
    ws.send(Message::Binary(ose_net::encode(&hello).unwrap().into()))
        .await
        .unwrap();
    match recv(ws).await {
        ServerMessage::Welcome {
            player_id, token, ..
        } => (player_id, token),
        other => panic!("expected Welcome, got {other:?}"),
    }
}

// Gameplay tests explicitly establish a shared test campaign and invite later accounts.
// Authentication/access tests use raw_hello (or campaign_access.rs) without this fixture.
type TestCampaigns = std::sync::Mutex<std::collections::HashMap<String, (String, String, String)>>;
static TEST_CAMPAIGNS: std::sync::OnceLock<TestCampaigns> = std::sync::OnceLock::new();
async fn hello(ws: &mut Ws, token: Option<String>, name: &str) -> (u64, String) {
    let identity = raw_hello(ws, token, name).await;
    establish_test_campaign(ws, &identity.1, name).await;
    identity
}
async fn invite(owner: &mut Ws, guest: &mut Ws, id: &str) {
    send_msg(owner, &ClientMessage::ShareSession { id: id.into() }).await;
    let code = wait_for(owner, |m| match m {
        ServerMessage::SessionShareCode { code, .. } => Some(code),
        _ => None,
    })
    .await;
    send_msg(guest, &ClientMessage::JoinSessionCode { code }).await;
    wait_for(guest, |m| {
        matches!(m, ServerMessage::SessionJoined { .. }).then_some(())
    })
    .await;
    wait_for(guest, |m| {
        matches!(m, ServerMessage::SessionList { .. }).then_some(())
    })
    .await;
}
async fn establish_test_campaign(ws: &mut Ws, token: &str, name: &str) {
    let addr = match ws.get_ref() {
        tokio_tungstenite::MaybeTlsStream::Plain(stream) => stream.peer_addr().unwrap().to_string(),
        _ => unreachable!(),
    };
    let fixture = TEST_CAMPAIGNS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(&addr)
        .cloned();
    if let Some((owner_token, initial_id, owner_name)) = fixture {
        let mut owner = connect_ws(&addr).await;
        raw_hello(&mut owner, Some(owner_token), &owner_name).await;
        send_msg(&mut owner, &ClientMessage::ListSessions).await;
        let id = wait_for(&mut owner, |m| match m {
            ServerMessage::SessionList { sessions } => Some(
                sessions
                    .first()
                    .map(|s| s.id.clone())
                    .unwrap_or(initial_id.clone()),
            ),
            _ => None,
        })
        .await;
        invite(&mut owner, ws, &id).await;
    } else {
        send_msg(ws, &ClientMessage::ListSessions).await;
        let existing = wait_for(ws, |m| match m {
            ServerMessage::SessionList { sessions } => Some(sessions),
            _ => None,
        })
        .await;
        if let Some(game) = existing.first() {
            TEST_CAMPAIGNS
                .get()
                .unwrap()
                .lock()
                .unwrap()
                .insert(addr, (token.into(), game.id.clone(), name.into()));
            return;
        }
        send_msg(
            ws,
            &ClientMessage::CreateSession {
                name: "Shared campaign".into(),
                mode: ose_net::SessionMode::Exploration,
                difficulty: vec![],
            },
        )
        .await;
        let id = wait_for(ws, |m| match m {
            ServerMessage::CampaignState {
                id, created: true, ..
            } => Some(id),
            _ => None,
        })
        .await;
        TEST_CAMPAIGNS
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .insert(addr, (token.into(), id, name.into()));
        send_msg(ws, &ClientMessage::LeaveSession).await;
        wait_for(ws, |m| {
            matches!(m, ServerMessage::SessionList { .. }).then_some(())
        })
        .await;
    }
}

#[tokio::test]
async fn multiplayer_streams_share_consistent_world_updates() {
    let (_server, addr) = spawn_server().await;
    // This peer deliberately stops reading after Hello while the other players keep flying.
    let mut idle = connect_ws(&addr).await;
    hello(&mut idle, None, "idle").await;
    // every player puts a craft up (a new world hands nobody one), each in its own orbit
    launch_to_orbit(&mut idle, 100_000.0).await;
    let mut peers = Vec::new();
    for i in 0..8 {
        let mut ws = connect_ws(&addr).await;
        let (id, _) = hello(&mut ws, None, &format!("pilot-{i}")).await;
        launch_to_orbit(&mut ws, 110_000.0 + 10_000.0 * i as f64).await;
        peers.push((id, ws));
    }
    let collect_worlds =
        futures_util::future::join_all(peers.into_iter().map(|(id, mut ws)| async move {
            let mut time_tick = None;
            let mut body_tick = None;
            let mut worlds = std::collections::BTreeMap::new();
            while worlds.len() < 5 {
                match recv(&mut ws).await {
                    ServerMessage::TimeState { tick, .. } => time_tick = Some(tick),
                    ServerMessage::Snapshot { tick, .. } => body_tick = Some(tick),
                    ServerMessage::Vessels { tick, vessels } if vessels.len() == 9 => {
                        assert_eq!(time_tick, Some(tick));
                        assert_eq!(body_tick, Some(tick));
                        assert!(vessels.iter().any(|v| v.owner == Some(id)));
                        worlds.insert(tick.0, vessels);
                    }
                    _ => {}
                }
            }
            // Reliable command replies remain responsive alongside the shared state feed.
            send_msg(
                &mut ws,
                &ClientMessage::Ping {
                    sent_tick: ose_data::Tick(id),
                },
            )
            .await;
            let pong = wait_for(&mut ws, |m| match m {
                ServerMessage::Pong { sent_tick } => Some(sent_tick),
                _ => None,
            })
            .await;
            assert_eq!(pong, ose_data::Tick(id));
            worlds
        }));
    let worlds = tokio::time::timeout(Duration::from_secs(10), collect_worlds)
        .await
        .expect("all players should receive complete world updates and ping replies");
    let common = worlds[0]
        .keys()
        .find(|tick| worlds.iter().all(|w| w.contains_key(tick)))
        .expect("all peers should receive a common publication");
    // every player sees the same world; each gets their own craft in full and the others' (far off, in their
    // own orbits) in brief
    let seen = |w: &Vec<ose_net::VesselState>| {
        w.iter()
            .map(|v| {
                (
                    v.id,
                    v.owner,
                    v.position_m,
                    v.velocity_mps,
                    v.orbit,
                    v.situation(),
                )
            })
            .collect::<Vec<_>>()
    };
    for world in &worlds[1..] {
        assert_eq!(seen(&world[common]), seen(&worlds[0][common]));
    }
    for world in &worlds {
        let full = world[common].iter().filter(|v| v.flight.is_some()).count();
        assert_eq!(full, 1, "only their own craft in full");
    }
}

/// Reproducible loopback load probe; timing is reported, not used as a flaky CI threshold.
/// cargo test -p ose-server --test ws_session multiplayer_latency_probe -- --ignored --nocapture
#[tokio::test]
#[ignore]
async fn multiplayer_latency_probe() {
    let powered = std::env::var_os("OSE_PERF_POWERED").is_some();
    for count in [1, 4, 16] {
        let (_server, addr) = spawn_server().await;
        let mut peers = Vec::new();
        for i in 0..count {
            let mut ws = connect_ws(&addr).await;
            hello(&mut ws, None, &format!("load-{i}")).await;
            if powered {
                send_msg(
                    &mut ws,
                    &ClientMessage::LaunchOnPad {
                        craft: starter_craft(),
                    },
                )
                .await;
                wait_for(&mut ws, |m| match m {
                    ServerMessage::CraftLaunched { vessel, reason, .. } => {
                        assert!(reason.is_none(), "{reason:?}");
                        vessel
                    }
                    _ => None,
                })
                .await;
            }
            peers.push(ws);
        }
        let results = futures_util::future::join_all(peers.into_iter().map(|mut ws| async move {
            let mut samples = Vec::new();
            let mut snapshots = 0;
            let mut first_tick = None;
            let mut last_tick = 0;
            let mut stream_bytes = 0;
            let started = std::time::Instant::now();
            for sequence in 0..30 {
                let sent = std::time::Instant::now();
                let marker = ose_data::Tick(sequence);
                send_msg(&mut ws, &ClientMessage::Ping { sent_tick: marker }).await;
                loop {
                    let message = recv(&mut ws).await;
                    if matches!(
                        &message,
                        ServerMessage::TimeState { .. }
                            | ServerMessage::Snapshot { .. }
                            | ServerMessage::Vessels { .. }
                            | ServerMessage::Trajectory { .. }
                    ) {
                        stream_bytes += ose_net::encode(&message).unwrap().len();
                    }
                    match message {
                        ServerMessage::Pong { sent_tick } if sent_tick == marker => break,
                        ServerMessage::Snapshot { tick, .. } => {
                            first_tick.get_or_insert(tick.0);
                            last_tick = tick.0;
                            snapshots += 1;
                        }
                        _ => {}
                    }
                }
                samples.push(sent.elapsed().as_secs_f64() * 1000.0);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(last_tick > first_tick.unwrap_or(0));
            (
                samples,
                snapshots,
                started.elapsed().as_secs_f64(),
                stream_bytes,
            )
        }))
        .await;
        let mut samples: Vec<f64> = results.iter().flat_map(|r| r.0.iter().copied()).collect();
        samples.sort_by(f64::total_cmp);
        let snapshot_hz = results.iter().map(|r| r.1 as f64 / r.2).sum::<f64>() / count as f64;
        let payload_mbps = results
            .iter()
            .map(|r| r.3 as f64 * 8.0 / r.2 / 1_000_000.0)
            .sum::<f64>();
        eprintln!("players={count} powered={powered} total_payload_mbps={payload_mbps:.3} ping_ms p50={:.2} p95={:.2} max={:.2} snapshots_per_client_hz={snapshot_hz:.2}",
            samples[samples.len() / 2], samples[samples.len() * 95 / 100], samples.last().unwrap());
    }
}

/// Payload and timing probe for one powered player (docs/multiplayer-performance.md): the size of each
/// streamed message kind, what deflate would make of it, and the tick spacing of consecutive snapshots.
/// `cargo test -p ose-server --test ws_session stream_payload_probe -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn stream_payload_probe() {
    use std::io::Write;
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "payload").await;
    send_msg(
        &mut ws,
        &ClientMessage::LaunchOnPad {
            craft: starter_craft(),
        },
    )
    .await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::SetControls {
            vessel,
            throttle: 1.0,
            attitude: ose_net::AttitudeMode::Up,
        },
    )
    .await;
    send_msg(&mut ws, &ClientMessage::Stage { vessel }).await;
    let mut sizes: std::collections::BTreeMap<&str, Vec<(usize, usize)>> = Default::default();
    let mut last_tick = None;
    let mut tick_gaps = Vec::new();
    let mut arrivals = Vec::new();
    let mut last_arrival: Option<std::time::Instant> = None;
    for _ in 0..200 {
        let message = recv(&mut ws).await;
        let kind = match &message {
            ServerMessage::TimeState { .. } => "TimeState",
            ServerMessage::Snapshot { tick, .. } => {
                if let Some(last) = last_tick {
                    tick_gaps.push(tick.0 as i64 - last);
                }
                last_tick = Some(tick.0 as i64);
                let now = std::time::Instant::now();
                if let Some(last) = last_arrival {
                    arrivals.push((now - last).as_secs_f64() * 1000.0);
                }
                last_arrival = Some(now);
                "Snapshot"
            }
            ServerMessage::Vessels { .. } => "Vessels",
            ServerMessage::Trajectory { .. } => "Trajectory",
            ServerMessage::LaunchSites { .. } => "LaunchSites",
            _ => continue,
        };
        let raw = ose_net::encode(&message).unwrap();
        let mut deflated =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        deflated.write_all(&raw).unwrap();
        let deflated = deflated.finish().unwrap();
        sizes
            .entry(kind)
            .or_default()
            .push((raw.len(), deflated.len()));
    }
    for (kind, list) in &sizes {
        let raw: usize = list.iter().map(|s| s.0).sum();
        let deflated: usize = list.iter().map(|s| s.1).sum();
        eprintln!(
            "{kind}: n={} raw_avg={} deflate_fast_avg={} ratio={:.2}",
            list.len(),
            raw / list.len(),
            deflated / list.len(),
            raw as f64 / deflated.max(1) as f64
        );
    }
    let mut gaps = tick_gaps.clone();
    gaps.sort_unstable();
    gaps.dedup();
    arrivals.sort_by(f64::total_cmp);
    eprintln!(
        "snapshot tick gaps seen: {gaps:?}; arrival spacing ms p50={:.1} p95={:.1} max={:.1}",
        arrivals[arrivals.len() / 2],
        arrivals[arrivals.len() * 95 / 100],
        arrivals.last().unwrap()
    );
}

#[tokio::test]
async fn restart_keeps_time_vessels_and_burns() {
    let dir = std::env::temp_dir().join(format!("ose-save-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("accounts.json");
    let save = dir.join("save.json");
    let args = [
        "--db",
        db.to_str().unwrap(),
        "--save",
        save.to_str().unwrap(),
        "--save-interval-s",
        "0.3",
    ];
    let (server, addr) = spawn_server_with(&args, None).await;
    let port: u16 = addr.rsplit(':').next().unwrap().parse().unwrap();
    let mut ws = connect_ws(&addr).await;
    let (pid, token) = hello(&mut ws, None, "saver").await;
    let craft = launch_to_orbit(&mut ws, 100_000.0).await;
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::ScheduleBurn {
            vessel: craft,
            ut: 5.0e5,
            prograde_mps: 100.0,
            normal_mps: 0.0,
            radial_mps: 0.0,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    ws.send(Message::Binary(
        ose_net::encode(&ClientMessage::RequestWarp { factor: 1000 })
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    // let a couple of saves happen at warp 1000
    tokio::time::sleep(Duration::from_millis(900)).await;
    let before = save::read_for_test(&save);
    assert!(before.tick > 0, "save has advanced time: {}", before.tick);
    assert_eq!(before.vessels.len(), 1);
    assert!(before.vessels[0].burn_ut.is_some());
    drop(ws);
    drop(server);
    wait_port_free(&addr).await;

    let (_server2, addr2) = spawn_server_with(&args, Some(port)).await;
    let mut ws2 = connect_ws(&addr2).await;
    let (pid2, _) = hello(&mut ws2, Some(token), "saver").await;
    assert_eq!(pid2, pid, "account survives restart");
    // Snapshot frequency and bootstrap traffic do not bound when the 1 Hz trajectory arrives.
    let restored = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match recv(&mut ws2).await {
                ServerMessage::TimeState { tick, .. } => {
                    assert!(
                        tick.0 >= before.tick,
                        "time went backwards: {} < {}",
                        tick.0,
                        before.tick
                    );
                }
                ServerMessage::Vessels { vessels, .. } => {
                    let mine: Vec<_> = vessels.iter().filter(|v| v.owner == Some(pid2)).collect();
                    assert_eq!(
                        mine.len(),
                        1,
                        "the restored craft, nothing new: {vessels:?}"
                    );
                    assert_eq!(mine[0].id, craft);
                }
                ServerMessage::Trajectory { patches, .. } => {
                    assert!(
                        patches.iter().any(|p| p.end == ose_net::PatchEnd::Maneuver),
                        "burn restored: {patches:?}"
                    );
                    break;
                }
                _ => {}
            }
        }
    })
    .await;
    assert!(
        restored.is_ok(),
        "no trajectory with the restored burn within 10 seconds"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

mod save {
    //! Minimal reader for the save file so the test does not depend on server internals.
    use serde::Deserialize;
    #[derive(Deserialize)]
    struct Burn {
        ut: f64,
    }
    #[derive(Deserialize)]
    struct Vessel {
        burn: Option<Burn>,
    }
    #[derive(Deserialize)]
    struct File {
        tick: u64,
        vessels: Vec<Vessel>,
    }
    pub struct Seen {
        pub tick: u64,
        pub vessels: Vec<SeenVessel>,
    }
    pub struct SeenVessel {
        pub burn_ut: Option<f64>,
    }
    pub fn read_for_test(p: &std::path::Path) -> Seen {
        let f: File =
            serde_json::from_str(&std::fs::read_to_string(p).expect("save file")).expect("parse");
        Seen {
            tick: f.tick,
            vessels: f
                .vessels
                .into_iter()
                .map(|v| SeenVessel {
                    burn_ut: v.burn.map(|b| b.ut),
                })
                .collect(),
        }
    }
}

#[tokio::test]
async fn deployment_snapshots_identify_panel_and_gear_instances() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "rig pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Rigs".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    let mut craft = starter_craft();
    // Shielded panels retract; the exposed OX-4L intentionally cannot (covered by part_controls).
    for (i, id) in [
        "solararray_1v_shielded_1x6",
        "solararray_1v_shielded_1x6",
        "landingleg_0v",
    ]
    .iter()
    .enumerate()
    {
        let mut part = craft.parts[0].clone();
        part.guid = format!("rig-{i}");
        part.part_id = (*id).into();
        part.parent = Some(0);
        part.local_position = ose_math::DVec3::new(i as f64 - 1.0, -0.5, 0.0);
        craft.parts.push(part);
    }
    send_msg(&mut ws, &ClientMessage::LaunchOnPad { craft }).await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    let flight = |m: ServerMessage| match m {
        ServerMessage::Vessels { vessels, .. } => vessels
            .into_iter()
            .find(|v| v.id == vessel)
            .and_then(|v| v.flight),
        _ => None,
    };
    let initial = wait_for(&mut ws, flight).await;
    assert_eq!(initial.panels, vec![(3, false), (4, false)]);
    assert_eq!(initial.gear.len(), 1);
    assert_eq!(initial.gear[0].0, 5);
    for deploy in [true, false] {
        send_msg(&mut ws, &ClientMessage::DeployPanels { vessel, deploy }).await;
        wait_for(&mut ws, |m| match m {
            ServerMessage::FlightAck {
                vessel: v,
                accepted,
                reason,
            } if v == vessel => {
                assert!(accepted, "{reason:?}");
                Some(())
            }
            _ => None,
        })
        .await;
        let f = wait_for(&mut ws, |m| {
            flight(m).filter(|f| f.panels.iter().all(|(_, out)| *out == deploy))
        })
        .await;
        assert_eq!(f.panels, vec![(3, deploy), (4, deploy)]);
        assert_eq!(f.panels_deployed, deploy);
        assert_eq!(
            f.gear, initial.gear,
            "solar commands must not move landing gear"
        );
    }
    let deploy = !initial.gear[0].1;
    send_msg(&mut ws, &ClientMessage::DeployGear { vessel, deploy }).await;
    let f = wait_for(&mut ws, |m| {
        flight(m).filter(|f| f.gear == vec![(5, deploy)])
    })
    .await;
    assert_eq!(f.panels, vec![(3, false), (4, false)]);
}

#[tokio::test]
async fn session_ownership_blocks_other_players_and_occupied_deletion() {
    let (_server, addr) = spawn_server().await;
    let mut owner = connect_ws(&addr).await;
    let (owner_id, _) = hello(&mut owner, None, "session owner").await;
    send_msg(&mut owner, &ClientMessage::ListSessions).await;
    let test_shared = wait_for(&mut owner, |m| match m {
        ServerMessage::SessionList { sessions } => Some(sessions[0].id.clone()),
        _ => None,
    })
    .await;
    let mut other = connect_ws(&addr).await;
    hello(&mut other, None, "visitor").await;
    send_msg(
        &mut owner,
        &ClientMessage::ClaimSession {
            id: test_shared.clone(),
        },
    )
    .await;
    let list = wait_for(&mut owner, |m| match m {
        ServerMessage::SessionList { sessions }
            if sessions.iter().any(|s| s.owner == Some(owner_id)) =>
        {
            Some(sessions)
        }
        _ => None,
    })
    .await;
    let shared = list.iter().find(|s| s.id == test_shared).unwrap();
    assert_eq!(shared.owner_name.as_deref(), Some("session owner"));
    send_msg(
        &mut other,
        &ClientMessage::ClaimSession {
            id: test_shared.clone(),
        },
    )
    .await;
    let reason = wait_for(&mut other, |m| match m {
        ServerMessage::Rejected { reason } => Some(reason),
        _ => None,
    })
    .await;
    assert!(reason.contains("already has an owner"));
    send_msg(
        &mut owner,
        &ClientMessage::CreateSession {
            name: "Owned flight".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: vec![],
        },
    )
    .await;
    let id = wait_for(&mut owner, |m| match m {
        ServerMessage::CampaignState {
            id, created: true, ..
        } => Some(id),
        _ => None,
    })
    .await;
    send_msg(&mut other, &ClientMessage::DeleteSession { id: id.clone() }).await;
    let reason = wait_for(&mut other, |m| match m {
        ServerMessage::Rejected { reason } => Some(reason),
        _ => None,
    })
    .await;
    assert!(reason.contains("only the session owner"));
    send_msg(&mut owner, &ClientMessage::DeleteSession { id: id.clone() }).await;
    let reason = wait_for(&mut owner, |m| match m {
        ServerMessage::Rejected { reason } => Some(reason),
        _ => None,
    })
    .await;
    assert!(reason.contains("all players must leave"));
    send_msg(&mut owner, &ClientMessage::LeaveSession).await;
    wait_for(&mut owner, |m| match m {
        ServerMessage::SessionList { sessions }
            if sessions.iter().any(|s| s.id == id && s.players == 0) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    invite(&mut owner, &mut other, &id).await;
    send_msg(&mut other, &ClientMessage::SelectSession { id: id.clone() }).await;
    wait_for(&mut other, |m| match m {
        ServerMessage::CampaignState {
            you_are_member: true,
            ..
        } => Some(()),
        _ => None,
    })
    .await;
    send_msg(&mut owner, &ClientMessage::DeleteSession { id: id.clone() }).await;
    let reason = wait_for(&mut owner, |m| match m {
        ServerMessage::Rejected { reason } => Some(reason),
        _ => None,
    })
    .await;
    assert!(reason.contains("all players must leave"));
    send_msg(&mut other, &ClientMessage::LeaveSession).await;
    wait_for(&mut other, |m| match m {
        ServerMessage::SessionList { sessions }
            if sessions.iter().any(|s| s.id == id && s.players == 0) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    send_msg(&mut owner, &ClientMessage::DeleteSession { id: id.clone() }).await;
    let list = wait_for(&mut owner, |m| match m {
        ServerMessage::SessionList { sessions } if !sessions.iter().any(|s| s.id == id) => {
            Some(sessions)
        }
        _ => None,
    })
    .await;
    assert!(list
        .iter()
        .any(|s| s.id == test_shared && s.owner == Some(owner_id)));
    // A shelved session can be deleted while another session is being played.
    send_msg(
        &mut owner,
        &ClientMessage::CreateSession {
            name: "Keep this session".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: vec![],
        },
    )
    .await;
    let keep = wait_for(&mut owner, |m| match m {
        ServerMessage::CampaignState {
            id, created: true, ..
        } => Some(id),
        _ => None,
    })
    .await;
    send_msg(
        &mut owner,
        &ClientMessage::DeleteSession {
            id: test_shared.clone(),
        },
    )
    .await;
    let list = wait_for(&mut owner, |m| match m {
        ServerMessage::SessionList { sessions }
            if !sessions.iter().any(|s| s.id == test_shared) =>
        {
            Some(sessions)
        }
        _ => None,
    })
    .await;
    assert!(list
        .iter()
        .any(|s| s.id == keep && s.players == 1 && s.owner == Some(owner_id)));
}

#[tokio::test]
async fn session_owner_survives_quickload_and_restart_and_deleted_sessions_stay_deleted() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("ose-session-owner-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("accounts.json");
    let file = dir.join("save.json");
    let args = [
        "--db",
        db.to_str().unwrap(),
        "--save",
        file.to_str().unwrap(),
        "--save-interval-s",
        "0.1",
    ];
    let (server, addr) = spawn_server_with(&args, None).await;
    let mut ws = connect_ws(&addr).await;
    let (pid, token) = hello(&mut ws, None, "persistent owner").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Persist ownership".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: vec![],
        },
    )
    .await;
    let id = wait_for(&mut ws, |m| match m {
        ServerMessage::CampaignState {
            id, created: true, ..
        } => Some(id),
        _ => None,
    })
    .await;
    for command in [ClientMessage::QuickSave, ClientMessage::QuickLoad] {
        send_msg(&mut ws, &command).await;
        wait_for(&mut ws, |m| match m {
            ServerMessage::SaveAck {
                accepted, reason, ..
            } => {
                assert!(accepted, "{reason:?}");
                Some(())
            }
            _ => None,
        })
        .await;
    }
    tokio::time::sleep(Duration::from_millis(350)).await;
    drop(ws);
    drop(server);
    wait_port_free(&addr).await;
    let (server, addr) = spawn_server_with(&args, None).await;
    let mut ws = connect_ws(&addr).await;
    assert_eq!(hello(&mut ws, Some(token), "persistent owner").await.0, pid);
    send_msg(&mut ws, &ClientMessage::ListSessions).await;
    wait_for(&mut ws, |m| match m {
        ServerMessage::SessionList { sessions }
            if sessions
                .iter()
                .any(|s| s.id == id && s.owner == Some(pid) && s.players == 0) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    send_msg(&mut ws, &ClientMessage::DeleteSession { id: id.clone() }).await;
    wait_for(&mut ws, |m| match m {
        ServerMessage::SessionList { sessions } if !sessions.iter().any(|s| s.id == id) => Some(()),
        _ => None,
    })
    .await;
    tokio::time::sleep(Duration::from_millis(350)).await;
    drop(ws);
    drop(server);
    wait_port_free(&addr).await;
    let (_server, addr) = spawn_server_with(&args, None).await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "reader").await;
    send_msg(&mut ws, &ClientMessage::ListSessions).await;
    let list = wait_for(&mut ws, |m| match m {
        ServerMessage::SessionList { sessions } => Some(sessions),
        _ => None,
    })
    .await;
    assert!(!list.iter().any(|s| s.id == id));
}

#[tokio::test]
async fn session_ownership_presence_and_cleanup() {
    let (_server, addr) = spawn_server().await;
    let mut owner = connect_ws(&addr).await;
    let (owner_id, token) = hello(&mut owner, None, "Owner").await;
    send_msg(&mut owner, &ClientMessage::ListSessions).await;
    let test_shared = wait_for(&mut owner, |m| match m {
        ServerMessage::SessionList { sessions } => Some(sessions[0].id.clone()),
        _ => None,
    })
    .await;
    let mut visitor = connect_ws(&addr).await;
    let (visitor_id, _) = hello(&mut visitor, None, "Visitor").await;
    send_msg(
        &mut owner,
        &ClientMessage::CreateSession {
            name: "Cleanup test".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: vec![],
        },
    )
    .await;
    let id = wait_for(&mut owner, |m| match m {
        ServerMessage::CampaignState {
            id, created: true, ..
        } => Some(id),
        _ => None,
    })
    .await;
    // Menu visitors cannot hold down warp.
    send_msg(&mut owner, &ClientMessage::RequestWarp { factor: 100 }).await;
    wait_for(&mut owner, |m| {
        matches!(m, ServerMessage::TimeState { warp: 100, .. }).then_some(())
    })
    .await;
    send_msg(
        &mut visitor,
        &ClientMessage::DeleteSession { id: id.clone() },
    )
    .await;
    wait_for(&mut visitor, |m| match m {
        ServerMessage::Rejected { reason } => {
            assert!(reason.contains("owner") || reason.contains("member"));
            Some(())
        }
        _ => None,
    })
    .await;
    send_msg(
        &mut visitor,
        &ClientMessage::ClaimSession { id: id.clone() },
    )
    .await;
    wait_for(&mut visitor, |m| match m {
        ServerMessage::Rejected { reason } => {
            assert!(reason.contains("owner") || reason.contains("member"));
            Some(())
        }
        _ => None,
    })
    .await;
    invite(&mut owner, &mut visitor, &id).await;
    send_msg(
        &mut visitor,
        &ClientMessage::SelectSession { id: id.clone() },
    )
    .await;
    wait_for(&mut visitor, |m| {
        matches!(
            m,
            ServerMessage::CampaignState {
                you_are_member: true,
                ..
            }
        )
        .then_some(())
    })
    .await;
    wait_for(&mut owner, |m| match m {
        ServerMessage::SessionPresence {
            members, sessions, ..
        } if members
            .iter()
            .any(|m| m.player_id == visitor_id && m.online)
            && sessions.iter().any(|s| s.id == id && s.players == 2) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    send_msg(&mut owner, &ClientMessage::DeleteSession { id: id.clone() }).await;
    wait_for(&mut owner, |m| match m {
        ServerMessage::Rejected { reason } => {
            assert!(reason.contains("leave"));
            Some(())
        }
        _ => None,
    })
    .await;
    send_msg(&mut visitor, &ClientMessage::LeaveSession).await;
    wait_for(&mut owner, |m| match m {
        ServerMessage::SessionPresence {
            members, sessions, ..
        } if members
            .iter()
            .any(|m| m.player_id == visitor_id && !m.online)
            && sessions.iter().any(|s| s.id == id && s.players == 1) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    wait_for(&mut owner, |m| {
        matches!(m, ServerMessage::TimeState { warp: 100, .. }).then_some(())
    })
    .await;
    // A second connection for the same account closing does not make its pilot disappear.
    let mut duplicate = connect_ws(&addr).await;
    hello(&mut duplicate, Some(token.clone()), "Owner").await;
    send_msg(&mut duplicate, &ClientMessage::CampaignInfo).await;
    wait_for(&mut duplicate, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    drop(duplicate);
    tokio::time::sleep(Duration::from_millis(200)).await;
    send_msg(&mut visitor, &ClientMessage::ListSessions).await;
    let sessions = wait_for(&mut visitor, |m| match m {
        ServerMessage::SessionList { sessions } => Some(sessions),
        _ => None,
    })
    .await;
    assert_eq!(sessions.iter().find(|s| s.id == id).unwrap().players, 1);
    drop(owner);
    wait_for(&mut visitor, |m| match m {
        ServerMessage::SessionPresence { sessions, .. }
            if sessions.iter().any(|s| s.id == id && s.players == 0) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    // Token resume retains ownership and an empty live campaign can be deleted.
    let mut owner = connect_ws(&addr).await;
    assert_eq!(hello(&mut owner, Some(token), "Owner").await.0, owner_id);
    send_msg(&mut owner, &ClientMessage::DeleteSession { id: id.clone() }).await;
    let sessions = wait_for(&mut owner, |m| match m {
        ServerMessage::SessionList { sessions } => Some(sessions),
        _ => None,
    })
    .await;
    assert!(sessions.iter().all(|s| s.id != id));
    // Legacy sessions can be claimed and deleted from the shelf.
    send_msg(
        &mut owner,
        &ClientMessage::ClaimSession {
            id: test_shared.clone(),
        },
    )
    .await;
    let sessions = wait_for(&mut owner, |m| match m {
        ServerMessage::SessionList { sessions } => Some(sessions),
        _ => None,
    })
    .await;
    assert_eq!(
        sessions.iter().find(|s| s.id == test_shared).unwrap().owner,
        Some(owner_id)
    );
    send_msg(
        &mut owner,
        &ClientMessage::CreateSession {
            name: "Another".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: vec![],
        },
    )
    .await;
    wait_for(&mut owner, |m| {
        matches!(m, ServerMessage::CampaignState { created: true, .. }).then_some(())
    })
    .await;
    send_msg(
        &mut owner,
        &ClientMessage::DeleteSession {
            id: test_shared.clone(),
        },
    )
    .await;
    let sessions = wait_for(&mut owner, |m| match m {
        ServerMessage::SessionList { sessions } => Some(sessions),
        _ => None,
    })
    .await;
    assert!(sessions.iter().all(|s| s.id != test_shared));
}

#[tokio::test]
async fn a_second_vab_rocket_rolls_out_whole_after_the_pad_is_cleared() {
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Pad twice".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    let mut craft = starter_craft();
    craft.parts[1].resources = vec![ose_data::craft::StoredResource {
        resource: "Methalox".into(),
        stored_units: 1.0,
        capacity_units: 1.0,
    }];
    craft.parts[2].stage_index = 1;
    // a science part on the side of the tank, as the editor attaches it
    let mut science = craft.parts[1].clone();
    science.guid = "d".into();
    science.part_id = "collector_0v_radial_science_general".into();
    science.parent = Some(1);
    science.own_node = Some("srfAttach".into());
    science.parent_node = None;
    science.local_position = ose_math::DVec3::new(0.66, -1.0, 0.0);
    science.resources = vec![];
    craft.parts.push(science);
    let parts = craft.parts.len();
    for round in 0..2 {
        send_msg(
            &mut ws,
            &ClientMessage::LaunchAt {
                craft: craft.clone(),
                site: None,
                crew: None,
            },
        )
        .await;
        let vessel = wait_for(&mut ws, |m| match m {
            ServerMessage::CraftLaunched { vessel, reason, .. } => {
                assert!(reason.is_none(), "round {round}: {reason:?}");
                vessel
            }
            _ => None,
        })
        .await;
        // for a few seconds on the pad: nothing breaks off, it does not move
        let mut first_alt = None;
        for _ in 0..30 {
            let (rev, f, others) = wait_for(&mut ws, |m| match m {
                ServerMessage::Vessels { vessels, .. } => {
                    let v = vessels.iter().find(|v| v.id == vessel)?;
                    Some((v.craft_rev, v.flight.clone()?, vessels.len()))
                }
                _ => None,
            })
            .await;
            assert_eq!(
                rev % 1024,
                0,
                "round {round}: parts were lost on the pad ({others} vessels)"
            );
            assert_eq!(
                f.situation,
                ose_net::FlightSituation::Landed,
                "round {round}: {f:?}"
            );
            let alt = *first_alt.get_or_insert(f.altitude_m);
            assert!(
                (f.altitude_m - alt).abs() < 0.05,
                "round {round}: {alt} -> {}",
                f.altitude_m
            );
        }
        let _ = parts;
        if round == 0 {
            // another player cannot clear it away
            let mut other = connect_ws(&addr).await;
            hello(&mut other, None, "other pilot").await;
            send_msg(&mut other, &ClientMessage::ClearLaunchSite { site: None }).await;
            wait_for(&mut other, |m| match m {
                ServerMessage::LaunchSiteCleared {
                    cleared, reason, ..
                } => {
                    assert_eq!(cleared, 0);
                    assert!(reason.unwrap().contains("in use by pilot"));
                    Some(())
                }
                _ => None,
            })
            .await;
            // the VAB's "clear the launchpad?": the owner clears it and rolls the next one out
            send_msg(&mut ws, &ClientMessage::ClearLaunchSite { site: None }).await;
            wait_for(&mut ws, |m| match m {
                ServerMessage::LaunchSiteCleared {
                    cleared, reason, ..
                } => {
                    assert!(reason.is_none(), "{reason:?}");
                    assert_eq!(cleared, 1);
                    Some(())
                }
                _ => None,
            })
            .await;
        } else {
            send_msg(&mut ws, &ClientMessage::RecoverVessel { vessel }).await;
            wait_for(&mut ws, |m| match m {
                ServerMessage::ScienceSubmitted {
                    vessel: v,
                    recovered,
                    reason,
                    ..
                } if v == vessel => {
                    assert!(recovered, "round {round}: {reason:?}");
                    Some(())
                }
                _ => None,
            })
            .await;
        }
    }
}

#[tokio::test]
async fn a_capsule_decoupled_on_the_pad_stays_on_the_dropped_stage() {
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Pad drop".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    let mut craft = starter_craft();
    // pod, decoupler, tank, Swivel: the decoupler fires in the second stage
    let mut decoupler = craft.parts[1].clone();
    decoupler.guid = "e".into();
    decoupler.part_id = "decoupler_1v_inline".into();
    decoupler.local_position = ose_math::DVec3::new(0.0, -0.39, 0.0);
    craft.parts.insert(1, decoupler);
    craft.parts[2].parent = Some(1);
    craft.parts[2].local_position = ose_math::DVec3::new(0.0, -0.9, 0.0);
    craft.parts[3].parent = Some(2);
    craft.parts[3].local_position = ose_math::DVec3::new(0.0, -2.18, 0.0);
    craft.stages = vec![vec![1], vec![3]];
    send_msg(
        &mut ws,
        &ClientMessage::LaunchAt {
            craft,
            site: None,
            crew: None,
        },
    )
    .await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    let flight = |m: ServerMessage| match m {
        ServerMessage::Vessels { vessels, .. } => vessels
            .iter()
            .find(|v| v.id == vessel)
            .and_then(|v| v.flight.clone()),
        _ => None,
    };
    let standing = wait_for(&mut ws, flight).await;
    // light the (throttled down) engine, then fire the decoupler on the pad
    send_msg(&mut ws, &ClientMessage::Stage { vessel }).await;
    send_msg(&mut ws, &ClientMessage::Stage { vessel }).await;
    let mut last = standing.clone();
    for _ in 0..60 {
        last = wait_for(&mut ws, flight).await;
    }
    assert!(last.stage >= 1, "{last:?}");
    // as KSP2's colliders hold it: the capsule stays on the dropped stage it sat on (its own centre of mass
    // stands higher than the whole craft's did), at rest, not sinking through it to the deck
    assert!(
        last.altitude_m >= standing.altitude_m,
        "the capsule rests on the dropped stage, not inside it: {:.2} m -> {:.2} m ({:?})",
        standing.altitude_m,
        last.altitude_m,
        last.situation
    );
    assert_eq!(format!("{:?}", last.situation), "Landed");
}

/// One shared agency: what one member earns, researches or takes on is the whole campaign's, and the other
/// members see it live (their `ScienceState` follows, and `AgencyNews` says who did it). Guests cannot spend it.
#[tokio::test]
async fn science_tech_and_missions_are_shared_by_the_campaign() {
    let (_server, addr) = spawn_server().await;
    let mut a = connect_ws(&addr).await;
    hello(&mut a, None, "alice").await;
    let mut b = connect_ws(&addr).await;
    hello(&mut b, None, "bob").await;
    // alice starts an exploration campaign (rewards raised so the KSC's own reports buy the first node) and
    // bob joins it
    send_msg(
        &mut a,
        &ClientMessage::CreateSession {
            name: "Co-op".into(),
            mode: ose_net::SessionMode::Exploration,
            difficulty: vec![ose_net::DifficultyOption {
                id: "ScienceRewards".into(),
                value: ose_net::DifficultyValue::Number(5.0),
            }],
        },
    )
    .await;
    let id = wait_for(&mut a, |m| match m {
        ServerMessage::CampaignState { id, .. } => Some(id),
        _ => None,
    })
    .await;
    // campaigns are private: bob joins with alice's invitation
    invite(&mut a, &mut b, &id).await;
    send_msg(&mut b, &ClientMessage::SelectSession { id }).await;
    let member = wait_for(&mut b, |m| match m {
        ServerMessage::CampaignState { you_are_member, .. } => Some(you_are_member),
        _ => None,
    })
    .await;
    assert!(member);
    // (a visitor without an invitation never gets into the campaign at all: campaign_access.rs)

    // alice observes the KSC with a starter craft and recovers it: the agency earns the points
    send_msg(
        &mut a,
        &ClientMessage::LaunchOnPad {
            craft: starter_craft(),
        },
    )
    .await;
    let vessel = wait_for(&mut a, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    send_msg(&mut a, &ClientMessage::RunExperiments { vessel }).await;
    wait_for(&mut a, |m| {
        matches!(m, ServerMessage::ScienceReports { .. }).then_some(())
    })
    .await;
    send_msg(&mut a, &ClientMessage::RecoverVessel { vessel }).await;
    let earned = wait_for(&mut a, |m| match m {
        ServerMessage::ScienceSubmitted { earned, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            Some(earned)
        }
        _ => None,
    })
    .await;
    assert!(earned > 0.0);

    // bob hears it and gets the agency's new total without asking
    let mut news = None;
    let mut capacity = None;
    for _ in response_window() {
        match recv(&mut b).await {
            ServerMessage::AgencyNews { by, event } => news = Some((by, event)),
            ServerMessage::ScienceState { capacity: c, .. } if c > 0 => capacity = Some(c),
            _ => {}
        }
        if news.is_some() && capacity.is_some() {
            break;
        }
    }
    let (by, event) = news.expect("bob hears alice's science");
    assert_eq!(by.as_deref(), Some("alice"));
    assert!(
        matches!(event, ose_net::AgencyEvent::ScienceEarned { science, reports } if (science - earned).abs() < 1e-6 && reports > 0),
        "{event:?}"
    );
    let capacity = capacity.expect("bob's science state follows");
    assert!(
        (capacity as f64 - earned).abs() < 1e-3,
        "{capacity} vs {earned}"
    );

    // bob spends it: the node is researched for alice too, and she is told who did it
    assert!(capacity >= 10, "the first node costs 10, earned {capacity}");
    send_msg(
        &mut b,
        &ClientMessage::UnlockTechNode {
            id: "tNode_1v_rockets_01".into(),
        },
    )
    .await;
    let (accepted, reason) = wait_for(&mut b, |m| match m {
        ServerMessage::TechUnlock {
            accepted, reason, ..
        } => Some((accepted, reason)),
        _ => None,
    })
    .await;
    assert!(accepted, "{reason:?}");
    let mut news = None;
    let mut unlocked = false;
    for _ in response_window() {
        match recv(&mut a).await {
            ServerMessage::AgencyNews {
                by,
                event: ose_net::AgencyEvent::TechResearched { node },
            } => news = Some((by, node)),
            ServerMessage::ScienceState {
                unlocked: u,
                allocated,
                ..
            } if u.iter().any(|n| n == "tNode_1v_rockets_01") => {
                assert_eq!(allocated, 10);
                unlocked = true;
            }
            _ => {}
        }
        if news.is_some() && unlocked {
            break;
        }
    }
    assert_eq!(
        news,
        Some((Some("bob".to_string()), "tNode_1v_rockets_01".to_string()))
    );
    assert!(unlocked, "alice's tech tree has bob's node");
    // and it is the agency's, not bob's: alice cannot research it again
    send_msg(
        &mut a,
        &ClientMessage::UnlockTechNode {
            id: "tNode_1v_rockets_01".into(),
        },
    )
    .await;
    let reason = wait_for(&mut a, |m| match m {
        ServerMessage::TechUnlock {
            accepted, reason, ..
        } => {
            assert!(!accepted);
            reason
        }
        _ => None,
    })
    .await;
    assert_eq!(reason, "already unlocked");
}

#[tokio::test]
async fn a_relaunch_after_recovery_gets_a_new_vessel_id() {
    // The second launch took the recovered rocket's id (one past the largest left), and the client drew it
    // with the first rocket's cached craft and animation state: parts missing or out of place.
    let (_server, addr) = spawn_server_with(&["--db", ":memory:", "--save", "none"], None).await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Relaunch".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    let mut ids = Vec::new();
    for _ in 0..2 {
        send_msg(
            &mut ws,
            &ClientMessage::LaunchOnPad {
                craft: starter_craft(),
            },
        )
        .await;
        let vessel = wait_for(&mut ws, |m| match m {
            ServerMessage::CraftLaunched { vessel, reason, .. } => {
                assert!(reason.is_none(), "{reason:?}");
                vessel
            }
            _ => None,
        })
        .await;
        ids.push(vessel);
        send_msg(&mut ws, &ClientMessage::RecoverVessel { vessel }).await;
        wait_for(&mut ws, |m| match m {
            ServerMessage::ScienceSubmitted {
                recovered, reason, ..
            } => {
                assert!(reason.is_none() && recovered, "{reason:?}");
                Some(())
            }
            _ => None,
        })
        .await;
    }
    assert_ne!(
        ids[0], ids[1],
        "the relaunched rocket reused the recovered one's id"
    );
}

/// What interest management saves: eight players, each with a craft in its own orbit (far apart). Each gets
/// their own vessel in full and the others slim; prints the `Vessels` bytes a player gets against what
/// sending all eight in full would take.
/// `cargo test -p ose-server --test ws_session interest_payload_probe -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn interest_payload_probe() {
    let (_server, addr) = spawn_server().await;
    let mut players = Vec::new();
    for i in 0..8 {
        let mut ws = connect_ws(&addr).await;
        hello(&mut ws, None, &format!("p{i}")).await;
        send_msg(&mut ws, &ClientMessage::JoinCampaign).await;
        let k1 = serde_json::from_str::<Vec<ose_data::craft::Craft>>(include_str!(
            "../../../assets/own/stock-craft.json"
        ))
        .unwrap()
        .into_iter()
        .find(|c| c.name == "Kerbal K1")
        .unwrap();
        send_msg(
            &mut ws,
            &ClientMessage::LaunchCraft {
                craft: k1,
                altitude_m: 100_000.0 + 10_000.0 * i as f64,
            },
        )
        .await;
        wait_for(&mut ws, |m| match m {
            ServerMessage::CraftLaunched { vessel, .. } => vessel,
            _ => None,
        })
        .await;
        players.push(ws);
    }
    let mut got = 0usize;
    let mut full_estimate = 0usize;
    let mut n = 0;
    for ws in &mut players {
        for _ in 0..5 {
            let (bytes, vessels) = wait_for(ws, |m| match &m {
                ServerMessage::Vessels { vessels, .. } if vessels.len() == 8 => {
                    Some((ose_net::encode(&m).unwrap().len(), vessels.clone()))
                }
                _ => None,
            })
            .await;
            let own = vessels
                .iter()
                .map(|v| ose_net::encode(v).unwrap().len())
                .max()
                .unwrap();
            got += bytes;
            full_estimate += own * vessels.len();
            n += 1;
        }
    }
    eprintln!(
        "Vessels per player per snapshot: {} bytes with interest, about {} all in full ({:.1}x less)",
        got / n,
        full_estimate / n,
        full_estimate as f64 / got as f64
    );
}

#[tokio::test]
async fn each_player_warps_on_their_own_and_can_sync_up() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    let (pilot, _) = hello(&mut ws, None, "pilot").await;
    send_msg(&mut ws, &ClientMessage::JoinCampaign).await;
    let vessel = launch_to_orbit(&mut ws, 120_000.0).await;
    let mut mate = connect_ws(&addr).await;
    let (mate_id, _) = hello(&mut mate, None, "teammate").await;
    send_msg(&mut mate, &ClientMessage::JoinCampaign).await;
    // the pilot warps; the teammate at the space center does not, and does not hold the pilot down
    send_msg(&mut ws, &ClientMessage::RequestWarp { factor: 50 }).await;
    wait_for(&mut ws, |m| match m {
        ServerMessage::TimeState {
            warp: 50,
            warp_limited_by,
            ..
        } => {
            assert_eq!(warp_limited_by, None);
            Some(())
        }
        _ => None,
    })
    .await;
    let ahead = wait_for(&mut mate, |m| match m {
        ServerMessage::PlayerTimes { players, .. } => players
            .iter()
            .find(|p| p.player == pilot && p.ahead_s > 2.0)
            .map(|p| {
                assert_eq!(p.warp, 50);
                p.ahead_s
            }),
        ServerMessage::TimeState { warp, .. } => {
            assert_eq!(warp, 1, "the teammate's own time runs at 1x");
            None
        }
        _ => None,
    })
    .await;
    assert!(ahead > 2.0);
    // the teammate still sees the pilot's craft, where its orbit puts it at the teammate's time
    wait_for(&mut mate, |m| match m {
        ServerMessage::Vessels { vessels, .. } => {
            vessels.iter().find(|v| v.id == vessel).map(|_| ())
        }
        _ => None,
    })
    .await;
    // nothing goes back in time: the pilot cannot sync to the teammate behind them
    send_msg(&mut ws, &ClientMessage::SyncTime { player: mate_id }).await;
    wait_for(&mut ws, |m| match m {
        ServerMessage::Rejected { reason } => {
            assert!(reason.contains("behind"), "{reason}");
            Some(())
        }
        _ => None,
    })
    .await;
    // the pilot stops warping; the teammate catches up and they share one time again
    send_msg(&mut ws, &ClientMessage::RequestWarp { factor: 1 }).await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::TimeState { warp: 1, .. }).then_some(())
    })
    .await;
    send_msg(&mut mate, &ClientMessage::SyncTime { player: pilot }).await;
    wait_for(&mut mate, |m| match m {
        ServerMessage::PlayerTimes { players, .. } => players
            .iter()
            .any(|p| p.player == pilot && p.ahead_s == 0.0)
            .then_some(()),
        ServerMessage::Rejected { reason } => panic!("{reason}"),
        _ => None,
    })
    .await;
    // together: the same clock in both streams
    let t1 = wait_for(&mut ws, |m| match m {
        ServerMessage::Snapshot { tick, .. } => Some(tick),
        _ => None,
    })
    .await;
    let t2 = wait_for(&mut mate, |m| match m {
        ServerMessage::Snapshot { tick, .. } if tick >= t1 => Some(tick),
        _ => None,
    })
    .await;
    assert!(t2.0 - t1.0 < 200, "{t1:?} {t2:?}");
}

#[tokio::test]
async fn a_route_is_recorded_from_the_pad_and_survives_revert_to_launch() {
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    let (me, _) = hello(&mut ws, None, "route pilot").await;
    send_msg(
        &mut ws,
        &ClientMessage::CreateSession {
            name: "Routes".into(),
            mode: ose_net::SessionMode::Sandbox,
            difficulty: Vec::new(),
        },
    )
    .await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    type Routes = (
        Vec<ose_net::DepotInfo>,
        Vec<ose_net::RecordingInfo>,
        Option<String>,
    );
    let routes = |m: ServerMessage| -> Option<Routes> {
        match m {
            ServerMessage::Routes {
                depots,
                recordings,
                reason,
                ..
            } => Some((depots, recordings, reason)),
            _ => None,
        }
    };
    // the first `Routes` that `want` accepts: a push from the recorder can still be on its way when the
    // answer to a request comes
    async fn until(ws: &mut Ws, want: fn(&Routes) -> bool) -> Routes {
        let mut last = None;
        for _ in 0..400 {
            if let ServerMessage::Routes {
                depots,
                recordings,
                reason,
                ..
            } = recv(ws).await
            {
                let r = (depots, recordings, reason);
                if want(&r) {
                    return r;
                }
                last = Some(r);
            }
        }
        panic!("never came; last routes: {last:?}");
    }
    // a depot in orbit, built from the same craft as the rocket (the same part names)
    let depot = launch_to_orbit(&mut ws, 100_000.0).await;
    send_msg(
        &mut ws,
        &ClientMessage::SetDepot {
            vessel: depot,
            depot: true,
        },
    )
    .await;
    let (depots, _, _) = until(&mut ws, |r| r.0.len() == 1 && r.2.is_none()).await;
    assert_eq!(depots[0].owner, me);
    // a depot cannot record its own route
    send_msg(&mut ws, &ClientMessage::RecordRoute { vessel: depot }).await;
    until(&mut ws, |r| r.2.is_some()).await;

    send_msg(
        &mut ws,
        &ClientMessage::LaunchOnPad {
            craft: starter_craft(),
        },
    )
    .await;
    let rocket = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, reason, .. } => {
            assert!(reason.is_none(), "{reason:?}");
            vessel
        }
        _ => None,
    })
    .await;
    send_msg(&mut ws, &ClientMessage::RecordRoute { vessel: rocket }).await;
    let (depots, recs, _) = until(&mut ws, |r| r.1.len() == 1 && r.2.is_none()).await;
    assert_eq!(
        depots[0].vessel,
        Some(depot),
        "the depot is still the depot"
    );
    assert_eq!(recs.len(), 1);
    assert_eq!(
        (recs[0].state.as_str(), recs[0].phase.as_str()),
        ("Recording", "Pad")
    );
    assert_eq!(recs[0].vessel, Some(rocket));
    // one recording at a time
    send_msg(&mut ws, &ClientMessage::RecordRoute { vessel: rocket }).await;
    until(&mut ws, |r| r.2.is_some()).await;

    // lift off: the recorder tells the pilot
    send_msg(
        &mut ws,
        &ClientMessage::SetControls {
            vessel: rocket,
            throttle: 1.0,
            attitude: ose_net::AttitudeMode::Up,
        },
    )
    .await;
    send_msg(&mut ws, &ClientMessage::Stage { vessel: rocket }).await;
    let recs = wait_for(&mut ws, |m| {
        routes(m).and_then(|(_, r, _)| r.iter().any(|x| x.phase == "Ascent").then_some(r))
    })
    .await;
    assert_eq!(recs[0].state, "Recording");

    // revert to launch: back on the pad, still recording
    send_msg(&mut ws, &ClientMessage::RevertToLaunch).await;
    let ok = wait_for(&mut ws, |m| match m {
        ServerMessage::SaveAck {
            accepted, reason, ..
        } => Some((accepted, reason)),
        _ => None,
    })
    .await;
    assert!(ok.0, "{:?}", ok.1);
    send_msg(&mut ws, &ClientMessage::RoutesInfo).await;
    let (depots, recs, _) = until(&mut ws, |r| {
        r.1.iter()
            .all(|x| x.phase == "Pad" && x.state == "Recording")
    })
    .await;
    assert_eq!(depots.len(), 1);
    assert_eq!(recs.len(), 1);

    // stopping away from the depot drops it, and a dropped recording can be forgotten
    send_msg(&mut ws, &ClientMessage::StopRecording).await;
    let (_, recs, _) = until(&mut ws, |r| r.1.iter().any(|x| x.state == "Dropped")).await;
    assert_eq!(recs[0].dropped.as_deref(), Some("stopped"));
    let id = recs[0].id;
    // only a finished one-way recording makes a route
    send_msg(
        &mut ws,
        &ClientMessage::CreateRoute {
            recording: id,
            name: String::new(),
        },
    )
    .await;
    until(&mut ws, |r| {
        r.2.as_deref().is_some_and(|w| w.contains("one-way"))
    })
    .await;
    send_msg(&mut ws, &ClientMessage::ForgetRecording { id }).await;
    until(&mut ws, |r| r.1.is_empty()).await;
    send_msg(
        &mut ws,
        &ClientMessage::SetDepot {
            vessel: depot,
            depot: false,
        },
    )
    .await;
    until(&mut ws, |r| r.0.is_empty()).await;
}

#[tokio::test]
async fn a_kerbal_on_a_landed_crafts_ladder_reads_landed() {
    // KSP2 reports the craft's situation for a Kerbal holding its ladder; on the pad that read Flying here.
    let (_server, addr) = spawn_server().await;
    let mut ws = connect_ws(&addr).await;
    hello(&mut ws, None, "ladder pilot").await;
    send_msg(&mut ws, &ClientMessage::JoinCampaign).await;
    wait_for(&mut ws, |m| {
        matches!(m, ServerMessage::CampaignState { .. }).then_some(())
    })
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::LaunchOnPad {
            craft: starter_craft(),
        },
    )
    .await;
    let vessel = wait_for(&mut ws, |m| match m {
        ServerMessage::CraftLaunched { vessel, .. } => vessel,
        _ => None,
    })
    .await;
    send_msg(
        &mut ws,
        &ClientMessage::GoEva {
            vessel,
            kerbal: None,
        },
    )
    .await;
    let eva = wait_for(&mut ws, |m| match m {
        ServerMessage::CrewAck { new_vessel, .. } => new_vessel,
        _ => None,
    })
    .await;
    let f = service_flight(&mut ws, eva, |f| f.on_ladder.is_some()).await;
    assert_eq!(f.situation, ose_net::FlightSituation::Landed);
}
