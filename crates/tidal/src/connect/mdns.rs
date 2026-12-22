//! mDNS advertisement of `_tidalconnect._tcp.local.` so TIDAL apps discover Sonora on the LAN.

use std::net::IpAddr;

use anyhow::{Context as _, Result};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::sync::mpsc::UnboundedSender;

use super::device::MODEL_NAME;

const SERVICE_TYPE: &str = "_tidalconnect._tcp.local.";
const CAPABILITIES: &str = "0";
const VERSION: &str = "1";
/// Maximum byte length allowed for mDNS TXT / instance name fields.
const MAX_FIELD_LEN: usize = 255;

/// Advertises Sonora as a TIDAL Connect receiver over mDNS until dropped.
pub(super) struct MdnsAdvertisement {
    daemon: ServiceDaemon,
    fullname: String,
    device_id: String,
    port: u16,
    friendly_name: String,
}

impl MdnsAdvertisement {
    /// Registers `_tidalconnect._tcp.local.` on `port` with the given device id and friendly name.
    pub(super) fn start(device_id: String, port: u16, friendly_name: String) -> Result<Self> {
        let daemon = ServiceDaemon::new().context("cannot start mdns daemon for tidal connect")?;
        let info = build_service_info(&device_id, port, &friendly_name)?;
        let fullname = info.get_fullname().to_owned();
        daemon
            .register(info)
            .context("cannot register tidal connect mdns service")?;
        log::info!(
            "tidal: connect: mdns registered {fullname} on port {port} as \"{friendly_name}\""
        );
        Ok(Self {
            daemon,
            fullname,
            device_id,
            port,
            friendly_name,
        })
    }

    /// Updates the advertised friendly name (`fn` TXT record) in place.
    pub(super) fn rename(&mut self, friendly_name: String) -> Result<()> {
        if self.friendly_name == friendly_name {
            return Ok(());
        }
        let info = build_service_info(&self.device_id, self.port, &friendly_name)?;
        self.daemon
            .register(info)
            .context("cannot update tidal connect mdns friendly name")?;
        self.friendly_name = friendly_name;
        log::debug!(
            "tidal: connect: mdns friendly name updated to \"{}\"",
            self.friendly_name
        );
        Ok(())
    }
}

impl Drop for MdnsAdvertisement {
    fn drop(&mut self) {
        if let Ok(receiver) = self.daemon.unregister(&self.fullname) {
            let _ = receiver.recv_timeout(std::time::Duration::from_millis(500));
        }
        let _ = self.daemon.shutdown();
        log::debug!("tidal: connect: mdns service stopped");
    }
}

/// A remote TIDAL Connect receiver discovered on the LAN via mDNS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiscoveredReceiver {
    pub id: String,
    pub fullname: String,
    pub name: String,
    pub addr: IpAddr,
    pub port: u16,
}

/// Discovery updates emitted by [`MdnsBrowser`].
#[derive(Clone, Debug)]
pub(super) enum DiscoveryEvent {
    Found(DiscoveredReceiver),
    Removed(String),
}

/// Browses `_tidalconnect._tcp.local.` on the LAN until dropped.
pub(super) struct MdnsBrowser {
    daemon: ServiceDaemon,
}

impl MdnsBrowser {
    /// Starts browsing for TIDAL Connect receivers, ignoring our own `own_device_id`.
    pub(super) fn start(
        own_device_id: String,
        tx: UnboundedSender<DiscoveryEvent>,
    ) -> Result<Self> {
        let daemon = ServiceDaemon::new().context("cannot start mdns browser for tidal connect")?;
        let receiver = daemon
            .browse(SERVICE_TYPE)
            .context("cannot browse tidal connect mdns services")?;
        std::thread::Builder::new()
            .name("tidal-mdns-browse".to_owned())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    match event {
                        ServiceEvent::ServiceResolved(info) => {
                            let id = info
                                .get_property_val_str("id")
                                .unwrap_or_default()
                                .trim()
                                .to_owned();
                            if id.is_empty() || id == own_device_id {
                                continue;
                            }
                            let Some(addr) = preferred_ip(info.get_addresses()) else {
                                continue;
                            };
                            let name = info
                                .get_property_val_str("fn")
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| info.get_property_val_str("mn"))
                                .unwrap_or("TIDAL Connect")
                                .trim()
                                .to_owned();
                            let found = DiscoveredReceiver {
                                id,
                                fullname: info.get_fullname().to_owned(),
                                name,
                                addr,
                                port: info.get_port(),
                            };
                            if tx.send(DiscoveryEvent::Found(found)).is_err() {
                                break;
                            }
                        }
                        ServiceEvent::ServiceRemoved(_, fullname) => {
                            if tx.send(DiscoveryEvent::Removed(fullname)).is_err() {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            })
            .context("cannot spawn tidal connect mdns browser thread")?;
        log::info!("tidal: connect: browsing {SERVICE_TYPE}");
        Ok(Self { daemon })
    }
}

impl Drop for MdnsBrowser {
    fn drop(&mut self) {
        let _ = self.daemon.stop_browse(SERVICE_TYPE);
        let _ = self.daemon.shutdown();
        log::debug!("tidal: connect: mdns browser stopped");
    }
}

fn preferred_ip(addrs: &std::collections::HashSet<mdns_sd::ScopedIp>) -> Option<IpAddr> {
    let mut loopback = None;
    let mut v6 = None;
    for scoped in addrs {
        let ip = scoped.to_ip_addr();
        match ip {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() => return Some(ip),
            IpAddr::V4(_) if loopback.is_none() => loopback = Some(ip),
            IpAddr::V6(v6_addr) if !v6_addr.is_loopback() && v6.is_none() => v6 = Some(ip),
            _ => {}
        }
    }
    v6.or(loopback)
        .or_else(|| addrs.iter().next().map(|s| s.to_ip_addr()))
}

fn build_service_info(device_id: &str, port: u16, friendly_name: &str) -> Result<ServiceInfo> {
    let instance = truncate(&format!("{MODEL_NAME}-{device_id}"), MAX_FIELD_LEN);
    let host_raw = gethostname::gethostname().to_string_lossy().into_owned();
    let host_clean: String = host_raw
        .trim()
        .trim_end_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let host_label = if host_clean.is_empty() {
        "sonora"
    } else {
        &host_clean
    };
    let host_name = format!("{host_label}.local.");
    let fn_value = truncate(friendly_name, MAX_FIELD_LEN);

    let properties = [
        ("mn", MODEL_NAME),
        ("ca", CAPABILITIES),
        ("id", device_id),
        ("fn", fn_value.as_str()),
        ("ve", VERSION),
    ];

    let info = ServiceInfo::new(
        SERVICE_TYPE,
        &instance,
        &host_name,
        "",
        port,
        &properties[..],
    )
    .context("cannot build tidal connect mdns service info")?
    .enable_addr_auto();

    Ok(info)
}

fn truncate(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}
