//! MIDI input for MIDI learn, read with midir (ALSA sequencer; PipeWire and
//! JACK bridge their MIDI devices to it).
//!
//! The audio path does not depend on this: hardware MIDI reaches the plugins
//! through Carla's own MIDI input. These listeners only watch for the
//! footswitches/controllers mapped to bypass, and for which devices send
//! something while a track's inputs are being picked.

use crossbeam_channel::{unbounded, Receiver, Sender};
use midir::{MidiInput, MidiInputConnection};

/// A port's name without the ALSA "client:port" numbers midir puts at its
/// end. A device can get others each time it is plugged in.
pub fn without_id(name: &str) -> &str {
    let name = name.trim();
    let number = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    match name.rsplit_once(' ') {
        Some((head, tail))
            if tail
                .split_once(':')
                .is_some_and(|(a, b)| number(a) && number(b)) =>
        {
            head.trim_end()
        }
        _ => name,
    }
}

/// Which of `ports` is the one saved as `port`: the very same, or the first
/// that differs only in its numbers.
pub fn find_port(ports: &[String], port: &str) -> Option<usize> {
    let same = |name: &str| name == port;
    let alike = |name: &str| without_id(name) == without_id(port);
    ports
        .iter()
        .position(|p| same(p))
        .or_else(|| ports.iter().position(|p| alike(p)))
}

/// The ports there are on ALSA's sequencer, other than Carlita's, to notice
/// that a device was plugged in or out. Reading this is cheap, unlike opening
/// the sequencer to list them.
pub fn ports_now() -> String {
    std::fs::read_to_string("/proc/asound/seq/clients")
        .map(|s| ports_in(&s))
        .unwrap_or_default()
}

fn ports_in(clients: &str) -> String {
    let mut out = String::new();
    let mut ours = true;
    for line in clients.lines() {
        if line.starts_with("Client ") {
            // "Client info" is the heading.
            ours = !line.contains(" : ") || line.contains("\"Carlita");
        }
        // Leaves out what the ports are connected to.
        if !ours && (line.starts_with("Client ") || line.starts_with("  Port ")) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

pub struct MidiListener {
    /// The client name the connections show under.
    client: &'static str,
    connections: Vec<MidiInputConnection<()>>,
    tx: Sender<(String, Vec<u8>)>,
    /// Each message, with the name of the port it came in on.
    pub messages: Receiver<(String, Vec<u8>)>,
}

impl MidiListener {
    pub fn new(client: &'static str) -> Self {
        let (tx, rx) = unbounded();
        Self {
            client,
            connections: Vec::new(),
            tx,
            messages: rx,
        }
    }

    /// Stops listening.
    pub fn stop(&mut self) {
        self.connections.clear();
    }

    pub fn is_listening(&self) -> bool {
        !self.connections.is_empty()
    }

    /// Names of the available MIDI input ports.
    pub fn ports() -> Vec<String> {
        let Ok(input) = MidiInput::new("Carlita (scan)") else {
            return Vec::new();
        };
        input
            .ports()
            .iter()
            .filter_map(|p| input.port_name(p).ok())
            .filter(|n| !n.contains("Carlita") && !n.contains("Midi Through"))
            .collect()
    }

    /// Listens on the named port, or on every port when `port` is empty.
    pub fn listen(&mut self, port: &str) {
        self.connections.clear();
        let mut names = Self::ports();
        if !port.is_empty() {
            names = find_port(&names, port)
                .map(|i| names.swap_remove(i))
                .into_iter()
                .collect();
        }
        for name in &names {
            let Ok(mut input) = MidiInput::new(self.client) else {
                continue;
            };
            input.ignore(midir::Ignore::All);
            let Some(p) = input
                .ports()
                .into_iter()
                .find(|p| input.port_name(p).ok().as_deref() == Some(name))
            else {
                continue;
            };
            let tx = self.tx.clone();
            let port_name = name.clone();
            match input.connect(
                &p,
                self.client,
                move |_, bytes, _| {
                    let _ = tx.send((port_name.clone(), bytes.to_vec()));
                },
                (),
            ) {
                Ok(c) => self.connections.push(c),
                Err(e) => log::warn!("cannot open MIDI input {name}: {e}"),
            }
        }
        log::info!(
            "{} listening on {} port(s)",
            self.client,
            self.connections.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_port_whose_number_changed() {
        let ports: Vec<String> = [
            "Pedal:Pedal MIDI 1 24:0",
            "Pedal:Pedal MIDI 1 28:0",
            "Keys:Keys MIDI 1 32:0",
        ]
        .map(String::from)
        .into();
        assert_eq!(find_port(&ports, "Pedal:Pedal MIDI 1 28:0"), Some(1));
        assert_eq!(find_port(&ports, "Pedal:Pedal MIDI 1 20:0"), Some(0));
        assert_eq!(find_port(&ports, "Keys:Keys MIDI 1 20:0"), Some(2));
        assert_eq!(find_port(&ports, "Other:Other MIDI 1 24:0"), None);
        assert_eq!(without_id("Foo:Bar 1:x"), "Foo:Bar 1:x");
    }

    #[test]
    fn notices_devices_and_nothing_else() {
        let before = "Client info\n  cur  clients : 3\n\n\
            Client   0 : \"System\" [Kernel Legacy]\n\
            \x20 Port   0 : \"Timer\" (Rwe-) [In/Out]\n\
            Client  24 : \"Pedal\" [Kernel Legacy]\n\
            \x20 Port   0 : \"Pedal MIDI 1\" (RWeX) [In/Out]\n";
        let listening = format!(
            "{}    Connecting To: 128:0\n\
             Client 128 : \"Carlita MIDI learn\" [User Legacy]\n\
             \x20 Port   0 : \"Carlita MIDI learn\" (-We-) [Out]\n\
             \x20   Connected From: 24:0\n",
            before.replace(": 3", ": 4")
        );
        assert!(ports_in(before).contains("Pedal MIDI 1"));
        assert_eq!(ports_in(before), ports_in(&listening));
        let unplugged = before.split("Client  24").next().unwrap();
        assert_ne!(ports_in(before), ports_in(unplugged));
    }
}
