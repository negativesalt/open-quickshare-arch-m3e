use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use anyhow::anyhow;
use bytes::Bytes;
use futures::FutureExt;
use hmac::{Hmac, KeyInit, Mac};
use libaes::{AES_256_KEY_LEN, Cipher};
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::ToSec1Point;
use prost::Message;
use rand::RngExt;
use sha2::{Digest, Sha256, Sha512};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast::{Receiver, Sender};

use super::info::{
    FileState, InternalFileInfo, TransferFile, TransferMetadata, TransferPayload,
    TransferPayloadKind,
};
use super::{InnerState, TransferState, file_cancel_frame, inbound::read_frame_resumable};
use crate::channel::{self, ChannelMessage, MessageClient, TransferAction, TransferKind};
use crate::location_nearby_connections::bandwidth_upgrade_negotiation_frame::upgrade_path_info::Medium;
use crate::location_nearby_connections::connection_response_frame::ResponseStatus;
use crate::location_nearby_connections::payload_transfer_frame::{
    PacketType, PayloadChunk, PayloadHeader, control_message, payload_header,
};
use crate::location_nearby_connections::{KeepAliveFrame, OfflineFrame, PayloadTransferFrame};
use crate::securegcm::ukey2_alert::AlertType;
use crate::securegcm::ukey2_client_init::CipherCommitment;
use crate::securegcm::{
    DeviceToDeviceMessage, GcmMetadata, Type, Ukey2Alert, Ukey2ClientFinished, Ukey2ClientInit,
    Ukey2HandshakeCipher, Ukey2Message, Ukey2ServerInit, ukey2_message,
};
use crate::securemessage::{
    EcP256PublicKey, EncScheme, GenericPublicKey, Header, HeaderAndBody, PublicKeyType,
    SecureMessage, SigScheme,
};
use crate::sharing_nearby::{
    FileMetadata, IntroductionFrame, file_metadata, paired_key_result_frame,
};
use crate::utils::{
    DeviceType, RemoteDeviceInfo, encode_point, gen_ecdsa_keypair, gen_random, hkdf_extract_expand,
    p256_public_key, stream_read_exact, to_four_digit_string,
};
use crate::{DEVICE_NAME, location_nearby_connections, sharing_nearby};

type HmacSha256 = Hmac<Sha256>;

const SANE_FRAME_LENGTH: i32 = 5 * 1024 * 1024;
const SANITY_DURATION: Duration = Duration::from_micros(10);

/// Classifies a transport as low-bandwidth (BLE) or not, and lets a BLE link be
/// swapped to a fresh TCP socket during a Wi-Fi bandwidth upgrade. `TcpStream`
/// (the Wi-Fi send path) is never low-bandwidth and never swaps.
pub(crate) trait WifiUpgradable {
    fn is_low_bandwidth(&self) -> bool;
    /// Replace the underlying transport with `tcp`; returns false if unsupported.
    fn upgrade_to_tcp(&mut self, tcp: TcpStream) -> bool;
    /// Bytes written but not yet acknowledged by the peer's TCP stack, when
    /// the transport can tell (TCP on Linux); None otherwise.
    fn unsent_bytes(&self) -> Option<usize> {
        None
    }
}

/// Bytes in a TCP socket's send queue not yet ACKed by the peer (TIOCOUTQ).
#[cfg(target_os = "linux")]
pub(crate) fn tcp_unsent_bytes(tcp: &TcpStream) -> Option<usize> {
    use std::os::fd::AsRawFd;
    let mut n: libc::c_int = 0;
    // SAFETY: TIOCOUTQ writes one c_int into `n`; the fd is valid for the
    // lifetime of `tcp`.
    let rc = unsafe { libc::ioctl(tcp.as_raw_fd(), libc::TIOCOUTQ, &mut n) };
    (rc == 0 && n >= 0).then_some(n as usize)
}
#[cfg(not(target_os = "linux"))]
pub(crate) fn tcp_unsent_bytes(_tcp: &TcpStream) -> Option<usize> {
    None
}

impl WifiUpgradable for TcpStream {
    fn is_low_bandwidth(&self) -> bool {
        false
    }
    fn upgrade_to_tcp(&mut self, _tcp: TcpStream) -> bool {
        false
    }
    fn unsent_bytes(&self) -> Option<usize> {
        tcp_unsent_bytes(self)
    }
}

