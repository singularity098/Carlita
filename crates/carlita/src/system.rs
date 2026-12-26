//! Background worker for WiFi, Bluetooth, brightness and power actions, so
//! slow D-Bus calls never block the UI.

use carlita_system::bluetooth::{Bluetooth, BtDevice};
use carlita_system::power::{self, Backlight};
use carlita_system::wifi::{Attempt, Progress, Wifi, WifiNetwork};
use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// How often to look at how connecting to a WiFi network goes.
const WIFI_CHECK: Duration = Duration::from_millis(500);
/// When to stop following it: NetworkManager gives up well before.
const WIFI_MAX_WAIT: Duration = Duration::from_secs(120);
/// How long a WiFi scan counts as going on. NetworkManager does not say when
/// it is done.
const WIFI_SCAN_TIME: Duration = Duration::from_secs(8);

pub enum SysCmd {
    RefreshWifi,
    RefreshBt,
    SetWifi(bool),
    ScanWifi,
    ConnectWifi {
        ssid: String,
        password: Option<String>,
    },
    DisconnectWifi,
    SetBt(bool),
    ScanBt(bool),
    ConnectBt(String),
    DisconnectBt(String),
    ForgetBt(String),
    SetBrightness(u32),
    PowerOff,
    Reboot,
}

pub enum SysEvent {
    Wifi {
        available: bool,
        enabled: bool,
        networks: Vec<WifiNetwork>,
        status: String,
    },
    Bt {
        available: bool,
        enabled: bool,
        devices: Vec<BtDevice>,
        scanning: bool,
        status: String,
    },
    Brightness(Option<u32>),
    Info(String),
    Error(String),
}

pub struct SystemWorker {
    tx: Sender<SysCmd>,
    pub events: Receiver<SysEvent>,
}

impl SystemWorker {
    pub fn spawn() -> Self {
        let (tx, rx) = unbounded::<SysCmd>();
        let (ev_tx, ev_rx) = unbounded();
        std::thread::Builder::new()
            .name("carlita-system".into())
            .spawn(move || {
                Worker {
                    events: ev_tx,
                    wifi: None,
                    bt: None,
                    bt_scanning: false,
                    wifi_attempt: None,
                    wifi_scan: None,
                    bt_status: String::new(),
                }
                .run(rx)
            })
            .expect("spawn system worker");
        Self { tx, events: ev_rx }
    }

    pub fn send(&self, cmd: SysCmd) {
        let _ = self.tx.send(cmd);
    }
}

struct Worker {
    events: Sender<SysEvent>,
    wifi: Option<Wifi>,
    bt: Option<Bluetooth>,
    bt_scanning: bool,
    /// The WiFi network being connected to, and since when.
    wifi_attempt: Option<(Attempt, Instant)>,
    /// When a WiFi scan was last asked for.
    wifi_scan: Option<Instant>,
    bt_status: String,
}

