use tokio::net::TcpStream;
use tokio::sync::broadcast::Sender;
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;

use crate::channel::{self, ChannelMessage, MessageClient, TransferKind};
use crate::errors::AppError;
use crate::hdl::{InboundRequest, OutboundPayload, OutboundRequest, TransferState};
use crate::listen::{Listeners, REFRESH_INTERVAL};
use crate::utils::RemoteDeviceInfo;

const INNER_NAME: &str = "TcpServer";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SendInfo {
    pub id: String,
    pub name: String,
    pub addr: String,
    pub ob: OutboundPayload,
    /// When set, send over BLE instead of Wi-Fi/TCP: the recipient is a phone
    /// discovered over BLE. The send path re-scans for it by `name` (its LE
    /// address and PSM rotate) and dials the fresh target. `addr`/`id` may be a
    /// placeholder in this case. Ignored on non-Linux / non-experimental builds.
    #[serde(default)]
    pub ble: bool,
    /// A currently discovered Bluetooth entry matches the selected Wi-Fi
    /// entry. Use it only if TCP fails before the transfer starts.
    #[serde(default)]
    pub fallback_to_ble: bool,
}

pub struct TcpServer {
    endpoint_id: [u8; 4],
    listeners: Listeners,
    sender: Sender<ChannelMessage>,
    connect_receiver: Receiver<SendInfo>,
}

impl TcpServer {
    pub fn new(
        endpoint_id: [u8; 4],
        listeners: Listeners,
        sender: Sender<ChannelMessage>,
        connect_receiver: Receiver<SendInfo>,
    ) -> Result<Self, anyhow::Error> {
        Ok(Self {
            endpoint_id,
            listeners,
            sender,
            connect_receiver,
        })
    }

