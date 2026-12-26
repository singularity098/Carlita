//! Carlita's own small JACK client ("Carlita.meters"), next to Carla's.
//!
//! It meters the hardware inputs: one input port per channel, so a track's
//! input level and the input picker's levels come from one client that hangs
//! off the hardware, instead of a Carla plugin (and so, under JACK, a client
//! with its own thread to wake every cycle) per track and per pair of
//! inputs.
//!
//! It is also how the engine sees and changes the JACK graph by port name
//! when Carla runs as a single JACK client: Carla then only describes its
//! internal graph, and the wiring between its client, the hardware, the MIDI
//! devices and the stem recorder happens out here.

use jack::{AudioIn, Client, ClientOptions, Control, PortFlags, ProcessScope};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The meter client's name. "Carlita." keeps it out of the device lists.
pub const METER_CLIENT: &str = "Carlita.meters";
/// The client that only looks whether there is a server.
const PROBE_CLIENT: &str = "Carlita.probe";
/// The most channels it meters.
pub const MAX_METERED: usize = 64;

const AUDIO: &str = "32 bit float mono audio";
const MIDI: &str = "8 bit raw midi";

struct Meter {
    ports: Vec<jack::Port<AudioIn>>,
    peaks: Arc<Vec<AtomicU32>>,
    cycles: Arc<AtomicU32>,
}

impl jack::ProcessHandler for Meter {
    fn process(&mut self, _: &Client, ps: &ProcessScope) -> Control {
        for (port, peak) in self.ports.iter().zip(self.peaks.iter()) {
            let p = port.as_slice(ps).iter().fold(0.0f32, |m, s| m.max(s.abs()));
            // Positive floats order like their bits.
            peak.fetch_max(p.to_bits(), Ordering::Relaxed);
        }
        self.cycles.fetch_add(1, Ordering::Relaxed);
        Control::Continue
    }
}

struct Notify {
    changed: Arc<AtomicBool>,
}

impl jack::NotificationHandler for Notify {
    fn client_registration(&mut self, _: &Client, _: &str, _: bool) {
        self.changed.store(true, Ordering::Relaxed);
    }
    fn port_registration(&mut self, _: &Client, _: jack::PortId, _: bool) {
        self.changed.store(true, Ordering::Relaxed);
    }
    fn ports_connected(&mut self, _: &Client, _: jack::PortId, _: jack::PortId, _: bool) {
        self.changed.store(true, Ordering::Relaxed);
    }
}

/// A JACK client's audio ports, for the device lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JackClientPorts {
    pub audio_ins: u32,
    pub audio_outs: u32,
}

pub struct JackSide {
    client: jack::AsyncClient<Notify, Meter>,
    /// Full names of the meter's inputs, in channel order.
    meter_ports: Vec<String>,
    peaks: Arc<Vec<AtomicU32>>,
    changed: Arc<AtomicBool>,
    /// Audio cycles the meter has run.
    cycles: Arc<AtomicU32>,
}

/// Whether there is a JACK server, without starting one.
pub fn server_runs() -> bool {
    // Asked again and again while there is none, which libjack would log each
    // time.
    jack::set_logger(jack::LoggerType::None);
    let found = Client::new(PROBE_CLIENT, ClientOptions::NO_START_SERVER).is_ok();
    jack::set_logger(jack::LoggerType::Log);
    found
}

impl JackSide {
    /// Opens the client, with a meter input for each audio output of
    /// `device` ("" = "system"), the hardware inputs tracks pick from.
    pub fn open(device: &str) -> Result<Self, String> {
        let (client, _) = Client::new(METER_CLIENT, ClientOptions::NO_START_SERVER)
            .map_err(|e| format!("could not connect to JACK: {e}"))?;
        let n = device_ports(&client, device, true, AUDIO)
            .len()
            .clamp(1, MAX_METERED);
        let mut ports = Vec::with_capacity(n);
        for k in 0..n {
            ports.push(
                client
                    .register_port(&format!("in_{}", k + 1), AudioIn::default())
                    .map_err(|e| format!("could not add the meter's inputs: {e}"))?,
            );
        }
        let meter_ports = ports.iter().map(|p| p.name().unwrap_or_default()).collect();
        let peaks: Arc<Vec<AtomicU32>> = Arc::new((0..n).map(|_| AtomicU32::new(0)).collect());
        let changed = Arc::new(AtomicBool::new(true));
        let cycles = Arc::new(AtomicU32::new(0));
        let client = client
            .activate_async(
                Notify {
                    changed: changed.clone(),
                },
                Meter {
                    ports,
                    peaks: peaks.clone(),
                    cycles: cycles.clone(),
                },
            )
            .map_err(|e| format!("could not start the meter client: {e}"))?;
        Ok(Self {
            client,
            meter_ports,
            peaks,
            changed,
            cycles,
        })
    }

