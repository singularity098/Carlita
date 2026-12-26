//! WiFi through NetworkManager's D-Bus API.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const DEVICE_TYPE_WIFI: u32 = 2;
/// NM_802_11_AP_FLAGS_PRIVACY
const AP_FLAGS_PRIVACY: u32 = 0x1;
/// NM_802_11_AP_SEC_KEY_MGMT_*: how an access point's WPA and RSN flags say
/// one signs in.
const KEY_MGMT_PSK: u32 = 0x100;
const KEY_MGMT_802_1X: u32 = 0x200;
const KEY_MGMT_SAE: u32 = 0x400;
const KEY_MGMT_OWE: u32 = 0x800;
const KEY_MGMT_OWE_TM: u32 = 0x1000;
/// NM_ACTIVE_CONNECTION_STATE_*
const STATE_ACTIVATED: u32 = 2;
const STATE_DEACTIVATING: u32 = 3;
const STATE_DEACTIVATED: u32 = 4;

/// How to sign in to a network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Security {
    Open,
    /// Open, but encrypted ("enhanced open").
    Owe,
    /// A password: WPA2, and WPA3 where the access point also takes WPA2.
    Psk,
    /// A password, WPA3 only.
    Sae,
    /// A user name and more (WPA enterprise).
    Enterprise,
}

impl Security {
    fn of(flags: u32, wpa: u32, rsn: u32) -> Self {
        let has = |f: u32| (wpa | rsn) & f != 0;
        if has(KEY_MGMT_PSK) {
            Self::Psk
        } else if has(KEY_MGMT_SAE) {
            Self::Sae
        } else if has(KEY_MGMT_802_1X) {
            Self::Enterprise
        } else if has(KEY_MGMT_OWE | KEY_MGMT_OWE_TM) {
            Self::Owe
        } else if flags & AP_FLAGS_PRIVACY != 0 || wpa != 0 || rsn != 0 {
            Self::Psk
        } else {
            Self::Open
        }
    }
}

/// A connection being made (see [`Wifi::progress`]).
#[derive(Debug)]
pub struct Attempt {
    pub ssid: String,
    active: OwnedObjectPath,
    /// The profile made for it, when there was none.
    added: Option<OwnedObjectPath>,
}