impl Worker {
    fn run(mut self, rx: Receiver<SysCmd>) {
        let _ = self.events.send(SysEvent::Brightness(
            Backlight::find().and_then(|b| b.percent().ok()),
        ));
        loop {
            let cmd = if self.wifi_attempt.is_some() {
                rx.recv_timeout(WIFI_CHECK)
            } else {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match cmd {
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.follow_wifi();
        }
    }

    /// Reports how connecting to a WiFi network ended, once it did.
    fn follow_wifi(&mut self) {
        let Some((attempt, since)) = self.wifi_attempt.take() else {
            return;
        };
        let Some(w) = self.wifi() else { return };
        let ssid = &attempt.ssid;
        let event = match w.progress(&attempt) {
            Progress::Connecting if since.elapsed() < WIFI_MAX_WAIT => {
                self.wifi_attempt = Some((attempt, since));
                return;
            }
            Progress::Connecting => {
                log::warn!("still connecting to {ssid}; not waiting any longer");
                None
            }
            Progress::Connected => Some(SysEvent::Info(format!("Connected to {ssid}"))),
            Progress::Failed => {
                if let Err(e) = w.forget_attempt(&attempt) {
                    log::warn!("could not forget {ssid}: {e:#}");
                }
                Some(SysEvent::Error(if attempt.is_new() {
                    format!("Could not connect to {ssid}. Check the password and try again.")
                } else {
                    format!("Could not connect to {ssid}")
                }))
            }
        };
        if let Some(e) = event {
            let _ = self.events.send(e);
        }
        self.report_wifi();
    }

    /// Stops following the network being connected to, as another one was
    /// picked or WiFi goes off: one that was new and never worked is
    /// forgotten.
    fn drop_wifi_attempt(&mut self) {
        let Some((attempt, _)) = self.wifi_attempt.take() else {
            return;
        };
        let Some(w) = self.wifi() else { return };
        if w.progress(&attempt) != Progress::Connected {
            if let Err(e) = w.forget_attempt(&attempt) {
                log::warn!("could not forget {}: {e:#}", attempt.ssid);
            }
        }
    }

    fn wifi(&mut self) -> Option<&Wifi> {
        if self.wifi.is_none() {
            self.wifi = Wifi::connect().ok();
        }
        self.wifi.as_ref()
    }

    fn bt(&mut self) -> Option<&mut Bluetooth> {
        if self.bt.is_none() {
            self.bt = Bluetooth::connect().ok();
        }
        self.bt.as_mut()
    }

    fn error(&self, what: &str, e: anyhow::Error) {
        log::warn!("{what}: {e:#}");
        let _ = self.events.send(SysEvent::Error(format!("{what}: {e}")));
    }

    fn handle(&mut self, cmd: SysCmd) {
        match cmd {
            SysCmd::RefreshWifi => self.report_wifi(),
            SysCmd::RefreshBt => self.report_bt(),
            SysCmd::SetWifi(on) => {
                if !on {
                    self.drop_wifi_attempt();
                }
                if let Some(Err(e)) = self.wifi().map(|w| w.set_enabled(on)) {
                    self.error("WiFi", e);
                }
                self.report_wifi();
            }
            SysCmd::ScanWifi => {
                match self.wifi().map(|w| w.request_scan()) {
                    Some(Ok(())) => self.wifi_scan = Some(Instant::now()),
                    Some(Err(e)) => self.error("WiFi scan", e),
                    None => {}
                }
                self.report_wifi();
            }
            // Tapped again while it connects: let it.
            SysCmd::ConnectWifi {
                ssid,
                password: None,
            } if self
                .wifi_attempt
                .as_ref()
                .is_some_and(|(a, _)| a.ssid == ssid) => {}
            SysCmd::ConnectWifi { ssid, password } => {
                self.drop_wifi_attempt();
                let result = self.wifi().map(|w| {
                    let nets = w.networks()?;
                    let net = nets
                        .iter()
                        .find(|n| n.ssid == ssid)
                        .ok_or_else(|| anyhow::anyhow!("{ssid} is no longer visible"))?;
                    w.connect_to(net, password.as_deref())
                });
                match result {
                    Some(Ok(attempt)) => {
                        self.wifi_attempt = Some((attempt, Instant::now()));
                        let _ = self
                            .events
                            .send(SysEvent::Info(format!("Connecting to {ssid}")));
                    }
                    Some(Err(e)) => self.error("WiFi", e),
                    None => {}
                }
                self.report_wifi();
            }
            SysCmd::DisconnectWifi => {
                self.drop_wifi_attempt();
                if let Some(Err(e)) = self.wifi().map(|w| w.disconnect()) {
                    self.error("WiFi", e);
                }
                self.report_wifi();
            }
            SysCmd::SetBt(on) => {
                if let Some(Err(e)) = self.bt().map(|b| b.set_powered(on)) {
                    self.error("Bluetooth", e);
                }
                self.report_bt();
            }
            SysCmd::ScanBt(on) => {
                let r = self.bt().map(|b| {
                    if on {
                        b.start_discovery()
                    } else {
                        b.stop_discovery()
                    }
                });
                match r {
                    Some(Ok(())) => self.bt_scanning = on,
                    Some(Err(e)) => self.error("Bluetooth", e),
                    None => {}
                }
                self.report_bt();
            }
            SysCmd::ConnectBt(path) => {
                self.bt_status = "Connecting…".into();
                self.report_bt();
                self.bt_scanning = false;
                // When it works, the device itself says that it is connected.
                if let Some(Err(e)) = self.bt().map(|b| b.pair_and_connect(&path)) {
                    self.error("Bluetooth", e);
                }
                self.bt_status.clear();
                self.report_bt();
            }
            SysCmd::DisconnectBt(path) => {
                if let Some(Err(e)) = self.bt().map(|b| b.disconnect(&path)) {
                    self.error("Bluetooth", e);
                }
                self.report_bt();
            }
            SysCmd::ForgetBt(path) => {
                if let Some(Err(e)) = self.bt().map(|b| b.forget(&path)) {
                    self.error("Bluetooth", e);
                }
                self.report_bt();
            }
            SysCmd::SetBrightness(p) => match Backlight::find() {
                Some(b) => {
                    if let Err(e) = b.set_percent(p) {
                        self.error("Brightness", e);
                    }
                }
                None => {
                    let _ = self.events.send(SysEvent::Brightness(None));
                }
            },
            SysCmd::PowerOff => {
                if let Err(e) = power::power_off() {
                    self.error("Shut down", e);
                }
            }
            SysCmd::Reboot => {
                if let Err(e) = power::reboot() {
                    self.error("Reboot", e);
                }
            }
        }
    }

    fn report_wifi(&mut self) {
        let connecting = self
            .wifi_attempt
            .as_ref()
            .map(|(a, _)| format!("Connecting to {}…", a.ssid));
        let scanning = self.wifi_scan.is_some_and(|t| t.elapsed() < WIFI_SCAN_TIME);
        let ev = match self.wifi() {
            Some(w) if w.is_available() => {
                let enabled = w.enabled().unwrap_or(false);
                let networks = if enabled {
                    w.networks().unwrap_or_default()
                } else {
                    Vec::new()
                };
                let status = match (connecting, networks.iter().find(|n| n.active)) {
                    _ if !enabled => "Off".into(),
                    (Some(c), _) => c,
                    (None, Some(n)) => format!("Connected to {}", n.ssid),
                    (None, None) if scanning => "Scanning…".into(),
                    (None, None) => "Not connected".into(),
                };
                SysEvent::Wifi {
                    available: true,
                    enabled,
                    networks,
                    status,
                }
            }
            _ => SysEvent::Wifi {
                available: false,
                enabled: false,
                networks: Vec::new(),
                status: String::new(),
            },
        };
        let _ = self.events.send(ev);
    }

    fn report_bt(&mut self) {
        let scanning = self.bt_scanning;
        let status = self.bt_status.clone();
        let ev = match self.bt() {
            Some(b) if b.is_available() => {
                let enabled = b.powered().unwrap_or(false);
                let devices = if enabled {
                    b.devices().unwrap_or_default()
                } else {
                    Vec::new()
                };
                let status = if !enabled {
                    "Off".into()
                } else if scanning {
                    "Searching…".into()
                } else if let Some(d) = devices.iter().find(|d| d.connected) {
                    format!("Connected to {}", d.name)
                } else if status.is_empty() {
                    "On".into()
                } else {
                    status
                };
                SysEvent::Bt {
                    available: true,
                    enabled,
                    devices,
                    scanning: scanning && enabled,
                    status,
                }
            }
            _ => SysEvent::Bt {
                available: false,
                enabled: false,
                devices: Vec::new(),
                scanning: false,
                status: String::new(),
            },
        };
        let _ = self.events.send(ev);
    }
}