    /// Wires the meter to `device`'s inputs, so that it runs in the same
    /// graph as the hardware (under PipeWire each interface has its own).
    pub fn connect_meters(&self, device: &str) {
        for (from, to) in self.hardware_inputs(device).iter().zip(&self.meter_ports) {
            if !self.connections(from).contains(to) {
                self.connect(from, to);
            }
        }
    }

    /// The sample rate the audio server runs at, or None when it does not
    /// run the meter within half a second. PipeWire only tells a client once
    /// it has run; before, it answers with what its settings ask for.
    pub fn running_rate(&self) -> Option<u32> {
        let from = self.cycles.load(Ordering::Relaxed);
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(500) {
            std::thread::sleep(Duration::from_millis(10));
            // A little while, for a change of rate to come through.
            if start.elapsed() >= Duration::from_millis(100)
                && self.cycles.load(Ordering::Relaxed).wrapping_sub(from) >= 4
            {
                return Some(self.c().sample_rate()).filter(|r| *r > 0);
            }
        }
        None
    }

    fn c(&self) -> &Client {
        self.client.as_client()
    }

    /// Whether the graph changed (clients or ports came or went, or
    /// connections changed) since the last call.
    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::Relaxed)
    }

    pub fn meter_count(&self) -> usize {
        self.meter_ports.len()
    }

    /// The highest level each metered channel reached since the last call.
    pub fn take_peaks(&self) -> Vec<f32> {
        self.peaks
            .iter()
            .map(|p| f32::from_bits(p.swap(0, Ordering::Relaxed)))
            .collect()
    }

    /// The full name of meter input `k`.
    pub fn meter_port(&self, k: usize) -> Option<&str> {
        self.meter_ports.get(k).map(String::as_str)
    }

    /// The audio outputs of `device` ("" = "system"): the hardware inputs
    /// tracks pick from.
    pub fn hardware_inputs(&self, device: &str) -> Vec<String> {
        device_ports(self.c(), device, true, AUDIO)
    }

    /// The audio inputs of `device` ("" = "system"): where the rig plays.
    pub fn hardware_outputs(&self, device: &str) -> Vec<String> {
        device_ports(self.c(), device, false, AUDIO)
    }

    /// MIDI outputs of hardware MIDI clients.
    pub fn midi_hardware(&self, is_hardware: impl Fn(&str) -> bool) -> Vec<String> {
        let mut v: Vec<String> = self
            .c()
            .ports(None, Some(MIDI), PortFlags::IS_OUTPUT)
            .into_iter()
            .filter(|p| client_of(p).is_some_and(&is_hardware))
            .collect();
        v.sort();
        v
    }

    /// Audio (or, with `kind` "midi", MIDI) ports of the client named
    /// `client` (JACK may have added "-01"), in name order.
    pub fn own_ports(&self, client: &str, inputs: bool, kind: &str) -> Vec<String> {
        let ty = if kind == "midi" { MIDI } else { AUDIO };
        let flags = if inputs {
            PortFlags::IS_INPUT
        } else {
            PortFlags::IS_OUTPUT
        };
        let mut v: Vec<String> = self
            .c()
            .ports(None, Some(ty), flags)
            .into_iter()
            .filter(|p| client_of(p).is_some_and(|c| crate::thread::client_matches(c, client)))
            .collect();
        v.sort_by_key(|p| natural_key(p));
        v
    }

    /// Every client with audio ports, by name.
    pub fn clients(&self) -> BTreeMap<String, JackClientPorts> {
        let mut out: BTreeMap<String, JackClientPorts> = BTreeMap::new();
        for (flags, input) in [(PortFlags::IS_INPUT, true), (PortFlags::IS_OUTPUT, false)] {
            for p in self.c().ports(None, Some(AUDIO), flags) {
                if let Some(c) = client_of(&p) {
                    let e = out.entry(c.to_string()).or_default();
                    if input {
                        e.audio_ins += 1;
                    } else {
                        e.audio_outs += 1;
                    }
                }
            }
        }
        out
    }

    /// The ports `port` is connected to.
    pub fn connections(&self, port: &str) -> Vec<String> {
        self.c()
            .port_by_name(port)
            .and_then(|p| p.get_connections().ok())
            .unwrap_or_default()
    }

    pub fn connect(&self, from: &str, to: &str) {
        if let Err(e) = self.c().connect_ports_by_name(from, to) {
            log::warn!("could not connect {from} to {to}: {e}");
        }
    }

    pub fn disconnect(&self, from: &str, to: &str) {
        if let Err(e) = self.c().disconnect_ports_by_name(from, to) {
            log::warn!("could not disconnect {from} from {to}: {e}");
        }
    }
}

