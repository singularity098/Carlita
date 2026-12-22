//! Runs the real Carla engine on a JACK server (CI runs `jackd -d dummy`),
//! with a test client standing in for the audio interface, in both ways
//! Carla can run under JACK: a client per plugin, and one client for the
//! whole rig. Checks that input levels come from Carlita's meter client
//! (not a Carla client per track), and that audio goes through the rig.

use carlita_core::rig::{BlockLayout, RigLayout, TrackLayout};
use carlita_core::{
    PluginCategory, PluginDescriptor, PluginFormat, SlotId, TrackId, TrackInput, TrackMidi,
};
use carlita_engine::*;
use jack::{AudioIn, AudioOut, Client, ClientOptions, Control, ProcessScope};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The stand-in interface: plays a steady level into its outputs (the
/// hardware inputs tracks take) and measures what reaches its inputs.
const DEVICE: &str = "testdev";
const LEVEL: f32 = 0.5;

struct Device {
    outs: Vec<jack::Port<AudioOut>>,
    ins: Vec<jack::Port<AudioIn>>,
    heard: Arc<Vec<AtomicU32>>,
}

impl jack::ProcessHandler for Device {
    fn process(&mut self, _: &Client, ps: &ProcessScope) -> Control {
        for o in &mut self.outs {
            o.as_mut_slice(ps).fill(LEVEL);
        }
        for (i, h) in self.ins.iter().zip(self.heard.iter()) {
            let p = i.as_slice(ps).iter().fold(0.0f32, |m, s| m.max(s.abs()));
            h.fetch_max(p.to_bits(), Ordering::Relaxed);
        }
        Control::Continue
    }
}

type Levels = Arc<Vec<AtomicU32>>;

/// Besides its inputs, the device has two monitors of its playback side, as
/// PipeWire gives an interface.
fn open_device(inputs: usize) -> Option<(jack::AsyncClient<(), Device>, Levels)> {
    let (client, _) = Client::new(DEVICE, ClientOptions::NO_START_SERVER).ok()?;
    let outs = (0..inputs)
        .map(|k| format!("capture_{}", k + 1))
        .chain((0..2).map(|k| format!("monitor_{}", k + 1)))
        .map(|name| client.register_port(&name, AudioOut::default()).unwrap())
        .collect();
    let ins = (0..2)
        .map(|k| {
            client
                .register_port(&format!("playback_{}", k + 1), AudioIn::default())
                .unwrap()
        })
        .collect();
    let heard = Arc::new((0..2).map(|_| AtomicU32::new(0)).collect::<Vec<_>>());
    let client = client
        .activate_async(
            (),
            Device {
                outs,
                ins,
                heard: heard.clone(),
            },
        )
        .ok()?;
    Some((client, heard))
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
            if let Event::Error(msg) = &e {
                eprintln!("engine error: {msg}");
            }
            if pred(&e) {
                return e;
            }
        }
    }
    panic!("timed out waiting for {what}");
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

/// Every JACK connection, as (output port, input port).
fn connections(client: &Client) -> Vec<(String, String)> {
    let mut v = Vec::new();
    for p in client.ports(None, None, jack::PortFlags::IS_OUTPUT) {
        if let Some(port) = client.port_by_name(&p) {
            for c in port.get_connections().unwrap_or_default() {
                v.push((p.clone(), c));
            }
        }
    }
    v
}

fn connected(client: &Client, from: &str, to: &str) -> bool {
    connections(client)
        .iter()
        .any(|(a, b)| a == from && b == to)
}

fn clients(client: &Client) -> Vec<String> {
    let mut v: Vec<String> = client
        .ports(None, None, jack::PortFlags::empty())
        .iter()
        .filter_map(|p| p.split_once(':').map(|(c, _)| c.to_string()))
        .collect();
    v.sort();
    v.dedup();
    v
}