impl Attempt {
    /// Whether NetworkManager did not know the network before.
    pub fn is_new(&self) -> bool {
        self.added.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Connecting,
    Connected,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WifiNetwork {
    pub ssid: String,
    /// Signal strength 0..=100.
    pub strength: u8,
    pub secured: bool,
    pub active: bool,
    /// Whether NetworkManager already has a saved profile for it.
    pub known: bool,
    pub(crate) security: Security,
    pub(crate) ap_path: String,
}

pub struct Wifi {
    conn: Connection,
}

impl Wifi {
    pub fn connect() -> Result<Self> {
        Ok(Self {
            conn: crate::system_bus().context("connecting to the system D-Bus")?,
        })
    }

    fn proxy(&self, path: &str, iface: &'static str) -> Result<Proxy<'static>> {
        Ok(Proxy::new(&self.conn, NM, path.to_string(), iface)?)
    }

    fn nm(&self) -> Result<Proxy<'static>> {
        self.proxy(NM_PATH, NM)
    }

    pub fn is_available(&self) -> bool {
        self.wifi_device().is_ok()
    }

    pub fn enabled(&self) -> Result<bool> {
        Ok(self.nm()?.get_property("WirelessEnabled")?)
    }

    pub fn set_enabled(&self, on: bool) -> Result<()> {
        self.nm()?.set_property("WirelessEnabled", on)?;
        Ok(())
    }

    fn wifi_device(&self) -> Result<OwnedObjectPath> {
        let devices: Vec<OwnedObjectPath> = self.nm()?.call("GetDevices", &())?;
        for d in devices {
            let p = self.proxy(d.as_str(), "org.freedesktop.NetworkManager.Device")?;
            if p.get_property::<u32>("DeviceType").unwrap_or(0) == DEVICE_TYPE_WIFI {
                return Ok(d);
            }
        }
        bail!("no WiFi device found")
    }

    /// Asks the device to rescan; results show up in [`Wifi::networks`] a few seconds later.
    pub fn request_scan(&self) -> Result<()> {
        let dev = self.wifi_device()?;
        let p = self.proxy(
            dev.as_str(),
            "org.freedesktop.NetworkManager.Device.Wireless",
        )?;
        let opts: HashMap<&str, Value> = HashMap::new();
        p.call_method("RequestScan", &(opts,))?;
        Ok(())
    }

    fn known_ssids(&self) -> Vec<(String, OwnedObjectPath)> {
        let mut out = Vec::new();
        let Ok(settings) = self.proxy(
            "/org/freedesktop/NetworkManager/Settings",
            "org.freedesktop.NetworkManager.Settings",
        ) else {
            return out;
        };
        let Ok(conns) = settings.call::<_, _, Vec<OwnedObjectPath>>("ListConnections", &()) else {
            return out;
        };
        for c in conns {
            let Ok(p) = self.proxy(
                c.as_str(),
                "org.freedesktop.NetworkManager.Settings.Connection",
            ) else {
                continue;
            };
            let Ok(s) = p
                .call::<_, _, HashMap<String, HashMap<String, zbus::zvariant::OwnedValue>>>(
                    "GetSettings",
                    &(),
                )
            else {
                continue;
            };
            if let Some(ssid) = s
                .get("802-11-wireless")
                .and_then(|w| crate::prop::<Vec<u8>>(w, "ssid"))
            {
                out.push((String::from_utf8_lossy(&ssid).into_owned(), c));
            }
        }
        out
    }

    /// Visible networks, strongest first, one entry per SSID.
    pub fn networks(&self) -> Result<Vec<WifiNetwork>> {
        let dev = self.wifi_device()?;
        let wl = self.proxy(
            dev.as_str(),
            "org.freedesktop.NetworkManager.Device.Wireless",
        )?;
        let aps: Vec<OwnedObjectPath> = wl.call("GetAllAccessPoints", &())?;
        let active: OwnedObjectPath = wl
            .get_property("ActiveAccessPoint")
            .unwrap_or_else(|_| OwnedObjectPath::try_from("/").unwrap());
        let known = self.known_ssids();

        let mut nets: Vec<WifiNetwork> = Vec::new();
        for ap in aps {
            let p = self.proxy(ap.as_str(), "org.freedesktop.NetworkManager.AccessPoint")?;
            let ssid: Vec<u8> = p.get_property("Ssid").unwrap_or_default();
            if ssid.is_empty() {
                continue; // hidden network
            }
            let ssid = String::from_utf8_lossy(&ssid).into_owned();
            let flags: u32 = p.get_property("Flags").unwrap_or(0);
            let wpa: u32 = p.get_property("WpaFlags").unwrap_or(0);
            let rsn: u32 = p.get_property("RsnFlags").unwrap_or(0);
            let security = Security::of(flags, wpa, rsn);
            let net = WifiNetwork {
                strength: p.get_property("Strength").unwrap_or(0),
                secured: !matches!(security, Security::Open | Security::Owe),
                security,
                active: ap == active,
                known: known.iter().any(|(s, _)| *s == ssid),
                ssid,
                ap_path: ap.to_string(),
            };
            match nets.iter_mut().find(|n| n.ssid == net.ssid) {
                Some(existing) if existing.strength < net.strength && !existing.active => {
                    *existing = net
                }
                Some(existing) => existing.active |= net.active,
                None => nets.push(net),
            }
        }
        nets.sort_by(|a, b| b.active.cmp(&a.active).then(b.strength.cmp(&a.strength)));
        Ok(nets)
    }

    /// Starts connecting to a network; [`Wifi::progress`] tells what comes
    /// of it. `password` is only needed for secured networks without a saved
    /// profile.
    pub fn connect_to(&self, net: &WifiNetwork, password: Option<&str>) -> Result<Attempt> {
        let dev = self.wifi_device()?;
        let ap = ObjectPath::try_from(net.ap_path.as_str())?;
        let nm = self.nm()?;
        if let Some((_, conn)) = self.known_ssids().into_iter().find(|(s, _)| *s == net.ssid) {
            if password.is_none() {
                let active: OwnedObjectPath = nm.call("ActivateConnection", &(conn, &dev, &ap))?;
                return Ok(Attempt {
                    ssid: net.ssid.clone(),
                    active,
                    added: None,
                });
            }
        }
        let mut settings: HashMap<&str, HashMap<&str, Value>> = HashMap::new();
        settings.insert(
            "802-11-wireless",
            HashMap::from([("ssid", Value::from(net.ssid.as_bytes().to_vec()))]),
        );
        settings.insert(
            "connection",
            HashMap::from([
                ("id", Value::from(net.ssid.clone())),
                ("type", Value::from("802-11-wireless")),
            ]),
        );
        let key_mgmt = match net.security {
            Security::Open => None,
            Security::Owe => Some("owe"),
            Security::Psk => Some("wpa-psk"),
            Security::Sae => Some("sae"),
            Security::Enterprise => bail!(
                "{} needs a user name: set it up in the desktop's network settings",
                net.ssid
            ),
        };
        if let Some(key_mgmt) = key_mgmt {
            let mut security = HashMap::from([("key-mgmt", Value::from(key_mgmt))]);
            if net.secured {
                let Some(pw) = password else {
                    bail!("a password is required for {}", net.ssid)
                };
                security.insert("psk", Value::from(pw.to_string()));
            }
            settings.insert("802-11-wireless-security", security);
        }
        let (added, active): (OwnedObjectPath, OwnedObjectPath) =
            nm.call("AddAndActivateConnection", &(settings, &dev, &ap))?;
        Ok(Attempt {
            ssid: net.ssid.clone(),
            active,
            added: Some(added),
        })
    }

    pub fn progress(&self, attempt: &Attempt) -> Progress {
        let state = self
            .proxy(
                attempt.active.as_str(),
                "org.freedesktop.NetworkManager.Connection.Active",
            )
            .and_then(|p| Ok(p.get_property::<u32>("State")?));
        match state {
            Ok(STATE_ACTIVATED) => Progress::Connected,
            // NetworkManager forgets one that failed soon after.
            Ok(STATE_DEACTIVATING | STATE_DEACTIVATED) | Err(_) => Progress::Failed,
            Ok(_) => Progress::Connecting,
        }
    }

    /// Deletes the profile made for an attempt that came to nothing.
    /// NetworkManager keeps it, wrong password and all, so the network would
    /// count as known and never ask for the password again.
    pub fn forget_attempt(&self, attempt: &Attempt) -> Result<()> {
        if let Some(added) = &attempt.added {
            self.proxy(
                added.as_str(),
                "org.freedesktop.NetworkManager.Settings.Connection",
            )?
            .call_method("Delete", &())?;
        }
        Ok(())
    }

    pub fn disconnect(&self) -> Result<()> {
        let dev = self.wifi_device()?;
        self.proxy(dev.as_str(), "org.freedesktop.NetworkManager.Device")?
            .call_method("Disconnect", &())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_how_to_sign_in() {
        // As NetworkManager reports them: ciphers in the low bits.
        let ccmp = 0x8 | 0x80;
        let of = Security::of;
        assert_eq!(of(0, 0, 0), Security::Open);
        assert_eq!(of(1, 0, ccmp | KEY_MGMT_PSK), Security::Psk);
        assert_eq!(of(1, KEY_MGMT_PSK, 0), Security::Psk);
        // WPA2 and WPA3: the password works either way.
        let mixed = ccmp | KEY_MGMT_PSK | KEY_MGMT_SAE;
        assert_eq!(of(1, 0, mixed), Security::Psk);
        assert_eq!(of(1, 0, ccmp | KEY_MGMT_SAE), Security::Sae);
        assert_eq!(of(1, 0, ccmp | KEY_MGMT_802_1X), Security::Enterprise);
        assert_eq!(of(0, 0, ccmp | KEY_MGMT_OWE), Security::Owe);
    }
}