/// Read one plaintext `[u32 len][frame]` message (the new TCP channel during a
/// bandwidth upgrade, before encryption resumes).
async fn read_plain_frame<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
) -> Result<Vec<u8>, anyhow::Error> {
    let mut len_buf = [0u8; 4];
    stream_read_exact(stream, &mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > SANE_FRAME_LENGTH as usize {
        return Err(anyhow!("bad frame length {len}"));
    }
    let mut data = vec![0u8; len];
    stream_read_exact(stream, &mut data).await?;
    Ok(data)
}

/// Write one length-prefixed `[u32 len][data]` frame to `socket`.
async fn send_frame_on_socket<W: AsyncWrite + Unpin>(
    socket: &mut W,
    data: &[u8],
) -> Result<(), anyhow::Error> {
    let length = data.len();
    let length_bytes = [
        (length >> 24) as u8,
        (length >> 16) as u8,
        (length >> 8) as u8,
        length as u8,
    ];
    let mut prefixed_length = Vec::with_capacity(length + 4);
    prefixed_length.extend_from_slice(&length_bytes);
    prefixed_length.extend_from_slice(data);
    socket.write_all(&prefixed_length).await?;
    socket.flush().await?;
    Ok(())
}

/// Write one plaintext `[u32 len][frame]` message.
async fn send_plain_frame<W: AsyncWrite + Unpin>(
    stream: &mut W,
    data: &[u8],
) -> Result<(), anyhow::Error> {
    send_frame_on_socket(stream, data).await
}

fn ipv4_in_cidr(target: std::net::Ipv4Addr, network: std::net::Ipv4Addr, prefix: u32) -> bool {
    if prefix > 32 {
        return false;
    }
    let mask = if prefix == 0 {
        0u32
    } else {
        !0u32 << (32 - prefix)
    };
    (u32::from(target) & mask) == (u32::from(network) & mask)
}

/// Fast local check (~2 ms) for whether `target` lies inside any active global
/// IPv4 subnet on this host. Fails open (`true`) if `ip` is unavailable.
#[cfg(target_os = "linux")]
fn is_ipv4_on_local_subnet(target: std::net::Ipv4Addr) -> bool {
    let Ok(out) = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", "scope", "global"])
        .output()
    else {
        return true;
    };
    if !out.status.success() {
        return true;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut parsed_any = false;
    for line in text.lines() {
        let mut tokens = line.split_whitespace();
        while let Some(tok) = tokens.next() {
            if tok == "inet" {
                if let Some(cidr) = tokens.next() {
                    if let Some((ip_s, pfx_s)) = cidr.split_once('/') {
                        if let (Ok(local_ip), Ok(prefix)) =
                            (ip_s.parse::<std::net::Ipv4Addr>(), pfx_s.parse::<u32>())
                        {
                            parsed_any = true;
                            if ipv4_in_cidr(target, local_ip, prefix) {
                                return true;
                            }
                        }
                    }
                }
                break;
            }
        }
    }
    !parsed_any
}

#[cfg(not(target_os = "linux"))]
fn is_ipv4_on_local_subnet(_target: std::net::Ipv4Addr) -> bool {
    true
}

/// Largest payload we'll attempt over a pure-BLE link when no Wi-Fi upgrade
/// happened. Above this the phone gives up, so we fail fast with guidance.
const BLE_SEND_MAX_BYTES: i64 = 1024 * 1024;
/// How long to wait, after consent, for the phone (advertiser) to offer a Wi-Fi
/// upgrade path before falling back to sending over BLE. When it comes, the
/// offer arrives within a few hundred ms, so this only bounds the give-up time.
const BWU_OFFER_TIMEOUT: Duration = Duration::from_secs(6);
/// How long to wait for the phone's retry offer after declining its first
/// Wi-Fi Direct/hotspot offer in favour of a possible WIFI_LAN one (Nearby's
/// BWU manager retries a failed upgrade after a short backoff).
const BWU_RETRY_WAIT: Duration = Duration::from_secs(15);
/// A single chunk write that blocks this long means the peer stopped reading;
/// abort cleanly instead of hanging the transfer (and the UI).
const CHUNK_WRITE_TIMEOUT: Duration = Duration::from_secs(20);
/// Payload chunk size over a pure-BLE link. Each file chunk becomes one
/// length-prefixed frame on the L2CAP socket; a frame larger than the BLE MTU
/// (~4 KB here) is never delivered/parsed by the phone — it accepts the
/// transfer, waits for bytes that never arrive, then fails with "Can't
/// transfer files". Keeping each chunk comfortably under the MTU (leaving room
/// for the socket tag, protobuf and encryption overhead) lets big files stream
/// over pure Bluetooth as a sequence of small frames, the way the protocol
/// intends. Over a high-bandwidth (Wi-Fi/TCP) link we use a big buffer instead.
const BLE_PAYLOAD_CHUNK: usize = 3 * 1024;
/// 64 KiB matches Google Nearby Connections / Android / Windows over Wi-Fi;
/// larger 512 KiB chunks force stop-and-wait decryption stalls on Android.
const WIFI_PAYLOAD_CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum OutboundPayload {
    Files(Vec<String>),
}

#[derive(Debug)]
pub struct OutboundRequest<S = TcpStream> {
    endpoint_id: [u8; 4],
    socket: S,
    rx_buf: Vec<u8>,
    pub state: InnerState,
    sender: Sender<ChannelMessage>,
    receiver: Receiver<ChannelMessage>,
    payload: OutboundPayload,
    /// Mediums advertised to the peer in the ConnectionRequest. Defaults to
    /// Wi-Fi-LAN (the mDNS/TCP send path); a BLE send sets `[Ble, WifiLan]` so
    /// the phone knows the link is BLE and may offer a Wi-Fi upgrade.
    mediums: Vec<i32>,
    /// A BandwidthUpgradeNegotiation frame that arrived while the state machine
    /// was mid-handshake; consumed by the upgrade wait after consent.
    pending_bwu: Option<OfflineFrame>,
    /// The peer's OS as reported in its ConnectionResponse. Windows receivers
    /// require the payload over a bandwidth-upgraded channel even when the
    /// initial connection is already TCP, so the upgrade wait runs for them.
    peer_os: Option<i32>,
    /// Set once a Wi-Fi Direct/hotspot offer has been declined to nudge the
    /// phone into re-evaluating (the LAN-preference dance in
    /// [`Self::try_wifi_upgrade_client`]); the next offer is taken as-is.
    bwu_declined_direct: bool,
    /// Keeps a hotspot we host for a bandwidth upgrade alive for the length of
    /// the transfer; torn down (and Wi-Fi restored) on drop.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    hotspot_guard: Option<crate::hdl::HotspotGuard>,
    /// Keeps our membership of a phone-hosted Wi-Fi Direct group/hotspot alive
    /// for the length of the transfer; leaves it (and restores Wi-Fi) on drop.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    join_guard: Option<crate::hdl::JoinGuard>,
    /// The upgrade offer we're answering asked for an unencrypted new channel
    /// (UpgradePathInfo.supports_disabling_encryption).
    bwu_offer_disables_encryption: bool,
    /// After such an upgrade the new channel carries plain OfflineFrames: the
    /// phone turns UKEY2 framing off on its WPA2 hotspot whatever we answer
    /// ("ignoring wire CLIENT_INTRODUCTION.supportsDisablingEncryption=false
    /// ... using true"), so we must match or it discards every frame.
    plaintext_channel: bool,
    /// Last time a file-progress `ChannelMessage` was broadcast, throttling
    /// UI updates to ~20 Hz instead of broadcasting + sleeping on every chunk.
    last_progress_emit: Option<tokio::time::Instant>,
}

#[allow(private_bounds)]
impl<S: AsyncRead + AsyncWrite + Unpin + WifiUpgradable> OutboundRequest<S> {
    pub fn new(
        endpoint_id: [u8; 4],
        socket: S,
        id: String,
        sender: Sender<ChannelMessage>,
        payload: OutboundPayload,
        rdi: RemoteDeviceInfo,
    ) -> Self {
        let receiver = sender.subscribe();
        let OutboundPayload::Files(files) = &payload;

        Self {
            endpoint_id,
            socket,
            rx_buf: Vec::new(),
            state: InnerState {
                id,
                server_seq: 0,
                client_seq: 0,
                state: TransferState::Initial,
                encryption_done: true,
                transfer_metadata: Some(TransferMetadata {
                    source: Some(rdi),
                    destination: None,
                    saved_paths: None,
                    skipped_empty_files: 0,
                    file_states: Vec::new(),
                    payload_kind: TransferPayloadKind::Files,
                    payload: Some(TransferPayload::Files(files.to_vec())),
                    id: Default::default(),
                    pin_code: Default::default(),
                    payload_preview: Default::default(),
                    total_bytes: Default::default(),
                    ack_bytes: Default::default(),
                }),
                ..Default::default()
            },
            sender,
            receiver,
            payload,
            mediums: vec![Medium::WifiLan.into()],
            pending_bwu: None,
            peer_os: None,
            bwu_declined_direct: false,
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            hotspot_guard: None,
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            join_guard: None,
            bwu_offer_disables_encryption: false,
            plaintext_channel: false,
            last_progress_emit: None,
        }
    }

    /// Override the mediums advertised in the ConnectionRequest. Call before
    /// [`Self::send_connection_request`]. Used by the BLE send path.
    pub fn set_mediums(&mut self, mediums: Vec<i32>) {
        self.mediums = mediums;
    }

    fn drop_wifi_guards(&mut self) {
        #[cfg(all(feature = "experimental", target_os = "linux"))]
        {
            self.join_guard = None;
            self.hotspot_guard = None;
        }
    }

    async fn cancel_and_disconnect(&mut self) {
        let _ = tokio::time::timeout(Duration::from_millis(300), self.disconnection()).await;
        self.drop_wifi_guards();
    }

    async fn handle_action(&mut self, message: ChannelMessage) -> anyhow::Result<()> {
        if message.id != self.state.id {
            return Ok(());
        }
        let channel::Message::Lib { action } = message.msg else {
            return Ok(());
        };
        match action {
            TransferAction::TransferCancel => {
                self.update_state(|state| state.state = TransferState::Cancelled, true)
                    .await;
                self.cancel_and_disconnect().await;
                Err(anyhow!(crate::errors::AppError::NotAnError))
            }
            TransferAction::FileCancel(id) if self.state.state == TransferState::SendingFiles => {
                if let Some(file) = self.state.cancel_file(id) {
                    self.encrypt_and_send(&file_cancel_frame(&file)).await?;
                    self.update_state(|_| {}, true).await;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub async fn handle(&mut self) -> anyhow::Result<()> {
        tokio::select! {
            message = self.receiver.recv() => {
                if let Ok(message) = message { self.handle_action(message).await?; }
            }
            frame = read_frame_resumable(&mut self.socket, &mut self.rx_buf) => {
                self.handle_frame(frame?).await?;
            }
        }
        Ok(())
    }

    async fn handle_frame(&mut self, frame_data: Vec<u8>) -> anyhow::Result<()> {
        let current_state = &self.state;
        // Now determine what will be the request type based on current state
        match current_state.state {
            TransferState::SentUkeyClientInit => {
                debug!("Handling State::SentUkeyClientInit frame");
                let msg = Ukey2Message::decode(&*frame_data)?;
                self.update_state(
                    |e| {
                        e.server_init_data = Some(frame_data);
                    },
                    false,
                )
                .await;
                self.process_ukey2_server_init(&msg).await?;

                // Advance current state
                self.update_state(
                    |e: &mut InnerState| {
                        e.state = TransferState::SentUkeyClientFinish;
                        e.encryption_done = true;
                    },
                    false,
                )
                .await;
            }
            TransferState::SentUkeyClientFinish => {
                debug!("Handling State::SentUkeyClientFinish frame");
                let frame = location_nearby_connections::OfflineFrame::decode(&*frame_data)?;
                self.process_connection_response(&frame).await?;

                // Advance current state
                self.update_state(
                    |e: &mut InnerState| {
                        e.state = TransferState::SentPairedKeyEncryption;
                        e.server_init_data = Some(frame_data);
                        e.encryption_done = true;
                    },
                    false,
                )
                .await;
            }
            _ => {
                if self.plaintext_channel {
                    debug!("Handling plaintext OfflineFrame");
                    let offline = OfflineFrame::decode(&*frame_data)?;
                    self.process_offline_frame(&offline).await?;
                } else {
                    debug!("Handling SecureMessage frame");
                    let smsg = SecureMessage::decode(&*frame_data)?;
                    self.decrypt_and_process_secure_message(&smsg).await?;
                }
            }
        }

        Ok(())
    }

    pub async fn send_connection_request(&mut self) -> Result<(), anyhow::Error> {
        let device_name = DEVICE_NAME.read().unwrap().clone();
        // Experiment knob for the paired-key-disconnect hunt: `PACKET_SEND_META`
        // = `plain` (no medium_metadata at all), `norole` (metadata without the
        // host-role/auth fields), `linux` (full metadata; only the os_info shim
        // is dropped, see send of the connection response). Unset = default.
        let meta_exp = std::env::var("PACKET_SEND_META")
            .ok()
            .map(|v| v.to_ascii_lowercase());
        let medium_metadata = match meta_exp.as_deref() {
            Some("plain") => None,
            Some("norole") => Some(location_nearby_connections::MediumMetadata {
                supports_5_ghz: Some(crate::hdl::local_supports_5ghz()),
                ip_address: crate::utils::local_ipv4().map(|ip| ip.to_vec()),
                ap_frequency: Some(-1),
                ..Default::default()
            }),
            _ => Some(location_nearby_connections::MediumMetadata {
                supports_5_ghz: Some(crate::hdl::local_supports_5ghz()),
                ip_address: crate::utils::local_ipv4().map(|ip| ip.to_vec()),
                ap_frequency: Some(-1),
                medium_role: Some(location_nearby_connections::MediumRole {
                    support_wifi_direct_group_owner: Some(true),
                    support_wifi_direct_group_client: Some(true),
                    support_wifi_hotspot_host: Some(true),
                    support_wifi_hotspot_client: Some(true),
                    ..Default::default()
                }),
                supported_wifi_direct_auth_types: vec![
                    location_nearby_connections::medium_metadata::WifiDirectAuthType::WifiDirectWithPassword.into(),
                ],
                ..Default::default()
            }),
        };
        let request = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::ConnectionRequest.into(),
                ),
                connection_request: Some(location_nearby_connections::ConnectionRequestFrame {
                    endpoint_id: Some(String::from_utf8_lossy(&self.endpoint_id).to_string()),
                    endpoint_name: Some(device_name.clone().into()),
                    endpoint_info: Some(
                        RemoteDeviceInfo {
                            name: device_name.clone().into(),
                            device_type: DeviceType::Laptop,
                        }
                        .serialize(),
                    ),
                    mediums: self.mediums.clone(),
                    // Tell the phone how we can carry the upgraded medium: our
                    // LAN address (so it can offer WIFI_LAN for us to connect
                    // to), and that we can HOST a Wi-Fi Direct group / hotspot
                    // ourselves (the dynamic role switch it uses when there is
                    // no shared LAN — the Quick Share for Windows path).
                    medium_metadata,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        self.send_frame(request.encode_to_vec()).await?;

        Ok(())
    }

    pub async fn send_ukey2_client_init(&mut self) -> Result<(), anyhow::Error> {
        let (secret_key, public_key) = gen_ecdsa_keypair();

        let encoded_point = public_key.to_sec1_point(false);
        let x = encoded_point.x().unwrap();
        let y = encoded_point.y().unwrap();

        let pkey = GenericPublicKey {
            r#type: PublicKeyType::EcP256.into(),
            ec_p256_public_key: Some(EcP256PublicKey {
                x: encode_point(Bytes::from(x.to_vec()))?,
                y: encode_point(Bytes::from(y.to_vec()))?,
            }),
            ..Default::default()
        };

        let finish_frame = Ukey2Message {
            message_type: Some(ukey2_message::Type::ClientFinish.into()),
            message_data: Some(
                Ukey2ClientFinished {
                    public_key: Some(pkey.encode_to_vec()),
                }
                .encode_to_vec(),
            ),
        };

        let sha512 = Sha512::digest(finish_frame.encode_to_vec());
        let frame = Ukey2Message {
            message_type: Some(ukey2_message::Type::ClientInit.into()),
            message_data: Some(
                Ukey2ClientInit {
                    version: Some(1),
                    random: Some(gen_random(32)),
                    next_protocol: Some(String::from("AES_256_CBC-HMAC_SHA256")),
                    cipher_commitments: vec![CipherCommitment {
                        handshake_cipher: Some(Ukey2HandshakeCipher::P256Sha512.into()),
                        commitment: Some(sha512.to_vec()),
                    }],
                }
                .encode_to_vec(),
            ),
        };

        self.send_frame(frame.encode_to_vec()).await?;

        self.update_state(
            |e| {
                e.state = TransferState::SentUkeyClientInit;
                e.private_key = Some(secret_key);
                e.public_key = Some(public_key);
                e.client_init_msg_data = Some(frame.encode_to_vec());
                e.ukey_client_finish_msg_data = Some(finish_frame.encode_to_vec());
            },
            false,
        )
        .await;

        Ok(())
    }

    async fn process_ukey2_server_init(&mut self, msg: &Ukey2Message) -> Result<(), anyhow::Error> {
        if msg.message_type() != ukey2_message::Type::ServerInit {
            self.send_ukey2_alert(AlertType::BadMessageType).await?;
            return Err(anyhow!(
                "UKey2: message_type({:?}) != ServerInit",
                msg.message_type
            ));
        }

        let server_init = match Ukey2ServerInit::decode(msg.message_data()) {
            Ok(uk2si) => uk2si,
            Err(e) => {
                return Err(anyhow!("UKey2: Ukey2ClientFinished::decode: {}", e));
            }
        };

        if server_init.version() != 1 {
            self.send_ukey2_alert(AlertType::BadVersion).await?;
            return Err(anyhow!("UKey2: server_init.version != 1"));
        }

        if server_init.random().len() != 32 {
            self.send_ukey2_alert(AlertType::BadRandom).await?;
            return Err(anyhow!("UKey2: server_init.random.len != 32"));
        }

        if server_init.handshake_cipher() != Ukey2HandshakeCipher::P256Sha512 {
            self.send_ukey2_alert(AlertType::BadHandshakeCipher).await?;
            return Err(anyhow!("UKey2: handshake_cipher != P256Sha512"));
        }

        let server_public_key = match GenericPublicKey::decode(server_init.public_key()) {
            Ok(spk) => spk,
            Err(e) => {
                return Err(anyhow!("UKey2: GenericPublicKey::decode: {}", e));
            }
        };

        self.finalize_key_exchange(server_public_key).await?;
        self.send_frame(self.state.ukey_client_finish_msg_data.clone().unwrap())
            .await?;

        let frame = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::ConnectionResponse.into(),
                ),
                connection_response: Some(location_nearby_connections::ConnectionResponseFrame {
                    response: Some(
                        location_nearby_connections::connection_response_frame::ResponseStatus::Accept.into(),
                    ),
                    // Present as WINDOWS: GmsCore's dynamic role switch (the phone
                    // asking US to host the Wi-Fi Direct/hotspot link when there is
                    // no shared LAN) only fires for an Android⇄Windows pair — it has
                    // no rule for LINUX. Same interop shim as Quick Share for
                    // Windows; the protocol is identical from here on.
                    // `PACKET_SEND_META=plain|linux` drops the shim (paired-key
                    // disconnect experiment).
                    os_info: match std::env::var("PACKET_SEND_META")
                        .ok()
                        .map(|v| v.to_ascii_lowercase())
                        .as_deref()
                    {
                        Some("plain") | Some("linux") => None,
                        _ => Some(location_nearby_connections::OsInfo {
                            r#type: Some(
                                location_nearby_connections::os_info::OsType::Windows.into(),
                            ),
                        }),
                    },
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        self.send_frame(frame.encode_to_vec()).await?;

        Ok(())
    }

    async fn process_connection_response(
        &mut self,
        frame: &location_nearby_connections::OfflineFrame,
    ) -> Result<(), anyhow::Error> {
        let v1_frame = frame
            .v1
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        if v1_frame.r#type() != location_nearby_connections::v1_frame::FrameType::ConnectionResponse
        {
            return Err(anyhow!(format!(
                "Unexpected frame type: {:?}",
                v1_frame.r#type()
            )));
        }

        if v1_frame.connection_response.is_none() {
            return Err(anyhow!(format!("Unexpected None connection_response",)));
        }

        // Remember who we're talking to: Windows receivers need the payload
        // over an upgraded channel (see try_wifi_upgrade_client).
        self.peer_os = v1_frame
            .connection_response
            .as_ref()
            .unwrap()
            .os_info
            .as_ref()
            .and_then(|o| o.r#type);
        info!("peer os_info: {:?}", self.peer_os);

        if v1_frame.connection_response.as_ref().unwrap().response() != ResponseStatus::Accept {
            return Err(anyhow!(format!("Connection rejected by third party",)));
        }

        let paired_encryption = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::PairedKeyEncryption.into()),
                paired_key_encryption: Some(sharing_nearby::PairedKeyEncryptionFrame {
                    secret_id_hash: Some(gen_random(6)),
                    signed_data: Some(gen_random(72)),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        self.send_encrypted_frame(&paired_encryption).await?;

        Ok(())
    }

    async fn decrypt_and_process_secure_message(
        &mut self,
        smsg: &SecureMessage,
    ) -> Result<(), anyhow::Error> {
        let mut hmac = HmacSha256::new_from_slice(self.state.recv_hmac_key.as_ref().unwrap())?;
        hmac.update(&smsg.header_and_body);
        if hmac.verify_slice(&smsg.signature).is_err() {
            return Err(anyhow!("hmac!=signature"));
        }

        let header_and_body = HeaderAndBody::decode(&*smsg.header_and_body)?;

        let msg_data = header_and_body.body;
        let key = self.state.decrypt_key.as_ref().unwrap();

        let mut cipher = Cipher::new_256(key[..AES_256_KEY_LEN].try_into()?);
        cipher.set_auto_padding(true);
        let decrypted = cipher.cbc_decrypt(header_and_body.header.iv(), &msg_data);

        let d2d_msg = DeviceToDeviceMessage::decode(&*decrypted)?;

        let seq = self.get_client_seq_inc().await;
        if d2d_msg.sequence_number() != seq {
            return Err(anyhow!(
                "Error d2d_msg.sequence_number invalid ({} vs {})",
                d2d_msg.sequence_number(),
                seq
            ));
        }

        let offline = location_nearby_connections::OfflineFrame::decode(d2d_msg.message())?;
        self.process_offline_frame(&offline).await
    }

    async fn process_offline_frame(&mut self, offline: &OfflineFrame) -> Result<(), anyhow::Error> {
        let v1_frame = offline
            .v1
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;
        debug!(
            "outbound recv offline frame: type={:?} (state={:?})",
            v1_frame.r#type(),
            self.state.state
        );
        match v1_frame.r#type() {
            location_nearby_connections::v1_frame::FrameType::PayloadTransfer => {
                trace!("Received FrameType::PayloadTransfer");
                let payload_transfer = v1_frame
                    .payload_transfer
                    .as_ref()
                    .ok_or_else(|| anyhow!("Missing required fields"))?;

                let header = payload_transfer
                    .payload_header
                    .as_ref()
                    .ok_or_else(|| anyhow!("Missing required fields"))?;
                if payload_transfer.packet_type() != PacketType::Data {
                    if header.r#type() == payload_header::PayloadType::File
                        && payload_transfer
                            .control_message
                            .as_ref()
                            .is_some_and(|ctrl| {
                                ctrl.event() == control_message::EventType::PayloadCanceled
                            })
                        && self.state.cancel_file(header.id()).is_some()
                    {
                        self.update_state(|_| {}, true).await;
                    }
                    return Ok(());
                }
                let chunk = payload_transfer
                    .payload_chunk
                    .as_ref()
                    .ok_or_else(|| anyhow!("Missing required fields"))?;

                match header.r#type() {
                    payload_header::PayloadType::Bytes => {
                        info!("Processing PayloadType::Bytes");
                        let payload_id = header.id();

                        if header.total_size() > SANE_FRAME_LENGTH.into() {
                            self.state.payload_buffers.remove(&payload_id);
                            return Err(anyhow!(
                                "Payload too large: {} bytes",
                                header.total_size()
                            ));
                        }

                        self.state
                            .payload_buffers
                            .entry(payload_id)
                            .or_insert_with(|| Vec::with_capacity(header.total_size() as usize));

                        // Get the current length of the buffer, if it exists, without holding a mutable borrow.
                        let buffer_len = self.state.payload_buffers.get(&payload_id).unwrap().len();
                        if chunk.offset() != buffer_len as i64 {
                            self.state.payload_buffers.remove(&payload_id);
                            return Err(anyhow!(
                                "Unexpected chunk offset: {}, expected: {}",
                                chunk.offset(),
                                buffer_len
                            ));
                        }

                        let buffer = self.state.payload_buffers.get_mut(&payload_id).unwrap();
                        if let Some(body) = &chunk.body {
                            buffer.extend(body);
                        }

                        if (chunk.flags() & 1) == 1 {
                            debug!("Chunk flags & 1 == 1 ?? End of data ??");

                            let inner_frame = sharing_nearby::Frame::decode(buffer.as_slice())?;
                            self.process_transfer_setup(&inner_frame).await?;
                        }
                    }
                    payload_header::PayloadType::File => {
                        error!("Unhandled PayloadType::File: {:?}", header.r#type())
                    }
                    payload_header::PayloadType::Stream => {
                        error!("Unhandled PayloadType::Stream: {:?}", header.r#type())
                    }
                    payload_header::PayloadType::UnknownPayloadType => {
                        error!(
                            "Invalid PayloadType::UnknownPayloadType: {:?}",
                            header.r#type()
                        )
                    }
                }
            }
            location_nearby_connections::v1_frame::FrameType::KeepAlive => {
                // Like Nearby's EndpointManager: answer pings only, never acks.
                if !v1_frame.keep_alive.as_ref().is_some_and(|k| k.ack()) {
                    trace!("Sending keepalive");
                    self.send_keepalive(true).await?;
                }
            }
            location_nearby_connections::v1_frame::FrameType::Disconnection => {
                if self.state.state != TransferState::Finished {
                    info!("Receiver closed the transfer in {:?}", self.state.state);
                    self.update_state(|e| e.state = TransferState::Disconnected, true)
                        .await;
                }
                return Err(anyhow!(crate::errors::AppError::NotAnError));
            }
            location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeNegotiation => {
                // The phone can start the upgrade negotiation while our state
                // machine is still mid-handshake; stash it for the upgrade wait.
                debug!("Stashing a BWU frame that arrived mid-handshake");
                self.pending_bwu = Some(offline.clone());
            }
            location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeRetry => {
                debug!("Ignoring BandwidthUpgradeRetry frame");
            }
            _ => {
                error!("Unhandled offline frame encrypted: {:?}", offline);
            }
        }

        Ok(())
    }

    async fn process_transfer_setup(
        &mut self,
        frame: &sharing_nearby::Frame,
    ) -> Result<(), anyhow::Error> {
        let v1_frame = frame
            .v1
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;
        debug!(
            "outbound recv sharing frame: type={:?} (state={:?})",
            v1_frame.r#type(),
            self.state.state
        );

        if v1_frame.r#type() == sharing_nearby::v1_frame::FrameType::Cancel {
            info!("Transfer canceled");
            self.update_state(
                |e| {
                    e.state = TransferState::Cancelled;
                },
                true,
            )
            .await;
            self.cancel_and_disconnect().await;
            return Err(anyhow!(crate::errors::AppError::NotAnError));
        }

        match self.state.state {
            TransferState::SentPairedKeyEncryption => {
                debug!("Processing State::SentPairedKeyEncryption");
                self.process_paired_key_encryption_frame(v1_frame).await?;
                self.update_state(
                    |e| {
                        e.state = TransferState::SentPairedKeyResult;
                    },
                    false,
                )
                .await;
            }
            TransferState::SentPairedKeyResult => {
                debug!("Processing State::SentPairedKeyResult");
                self.process_paired_key_result(v1_frame).await?;
                self.update_state(
                    |e| {
                        e.state = TransferState::SentIntroduction;
                    },
                    true,
                )
                .await;
            }
            TransferState::SentIntroduction => {
                debug!("Processing State::SentIntroduction");
                self.process_consent(v1_frame).await?;
            }
            TransferState::SendingFiles => {}
            _ => {
                debug!(
                    "Unhandled connection state in process_transfer_setup: {:?}",
                    self.state.state
                );
            }
        }

        Ok(())
    }

    async fn process_paired_key_encryption_frame(
        &mut self,
        v1_frame: &sharing_nearby::V1Frame,
    ) -> Result<(), anyhow::Error> {
        if v1_frame.paired_key_encryption.is_none() {
            return Err(anyhow!("Missing required fields"));
        }

        let paired_result = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::PairedKeyResult.into()),
                paired_key_result: Some(sharing_nearby::PairedKeyResultFrame {
                    status: Some(paired_key_result_frame::Status::Unable.into()),
                }),
                ..Default::default()
            }),
        };

        self.send_encrypted_frame(&paired_result).await?;

        Ok(())
    }

    async fn process_paired_key_result(
        &mut self,
        v1_frame: &sharing_nearby::V1Frame,
    ) -> Result<(), anyhow::Error> {
        let result = v1_frame
            .paired_key_result
            .as_ref()
            .ok_or_else(|| anyhow!("Missing paired key result"))?;
        info!("Receiver paired key result: {:?}", result.status());

        let mut file_metadata: Vec<FileMetadata> = vec![];
        let mut transferred_files: HashMap<i64, InternalFileInfo> = HashMap::new();
        let mut shareable_paths = Vec::new();
        let mut skipped_empty_files = 0;
        let android =
            self.peer_os == Some(location_nearby_connections::os_info::OsType::Android as i32);
        let mut total_to_send = 0;
        // TODO - Handle sending Text
        match &self.payload {
            OutboundPayload::Files(files) => {
                for f in files {
                    let path = Path::new(f);
                    if !path.is_file() {
                        warn!("Path is not a file: {}", f);
                        continue;
                    }

                    let file = match File::open(f) {
                        Ok(_f) => _f,
                        Err(e) => {
                            error!("Failed to open file: {f}: {:?}", e);
                            continue;
                        }
                    };
                    let fmetadata = match file.metadata() {
                        Ok(_fm) => _fm,
                        Err(e) => {
                            error!("Failed to get metadata for: {f}: {:?}", e);
                            continue;
                        }
                    };
                    // Android Quick Share implementations can close the entire
                    // offer when it includes an empty file. Keep those files
                    // local and report the omission to the sender.
                    if android && fmetadata.size() == 0 {
                        skipped_empty_files += 1;
                        continue;
                    }

                    let ftype = mime_guess::from_path(path)
                        .first_or_octet_stream()
                        .to_string();

                    let meta_type = if ftype.starts_with("image/") {
                        file_metadata::Type::Image
                    } else if ftype.starts_with("video/") {
                        file_metadata::Type::Video
                    } else if ftype.starts_with("audio/") {
                        file_metadata::Type::Audio
                    } else if path.extension().unwrap_or_default() == "apk" {
                        file_metadata::Type::App
                    } else {
                        file_metadata::Type::Unknown
                    };

                    let fname = path
                        .file_name()
                        .ok_or_else(|| anyhow!("Failed to get file_name for {f}"))?;
                    let fmeta = FileMetadata {
                        // Positive like Google's own implementations generate —
                        // a strict receiver (Windows) may discard payloads with
                        // a negative id as invalid.
                        payload_id: Some(
                            rand::rng().random::<i64>().unsigned_abs() as i64 & i64::MAX,
                        ),
                        name: Some(fname.to_string_lossy().into_owned()),
                        // A missing parent folder means the root destination.
                        // Avoid spending two bytes per flat file in the BYTES
                        // payload on receivers with the legacy 32 KiB limit.
                        parent_folder: None,
                        size: Some(fmetadata.size() as i64),
                        mime_type: Some(ftype),
                        r#type: Some(meta_type.into()),
                        // The attachment uuid ("Should be unique across all
                        // attachments"). Receivers key their transfer
                        // bookkeeping on it — Android tolerates its absence,
                        // Windows sits at "Connecting…" without it while the
                        // payload still saves.
                        id: Some(rand::rng().random::<i64>().unsigned_abs() as i64 & i64::MAX),
                        ..Default::default()
                    };
                    transferred_files.insert(
                        fmeta.payload_id(),
                        InternalFileInfo {
                            payload_id: fmeta.payload_id(),
                            file_url: path.to_path_buf(),
                            bytes_transferred: 0,
                            total_size: fmeta.size(),
                            file: Some(file),
                        },
                    );
                    file_metadata.push(fmeta);
                    shareable_paths.push(f.clone());
                    total_to_send += fmetadata.size();
                }
            }
        }

        if file_metadata.is_empty() && skipped_empty_files == 0 {
            return Err(anyhow!("No selected files could be opened"));
        }
        let file_count = file_metadata.len();
        let file_states = file_metadata
            .iter()
            .map(|file| TransferFile {
                id: file.payload_id(),
                name: file.name().to_owned(),
                state: FileState::Pending,
            })
            .collect();
        self.update_state(
            |e| {
                if let Some(tmd) = e.transfer_metadata.as_mut() {
                    tmd.total_bytes = total_to_send;
                    tmd.payload = Some(TransferPayload::Files(shareable_paths));
                    tmd.skipped_empty_files = skipped_empty_files;
                    tmd.file_states = file_states;
                }
                e.transferred_files = transferred_files;
            },
            false,
        )
        .await;
        if skipped_empty_files > 0 {
            info!("Left {skipped_empty_files} empty files on this device for Android Quick Share");
        }
        if file_count == 0 {
            self.update_state(|e| e.state = TransferState::Rejected, true)
                .await;
            self.disconnection().await?;
            return Err(anyhow!(crate::errors::AppError::NotAnError));
        }

        let introduction = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::Introduction.into()),
                introduction: Some(IntroductionFrame {
                    file_metadata,
                    start_transfer: Some(true),
                    use_case: Some(
                        sharing_nearby::introduction_frame::SharingUseCase::NearbyShare.into(),
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        info!(
            "Sending introduction for {file_count} files, {total_to_send} file bytes ({} control bytes)",
            introduction.encoded_len(),
        );
        self.send_encrypted_frame(&introduction).await?;

        // The Nearby sender waits for the receiver's response after the
        // introduction. Preserve the existing Windows compatibility reply
        // only for peers that identified themselves as Windows.
        if self.peer_os != Some(location_nearby_connections::os_info::OsType::Windows as i32) {
            return Ok(());
        }
        let sender_accept = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::Response.into()),
                connection_response: Some(sharing_nearby::ConnectionResponseFrame {
                    status: Some(sharing_nearby::connection_response_frame::Status::Accept.into()),
                }),
                ..Default::default()
            }),
        };
        self.send_encrypted_frame(&sender_accept).await?;

        Ok(())
    }

    /// Build a BandwidthUpgradeNegotiation OfflineFrame.
    fn bwu_frame(
        event_type: location_nearby_connections::bandwidth_upgrade_negotiation_frame::EventType,
        upgrade_path_info: Option<
            location_nearby_connections::bandwidth_upgrade_negotiation_frame::UpgradePathInfo,
        >,
        client_introduction: Option<
            location_nearby_connections::bandwidth_upgrade_negotiation_frame::ClientIntroduction,
        >,
    ) -> OfflineFrame {
        use location_nearby_connections::BandwidthUpgradeNegotiationFrame;
        OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeNegotiation
                        .into(),
                ),
                bandwidth_upgrade_negotiation: Some(BandwidthUpgradeNegotiationFrame {
                    event_type: Some(event_type.into()),
                    upgrade_path_info,
                    client_introduction,
                    client_introduction_ack: None,
                }),
                ..Default::default()
            }),
        }
    }

    /// Plaintext CLIENT_INTRODUCTION_ACK, sent over the newly-established
    /// upgrade channel.
    fn bwu_ack_frame() -> OfflineFrame {
        use location_nearby_connections::BandwidthUpgradeNegotiationFrame;
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::{
            ClientIntroductionAck, EventType,
        };
        OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeNegotiation
                        .into(),
                ),
                bandwidth_upgrade_negotiation: Some(BandwidthUpgradeNegotiationFrame {
                    event_type: Some(EventType::ClientIntroductionAck.into()),
                    client_introduction_ack: Some(ClientIntroductionAck {}),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        }
    }

    /// Decode one frame already read off the current channel (advancing client_seq).
    async fn decode_encrypted_frame(&mut self, data: &[u8]) -> Result<OfflineFrame, anyhow::Error> {
        if self.plaintext_channel {
            return Ok(OfflineFrame::decode(data)?);
        }

        let smsg = match SecureMessage::decode(data) {
            Ok(m) => m,
            Err(e) => {
                // Not an encrypted frame. Say what it was: a plaintext
                // OfflineFrame here means the peer no longer treats this
                // channel as encrypted (e.g. it is tearing the session down).
                match OfflineFrame::decode(data) {
                    Ok(f) => warn!(
                        "peer sent a PLAINTEXT frame on the encrypted channel ({} bytes): {:?}",
                        data.len(),
                        f
                    ),
                    Err(_) => warn!(
                        "peer sent an undecodable frame ({} bytes): {}",
                        data.len(),
                        hex::encode(&data[..data.len().min(64)])
                    ),
                }
                return Err(e.into());
            }
        };
        let mut hmac = HmacSha256::new_from_slice(self.state.recv_hmac_key.as_ref().unwrap())?;
        hmac.update(&smsg.header_and_body);
        if hmac.verify_slice(&smsg.signature).is_err() {
            return Err(anyhow!("hmac!=signature"));
        }
        let header_and_body = HeaderAndBody::decode(&*smsg.header_and_body)?;
        let key = self.state.decrypt_key.as_ref().unwrap();
        let mut cipher = Cipher::new_256(key[..AES_256_KEY_LEN].try_into()?);
        cipher.set_auto_padding(true);
        let decrypted = cipher.cbc_decrypt(header_and_body.header.iv(), &header_and_body.body);
        let d2d_msg = DeviceToDeviceMessage::decode(&*decrypted)?;

        let seq = self.get_client_seq_inc().await;
        if d2d_msg.sequence_number() != seq {
            return Err(anyhow!(
                "seq invalid ({} vs {})",
                d2d_msg.sequence_number(),
                seq
            ));
        }
        Ok(OfflineFrame::decode(d2d_msg.message())?)
    }

    /// Read one encrypted frame from the current channel, decrypt it (advancing
    /// client_seq), and return the OfflineFrame without dispatching to the
    /// payload state machine.
    async fn read_encrypted_offline_frame(&mut self) -> Result<OfflineFrame, anyhow::Error> {
        let data = read_frame_resumable(&mut self.socket, &mut self.rx_buf).await?;
        self.decode_encrypted_frame(&data).await
    }

    /// As the SENDER (the *discoverer*), take the Wi-Fi upgrade the phone (the
    /// *advertiser*) offers: the phone hosts and sends UPGRADE_PATH_AVAILABLE
    /// with its own ip:port; we connect out to it, introduce ourselves, drain the
    /// BLE channel, and swap the socket to TCP. This is the correct role — Google's
    /// bwu_manager drops a discoverer-hosted offer as "ignored by Advertiser", so
    /// we must be the client, not the host. `Ok(true)` if upgraded.
    async fn try_wifi_upgrade_client(&mut self) -> Result<bool, anyhow::Error> {
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::EventType;
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::upgrade_path_info::Medium as UpMedium;

        let peer_is_windows =
            self.peer_os == Some(location_nearby_connections::os_info::OsType::Windows as i32);
        if !self.socket.is_low_bandwidth() && !peer_is_windows {
            return Ok(false); // already on Wi-Fi/TCP and the peer is fine with it.
        }
        if !self.socket.is_low_bandwidth() {
            // Windows accepts the transfer but never consumes the payload on
            // the initial connection — it offers an upgraded channel and spins
            // "Connecting…" until the sender joins it. Take the offer.
            info!("BWU(send): peer is Windows; waiting for its upgrade offer");
        }

        // Wait for the phone's move: an UPGRADE_PATH_AVAILABLE (WIFI_LAN — same
        // LAN, we connect to it) or an UPGRADE_PATH_REQUEST (no shared LAN —
        // the phone asks US to host; the Quick Share for Windows path).
        let mut deadline = tokio::time::Instant::now() + BWU_OFFER_TIMEOUT;
        let mut failed_lan = false;
        let mut declined_empty = 0u8;
        let mut rx_open = true;
        loop {
            let offline = if let Some(stashed) = self.pending_bwu.take() {
                stashed
            } else {
                let frame_data = tokio::select! {
                    action = self.receiver.recv(), if rx_open => {
                        match action {
                            Ok(action) => self.handle_action(action).await?,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                rx_open = false;
                            }
                        }
                        continue;
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        info!("BWU(send): phone offered no Wi-Fi upgrade within timeout; staying on BLE");
                        return Ok(false);
                    }
                    frame = read_frame_resumable(&mut self.socket, &mut self.rx_buf) => frame?,
                };
                self.decode_encrypted_frame(&frame_data).await?
            };
            let bwu = offline
                .v1
                .as_ref()
                .filter(|v| {
                    v.r#type()
                        == location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeNegotiation
                })
                .and_then(|v| v.bandwidth_upgrade_negotiation.as_ref());
            let Some(bwu) = bwu else {
                // KeepAlive or other in-band frame while waiting; ack pings so
                // the peer's keepalive timer doesn't kill the session, then
                // keep waiting.
                if let Some(v1) = offline.v1.as_ref() {
                    use location_nearby_connections::v1_frame::FrameType;
                    if v1.r#type() == FrameType::KeepAlive
                        && v1.keep_alive.as_ref().is_some_and(|ping| !ping.ack())
                    {
                        self.send_keepalive(true).await?;
                    }
                    if v1.r#type() == FrameType::Disconnection {
                        return Ok(false);
                    }
                }
                continue;
            };
            match bwu.event_type() {
                EventType::UpgradePathAvailable => {
                    let upi = bwu.upgrade_path_info.as_ref();
                    self.bwu_offer_disables_encryption =
                        upi.and_then(|u| u.supports_disabling_encryption) == Some(true);
                    let medium = upi.map(|u| u.medium());
                    match medium {
                        Some(UpMedium::WifiLan) => {
                            let socket =
                                upi.and_then(|u| u.wifi_lan_socket.as_ref()).and_then(|w| {
                                    let bytes: [u8; 4] = w.ip_address().try_into().ok()?;
                                    let port =
                                        u16::try_from(w.wifi_port()).ok().filter(|p| *p != 0)?;
                                    Some((std::net::Ipv4Addr::from(bytes), port))
                                });
                            if let Some((ip, port)) = socket {
                                if !is_ipv4_on_local_subnet(ip) {
                                    info!(
                                        "BWU(send): phone offered WIFI_LAN at {ip}:{port} (not on any local subnet); skipping probe"
                                    );
                                } else {
                                    info!(
                                        "BWU(send): phone offered WIFI_LAN at {ip}:{port}; connecting"
                                    );
                                    if let Ok(Ok(tcp)) = tokio::time::timeout(
                                        Duration::from_millis(1500),
                                        tokio::net::TcpStream::connect((ip, port)),
                                    )
                                    .await
                                    {
                                        return self.finish_upgrade_over(tcp).await;
                                    }
                                }
                            }

                            // Tell the receiver which route failed so it can offer
                            // another medium, instead of cancelling a big send
                            // when the devices' Wi-Fi networks are different.
                            if failed_lan {
                                return Ok(false);
                            }
                            failed_lan = true;
                            info!(
                                "BWU(send): phone's LAN socket unavailable; requesting another offer"
                            );
                            let failure = location_nearby_connections::bandwidth_upgrade_negotiation_frame::UpgradePathInfo {
                                medium: Some(UpMedium::WifiLan.into()),
                                ..Default::default()
                            };
                            self.encrypt_and_send(&Self::bwu_frame(
                                EventType::UpgradeFailure,
                                Some(failure),
                                None,
                            ))
                            .await?;
                            deadline = tokio::time::Instant::now() + BWU_RETRY_WAIT;
                        }
                        Some(UpMedium::WifiDirect) | Some(UpMedium::WifiHotspot) => {
                            // LAN-preference dance: a phone sitting on its
                            // receive screen drops off Wi-Fi for discovery and
                            // only rejoins after the connection lands, so its
                            // FIRST offer says Wi-Fi Direct even when both
                            // devices share a network. Declining one offer
                            // makes the phone's BWU manager retry a few
                            // seconds later with Wi-Fi back up: same LAN → the
                            // retry offers WIFI_LAN (no need to drop this
                            // machine off its own network); genuinely no
                            // shared network → Direct again, taken as-is.
                            // `PACKET_BWU_LAN_PREF=off` disables the dance.
                            // Accept the first Wi-Fi Direct/Hotspot offer immediately for
                            // fast off-LAN startups. Set `PACKET_BWU_LAN_PREF=on` to
                            // re-enable declining the first Direct offer in favour of LAN.
                            if !failed_lan
                                && !self.bwu_declined_direct
                                && crate::utils::local_ipv4().is_some()
                                && std::env::var("PACKET_BWU_LAN_PREF")
                                    .map(|v| v.eq_ignore_ascii_case("on"))
                                    .unwrap_or(false)
                            {
                                self.bwu_declined_direct = true;
                                info!(
                                    "BWU(send): declining the first {medium:?} offer in case the phone re-offers WIFI_LAN now that its Wi-Fi is back"
                                );
                                let failure = location_nearby_connections::bandwidth_upgrade_negotiation_frame::UpgradePathInfo {
                                    medium: upi.and_then(|u| u.medium),
                                    ..Default::default()
                                };
                                let _ = self
                                    .encrypt_and_send(&Self::bwu_frame(
                                        EventType::UpgradeFailure,
                                        Some(failure),
                                        None,
                                    ))
                                    .await;
                                deadline = tokio::time::Instant::now() + BWU_RETRY_WAIT;
                                continue;
                            }
                            // The phone hosts its own Wi-Fi Direct group /
                            // hotspot (the no-shared-LAN path): join it and
                            // connect to its gateway.
                            let creds = upi
                                .and_then(|u| u.wifi_direct_credentials.as_ref())
                                .map(|c| {
                                    (
                                        c.ssid().to_owned(),
                                        c.password().to_owned(),
                                        c.gateway().to_owned(),
                                        c.port(),
                                        c.frequency(),
                                    )
                                })
                                .or_else(|| {
                                    upi.and_then(|u| u.wifi_hotspot_credentials.as_ref())
                                        .map(|c| {
                                            (
                                                c.ssid().to_owned(),
                                                c.password().to_owned(),
                                                c.gateway().to_owned(),
                                                c.port(),
                                                c.frequency(),
                                            )
                                        })
                                });
                            let Some((ssid, password, gateway, port, freq)) = creds else {
                                info!(
                                    "BWU(send): {medium:?} offer carried no credentials; staying on BLE"
                                );
                                return Ok(false);
                            };
                            if ssid.trim().is_empty() || password.is_empty() {
                                let offer_medium = medium.unwrap_or(UpMedium::WifiDirect);
                                if declined_empty < 2 {
                                    declined_empty += 1;
                                    info!(
                                        "BWU(send): {offer_medium:?} offer carried empty SSID/password; declining to request explicit credentials"
                                    );
                                    self.send_upgrade_failure(offer_medium).await;
                                    deadline = tokio::time::Instant::now() + BWU_RETRY_WAIT;
                                    continue;
                                }
                                info!(
                                    "BWU(send): {offer_medium:?} offer repeatedly lacked credentials; staying on BLE"
                                );
                                return Ok(false);
                            }
                            info!(
                                "BWU(send): phone hosts {medium:?} '{ssid}' (gateway {gateway}:{port}, freq {freq}); joining"
                            );
                            #[cfg(all(feature = "experimental", target_os = "linux"))]
                            return self
                                .join_and_upgrade(
                                    medium.unwrap_or(UpMedium::WifiHotspot),
                                    &ssid,
                                    &password,
                                    &gateway,
                                    port as u16,
                                    (freq > 0).then_some(freq),
                                )
                                .await;
                            #[cfg(not(all(feature = "experimental", target_os = "linux")))]
                            return Ok(false);
                        }
                        other => {
                            info!(
                                "BWU(send): phone offered unsupported medium {other:?}; staying on BLE"
                            );
                            return Ok(false);
                        }
                    }
                }
                EventType::UpgradeFailure => {
                    warn!("BWU(send): phone reported UPGRADE_FAILURE; staying on BLE");
                    return Ok(false);
                }
                EventType::UpgradePathRequest => {
                    // Dynamic role switch: no shared LAN, so the phone asks US
                    // to host the upgraded medium.
                    let request = bwu
                        .upgrade_path_info
                        .as_ref()
                        .and_then(|u| u.upgrade_path_request.as_ref());
                    let phone_role = request
                        .and_then(|r| r.medium_meta_data.as_ref())
                        .and_then(|m| m.medium_role.as_ref());
                    #[cfg(all(feature = "experimental", target_os = "linux"))]
                    {
                        let supports =
                            |medium| request.is_some_and(|r| r.mediums.contains(&(medium as i32)));
                        // NetworkManager starts a SoftAP, not a native P2P group.
                        // Offer the matching Wi-Fi Hotspot medium first when the
                        // phone's role negotiation allows it.
                        let mut candidates = Vec::with_capacity(2);
                        if supports(UpMedium::WifiHotspot)
                            && phone_role.and_then(|r| r.support_wifi_hotspot_client) != Some(false)
                        {
                            candidates.push(UpMedium::WifiHotspot);
                        }
                        if supports(UpMedium::WifiDirect)
                            && phone_role.and_then(|r| r.support_wifi_direct_group_client)
                                != Some(false)
                        {
                            candidates.push(UpMedium::WifiDirect);
                        }
                        info!(
                            "BWU(send): phone requested hosting; compatible offers: {candidates:?}"
                        );
                        if candidates.is_empty() {
                            return Ok(false);
                        }
                        let peer_5ghz = request
                            .and_then(|r| r.medium_meta_data.as_ref())
                            .and_then(|m| m.supports_5_ghz)
                            .unwrap_or(true);
                        return self.host_wifi_upgrade(&candidates, peer_5ghz).await;
                    }
                    #[cfg(not(all(feature = "experimental", target_os = "linux")))]
                    return Ok(false);
                }
                other => {
                    debug!("BWU(send): awaiting offer, got event {other:?}");
                }
            }
        }
    }

    async fn send_upgrade_failure(&mut self, medium: Medium) {
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::{
            EventType, UpgradePathInfo,
        };
        let failure = UpgradePathInfo {
            medium: Some(medium.into()),
            ..Default::default()
        };
        let _ = self
            .encrypt_and_send(&Self::bwu_frame(
                EventType::UpgradeFailure,
                Some(failure),
                None,
            ))
            .await;
    }

    /// Join the phone-hosted Wi-Fi network, connect to its gateway and run the
    /// upgrade over that link. The network membership lives until the transfer
    /// ends (`join_guard`); the previous Wi-Fi connection is then restored.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    async fn join_and_upgrade(
        &mut self,
        medium: Medium,
        ssid: &str,
        password: &str,
        gateway: &str,
        port: u16,
        frequency: Option<i32>,
    ) -> Result<bool, anyhow::Error> {
        let guard = {
            let join_fut = crate::hdl::join_wifi_hinted(ssid, password, frequency, Some(gateway));
            tokio::pin!(join_fut);
            let mut rx_open = true;
            loop {
                tokio::select! {
                    res = &mut join_fut => break match res {
                        Ok(g) => g,
                        Err(e) => {
                            warn!("BWU(send): couldn't join '{ssid}' ({e}); staying on BLE");
                            self.send_upgrade_failure(medium).await;
                            return Ok(false);
                        }
                    },
                    action = self.receiver.recv(), if rx_open => {
                        match action {
                            Ok(message)
                                if message.id == self.state.id
                                    && matches!(
                                        message.msg,
                                        channel::Message::Lib {
                                            action: TransferAction::TransferCancel
                                        }
                                    ) =>
                            {
                                self.update_state(|state| state.state = TransferState::Cancelled, true).await;
                                self.cancel_and_disconnect().await;
                                return Err(anyhow!(crate::errors::AppError::NotAnError));
                            }
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                rx_open = false;
                            }
                        }
                    }
                }
            }
        };
        let gw: std::net::Ipv4Addr = match gateway.parse() {
            Ok(ip) => ip,
            Err(_) => {
                warn!("BWU(send): unusable gateway '{gateway}'; staying on BLE");
                drop(guard);
                self.send_upgrade_failure(medium).await;
                return Ok(false);
            }
        };
        // The phone's listener may lag DHCP by a moment; retry briefly.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let tcp = loop {
            match tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::TcpStream::connect((gw, port)),
            )
            .await
            {
                Ok(Ok(s)) => break s,
                _ if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(700)).await;
                }
                _ => {
                    warn!("BWU(send): couldn't reach {gw}:{port} on '{ssid}'; staying on BLE");
                    drop(guard);
                    self.send_upgrade_failure(medium).await;
                    return Ok(false);
                }
            }
        };
        info!("BWU(send): connected to the phone at {gw}:{port} over '{ssid}'");
        match self.finish_upgrade_over(tcp).await {
            Ok(true) => {
                self.join_guard = Some(guard);
                Ok(true)
            }
            Ok(false) => {
                drop(guard);
                self.send_upgrade_failure(medium).await;
                Ok(false)
            }
            Err(e) => {
                drop(guard);
                Err(e)
            }
        }
    }

    /// Close out the prior (BLE) channel before swapping sockets: send our
    /// LAST_WRITE, then keep reading until we have seen BOTH the phone's
    /// SAFE_TO_CLOSE (its answer to our LAST_WRITE) and its own LAST_WRITE —
    /// which we answer with SAFE_TO_CLOSE. The phone may send SAFE_TO_CLOSE
    /// first; stopping there (as this used to) closed BLE before the phone's
    /// LAST_WRITE was answered, so the phone never finished its side of the
    /// switch and failed the transfer while we reported success. Mirrors
    /// InboundRequest::drain_prior_channel.
    async fn drain_prior_channel(&mut self) -> Result<(), anyhow::Error> {
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::EventType;
        use location_nearby_connections::v1_frame::FrameType;

        self.encrypt_and_send(&Self::bwu_frame(
            EventType::LastWriteToPriorChannel,
            None,
            None,
        ))
        .await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        let (mut peer_last_write, mut peer_safe_to_close) = (false, false);
        while !(peer_last_write && peer_safe_to_close) {
            let offline = match tokio::time::timeout_at(
                deadline,
                self.read_encrypted_offline_frame(),
            )
            .await
            {
                Ok(Ok(f)) => f,
                Ok(Err(e)) => {
                    debug!("BWU(send) drain: prior channel ended ({e})");
                    break;
                }
                Err(_) => {
                    warn!(
                        "BWU(send) drain: deadline reached (last_write={peer_last_write}, \
                             safe_to_close={peer_safe_to_close}); proceeding with the swap"
                    );
                    break;
                }
            };
            let Some(v1) = offline.v1.as_ref() else {
                continue;
            };
            match v1.r#type() {
                FrameType::BandwidthUpgradeNegotiation => {
                    match v1
                        .bandwidth_upgrade_negotiation
                        .as_ref()
                        .map(|b| b.event_type())
                    {
                        Some(EventType::LastWriteToPriorChannel) => {
                            debug!("BWU(send) drain: phone LAST_WRITE → sending SAFE_TO_CLOSE");
                            peer_last_write = true;
                            let _ = self
                                .encrypt_and_send(&Self::bwu_frame(
                                    EventType::SafeToClosePriorChannel,
                                    None,
                                    None,
                                ))
                                .await;
                        }
                        Some(EventType::SafeToClosePriorChannel) => {
                            debug!("BWU(send) drain: phone SAFE_TO_CLOSE");
                            peer_safe_to_close = true;
                        }
                        other => debug!("BWU(send) drain: event {other:?}"),
                    }
                }
                // Never write to a channel we already LAST_WRITE'd.
                FrameType::KeepAlive => {}
                other => debug!("BWU(send) drain: ignoring {other:?} frame"),
            }
        }
        Ok(())
    }

    /// Common tail of a client-role upgrade: introduce ourselves on the new TCP
    /// channel, drain the BLE channel, and swap the socket.
    async fn finish_upgrade_over(
        &mut self,
        mut tcp: tokio::net::TcpStream,
    ) -> Result<bool, anyhow::Error> {
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::EventType;

        let _ = tcp.set_nodelay(true);
        // Introduce ourselves on the new channel (plaintext), then read the ack.
        let intro = Self::bwu_frame(
            EventType::ClientIntroduction,
            None,
            Some(location_nearby_connections::bandwidth_upgrade_negotiation_frame::ClientIntroduction {
                endpoint_id: Some(String::from_utf8_lossy(&self.endpoint_id).to_string()),
                supports_disabling_encryption: Some(self.bwu_offer_disables_encryption),
            }),
        );
        send_plain_frame(&mut tcp, &intro.encode_to_vec()).await?;
        // The ack is best-effort (only sent if the phone set supports_client_introduction_ack).
        if let Ok(Err(e)) =
            tokio::time::timeout(Duration::from_secs(3), read_plain_frame(&mut tcp)).await
        {
            return Err(e);
        }

        // Drain the BLE channel: our LAST_WRITE, then respond to the phone's
        // control frames until it is safe to close the prior channel.
        self.drain_prior_channel().await?;

        if self.socket.upgrade_to_tcp(tcp) {
            self.rx_buf.clear();
            if self.bwu_offer_disables_encryption {
                self.plaintext_channel = true;
                info!("BWU(send): new channel is unencrypted (phone's choice; the link is WPA2)");
            }
            info!("BWU(send): upgraded to Wi-Fi; payload continues over TCP");
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Host the upgraded medium ourselves (the dynamic role switch): bring up a
    /// hotspot, offer its credentials over the BLE channel, wait for the phone
    /// to join our network and connect, introduce, drain the BLE channel and
    /// swap the socket. Mirror of Quick Share for Windows when sender and
    /// receiver share no LAN. The hotspot lives until the transfer ends.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    async fn host_wifi_upgrade(
        &mut self,
        candidates: &[Medium],
        peer_5ghz: bool,
    ) -> Result<bool, anyhow::Error> {
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::upgrade_path_info::{
            WifiDirectCredentials, WifiHotspotCredentials,
        };
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::{
            EventType, UpgradePathInfo,
        };
        use location_nearby_connections::v1_frame::FrameType;

        let Some(&first_medium) = candidates.first() else {
            return Ok(false);
        };
        let guard = match crate::hdl::start_hotspot(peer_5ghz).await {
            Ok(g) => g,
            Err(e) => {
                warn!("BWU(send): couldn't host a hotspot ({e}); staying on BLE");
                let failure = UpgradePathInfo {
                    medium: Some(first_medium.into()),
                    ..Default::default()
                };
                let _ = self
                    .encrypt_and_send(&Self::bwu_frame(
                        EventType::UpgradeFailure,
                        Some(failure),
                        None,
                    ))
                    .await;
                return Ok(false);
            }
        };
        let listener =
            tokio::net::TcpListener::bind((guard.gateway, crate::hdl::HOTSPOT_TCP_PORT)).await?;
        let port = listener.local_addr()?.port();
        let mut connected = None;
        for &medium in candidates {
            info!(
                "BWU(send): offering hosted network '{}' as {medium:?} (gateway {}:{port})",
                guard.ssid, guard.gateway
            );
            let mut offer = UpgradePathInfo {
                medium: Some(medium.into()),
                supports_client_introduction_ack: Some(true),
                ..Default::default()
            };
            if medium == Medium::WifiDirect {
                offer.wifi_direct_credentials = Some(WifiDirectCredentials {
                    ssid: Some(guard.ssid.clone()),
                    password: Some(guard.password.clone()),
                    port: Some(port as i32),
                    frequency: Some(guard.frequency),
                    gateway: Some(guard.gateway.to_string()),
                });
            } else {
                offer.wifi_hotspot_credentials = Some(WifiHotspotCredentials {
                    ssid: Some(guard.ssid.clone()),
                    password: Some(guard.password.clone()),
                    port: Some(port as i32),
                    gateway: Some(guard.gateway.to_string()),
                    frequency: Some(guard.frequency),
                });
            }
            self.encrypt_and_send(&Self::bwu_frame(
                EventType::UpgradePathAvailable,
                Some(offer),
                None,
            ))
            .await?;

            let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (socket, peer) = accepted?;
                        info!("BWU(send): phone connected via hosted {medium:?} from {peer}");
                        connected = Some(socket);
                        break;
                    }
                    frame = self.read_encrypted_offline_frame() => {
                        let offline = frame?;
                        let Some(v1) = offline.v1.as_ref() else { continue };
                        if v1.r#type() == FrameType::KeepAlive {
                            if v1.keep_alive.as_ref().is_some_and(|f| !f.ack()) {
                                self.send_keepalive(true).await?;
                            }
                        } else if v1.r#type() == FrameType::BandwidthUpgradeNegotiation
                            && v1.bandwidth_upgrade_negotiation.as_ref().is_some_and(|frame| {
                                frame.event_type() == EventType::UpgradeFailure
                                    && frame.upgrade_path_info.as_ref().is_none_or(|path| {
                                        path.medium.is_none() || path.medium() == medium
                                    })
                            })
                        {
                            warn!("BWU(send): phone rejected hosted {medium:?}");
                            break;
                        } else if v1.r#type() == FrameType::Disconnection {
                            return Ok(false);
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        warn!("BWU(send): phone did not connect to hosted {medium:?}");
                        return Ok(false);
                    }
                }
            }
            if connected.is_some() {
                break;
            }
        }
        let Some(mut tcp) = connected else {
            return Ok(false);
        };

        // Plaintext CLIENT_INTRODUCTION from the phone → our ACK.
        let _ = tcp.set_nodelay(true);
        let intro =
            tokio::time::timeout(Duration::from_secs(6), read_plain_frame(&mut tcp)).await??;
        if let Ok(f) = OfflineFrame::decode(&*intro) {
            debug!(
                "BWU(send): hosted-channel intro frame type={:?}",
                f.v1.as_ref().map(|v| v.r#type())
            );
        }
        send_plain_frame(&mut tcp, &Self::bwu_ack_frame().encode_to_vec()).await?;

        // Drain the BLE channel, then swap the socket to the hosted TCP link.
        self.drain_prior_channel().await?;

        if self.socket.upgrade_to_tcp(tcp) {
            self.rx_buf.clear();
            self.hotspot_guard = Some(guard);
            info!("BWU(send): upgraded to our hosted Wi-Fi; payload continues over TCP");
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn process_consent(
        &mut self,
        v1_frame: &sharing_nearby::V1Frame,
    ) -> Result<(), anyhow::Error> {
        if v1_frame.r#type() != sharing_nearby::v1_frame::FrameType::Response
            || v1_frame.connection_response.is_none()
        {
            return Err(anyhow!("Missing required fields"));
        }

        match v1_frame.connection_response.as_ref().unwrap().status() {
            sharing_nearby::connection_response_frame::Status::Accept => {
                info!("State is now State::SendingFiles");
                self.update_state(
                    |e| {
                        e.state = TransferState::SendingFiles;
                    },
                    true,
                )
                .await;

                let total: i64 = self
                    .state
                    .transferred_files
                    .values()
                    .map(|f| f.total_size)
                    .sum();

                // Take the phone's Wi-Fi upgrade if it offers one (we connect out
                // to it — the phone, as advertiser, hosts). No-op on a Wi-Fi/TCP
                // send. If it upgrades, the transfer streams fast over Wi-Fi.
                // A payload that fits over BLE skips the upgrade outright: a
                // multi-second Wi-Fi Direct join (which also drops this machine
                // off its own network) is never worth it for a few bytes.
                let upgraded = if self.socket.is_low_bandwidth()
                    && total <= crate::hdl::PREFER_WIFI_ABOVE_BYTES as i64
                {
                    info!("BWU(send): {total}-byte payload stays on BLE; skipping Wi-Fi upgrade");
                    false
                } else if !self.socket.is_low_bandwidth() {
                    false
                } else {
                    // Like Nearby's BwuManager, give the receiver more chances
                    // to offer Wi-Fi (it retries the upgrade itself after a
                    // few seconds) before giving up.
                    let mut upgraded = false;
                    for attempt in 1..=3u8 {
                        match self.try_wifi_upgrade_client().await {
                            Ok(true) => {
                                upgraded = true;
                                break;
                            }
                            Ok(false) => {
                                info!("BWU(send): Wi-Fi attempt {attempt}/3 did not connect")
                            }
                            Err(e) => {
                                warn!("BWU(send): Wi-Fi attempt {attempt}/3 errored ({e})");
                                break;
                            }
                        }
                    }
                    upgraded
                };

                // Wi-Fi only: never stream file data over Bluetooth.
                if !upgraded && self.socket.is_low_bandwidth() && total > 0 {
                    warn!(
                        "Wi-Fi connection to the receiver could not be set up; cancelling (Bluetooth is not used for file data)"
                    );
                    self.update_state(|e| e.state = TransferState::Cancelled, true)
                        .await;
                    self.disconnection().await?;
                    return Err(anyhow!(crate::errors::AppError::NotAnError));
                }

                // If we're still on a pure-BLE link, a large payload would stall
                // then get dropped by the phone. Refuse it up front with guidance.
                if !upgraded && self.socket.is_low_bandwidth() {
                    if total > BLE_SEND_MAX_BYTES {
                        warn!(
                            "Payload {total} bytes is too large to send over Bluetooth; \
                             put both devices on the same Wi-Fi and send over Wi-Fi instead"
                        );
                        self.update_state(|e| e.state = TransferState::Cancelled, true)
                            .await;
                        self.disconnection().await?;
                        return Err(anyhow!(crate::errors::AppError::NotAnError));
                    }
                }

                // TODO - Handle sending Text
                let ids: Vec<i64> = self
                    .state
                    .transfer_metadata
                    .as_ref()
                    .map(|meta| meta.file_states.iter().map(|file| file.id).collect())
                    .unwrap_or_default();
                info!("We are sending: {:?}", ids);
                let mut ids_iter = ids.into_iter();

                // Over pure BLE the socket MTU caps how big a single frame can be
                // delivered, so stream the payload in small chunks; over Wi-Fi a
                // large buffer keeps throughput high.
                let peer_is_windows = self.peer_os
                    == Some(location_nearby_connections::os_info::OsType::Windows as i32);
                let payload_buf_len = if self.socket.is_low_bandwidth() {
                    BLE_PAYLOAD_CHUNK
                } else if peer_is_windows {
                    // Mirror Windows' own chunking (its sender uses 64 KB).
                    64 * 1024
                } else {
                    WIFI_PAYLOAD_CHUNK
                };

                let transport = if self.socket.is_low_bandwidth() {
                    "Bluetooth"
                } else {
                    "Wi-Fi/TCP"
                };
                let transfer_started = tokio::time::Instant::now();
                info!("Sending {total} bytes over {transport}");

                // Loop through all files
                loop {
                    let current = match ids_iter.next() {
                        Some(i) => i,
                        None => {
                            let result = self.state.file_result();
                            if result == TransferState::Cancelled {
                                self.update_state(|state| state.state = result, true).await;
                                self.cancel_and_disconnect().await;
                                return Err(anyhow!(crate::errors::AppError::NotAnError));
                            }
                            let total = self
                                .state
                                .transfer_metadata
                                .as_ref()
                                .map_or(0, |meta| meta.ack_bytes);
                            info!("All remaining files have been transferred");
                            // Let the RECEIVER hang up first. Windows finalizes the share
                            // after the payload completes, and a DISCONNECTION frame from
                            // us in that window makes it abort with "Can't complete
                            // transfer" (observed: it slams the socket shut the same
                            // second ours lands). Android receivers close / send their own
                            // disconnection within ~1s of the last chunk, so waiting first
                            // costs nothing there. Only if the peer holds the socket open
                            // past the grace period do we announce our own disconnection
                            // (the previous behavior) so nobody waits on us forever.
                            // "Written" isn't "received": over Wi-Fi megabytes can
                            // still sit in our socket's send queue. Start the grace
                            // only once the phone's TCP stack has everything.
                            self.wait_until_sent().await;
                            let seconds = transfer_started.elapsed().as_secs_f64();
                            if seconds > 0.0 {
                                info!(
                                    "Payload sent over {transport}: {total} bytes in {seconds:.2}s ({:.2} MiB/s)",
                                    total as f64 / (1024.0 * 1024.0 * seconds)
                                );
                            }
                            let peer_closed =
                                self.wait_for_peer_close(Duration::from_secs(15)).await;
                            if !peer_closed {
                                // Windows never sends a DISCONNECTION frame as a
                                // sender and treats receiving one as a broken
                                // transfer ("Can't complete") even with the file
                                // already saved — mirror its etiquette: linger,
                                // then hang up silently. Android peers keep the
                                // announced disconnection (proven behavior).
                                if peer_is_windows {
                                    debug!("windows peer: closing quietly, no disconnection frame");
                                } else {
                                    debug!(
                                        "peer still connected after grace; sending disconnection"
                                    );
                                    self.disconnection().await?;
                                    self.wait_for_peer_close(Duration::from_secs(2)).await;
                                }
                            }
                            // An Android receiver confirms by hanging up within a
                            // second or two of the last byte. If it never did, it
                            // did not complete the share — don't claim success.
                            let confirmed = peer_closed || peer_is_windows;
                            if !confirmed {
                                warn!(
                                    "receiver never confirmed the transfer; reporting it as failed"
                                );
                            }
                            self.update_state(
                                |e| {
                                    e.state = if confirmed {
                                        TransferState::Finished
                                    } else {
                                        TransferState::Disconnected
                                    };
                                },
                                true,
                            )
                            .await;
                            // Breaking instead of NotAnError to allow peacefull termination
                            break;
                        }
                    };

                    let mut chunk_index = 0;
                    loop {
                        while let Ok(message) = self.receiver.try_recv() {
                            self.handle_action(message).await?;
                        }
                        // Drain any queued peer control frames (cancel, keep-alive,
                        // disconnection) before the next chunk write; a partial reply
                        // stays buffered in rx_buf.
                        for _ in 0..16 {
                            let Some(frame) =
                                read_frame_resumable(&mut self.socket, &mut self.rx_buf)
                                    .now_or_never()
                            else {
                                break;
                            };
                            Box::pin(self.handle_frame(frame?)).await?;
                        }

                        let Some(file) = self.state.transferred_files.get(&current) else {
                            break;
                        };
                        let offset = file.bytes_transferred;
                        let total_size = file.total_size;
                        let last_chunk = offset == total_size;
                        let mut body = None;
                        let mut bytes_read = 0;
                        if !last_chunk {
                            let mut input = file
                                .file
                                .as_ref()
                                .ok_or_else(|| anyhow!("Missing open payload file"))?;
                            let read_size =
                                (total_size - offset).min(payload_buf_len as i64) as usize;
                            let mut buffer = vec![0; read_size];
                            bytes_read = input.read(&mut buffer)?;
                            anyhow::ensure!(
                                bytes_read > 0,
                                "A selected file shrank during transfer"
                            );
                            buffer.truncate(bytes_read);
                            body = Some(buffer);
                        }

                        let payload_header = PayloadHeader {
                            id: Some(current),
                            r#type: Some(payload_header::PayloadType::File.into()),
                            total_size: Some(total_size),
                            is_sensitive: Some(false),
                            file_name: file
                                .file_url
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned()),
                            // Present-but-empty, matching Windows' own frames.
                            parent_folder: Some(String::new()),
                            ..Default::default()
                        };

                        let wrapper = location_nearby_connections::OfflineFrame {
							version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
							v1: Some(location_nearby_connections::V1Frame {
								r#type: Some(
									location_nearby_connections::v1_frame::FrameType::PayloadTransfer.into(),
								),
								payload_transfer: Some(PayloadTransferFrame {
									packet_type: Some(PacketType::Data.into()),
									payload_chunk: Some(PayloadChunk {
										offset: Some(offset),
										flags: Some(i32::from(last_chunk)),
										body: body.or(Some(vec![])),
										index: Some(chunk_index),
										..Default::default()
									}),
									payload_header: Some(payload_header),
									..Default::default()
								}),
								..Default::default()
							}),
						};

                        let encoded_chunk = self.encode_encrypted_frame(&wrapper).await?;
                        let mut deferred_file_cancels = Vec::new();
                        let mut cancelled = false;
                        {
                            let write_fut = tokio::time::timeout(
                                CHUNK_WRITE_TIMEOUT,
                                send_frame_on_socket(&mut self.socket, &encoded_chunk),
                            );
                            tokio::pin!(write_fut);
                            let mut rx_open = true;
                            loop {
                                tokio::select! {
                                    res = &mut write_fut => {
                                        res.map_err(|_| anyhow!("chunk write stalled (peer stopped reading)"))??;
                                        break;
                                    }
                                    msg = self.receiver.recv(), if rx_open => {
                                        match msg {
                                            Ok(message) if message.id == self.state.id => {
                                                match message.msg {
                                                    channel::Message::Lib { action: TransferAction::TransferCancel } => {
                                                        cancelled = true;
                                                        break;
                                                    }
                                                    channel::Message::Lib { action: TransferAction::FileCancel(_) } => {
                                                        deferred_file_cancels.push(message);
                                                    }
                                                    _ => {}
                                                }
                                            }
                                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                                rx_open = false;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if cancelled {
                            // `write_all` may have been dropped mid-frame; drop Wi-Fi guards
                            // immediately instead of writing a frame onto a partial wire stream.
                            self.update_state(|state| state.state = TransferState::Cancelled, true)
                                .await;
                            self.drop_wifi_guards();
                            return Err(anyhow!(crate::errors::AppError::NotAnError));
                        }
                        for msg in deferred_file_cancels {
                            self.handle_action(msg).await?;
                        }
                        // Every file sends a final chunk. For a zero-byte file
                        // it is also the first chunk, at offset and index zero.
                        if last_chunk {
                            self.state.transferred_files.remove(&current);
                            self.update_state(
                                |state| state.set_file_state(current, FileState::Complete),
                                true,
                            )
                            .await;
                            break;
                        }
                        chunk_index += 1;
                        let file_done = offset + bytes_read as i64 == total_size;
                        let now = tokio::time::Instant::now();
                        let should_emit = file_done
                            || self
                                .last_progress_emit
                                .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(50));
                        if should_emit {
                            self.last_progress_emit = Some(now);
                        }
                        self.update_state(
                            |e| {
                                if let Some(mu) = e.transferred_files.get_mut(&current) {
                                    mu.bytes_transferred += bytes_read as i64;
                                }

                                if let Some(tmd) = e.transfer_metadata.as_mut() {
                                    tmd.ack_bytes += bytes_read as u64;
                                }
                            },
                            should_emit,
                        )
                        .await;
                    }
                }
            }
            sharing_nearby::connection_response_frame::Status::Reject
            | sharing_nearby::connection_response_frame::Status::NotEnoughSpace
            | sharing_nearby::connection_response_frame::Status::UnsupportedAttachmentType
            | sharing_nearby::connection_response_frame::Status::TimedOut => {
                // An explicit answer from the peer (declined, out of space, or
                // its accept prompt timed out — Windows expires the prompt
                // after ~60s) — surface it as Rejected, not "unexpected
                // disconnection".
                warn!(
                    "Cannot process: consent denied: {:?}",
                    v1_frame.connection_response.as_ref().unwrap().status()
                );
                self.update_state(
                    |e| {
                        e.state = TransferState::Rejected;
                    },
                    true,
                )
                .await;
                self.disconnection().await?;
                return Err(anyhow!(crate::errors::AppError::NotAnError));
            }
            sharing_nearby::connection_response_frame::Status::Unknown => {
                error!("Unknown consent type: aborting");
                self.update_state(
                    |e| {
                        e.state = TransferState::Disconnected;
                    },
                    true,
                )
                .await;
                self.disconnection().await?;
                return Err(anyhow!(crate::errors::AppError::NotAnError));
            }
        }

        Ok(())
    }

    async fn disconnection(&mut self) -> Result<(), anyhow::Error> {
        let frame = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::Disconnection.into(),
                ),
                disconnection: Some(location_nearby_connections::DisconnectionFrame {
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        if self.state.encryption_done {
            self.encrypt_and_send(&frame).await
        } else {
            self.send_frame(frame.encode_to_vec()).await
        }
    }

    /// After the last payload chunk, give the receiver time to finish writing
    /// the file and close the connection on its own. We drain (and discard) any
    /// trailing frames it sends — its own keep-alives / disconnection — and
    /// return as soon as the peer closes (EOF) or `grace` elapses. This prevents
    /// a fast caller from ripping the TCP socket down before the phone has
    /// finalized the transfer.
    /// Drain incoming frames until the peer closes the connection or `grace`
    /// elapses, ACKING ITS KEEPALIVES along the way — a receiver that pings
    /// every 5s (Windows) tears the session down if the pings go unanswered
    /// while it finalizes. Returns `true` if the peer closed (EOF or an
    /// explicit DISCONNECTION frame).
    /// Wait (bounded) until the transport's send queue is empty, i.e. the peer's
    /// TCP stack has acknowledged every byte. Gives up if the queue stops
    /// shrinking for 10 s. No-op where the transport can't tell (BLE).
    async fn wait_until_sent(&mut self) {
        let Some(mut last) = self.socket.unsent_bytes() else {
            return;
        };
        let mut last_progress = tokio::time::Instant::now();
        while last > 0 {
            if last_progress.elapsed() > Duration::from_secs(10) {
                warn!("send queue stuck at {last} unsent bytes; continuing");
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = self.socket.unsent_bytes().unwrap_or(0);
            if now < last {
                last_progress = tokio::time::Instant::now();
            }
            last = now;
        }
        debug!("send queue drained");
    }

    async fn wait_for_peer_close(&mut self, grace: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            match tokio::time::timeout_at(deadline, self.read_encrypted_offline_frame()).await {
                Err(_) => return false, // grace elapsed, peer still connected
                Ok(Err(e)) => {
                    // A clean close (EOF/reset) is how a receiver that finished
                    // hangs up. Anything else (garbage, a bad MAC, a plaintext
                    // teardown) is not a confirmation.
                    let closed = e.chain().any(|c| {
                        c.downcast_ref::<std::io::Error>().is_some_and(|io| {
                            matches!(
                                io.kind(),
                                std::io::ErrorKind::UnexpectedEof
                                    | std::io::ErrorKind::ConnectionReset
                                    | std::io::ErrorKind::ConnectionAborted
                                    | std::io::ErrorKind::BrokenPipe
                            )
                        })
                    });
                    if !closed {
                        warn!("close-wait: peer sent something other than a hang-up: {e}");
                    }
                    return closed;
                }
                Ok(Ok(frame)) => {
                    if let Some(v1) = frame.v1.as_ref() {
                        match v1.r#type() {
                            location_nearby_connections::v1_frame::FrameType::KeepAlive => {
                                let _ = self.send_keepalive(true).await;
                            }
                            location_nearby_connections::v1_frame::FrameType::Disconnection => {
                                debug!("peer sent DISCONNECTION during close-wait");
                                return true;
                            }
                            _ => {} // drained and ignored
                        }
                    }
                }
            }
        }
    }

    async fn finalize_key_exchange(
        &mut self,
        raw_peer_key: GenericPublicKey,
    ) -> Result<(), anyhow::Error> {
        let peer_p256_key = raw_peer_key
            .ec_p256_public_key
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        let peer_key = p256_public_key(&peer_p256_key.x, &peer_p256_key.y)?;
        let priv_key = self.state.private_key.as_ref().unwrap();

        let dhs = diffie_hellman(priv_key.to_nonzero_scalar(), peer_key.as_affine());
        let derived_secret = Sha256::digest(dhs.raw_secret_bytes());

        let mut ukey_info: Vec<u8> = vec![];
        ukey_info.extend_from_slice(self.state.client_init_msg_data.as_ref().unwrap());
        ukey_info.extend_from_slice(self.state.server_init_data.as_ref().unwrap());

        let auth_label = "UKEY2 v1 auth".as_bytes();
        let next_label = "UKEY2 v1 next".as_bytes();

        let auth_string = hkdf_extract_expand(auth_label, &derived_secret, &ukey_info, 32)?;
        let next_secret = hkdf_extract_expand(next_label, &derived_secret, &ukey_info, 32)?;

        let salt_hex = "82AA55A0D397F88346CA1CEE8D3909B95F13FA7DEB1D4AB38376B8256DA85510";
        let salt =
            hex::decode(salt_hex).map_err(|e| anyhow!("Failed to decode salt_hex: {}", e))?;

        let d2d_client = hkdf_extract_expand(&salt, &next_secret, "client".as_bytes(), 32)?;
        let d2d_server = hkdf_extract_expand(&salt, &next_secret, "server".as_bytes(), 32)?;

        let key_salt_hex = "BF9D2A53C63616D75DB0A7165B91C1EF73E537F2427405FA23610A4BE657642E";
        let key_salt = hex::decode(key_salt_hex)
            .map_err(|e| anyhow!("Failed to decode key_salt_hex: {}", e))?;

        let client_key = hkdf_extract_expand(&key_salt, &d2d_client, "ENC:2".as_bytes(), 32)?;
        let client_hmac_key = hkdf_extract_expand(&key_salt, &d2d_client, "SIG:1".as_bytes(), 32)?;
        let server_key = hkdf_extract_expand(&key_salt, &d2d_server, "ENC:2".as_bytes(), 32)?;
        let server_hmac_key = hkdf_extract_expand(&key_salt, &d2d_server, "SIG:1".as_bytes(), 32)?;

        self.update_state(
            |e| {
                e.decrypt_key = Some(server_key);
                e.recv_hmac_key = Some(server_hmac_key);
                e.encrypt_key = Some(client_key);
                e.send_hmac_key = Some(client_hmac_key);
                e.pin_code = Some(to_four_digit_string(&auth_string));
                e.encryption_done = true;

                if let Some(ref mut tm) = e.transfer_metadata {
                    tm.pin_code = Some(to_four_digit_string(&auth_string));
                }
            },
            true,
        )
        .await;

        info!("Pin code: {:?}", self.state.pin_code);

        Ok(())
    }

    async fn send_ukey2_alert(&mut self, atype: AlertType) -> Result<(), anyhow::Error> {
        let alert = Ukey2Alert {
            r#type: Some(atype.into()),
            error_message: None,
        };

        let data = Ukey2Message {
            message_type: Some(atype.into()),
            message_data: Some(alert.encode_to_vec()),
        };

        self.send_frame(data.encode_to_vec()).await
    }

    async fn send_encrypted_frame(
        &mut self,
        frame: &sharing_nearby::Frame,
    ) -> Result<(), anyhow::Error> {
        let frame_data = frame.encode_to_vec();
        let body_size = frame_data.len();

        let payload_header = PayloadHeader {
            id: Some(rand::rng().random_range(i64::MIN..i64::MAX)),
            r#type: Some(payload_header::PayloadType::Bytes.into()),
            total_size: Some(body_size as i64),
            is_sensitive: Some(false),
            ..Default::default()
        };

        let transfer = PayloadTransferFrame {
            packet_type: Some(PacketType::Data.into()),
            payload_chunk: Some(PayloadChunk {
                offset: Some(0),
                flags: Some(0),
                body: Some(frame_data),
                index: Some(0),
                ..Default::default()
            }),
            payload_header: Some(payload_header.clone()),
            ..Default::default()
        };

        let wrapper = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::PayloadTransfer.into(),
                ),
                payload_transfer: Some(transfer),
                ..Default::default()
            }),
        };

        // Encrypt and send offline
        self.encrypt_and_send(&wrapper).await?;

        // Send lastChunk
        let transfer = PayloadTransferFrame {
            packet_type: Some(PacketType::Data.into()),
            payload_chunk: Some(PayloadChunk {
                offset: Some(body_size as i64),
                flags: Some(1), // lastChunk
                body: Some(vec![]),
                index: Some(1),
                ..Default::default()
            }),
            payload_header: Some(payload_header),
            ..Default::default()
        };

        let wrapper = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::PayloadTransfer.into(),
                ),
                payload_transfer: Some(transfer),
                ..Default::default()
            }),
        };

        // Encrypt and send offline
        self.encrypt_and_send(&wrapper).await?;

        Ok(())
    }

    async fn encode_encrypted_frame(
        &mut self,
        frame: &OfflineFrame,
    ) -> Result<Vec<u8>, anyhow::Error> {
        if self.plaintext_channel {
            return Ok(frame.encode_to_vec());
        }
        let d2d_msg = DeviceToDeviceMessage {
            sequence_number: Some(self.get_server_seq_inc().await),
            message: Some(frame.encode_to_vec()),
        };

        let key = self.state.encrypt_key.as_ref().unwrap();
        let msg_data = d2d_msg.encode_to_vec();
        let iv = gen_random(16);

        let mut cipher = Cipher::new_256(&key[..AES_256_KEY_LEN].try_into().unwrap());
        cipher.set_auto_padding(true);
        let encrypted = cipher.cbc_encrypt(&iv, &msg_data);

        let hb = HeaderAndBody {
            body: encrypted,
            header: Header {
                encryption_scheme: EncScheme::Aes256Cbc.into(),
                signature_scheme: SigScheme::HmacSha256.into(),
                iv: Some(iv),
                public_metadata: Some(
                    GcmMetadata {
                        r#type: Type::DeviceToDeviceMessage.into(),
                        version: Some(1),
                    }
                    .encode_to_vec(),
                ),
                ..Default::default()
            },
        };

        let hb_bytes = hb.encode_to_vec();
        let mut hmac = HmacSha256::new_from_slice(self.state.send_hmac_key.as_ref().unwrap())?;
        hmac.update(&hb_bytes);
        let result = hmac.finalize();

        let smsg = SecureMessage {
            header_and_body: hb_bytes,
            signature: result.into_bytes().to_vec(),
        };

        Ok(smsg.encode_to_vec())
    }

    async fn encrypt_and_send(&mut self, frame: &OfflineFrame) -> Result<(), anyhow::Error> {
        let data = self.encode_encrypted_frame(frame).await?;
        self.send_frame(data).await
    }

    async fn send_keepalive(&mut self, ack: bool) -> Result<(), anyhow::Error> {
        let ack_frame = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(location_nearby_connections::v1_frame::FrameType::KeepAlive.into()),
                keep_alive: Some(KeepAliveFrame { ack: Some(ack) }),
                ..Default::default()
            }),
        };

        if self.state.encryption_done {
            self.encrypt_and_send(&ack_frame).await
        } else {
            self.send_frame(ack_frame.encode_to_vec()).await
        }
    }

    async fn send_frame(&mut self, data: Vec<u8>) -> Result<(), anyhow::Error> {
        send_frame_on_socket(&mut self.socket, &data).await
    }

    async fn get_server_seq_inc(&mut self) -> i32 {
        self.update_state(
            |e| {
                e.server_seq += 1;
            },
            false,
        )
        .await;

        self.state.server_seq
    }

    async fn get_client_seq_inc(&mut self) -> i32 {
        self.update_state(
            |e| {
                e.client_seq += 1;
            },
            false,
        )
        .await;

        self.state.client_seq
    }

    async fn update_state<F>(&mut self, f: F, inform: bool)
    where
        F: FnOnce(&mut InnerState),
    {
        f(&mut self.state);

        if !inform {
            return;
        }

        let _ = self.sender.send(ChannelMessage {
            id: self.state.id.clone(),
            msg: channel::Message::Client(MessageClient {
                kind: TransferKind::Outbound,
                state: Some(self.state.state.clone()),
                metadata: self.state.transfer_metadata.clone(),
            }),
        });
        // Add a small sleep timer to allow the Tokio runtime to have
        // some spare time to process channel's message. Otherwise it
        // get spammed by new requests. Currently set to 10 micro secs.
        tokio::time::sleep(SANITY_DURATION).await;
    }
}