/// The client part of a full port name.
pub fn client_of(port: &str) -> Option<&str> {
    port.split_once(':').map(|(c, _)| c)
}

/// Audio ports of `device` ("" = "system"): its outputs (`outputs`) or its
/// inputs, in the order JACK lists them.
fn device_ports(client: &Client, device: &str, outputs: bool, ty: &str) -> Vec<String> {
    let device = if device.is_empty() { "system" } else { device };
    let flags = if outputs {
        PortFlags::IS_OUTPUT
    } else {
        PortFlags::IS_INPUT
    };
    let ports = client
        .ports(None, Some(ty), flags)
        .into_iter()
        .filter(|p| client_of(p) == Some(device))
        .collect();
    if outputs {
        without_monitors(ports, |p| p.split_once(':').map_or(p, |(_, n)| n))
    } else {
        ports
    }
}

/// Leaves a device's monitor ports out of its outputs. PipeWire gives an
/// interface's playback side outputs that repeat what is played
/// ("monitor_1", "monitor_AUX0", "monitor_FL"), in the same JACK client as
/// its inputs when both sides have the same name. They are not hardware
/// inputs, and a track taking one would hear itself. A client with nothing
/// but monitors (a sink picked as the input device on purpose) keeps them.
pub(crate) fn without_monitors<T>(ports: Vec<T>, name: impl Fn(&T) -> &str) -> Vec<T> {
    let monitor = |p: &T| name(p).starts_with("monitor_");
    if ports.iter().all(monitor) {
        return ports;
    }
    ports.into_iter().filter(|p| !monitor(p)).collect()
}

/// Sorts "audio-in10" after "audio-in9".
fn natural_key(name: &str) -> (String, u64) {
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let (head, tail) = name.split_at(name.len() - digits);
    (head.to_string(), tail.parse().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_monitor_ports_out() {
        let pick = |v: &[&'static str]| without_monitors(v.to_vec(), |p| p);
        assert_eq!(
            pick(&["capture_1", "capture_2", "monitor_1", "monitor_AUX1"]),
            ["capture_1", "capture_2"]
        );
        // A sink picked on purpose has nothing else.
        assert_eq!(
            pick(&["monitor_FL", "monitor_FR"]),
            ["monitor_FL", "monitor_FR"]
        );
        assert!(pick(&[]).is_empty());
    }

    #[test]
    fn orders_ports_naturally() {
        let mut v = vec!["c:audio-in10", "c:audio-in2", "c:audio-in1", "c:events-in"];
        v.sort_by_key(|p| natural_key(p));
        assert_eq!(
            v,
            ["c:audio-in1", "c:audio-in2", "c:audio-in10", "c:events-in"]
        );
        assert_eq!(client_of("system:capture_1"), Some("system"));
    }
}
