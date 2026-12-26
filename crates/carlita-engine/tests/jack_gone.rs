//! The JACK server goes away while a rig plays on it: Carlita has to survive
//! that, keep every plugin's state, and play again once there is a server.
//! Runs a server of its own, so it is a test binary of its own too (libjack
//! has one server per process).

use carlita_core::rig::{BlockLayout, RigLayout, TrackLayout};
use carlita_core::{
    PluginCategory, PluginDescriptor, PluginFormat, SlotId, TrackId, TrackInput, TrackMidi,
};
use carlita_engine::*;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

/// The test's own server.
const SERVER: &str = "carlita-test";

struct Server(Child);

impl Server {
    fn start() -> Option<Self> {
        let child = std::process::Command::new("jackd")
            .args(["-n", SERVER, "--no-realtime", "-d", "dummy"])
            .args(["-r", "48000", "-p", "256"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        Some(Self(child))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // SIGTERM: a server that is killed never gives back its place in
        // JACK's registry, which has room for eight.
        let _ = std::process::Command::new("kill")
            .arg(self.0.id().to_string())
            .status();
        let _ = self.0.wait();
    }
}

fn gain(slot: u64) -> PluginLoad {
    PluginLoad {
        slot: SlotId(slot),
        plugin: PluginDescriptor {
            format: PluginFormat::Internal,
            arch: Default::default(),
            name: "audiogain_s".into(),
            label: "audiogain_s".into(),
            maker: String::new(),
            filename: String::new(),
            unique_id: 0,
            category: PluginCategory::Utility,
            audio_ins: 2,
            audio_outs: 2,
            midi_ins: 0,
            midi_outs: 0,
            parameters: 1,
            is_synth: false,
            has_custom_ui: false,
            yabridge: false,
        },
        name: format!("gain-{slot}"),
        bypassed: false,
        state: None,
        headless: false,
        isolate: None,
    }
}

fn wait_for(engine: &EngineHandle, what: &str, mut pred: impl FnMut(&Event) -> bool) -> Event {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(e) = engine.events().recv_timeout(Duration::from_millis(100)) {
            assert!(
                !matches!(e, Event::PluginCrashed { .. }),
                "waiting for {what}, a plugin counted as crashed: {e:?}"
            );
            if pred(&e) {
                return e;
            }
        }
    }
    panic!("timed out waiting for {what}");
}

/// Starts the engine, again and again while the server is still coming up.
fn start(engine: &EngineHandle, single: bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        engine.send(Command::Start(EngineConfig {
            driver: "JACK".into(),
            isolate_plugins: false,
            single_client: single,
            ..Default::default()
        }));
        match wait_for(engine, "start", |e| {
            matches!(e, Event::Started { .. } | Event::StartFailed(_))
        }) {
            Event::Started { .. } => return,
            e if Instant::now() > deadline => panic!("engine did not start: {e:?}"),
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn load_rig(engine: &EngineHandle, loads: Vec<PluginLoad>) {
    let blocks = loads.iter().map(|l| BlockLayout::Slot(l.slot)).collect();
    engine.send(Command::LoadRig {
        loads,
        layout: RigLayout {
            tracks: vec![TrackLayout {
                id: TrackId(100),
                input: TrackInput::stereo(),
                midi: TrackMidi::All,
                volume: 1.0,
                muted: false,
                blocks,
            }],
        },
    });
    wait_for(engine, "rig", |e| matches!(e, Event::RigLoaded));
}

#[test]
fn survives_the_server_going_away() {
    std::env::set_var("JACK_DEFAULT_SERVER", SERVER);
    let Some(mut server) = Server::start() else {
        assert!(
            std::env::var_os("CARLITA_REQUIRE_ENGINE").is_none(),
            "jackd is not installed"
        );
        eprintln!("jackd is not installed; skipping");
        return;
    };
    let engine = EngineHandle::spawn();
    for single in [false, true] {
        eprintln!("--- single client: {single}");
        start(&engine, single);
        load_rig(&engine, (0..4).map(gain).collect());
        engine.send(Command::SetParameter {
            slot: SlotId(2),
            index: 0,
            value: 0.25,
        });
        // Wired up and running for a moment.
        std::thread::sleep(Duration::from_millis(700));

        drop(server);
        let states = match wait_for(&engine, "the loss", |e| matches!(e, Event::Lost { .. })) {
            Event::Lost { states, .. } => states,
            _ => unreachable!(),
        };
        wait_for(&engine, "stopped", |e| matches!(e, Event::Stopped));
        assert_eq!(states.len(), 4);
        assert!(states.iter().all(|(_, s)| s.is_some()), "{states:?}");

        // It says when there is a server again, not before.
        engine.send(Command::AwaitServer {
            delay: Duration::ZERO,
        });
        std::thread::sleep(Duration::from_millis(1300));
        let early: Vec<Event> = engine.events().try_iter().collect();
        assert!(early.is_empty(), "{early:?}");
        server = Server::start().unwrap();
        wait_for(&engine, "the new server", |e| {
            matches!(e, Event::ServerBack)
        });

        // Back on it, with what the plugins were set to.
        start(&engine, single);
        load_rig(
            &engine,
            states
                .into_iter()
                .map(|(slot, state)| PluginLoad {
                    state,
                    ..gain(slot.0)
                })
                .collect(),
        );
        engine.send(Command::QueryParameters { slot: SlotId(2) });
        match wait_for(&engine, "parameters", |e| {
            matches!(e, Event::Parameters { .. })
        }) {
            Event::Parameters { params, .. } => {
                assert!((params[0].value - 0.25).abs() < 0.001, "{params:?}");
            }
            _ => unreachable!(),
        }
        engine.send(Command::Stop);
        wait_for(&engine, "stopped", |e| matches!(e, Event::Stopped));
    }
}