#[cfg(test)]
mod empty_file_tests {
    use super::*;

    impl WifiUpgradable for tokio::io::DuplexStream {
        fn is_low_bandwidth(&self) -> bool {
            false
        }

        fn upgrade_to_tcp(&mut self, _tcp: TcpStream) -> bool {
            false
        }
    }

    struct TestDirectory(std::path::PathBuf);

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn android_offers_nonempty_files_and_leaves_empty_originals_intact() -> anyhow::Result<()>
    {
        use location_nearby_connections::os_info::OsType;

        let directory =
            std::env::temp_dir().join(format!("quickshare-empty-test-{}", rand::random::<u64>()));
        std::fs::create_dir(&directory)?;
        let directory = TestDirectory(directory);
        let empty_path = directory.0.join("empty.png");
        let content_path = directory.0.join("content.txt");
        std::fs::write(&empty_path, [])?;
        std::fs::write(&content_path, b"test")?;
        let empty = empty_path.to_string_lossy().into_owned();
        let content = content_path.to_string_lossy().into_owned();
        let verified = sharing_nearby::V1Frame {
            paired_key_result: Some(sharing_nearby::PairedKeyResultFrame {
                status: Some(paired_key_result_frame::Status::Unable.into()),
            }),
            ..Default::default()
        };

        for (os, selected, expected, skipped) in [
            (
                OsType::Android,
                vec![empty.clone(), content.clone()],
                vec![content.clone()],
                1,
            ),
            (OsType::Android, vec![empty.clone()], vec![], 1),
            (
                OsType::Linux,
                vec![empty.clone(), content.clone()],
                vec![empty, content],
                0,
            ),
        ] {
            let (socket, _peer) = tokio::io::duplex(4096);
            let (sender, _receiver) = tokio::sync::broadcast::channel(4);
            let mut transfer = OutboundRequest::new(
                *b"test",
                socket,
                "test".into(),
                sender,
                OutboundPayload::Files(selected),
                RemoteDeviceInfo {
                    device_type: DeviceType::Unknown,
                    name: "Test receiver".into(),
                },
            );
            transfer.peer_os = Some(os as i32);
            transfer.plaintext_channel = true;
            let result = transfer.process_paired_key_result(&verified).await;
            if expected.is_empty() {
                assert_eq!(transfer.state.state, TransferState::Rejected);
                assert!(result.is_err());
            } else {
                result?;
            }
            assert_eq!(transfer.state.transferred_files.len(), expected.len());
            let metadata = transfer.state.transfer_metadata.unwrap();
            assert_eq!(metadata.skipped_empty_files, skipped);
            let Some(TransferPayload::Files(offered)) = metadata.payload else {
                panic!("Expected file metadata");
            };
            assert_eq!(offered, expected);
        }
        assert_eq!(std::fs::metadata(empty_path)?.len(), 0);
        assert_eq!(std::fs::read(content_path)?, b"test");
        Ok(())
    }

    #[tokio::test]
    async fn cancel_transfer_action_aborts_immediately() -> anyhow::Result<()> {
        let (socket, _peer) = tokio::io::duplex(64);
        let (sender, _) = tokio::sync::broadcast::channel(8);
        let mut transfer = OutboundRequest::new(
            *b"test",
            socket,
            "cancel-id".into(),
            sender.clone(),
            OutboundPayload::Files(vec![]),
            RemoteDeviceInfo {
                device_type: DeviceType::Phone,
                name: "Test".into(),
            },
        );
        transfer.plaintext_channel = true;
        sender.send(ChannelMessage {
            id: "cancel-id".into(),
            msg: channel::Message::Lib {
                action: TransferAction::TransferCancel,
            },
        })?;
        let err = tokio::time::timeout(Duration::from_millis(500), transfer.handle())
            .await?
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref(),
            Some(crate::errors::AppError::NotAnError)
        ));
        assert_eq!(transfer.state.state, TransferState::Cancelled);
        Ok(())
    }
}