    pub async fn run(&mut self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!("{INNER_NAME}: service starting");
        let mut refresh = tokio::time::interval(REFRESH_INTERVAL);
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            let cctk = ctk.clone();

            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("{INNER_NAME}: tracker cancelled, breaking");
                    break;
                }
                Some(i) = self.connect_receiver.recv() => {
                    info!("{INNER_NAME}: connect_receiver: got {:?}", i);
                    let report_id = i.id.clone();
                    if let Err(e) = self.connect(cctk, i).await {
                        error!("{INNER_NAME}: error sending: {}", e);
                        // Surface the failure -- a click that only dies in the
                        // log looks like a dead button in the UI.
                        let _ = self.sender.send(ChannelMessage {
                            id: report_id,
                            msg: channel::Message::Client(MessageClient {
                                kind: TransferKind::Outbound,
                                state: Some(TransferState::Disconnected),
                                metadata: Default::default(),
                            }),
                        });
                    }
                }
                _ = refresh.tick() => self.listeners.refresh().await,
                (socket, remote_addr) = self.listeners.accept() => {
                    trace!("{INNER_NAME}: new client: {remote_addr}");
                    let esender = self.sender.clone();
                    let csender = self.sender.clone();

                    tokio::spawn(async move {
                        // Detect a Wi-Fi bandwidth-upgrade CLIENT_INTRODUCTION so it can be
                        // routed to its in-flight BLE session (Milestone A: observe only).
                        #[cfg(all(feature = "experimental", target_os = "linux"))]
                        {
                            let mut pbuf = [0u8; 512];
                            if let Ok(n) = socket.peek(&mut pbuf).await {
                                if let Some(eid) = crate::hdl::peek_client_introduction(&pbuf[..n]) {
                                    info!("{INNER_NAME}: BWU CLIENT_INTRODUCTION from {remote_addr} (endpoint_id={eid}) — routing TODO");
                                    return;
                                }
                            }
                        }
                        let mut ir = InboundRequest::new(socket, remote_addr.to_string(), csender);

                        loop {
                            match ir.handle().await {
                                Ok(_) => {},
                                Err(e) => match e.downcast_ref() {
                                    Some(AppError::NotAnError) => break,
                                    None => {
                                        if ir.state.state == TransferState::Initial {
                                            break;
                                        }

                                        if ir.state.state != TransferState::Finished {
                                            let _ = esender.send(ChannelMessage {
                                                id: remote_addr.to_string(),
                                                msg: channel::Message::Client(MessageClient {
                                                    kind: TransferKind::Inbound,
                                                    state: Some(TransferState::Disconnected),
                                                    metadata: Default::default()
                                                }),
                                            });
                                        }
                                        if ir.state.state == TransferState::Finished {
                                            // The peer closing after a completed transfer is normal.
                                            debug!("{INNER_NAME}: connection closed after transfer: {e}");
                                        } else {
                                            error!("{INNER_NAME}: error while handling client: {e} ({:?})", ir.state.state);
                                        }
                                        break;
                                    }
                                },
                            }
                        }
                    });
                }
            }
        }

        Ok(())
    }

    /// To be called inside a separate task if we want to handle concurrency
    pub async fn connect(&self, ctk: CancellationToken, si: SendInfo) -> Result<(), anyhow::Error> {
        // Pause BLE recipient scanning while transferring over Wi-Fi so combo
        // Wi-Fi+BT adapters (e.g. Intel BE200/AX210) don't suffer BT/Wi-Fi
        // coexistence TX stalls every scan cycle.
        #[cfg(all(feature = "experimental", target_os = "linux"))]
        let _disc_suppressor = crate::hdl::BleDiscoverySuppressor::new();
        #[cfg(feature = "experimental")]
        let _scan_suppressor = crate::hdl::BleScanSuppressor::new();

        #[cfg(all(feature = "experimental", target_os = "linux"))]
        if si.ble {
            // Prefer a live LAN mDNS endpoint over ble:// whenever both are
            // resolved for the same device (even if the user clicked the BLE card).
            if let Some(lan_addr) = crate::hdl::live_lan_endpoint(&si.name) {
                info!(
                    "{INNER_NAME}: preferring live LAN endpoint {lan_addr} over {} for {:?}",
                    si.id, si.name
                );
                if let Ok(Ok(socket)) = tokio::time::timeout(
                    std::time::Duration::from_millis(1200),
                    TcpStream::connect(&lan_addr),
                )
                .await
                {
                    return self.run_outbound_tcp(ctk, socket, si).await;
                }
                crate::hdl::evict_lan_endpoint(&lan_addr);
                info!("{INNER_NAME}: live LAN {lan_addr} unavailable; falling back to BLE");
            }
            drop(_scan_suppressor);
            drop(_disc_suppressor);
            return self.connect_ble(ctk, si).await;
        }

        info!("{INNER_NAME}: connecting directly over TCP to {}", si.addr);
        // A stale mDNS endpoint (device left the network) otherwise spins for
        // the OS's full connect timeout (~40s) with the UI stuck on it.
        let socket = match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            TcpStream::connect(&si.addr),
        )
        .await
        {
            Ok(Ok(socket)) => socket,
            result => {
                let err = match result {
                    Ok(Err(err)) => anyhow::Error::from(err),
                    Err(_) => anyhow::anyhow!("connect to {} timed out", si.addr),
                    Ok(Ok(_)) => unreachable!(),
                };
                #[cfg(all(feature = "experimental", target_os = "linux"))]
                if si.fallback_to_ble {
                    info!("{INNER_NAME}: Wi-Fi route unavailable ({err}); trying Bluetooth");
                    drop(_scan_suppressor);
                    drop(_disc_suppressor);
                    return self.connect_ble(ctk, si).await;
                }
                return Err(err);
            }
        };
        self.run_outbound_tcp(ctk, socket, si).await
    }

    async fn run_outbound_tcp(
        &self,
        ctk: CancellationToken,
        socket: TcpStream,
        si: SendInfo,
    ) -> Result<(), anyhow::Error> {
        let _ = socket.set_nodelay(true);

        // Wrap in the migratable stream so a bandwidth upgrade can swap the
        // transport even on a direct TCP send (Windows receivers demand the
        // payload over an upgraded channel).
        #[cfg(all(feature = "experimental", target_os = "linux"))]
        let socket = crate::hdl::MigratableStream::Tcp(socket);

        let report_id = si.id.clone();
        let mut or = OutboundRequest::new(
            self.endpoint_id,
            socket,
            si.id,
            self.sender.clone(),
            si.ob,
            RemoteDeviceInfo {
                device_type: crate::DeviceType::Unknown,
                name: si.name,
            },
        );

        // Send connection request
        or.send_connection_request().await?;
        // Send UKEY init
        or.send_ukey2_client_init().await?;

        self.drive_outbound(ctk, or, report_id).await;
        Ok(())
    }

    /// Send over BLE to a phone discovered on its receive screen. Re-scans for
    /// it by name (its LE address and PSM rotate), dials the fresh target, then
    /// drives the same outbound handshake over the L2CAP-backed stream.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    async fn connect_ble(&self, ctk: CancellationToken, si: SendInfo) -> Result<(), anyhow::Error> {
        use crate::hdl::{
            dial, dial_rfcomm, invalidate_cached_target, recent_rfcomm_target,
            remove_stale_bluez_device, scan_once,
        };
        use std::time::Duration;

        debug!("{INNER_NAME}: BLE send to {:?}", si.name);
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        adapter.set_powered(true).await?;

        // Airtime for the scan/connect/transfer; stops both the receiver
        // scanner and the outbound BLE recipient discovery loop.
        let _disc_suppressor = crate::hdl::BleDiscoverySuppressor::new();
        let _suppressor = crate::hdl::BleScanSuppressor::new();

        let mut tried: Vec<bluer::Address> = Vec::new();
        let mut tried_classic = std::collections::HashSet::new();
        let mut connected = None;
        let mut last_err: Option<anyhow::Error> = None;

        // Fast path: if discovery just saw this RFCOMM-only device (static BR/EDR
        // MAC, no rotating L2CAP PSM), dial RFCOMM directly without burning a scan.
        if let Some((recent, mac)) =
            recent_rfcomm_target(&si.name).and_then(|r| r.bt_mac.map(|m| (r, m)))
        {
            tried_classic.insert(mac);
            match dial_rfcomm(mac).await {
                Ok(stream) => {
                    connected = Some((stream, recent.rdi));
                }
                Err(e) => {
                    debug!("{INNER_NAME}: fast-path RFCOMM to {mac} failed ({e}); scanning");
                    invalidate_cached_target(&si.name, Some(recent.addr));
                    remove_stale_bluez_device(&adapter, recent.addr).await;
                    last_err = Some(e);
                }
            }
        }

        // The phone rotates its LE address (and PSM) every few minutes, and a
        // scan can still surface the pre-rotation address from BlueZ's cache.
        // A failed dial retries with a fresh scan. Addresses that already
        // failed are deprioritized; cached stale entries are evicted on timeout.
        for round in 1..=3u8 {
            if connected.is_some() {
                break;
            }
            if round > 1 {
                // Brief settle so BlueZ finishes winding the previous discovery/dial down.
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
            let targets = match scan_once(&adapter, Duration::from_secs(12), Some(&si.name)).await {
                Ok(t) => t,
                Err(e) => {
                    warn!("{INNER_NAME}: scan round {round} failed ({e}); retrying");
                    last_err = Some(e);
                    continue;
                }
            };
            let (fresh, retry): (Vec<_>, Vec<_>) =
                targets.into_iter().partition(|t| !tried.contains(&t.addr));
            let Some(target) = fresh
                .into_iter()
                .next()
                .or_else(|| retry.into_iter().next())
            else {
                last_err = Some(anyhow::anyhow!(
                    "{} is no longer advertising over BLE",
                    si.name
                ));
                continue;
            };
            match dial(&adapter, &target).await {
                Ok(stream) => {
                    connected = Some((stream, target.rdi));
                    break;
                }
                Err(e) => {
                    warn!(
                        "{INNER_NAME}: dial {} failed on round {round} ({e}); re-scanning",
                        target.addr
                    );
                    tried.push(target.addr);
                    invalidate_cached_target(&si.name, Some(target.addr));
                    last_err = Some(e);
                    // The phone can advertise both methods. A working LE
                    // socket alone does not mean the app answered its setup.
                    // Try the advertised Classic service once before retrying LE.
                    if let Some(mac) = target
                        .bt_mac
                        .filter(|mac| target.psm.is_some() && tried_classic.insert(*mac))
                    {
                        info!(
                            "{INNER_NAME}: trying receiver's advertised Classic Bluetooth service"
                        );
                        match tokio::time::timeout(Duration::from_secs(8), dial_rfcomm(mac)).await {
                            Ok(Ok(stream)) => {
                                connected = Some((stream, target.rdi));
                                break;
                            }
                            Ok(Err(err)) => {
                                warn!("{INNER_NAME}: Classic Bluetooth unavailable: {err}")
                            }
                            Err(_) => warn!("{INNER_NAME}: Classic Bluetooth fallback timed out"),
                        }
                    }
                }
            }
        }
        let Some((stream, rdi)) = connected else {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("BLE connect failed")));
        };

        // A payload that fits comfortably over BLE never needs a Wi-Fi
        // upgrade: a few bytes of pasted text shouldn't cost a multi-second
        // Wi-Fi Direct join that also drops this machine off its own network.
        let OutboundPayload::Files(files) = &si.ob;
        let total_bytes: u64 = files
            .iter()
            .filter_map(|f| std::fs::metadata(f).ok().map(|m| m.len()))
            .sum();

        // The UI knows this transfer by `si.id` (the `ble://<name>` endpoint
        // id) -- a Disconnected report under any other id renders as a
        // detached "Unknown" card.
        let report_id = si.id.clone();
        let is_rfcomm = matches!(stream, crate::hdl::MigratableStream::Rfcomm(_));
        let mut or = OutboundRequest::new(
            self.endpoint_id,
            stream,
            si.id,
            self.sender.clone(),
            si.ob,
            rdi,
        );
        #[allow(clippy::absurd_extreme_comparisons)]
        if total_bytes <= crate::hdl::PREFER_WIFI_ABOVE_BYTES {
            // Bluetooth/BLE_L2CAP only: the phone (advertiser) has no Wi-Fi
            // medium in common with us, so it never offers an upgrade.
            info!("{INNER_NAME}: {total_bytes}-byte payload; Bluetooth only, no Wi-Fi upgrade");
            or.set_mediums(if is_rfcomm { vec![2] } else { vec![10] });
        } else if is_rfcomm {
            // Connected over Classic Bluetooth RFCOMM (2): advertise WIFI_LAN (5),
            // WIFI_HOTSPOT (3), and BLUETOOTH (2). Omit WIFI_DIRECT (8) because
            // Android phones leave WifiDirect SSID/password empty for Windows peers
            // and fall back to WIFI_HOTSPOT with explicit credentials instead.
            or.set_mediums(vec![5, 3, 2]);
        } else {
            // Advertise WIFI_LAN (5) + WIFI_HOTSPOT (3) + BLE_L2CAP (10).
            // Omit WIFI_DIRECT (8) so the phone either picks WIFI_LAN (same LAN)
            // or WIFI_HOTSPOT (phone hosts an AP with explicit SSID/password).
            or.set_mediums(vec![5, 3, 10]);
        }

        or.send_connection_request().await?;
        or.send_ukey2_client_init().await?;

        self.drive_outbound(ctk, or, report_id).await;
        Ok(())
    }

    /// Drives an outbound transfer to completion, reporting a Disconnected state
    /// on an unexpected error. Generic over the transport (`TcpStream` for
    /// Wi-Fi, the BLE-backed stream for L2CAP).
    async fn drive_outbound<S>(
        &self,
        ctk: CancellationToken,
        mut or: OutboundRequest<S>,
        report_id: String,
    ) where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + crate::hdl::WifiUpgradable,
    {
        loop {
            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("{INNER_NAME}: tracker cancelled, breaking");
                    break;
                },
                r = or.handle() => {
                    if let Err(e) = r {
                        match e.downcast_ref() {
                            Some(AppError::NotAnError) => break,
                            None => {
                                if or.state.state == TransferState::Initial {
                                    break;
                                }

                                if or.state.state != TransferState::Finished && or.state.state != TransferState::Cancelled {
                                    let _ = self.sender.clone().send(ChannelMessage {
                                        id: report_id.clone(),
                                        msg: channel::Message::Client(MessageClient {
                                            kind: TransferKind::Outbound,
                                            state: Some(TransferState::Disconnected),
                                            metadata: Default::default()
                                        }),
                                    });
                                }
                                if or.state.state == TransferState::Finished {
                                    // The peer closing after a completed transfer is normal.
                                    debug!("{INNER_NAME}: connection closed after transfer: {e}");
                                } else {
                                    error!("{INNER_NAME}: error while handling client: {e} ({:?})", or.state.state);
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}
