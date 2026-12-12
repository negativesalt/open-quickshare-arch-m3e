use std::collections::HashMap;

use info::{FileState, InternalFileInfo, TransferMetadata};
use p256::{PublicKey, SecretKey};

use crate::securegcm::ukey2_client_init::CipherCommitment;
use crate::sharing_nearby::wifi_credentials_metadata::SecurityType;
use crate::utils::RemoteDeviceInfo;

/// Wi-Fi only: any non-empty payload negotiates Wi-Fi; Bluetooth carries
/// discovery and the handshake, never file data.
pub(crate) const PREFER_WIFI_ABOVE_BYTES: u64 = 512 * 1024;

/// MediumMetadata.supports_5_ghz: what the local radio really supports.
pub(crate) fn local_supports_5ghz() -> bool {
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    return wifi_caps().supports_5ghz;
    #[cfg(not(all(feature = "experimental", target_os = "linux")))]
    return true;
}

#[cfg(feature = "experimental")]
mod ble;
#[cfg(feature = "experimental")]
pub use ble::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod blea;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use blea::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod gatt;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use gatt::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod l2cap;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use l2cap::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod migratable;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use migratable::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod ble_client;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use ble_client::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod hotspot;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use hotspot::*;
mod inbound;
pub use inbound::*;
pub mod info;
mod mdns_discovery;
pub use mdns_discovery::*;
mod mdns;
pub use mdns::*;
mod outbound;
pub use outbound::*;

#[allow(dead_code)]
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum TransferState {
    #[default]
    Initial,
    ReceivedConnectionRequest,
    SentUkeyServerInit,
    SentUkeyClientInit,
    SentUkeyClientFinish,
    SentPairedKeyEncryption,
    ReceivedUkeyClientFinish,
    SentConnectionResponse,
    SentPairedKeyResult,
    SentIntroduction,
    ReceivedPairedKeyResult,
    WaitingForUserConsent,
    ReceivingFiles,
    SendingFiles,
    Disconnected,
    Rejected,
    Cancelled,
    Finished,
}

#[derive(Debug, Default)]
pub struct InnerState {
    pub id: String,
    pub server_seq: i32,
    pub client_seq: i32,
    pub encryption_done: bool,

    // Subject to be used-facing for progress, ...
    pub state: TransferState,
    pub remote_device_info: Option<RemoteDeviceInfo>,
    pub pin_code: Option<String>,
    pub transfer_metadata: Option<TransferMetadata>,
    pub transferred_files: HashMap<i64, InternalFileInfo>,

    // Everything needed for encryption/decryption/verif
    pub cipher_commitment: Option<CipherCommitment>,
    pub private_key: Option<SecretKey>,
    pub public_key: Option<PublicKey>,
    pub server_init_data: Option<Vec<u8>>,
    pub client_init_msg_data: Option<Vec<u8>>,
    pub ukey_client_finish_msg_data: Option<Vec<u8>>,
    pub decrypt_key: Option<Vec<u8>>,
    pub recv_hmac_key: Option<Vec<u8>>,
    pub encrypt_key: Option<Vec<u8>>,
    pub send_hmac_key: Option<Vec<u8>>,

    // Used to handle/track ingress transfer
    pub text_payload: Option<TextPayloadInfo>,
    /// Data chunks received per payload id — answers the sender's
    /// AUTO_RESUME (payload resume) question after a mid-transfer channel switch.
    pub payload_chunk_counts: HashMap<i64, i32>,
    // pub text_payload_id: i64,
    // pub text_is_url: bool,
    // pub wifi_ssid: Option<String>,
    pub payload_buffers: HashMap<i64, Vec<u8>>,
}

impl InnerState {
    pub(crate) fn file_state(&self, id: i64) -> Option<FileState> {
        self.transfer_metadata
            .as_ref()?
            .file_states
            .iter()
            .find(|file| file.id == id)
            .map(|file| file.state)
    }

    pub(crate) fn set_file_state(&mut self, id: i64, state: FileState) {
        if let Some(file) = self
            .transfer_metadata
            .as_mut()
            .and_then(|metadata| metadata.file_states.iter_mut().find(|file| file.id == id))
        {
            file.state = state;
        }
    }

    pub(crate) fn cancel_file(&mut self, id: i64) -> Option<InternalFileInfo> {
        let file = self.transferred_files.remove(&id)?;
        self.set_file_state(id, FileState::Cancelled);
        if let Some(metadata) = self.transfer_metadata.as_mut() {
            metadata.total_bytes = metadata.total_bytes.saturating_sub(file.total_size as u64);
            metadata.ack_bytes = metadata
                .ack_bytes
                .saturating_sub(file.bytes_transferred as u64);
        }
        self.payload_chunk_counts.remove(&id);
        Some(file)
    }

    pub(crate) fn file_result(&self) -> TransferState {
        if self.transfer_metadata.as_ref().is_some_and(|metadata| {
            !metadata.file_states.is_empty()
                && metadata
                    .file_states
                    .iter()
                    .all(|file| file.state == FileState::Cancelled)
        }) {
            TransferState::Cancelled
        } else {
            TransferState::Finished
        }
    }
}

pub(crate) fn file_cancel_frame(
    file: &InternalFileInfo,
) -> crate::location_nearby_connections::OfflineFrame {
    use crate::location_nearby_connections as wire;
    use wire::payload_transfer_frame::{
        ControlMessage, PacketType, PayloadHeader, control_message, payload_header,
    };

    wire::OfflineFrame {
        version: Some(wire::offline_frame::Version::V1.into()),
        v1: Some(wire::V1Frame {
            r#type: Some(wire::v1_frame::FrameType::PayloadTransfer.into()),
            payload_transfer: Some(wire::PayloadTransferFrame {
                packet_type: Some(PacketType::Control.into()),
                payload_header: Some(PayloadHeader {
                    id: Some(file.payload_id),
                    r#type: Some(payload_header::PayloadType::File.into()),
                    total_size: Some(file.total_size),
                    ..Default::default()
                }),
                control_message: Some(ControlMessage {
                    event: Some(control_message::EventType::PayloadCanceled.into()),
                    offset: Some(file.bytes_transferred),
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
    }
}

#[derive(Debug, Clone)]
pub enum TextPayloadInfo {
    Url(i64),
    Text(i64),
    Wifi((i64, String, SecurityType)), // id, ssid, security type
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum TextPayloadType {
    Url,
    Text,
    Wifi,
}

impl TextPayloadInfo {
    fn get_i64_value(&self) -> i64 {
        match self {
            TextPayloadInfo::Url(value)
            | TextPayloadInfo::Text(value)
            | TextPayloadInfo::Wifi((value, _, _)) => value.to_owned(),
        }
    }
}
