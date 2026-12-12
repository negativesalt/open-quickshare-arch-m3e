use std::collections::HashMap;
use std::sync::RwLock;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use once_cell::sync::Lazy;
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::DeviceType;
use crate::utils::{is_not_self_ip, parse_mdns_endpoint_info};

/// Live mDNS-resolved LAN endpoints keyed by service fullname -> `(device_name, ip:port)`.
/// Cleared when discovery stops so stale LAN entries never linger across sessions.
static LIVE_LAN_ENDPOINTS: Lazy<RwLock<HashMap<String, (String, String)>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

pub(crate) fn live_lan_endpoint(name: &str) -> Option<String> {
    let guard = LIVE_LAN_ENDPOINTS.read().ok()?;
    let mut matches = guard
        .values()
        .filter(|(dev_name, _)| dev_name == name)
        .map(|(_, addr)| addr.as_str());
    let first = matches.next()?;
    if matches.any(|other| other != first) {
        return None;
    }
    Some(first.to_owned())
}

pub(crate) fn evict_lan_endpoint(addr: &str) {
    if let Ok(mut guard) = LIVE_LAN_ENDPOINTS.write() {
        guard.retain(|_, (_, entry_addr)| entry_addr != addr);
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct EndpointInfo {
    pub fullname: String,
    pub id: String,
    pub name: Option<String>,
    pub ip: Option<String>,
    pub port: Option<String>,
    pub rtype: Option<DeviceType>,
    pub present: Option<bool>,
    /// Set for a recipient discovered over BLE (a phone on its receive screen).
    /// `ble_addr` is the peer's current LE address; `ble_psm` its L2CAP PSM.
    /// Both rotate, so the send path re-scans by name before dialing — these are
    /// a hint and the marker that this endpoint is reachable over BLE.
    pub ble_addr: Option<String>,
    pub ble_psm: Option<u16>,
}

pub struct MDnsDiscovery {
    daemon: ServiceDaemon,
    sender: broadcast::Sender<EndpointInfo>,
}

impl MDnsDiscovery {
    pub fn new(sender: broadcast::Sender<EndpointInfo>) -> Result<Self, anyhow::Error> {
        let daemon = ServiceDaemon::new()?;
        daemon.disable_interface("CloudflareWARP")?;
        daemon.disable_interface("lo")?;

        Ok(Self { daemon, sender })
    }

    pub async fn run(self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!("MDnsDiscovery: service starting");

        let service_type = "_FC9F5ED42C8A._tcp.local.";
        let receiver = self.daemon.browse(service_type)?;

        // Map with fullname as key and EndpointInfo as value
        let mut cache: HashMap<String, EndpointInfo> = HashMap::new();

        loop {
            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("MDnsDiscovery: tracker cancelled, breaking");
                    break;
                }
                r = receiver.recv_async() => {
                    match r {
                        Ok(event) => {
                            match event {
                                ServiceEvent::ServiceResolved(info) => {
                                    let port = info.get_port();

                                    let ips = info.get_addresses_v4();

                                    // Decode the "n" text properties
                                    let n = match info.get_property("n") {
                                        Some(_n) => _n,
                                        None => continue,
                                    };

                                    // Parse the endpoint info
                                    let (dt, dn) = match parse_mdns_endpoint_info(n.val_str()) {
                                        Ok(r) => r,
                                        Err(_) => continue
                                    };

                                    let fullname = info.get_fullname().to_string();
                                    // An announcement can carry addresses from multiple
                                    // interfaces. Try the ones on our LAN first and avoid
                                    // blocking discovery on a stale address for seconds.
                                    let mut candidates: Vec<_> = ips.into_iter().copied()
                                        .filter(is_not_self_ip)
                                        .collect();
                                    candidates.sort_by_key(|ip| !crate::utils::same_subnet(ip.octets()));
                                    for ip in candidates {
                                        let ip_port = format!("{ip}:{port}");
                                        let probe = tokio::time::timeout(
                                            std::time::Duration::from_millis(500),
                                            TcpStream::connect((ip, port)),
                                        ).await;
                                        if !matches!(probe, Ok(Ok(_))) {
                                            continue;
                                        }
                                        let ei = EndpointInfo {
                                            fullname: fullname.clone(),
                                            id: ip_port.clone(),
                                            name: Some(dn.clone()),
                                            ip: Some(ip.to_string()),
                                            port: Some(port.to_string()),
                                            rtype: Some(dt),
                                            present: Some(true),
                                            ble_addr: None,
                                            ble_psm: None,
                                        };
                                        info!("ServiceResolved: Resolved a new service: {:?}", ei);
                                        if let Ok(mut live) = LIVE_LAN_ENDPOINTS.write() {
                                            live.insert(fullname.clone(), (dn, ip_port));
                                        }
                                        cache.insert(fullname.clone(), ei.clone());
                                        let _ = self.sender.send(ei);
                                        break;
                                    }
                                }
                                ServiceEvent::ServiceRemoved(_, fullname) => {
                                    trace!("ServiceRemoved: checking if should remove {}", fullname);
                                    // Only remove if it has not been seen in the last cleanup_threshold
                                    let should_remove = cache.get(&fullname).map(|ei| ei.id.clone());

                                    if let Some(id) = should_remove {
                                        info!("ServiceRemoved: Remove a previous service: {}", fullname);
                                        cache.remove(&fullname);
                                        if let Ok(mut live) = LIVE_LAN_ENDPOINTS.write() {
                                            live.remove(&fullname);
                                        }
                                        let _ = self.sender.send(EndpointInfo {
                                            id,
                                            ..Default::default()
                                        });
                                    }
                                }
                                ServiceEvent::SearchStarted(_) | ServiceEvent::SearchStopped(_) => {}
                                _ => {}
                            }
                        },
                        Err(err) => {
                            debug!("MDnsDiscovery: browse stream closed: {err}");
                            break;
                        },
                    }
                }
            }
        }

        if let Ok(mut live) = LIVE_LAN_ENDPOINTS.write() {
            live.clear();
        }
        let _ = self.daemon.stop_browse(service_type);
        if let Ok(rx) = self.daemon.shutdown() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv_async()).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_lan_endpoint_tracks_and_clears_by_device_name() {
        let fullname = "test-lan._FC9F5ED42C8A._tcp.local.".to_string();
        {
            let mut live = LIVE_LAN_ENDPOINTS.write().unwrap();
            live.insert(
                fullname.clone(),
                ("ZilchTest".into(), "192.168.1.42:43563".into()),
            );
        }
        assert_eq!(
            live_lan_endpoint("ZilchTest").as_deref(),
            Some("192.168.1.42:43563")
        );
        {
            let mut live = LIVE_LAN_ENDPOINTS.write().unwrap();
            live.remove(&fullname);
        }
        assert_eq!(live_lan_endpoint("ZilchTest"), None);
    }
}