#[test]
fn rig_on_jack() {
    let Some((device, heard)) = open_device(4) else {
        assert!(
            std::env::var_os("CARLITA_REQUIRE_ENGINE").is_none(),
            "no JACK server running"
        );
        eprintln!("no JACK server running; skipping");
        return;
    };
    let jc = device.as_client();
    let engine = EngineHandle::spawn();
    for single in [false, true] {
        eprintln!("--- single client: {single}");
        engine.send(Command::Start(EngineConfig {
            driver: "JACK".into(),
            isolate_plugins: false,
            single_client: single,
            input_client: DEVICE.into(),
            output_client: DEVICE.into(),
            sample_rate: 44_100,
            buffer_size: 256,
            ..Default::default()
        }));
        match wait_for(&engine, "start", |e| {
            matches!(e, Event::Started { .. } | Event::StartFailed(_))
        }) {
            // At the server's rate, whatever the settings ask for.
            Event::Started { sample_rate, .. } => {
                assert_eq!(sample_rate as u32, jc.sample_rate());
            }
            other => panic!("engine did not start: {other:?}"),
        }
        let inputs = match wait_for(
            &engine,
            "hardware inputs",
            |e| matches!(e, Event::Hardware { inputs, .. } if inputs.len() == 4),
        ) {
            Event::Hardware {
                inputs,
                merged_midi,
                ..
            } => {
                assert_eq!(merged_midi, single);
                inputs
            }
            _ => unreachable!(),
        };
        assert_eq!(inputs[0], "capture_1", "{inputs:?}");
        // The size the server runs at is reported, also when it is not the
        // one asked for.
        let frames = jc.buffer_size();
        wait_for(
            &engine,
            "the server's buffer size",
            |e| matches!(e, Event::Meters(m) if m.buffer_size == frames),
        );

        // Track 1 takes inputs 1+2 through a gain; track 2 takes input 3.
        let layout = RigLayout {
            tracks: vec![
                TrackLayout {
                    id: TrackId(100),
                    input: TrackInput::stereo(),
                    midi: TrackMidi::All,
                    volume: 1.0,
                    muted: false,
                    blocks: vec![BlockLayout::Slot(SlotId(0))],
                },
                TrackLayout {
                    id: TrackId(101),
                    input: TrackInput::new([2]),
                    midi: TrackMidi::All,
                    volume: 1.0,
                    muted: true,
                    blocks: vec![],
                },
            ],
        };
        engine.send(Command::SetLayout(layout.clone()));
        engine.send(Command::AddPlugin { load: gain(0) });
        wait_for(
            &engine,
            "plugin loaded",
            |e| matches!(e, Event::PluginLoaded { slot, .. } if slot.0 == 0),
        );

        // The inputs are metered by Carlita's one meter client, wired to
        // the device; no Carla client meters a track's inputs.
        until("meters wired", || {
            (1..=4).all(|k| {
                connected(
                    jc,
                    &format!("{DEVICE}:capture_{k}"),
                    &format!("{METER_CLIENT}:in_{k}"),
                )
            })
        });
        // The device's monitors are not inputs.
        assert!(
            !connections(jc)
                .iter()
                .any(|(a, _)| a.starts_with(&format!("{DEVICE}:monitor_"))),
            "a monitor port is wired"
        );
        let names = clients(jc);
        assert!(
            !names.iter().any(|c| c.starts_with("Carlita.in-")),
            "{names:?}"
        );
        if single {
            // Carla is one client with an input per hardware input.
            assert!(
                !names.iter().any(|c| c.starts_with("Carlita.0")),
                "{names:?}"
            );
            until("Carla's client wired", || {
                (1..=4).all(|k| {
                    connected(
                        jc,
                        &format!("{DEVICE}:capture_{k}"),
                        &format!("Carlita:audio-in{k}"),
                    )
                }) && connected(jc, "Carlita:audio-out1", &format!("{DEVICE}:playback_1"))
                    && connected(jc, "Carlita:audio-out2", &format!("{DEVICE}:playback_2"))
            });
        } else {
            assert!(
                names.iter().any(|c| c.starts_with("Carlita.0")),
                "{names:?}"
            );
        }

        // Levels: track 1 hears inputs 1+2, track 2 input 3.
        wait_for(&engine, "input levels", |e| match e {
            Event::Meters(m) => {
                let t = |id| {
                    m.track_inputs
                        .iter()
                        .find(|(t, _)| t.0 == id)
                        .map_or([0.0; 2], |(_, l)| *l)
                };
                (t(100)[0] - LEVEL).abs() < 0.01
                    && (t(100)[1] - LEVEL).abs() < 0.01
                    && (t(101)[0] - LEVEL).abs() < 0.01
            }
            _ => false,
        });
        engine.send(Command::ProbeInputs { count: 4 });
        wait_for(&engine, "probe levels", |e| {
            matches!(e, Event::Meters(m) if m.hardware_inputs.len() == 4
                && m.hardware_inputs.iter().all(|l| (l - LEVEL).abs() < 0.01))
        });
        engine.send(Command::ProbeInputs { count: 0 });

        // Audio goes through the rig and back out to the device (track 2
        // is muted, so only track 1's level).
        for h in heard.iter() {
            h.store(0, Ordering::Relaxed);
        }
        until("audio through the rig", || {
            heard
                .iter()
                .all(|h| (f32::from_bits(h.swap(0, Ordering::Relaxed)) - LEVEL).abs() < 0.01)
        });

        // Silence with track 1 muted too: the sound came through the rig.
        let mut quiet = layout.clone();
        quiet.tracks[0].muted = true;
        engine.send(Command::SetLayout(quiet));
        std::thread::sleep(Duration::from_millis(300));
        for h in heard.iter() {
            h.store(0, Ordering::Relaxed);
        }
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            heard
                .iter()
                .all(|h| f32::from_bits(h.load(Ordering::Relaxed)) < 0.001),
            "sound with every track muted"
        );
        engine.send(Command::SetLayout(layout.clone()));

        // A stem recorder gets each track's output and its dry inputs.
        let (rec, _) = Client::new("Carlita.recorder", ClientOptions::NO_START_SERVER).unwrap();
        let ports: Vec<_> = [
            recorder_port(TrackId(100), false, 0),
            recorder_port(TrackId(100), false, 1),
            recorder_port(TrackId(100), true, 0),
            recorder_port(TrackId(100), true, 1),
            recorder_port(TrackId(101), false, 0),
            recorder_port(TrackId(101), false, 1),
        ]
        .iter()
        .map(|n| rec.register_port(n, AudioIn::default()).unwrap())
        .collect();
        let rec = rec.activate_async((), ()).unwrap();
        let rec_name = rec.as_client().name().to_string();
        engine.send(Command::SetRecorder(Some(rec_name.clone())));
        until("recorder wired", || {
            let into = |port: &str| -> Vec<String> {
                connections(jc)
                    .into_iter()
                    .filter(|(_, b)| b == &format!("{rec_name}:{port}"))
                    .map(|(a, _)| a)
                    .collect()
            };
            let one = |port: &str| into(port).len() == 1;
            one("t100_out_1")
                && one("t100_out_2")
                && one("t101_out_1")
                && into("t100_dry_1") == [format!("{DEVICE}:capture_1")]
                && into("t100_dry_2") == [format!("{DEVICE}:capture_2")]
        });
        engine.send(Command::SetRecorder(None));
        drop(ports);
        drop(rec);

        engine.send(Command::Stop);
        wait_for(&engine, "stopped", |e| matches!(e, Event::Stopped));
        until("Carla's clients gone", || {
            !clients(jc).iter().any(|c| c.starts_with("Carlita"))
        });
    }
}
