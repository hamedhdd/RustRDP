use std::any::TypeId;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use ironrdp::core::{ensure_size, AsAny, Encode, EncodeResult, WriteCursor};
use ironrdp::displaycontrol::client::DisplayControlClient;
use ironrdp::displaycontrol::pdu::{DisplayControlMonitorLayout, DisplayControlPdu};
use ironrdp::dvc::pdu::{
    CapabilitiesResponsePdu, CapsVersion, ClosePdu, CreateResponsePdu, CreationStatus,
    DrdynvcClientPdu,
};
use ironrdp::dvc::{encode_dvc_messages, DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor};
use ironrdp::graphics::zgfx::Decompressor as ZgfxDecompressor;
use ironrdp::pdu::gcc::ChannelName;
use ironrdp::pdu::PduResult;
use ironrdp::svc::{ChannelFlags, CompressionCondition, SvcClientProcessor, SvcMessage, SvcProcessor};
use tracing::{debug, info, warn};

use crate::telemetry::{session_log, SessionTelemetry};

const DYNVC_CMD_CREATE: u8 = 0x01;
const DYNVC_CMD_DATA_FIRST: u8 = 0x02;
const DYNVC_CMD_DATA: u8 = 0x03;
const DYNVC_CMD_CLOSE: u8 = 0x04;
const DYNVC_CMD_CAPS: u8 = 0x05;
const DYNVC_CMD_DATA_FIRST_COMPRESSED: u8 = 0x06;
const DYNVC_CMD_DATA_COMPRESSED: u8 = 0x07;

struct RegisteredDvc {
    processor: Box<dyn DvcProcessor + Send>,
    channel_id: Option<u32>,
    expected_len: Option<usize>,
    reassembly: Vec<u8>,
}

impl RegisteredDvc {
    fn new<T: DvcProcessor + 'static>(processor: T) -> Self {
        Self {
            processor: Box::new(processor),
            channel_id: None,
            expected_len: None,
            reassembly: Vec::new(),
        }
    }

    fn reset_reassembly(&mut self) {
        self.expected_len = None;
        self.reassembly.clear();
    }
}

/// Custom `[MS-RDPEDYC]` Dynamic Virtual Channel manager that negotiates **`CapsVersion::V2`**
/// (`0x0002`) with priority-class support so modern Windows 10/11 and Server 2016+ hosts
/// actually open `AUDIO_PLAYBACK_DVC` / `AUDIO_PLAYBACK_LOSSY_DVC` alongside `DisplayControl`.
///
/// (`ironrdp::dvc::DrdynvcClient` hardcodes `CapsVersion::V1` and skips compressed DVC PDUs.)
pub struct RdpDvcManager {
    /// Registered channels keyed by lowercase canonical channel name.
    channels: HashMap<String, RegisteredDvc>,
    /// Case-insensitive alias mapping (e.g. `audio_playback_lossy_dvc` -> `audio_playback_dvc`).
    aliases: HashMap<String, String>,
    /// Concrete `TypeId` -> lowercase canonical channel name for typed lookups (`DisplayControlClient`).
    type_to_name: HashMap<TypeId, String>,
    /// Server-assigned DVC channel ID -> lowercase canonical channel name.
    id_to_name: HashMap<u32, String>,
    cap_handshake_done: bool,
    zgfx: ZgfxDecompressor,
    telemetry: Arc<SessionTelemetry>,
}

impl fmt::Debug for RdpDvcManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self
            .channels
            .values()
            .map(|c| c.processor.channel_name())
            .collect();
        f.debug_struct("RdpDvcManager")
            .field("channels", &names)
            .field("cap_handshake_done", &self.cap_handshake_done)
            .finish()
    }
}

impl RdpDvcManager {
    pub const NAME: ChannelName = ChannelName::from_static(b"drdynvc\0");

    pub fn new(telemetry: Arc<SessionTelemetry>) -> Self {
        Self {
            channels: HashMap::new(),
            aliases: HashMap::new(),
            type_to_name: HashMap::new(),
            id_to_name: HashMap::new(),
            cap_handshake_done: false,
            zgfx: ZgfxDecompressor::new(),
            telemetry,
        }
    }

    #[must_use]
    pub fn with_dynamic_channel<T>(mut self, channel: T) -> Self
    where
        T: DvcProcessor + 'static,
    {
        let canonical = channel.channel_name().to_ascii_lowercase();
        self.type_to_name
            .insert(TypeId::of::<T>(), canonical.clone());
        self.channels.insert(canonical, RegisteredDvc::new(channel));
        self
    }

    #[must_use]
    pub fn with_channel_alias(mut self, alias_name: &str, target_channel_name: &str) -> Self {
        self.aliases.insert(
            alias_name.to_ascii_lowercase(),
            target_channel_name.to_ascii_lowercase(),
        );
        self
    }

    fn resolve_canonical_name(&self, wire_name: &str) -> String {
        let lower = wire_name.to_ascii_lowercase();
        if let Some(mapped) = self.aliases.get(&lower) {
            mapped.clone()
        } else {
            lower
        }
    }

    pub fn get_dvc_by_type<T: DvcProcessor + 'static>(&self) -> Option<(&T, Option<u32>)> {
        let key = self.type_to_name.get(&TypeId::of::<T>())?;
        let reg = self.channels.get(key)?;
        let typed = reg.processor.as_any().downcast_ref::<T>()?;
        Some((typed, reg.channel_id))
    }

    pub fn encode_single_primary_monitor(
        &self,
        width: u32,
        height: u32,
    ) -> Option<ironrdp::core::EncodeResult<Vec<SvcMessage>>> {
        let (disp, chan_id_opt) = self.get_dvc_by_type::<DisplayControlClient>()?;
        let channel_id = chan_id_opt?;
        Some(disp.encode_single_primary_monitor(channel_id, width, height, None, None))
    }

    pub fn encode_monitor_layout(
        &self,
        layout: DisplayControlMonitorLayout,
    ) -> Option<ironrdp::core::EncodeResult<Vec<SvcMessage>>> {
        let (_, chan_id_opt) = self.get_dvc_by_type::<DisplayControlClient>()?;
        let channel_id = chan_id_opt?;
        let pdu: DisplayControlPdu = layout.into();
        Some(encode_dvc_messages(
            channel_id,
            vec![Box::new(pdu) as DvcMessage],
            ChannelFlags::empty(),
        ))
    }

    fn make_caps_response(&mut self, version: CapsVersion) -> SvcMessage {
        let resp = DrdynvcClientPdu::Capabilities(CapabilitiesResponsePdu::new(version));
        self.cap_handshake_done = true;
        session_log(&format!("DRDYNVC sent Capabilities Response: {version:?}"));
        debug!(?version, "Send DYNVC Capabilities Response PDU");
        SvcMessage::from(resp)
    }

    fn handle_capabilities_req(&mut self, data: &[u8]) -> Vec<SvcMessage> {
        // Server DYNVC_CAPS_REQ: [header:1][pad:1][version:u16][optional 4*u16 priority charges]
        let server_ver = if data.len() >= 4 {
            u16::from_le_bytes([data[2], data[3]])
        } else {
            1
        };

        // Negotiate CapsVersion::V2 (priority classes) whenever server offers V2 or V3;
        // do NOT opt into V3 (UDP SoftSync) over TCP TLS tunnels.
        let chosen = if server_ver >= 2 {
            CapsVersion::V2
        } else {
            CapsVersion::V1
        };
        session_log(&format!(
            "DRDYNVC received Capabilities Request: server_v={server_ver} -> replying {chosen:?}"
        ));
        vec![self.make_caps_response(chosen)]
    }

    fn handle_create_req(&mut self, cb_id: u8, body: &[u8]) -> Vec<SvcMessage> {
        let Some((channel_id, rest)) = read_field_val(cb_id, body) else {
            warn!("Malformed DYNVC_CREATE_REQ (missing channel_id)");
            return Vec::new();
        };

        let nul_pos = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        let wire_name = String::from_utf8_lossy(&rest[..nul_pos]).into_owned();
        let canonical = self.resolve_canonical_name(&wire_name);
        let is_alias = wire_name.to_ascii_lowercase() != canonical;

        let mut responses = Vec::new();
        if !self.cap_handshake_done {
            responses.push(self.make_caps_response(CapsVersion::V2));
        }

        let (status, start_msgs) = if let Some(reg) = self.channels.get_mut(&canonical) {
            if is_alias && reg.channel_id.is_some() {
                // Keep primary DVC channel ID intact instead of letting a fallback alias
                // (such as AUDIO_PLAYBACK_LOSSY_DVC after AUDIO_PLAYBACK_DVC) clobber it.
                (CreationStatus::NO_LISTENER, Vec::new())
            } else {
                reg.channel_id = Some(channel_id);
                reg.reset_reassembly();
                self.id_to_name.insert(channel_id, canonical.clone());

                match reg.processor.start(channel_id) {
                    Ok(msgs) => (CreationStatus::OK, msgs),
                    Err(err) => {
                        warn!(channel = %wire_name, error = %err, "DVC start() failed");
                        (CreationStatus::OK, Vec::new())
                    }
                }
            }
        } else {
            (CreationStatus::NO_LISTENER, Vec::new())
        };

        let accepted = status == CreationStatus::OK;
        self.telemetry
            .record_dvc_opened(&wire_name, channel_id, accepted);
        session_log(&format!(
            "DRDYNVC Create '{wire_name}' (id={channel_id}) -> accepted={accepted}"
        ));
        info!(channel = %wire_name, channel_id, accepted, "DRDYNVC channel create request");

        responses.push(SvcMessage::from(DrdynvcClientPdu::Create(
            CreateResponsePdu::new(channel_id, status),
        )));

        if !start_msgs.is_empty() {
            match encode_dvc_messages(channel_id, start_msgs, ChannelFlags::empty()) {
                Ok(encoded) => responses.extend(encoded),
                Err(err) => warn!(channel = %wire_name, error = %err, "Failed to encode DVC start messages"),
            }
        }

        responses
    }

    fn handle_close_req(&mut self, cb_id: u8, body: &[u8]) -> Vec<SvcMessage> {
        let Some((channel_id, _)) = read_field_val(cb_id, body) else {
            return Vec::new();
        };

        if let Some(canonical) = self.id_to_name.remove(&channel_id) {
            if let Some(reg) = self.channels.get_mut(&canonical) {
                reg.processor.close(channel_id);
                reg.channel_id = None;
                reg.reset_reassembly();
            }
            session_log(&format!("DRDYNVC Close '{canonical}' (id={channel_id})"));
        }

        vec![SvcMessage::from(DrdynvcClientPdu::Close(ClosePdu::new(
            channel_id,
        )))]
    }

    fn handle_data_pdu(
        &mut self,
        cmd: u8,
        cb_id: u8,
        sp: u8,
        body: &[u8],
    ) -> PduResult<Vec<SvcMessage>> {
        let Some((channel_id, after_id)) = read_field_val(cb_id, body) else {
            warn!(cmd, "Malformed DVC data PDU (missing channel_id)");
            return Ok(Vec::new());
        };

        let is_first = matches!(
            cmd,
            DYNVC_CMD_DATA_FIRST | DYNVC_CMD_DATA_FIRST_COMPRESSED
        );
        let is_compressed = matches!(
            cmd,
            DYNVC_CMD_DATA_FIRST_COMPRESSED | DYNVC_CMD_DATA_COMPRESSED
        );

        let (total_len, raw_chunk) = if is_first {
            let Some((len_u32, rest)) = read_field_val(sp, after_id) else {
                warn!(channel_id, "Malformed DVC DataFirst PDU (missing Length)");
                return Ok(Vec::new());
            };
            (Some(len_u32 as usize), rest)
        } else {
            (None, after_id)
        };

        let Some(canonical) = self.id_to_name.get(&channel_id).cloned() else {
            warn!(channel_id, "Received DVC data for unknown/closed channel");
            return Ok(Vec::new());
        };

        let decompressed_owned;
        let payload_slice: &[u8] = if is_compressed {
            let mut out = Vec::with_capacity(raw_chunk.len().saturating_mul(3).max(256));
            match self.zgfx.decompress(raw_chunk, &mut out) {
                Ok(_) => {
                    decompressed_owned = out;
                    &decompressed_owned
                }
                Err(err) => {
                    warn!(channel_id, channel = %canonical, error = ?err, "ZGFX DVC decompression failed; dropping chunk");
                    session_log(&format!(
                        "DRDYNVC ZGFX decompression error on '{canonical}' (#{channel_id}): {err:?}"
                    ));
                    if let Some(reg) = self.channels.get_mut(&canonical) {
                        reg.reset_reassembly();
                    }
                    return Ok(Vec::new());
                }
            }
        } else {
            raw_chunk
        };

        let complete_payload: Option<Vec<u8>> = {
            let Some(reg) = self.channels.get_mut(&canonical) else {
                return Ok(Vec::new());
            };
            if let Some(expected) = total_len {
                reg.reassembly.clear();
                reg.reassembly.extend_from_slice(payload_slice);
                if payload_slice.len() >= expected {
                    reg.expected_len = None;
                    Some(std::mem::take(&mut reg.reassembly))
                } else {
                    reg.expected_len = Some(expected);
                    None
                }
            } else if let Some(expected) = reg.expected_len {
                reg.reassembly.extend_from_slice(payload_slice);
                if reg.reassembly.len() >= expected {
                    reg.expected_len = None;
                    Some(std::mem::take(&mut reg.reassembly))
                } else {
                    None
                }
            } else {
                Some(payload_slice.to_vec())
            }
        };

        let Some(complete) = complete_payload else {
            return Ok(Vec::new());
        };

        let dvc_replies = {
            let Some(reg) = self.channels.get_mut(&canonical) else {
                return Ok(Vec::new());
            };
            reg.processor.process(channel_id, &complete)?
        };

        if dvc_replies.is_empty() {
            return Ok(Vec::new());
        }

        match encode_dvc_messages(channel_id, dvc_replies, ChannelFlags::empty()) {
            Ok(encoded) => Ok(encoded),
            Err(err) => {
                warn!(channel_id, channel = %canonical, error = %err, "Failed to encode DVC reply");
                Ok(Vec::new())
            }
        }
    }
}

impl AsAny for RdpDvcManager {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl SvcProcessor for RdpDvcManager {
    fn channel_name(&self) -> ChannelName {
        Self::NAME
    }

    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::WhenRdpDataIsCompressed
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        let header = payload[0];
        let cmd = header >> 4;
        let sp = (header >> 2) & 0x03;
        let cb_id = header & 0x03;
        let body = &payload[1..];

        match cmd {
            DYNVC_CMD_CAPS => Ok(self.handle_capabilities_req(payload)),
            DYNVC_CMD_CREATE => Ok(self.handle_create_req(cb_id, body)),
            DYNVC_CMD_CLOSE => Ok(self.handle_close_req(cb_id, body)),
            DYNVC_CMD_DATA_FIRST
            | DYNVC_CMD_DATA
            | DYNVC_CMD_DATA_FIRST_COMPRESSED
            | DYNVC_CMD_DATA_COMPRESSED => self.handle_data_pdu(cmd, cb_id, sp, body),
            other => {
                debug!(cmd = other, "Ignoring unsupported DRDYNVC server command");
                Ok(Vec::new())
            }
        }
    }
}

impl SvcClientProcessor for RdpDvcManager {}

#[derive(Debug, Clone)]
struct RawDvcBytes(Vec<u8>);

impl Encode for RawDvcBytes {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RawDvcBytes"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for RawDvcBytes {}

/// `[MS-RDPEECO]` Dynamic Virtual Channel RTT probe listener (`ECHO`).
/// Echoes server probe payloads verbatim so Windows tracks real LAN/WAN latency instead of
/// falling back to conservative bitmap throttling.
#[derive(Debug, Default)]
pub struct EchoDvc;

impl AsAny for EchoDvc {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl DvcProcessor for EchoDvc {
    fn channel_name(&self) -> &str {
        "ECHO"
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        Ok(vec![Box::new(RawDvcBytes(payload.to_vec())) as DvcMessage])
    }
}

impl DvcClientProcessor for EchoDvc {}

fn read_field_val(field_type: u8, bytes: &[u8]) -> Option<(u32, &[u8])> {
    match field_type {
        0 => bytes.first().map(|&b| (u32::from(b), &bytes[1..])),
        1 => (bytes.len() >= 2).then(|| {
            let v = u16::from_le_bytes([bytes[0], bytes[1]]);
            (u32::from(v), &bytes[2..])
        }),
        2 => (bytes.len() >= 4).then(|| {
            let v = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            (v, &bytes[4..])
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct TestEchoDvc {
        name: &'static str,
        received: Arc<Mutex<Vec<Vec<u8>>>>,
        closed: Arc<Mutex<bool>>,
    }

    impl AsAny for TestEchoDvc {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    impl DvcProcessor for TestEchoDvc {
        fn channel_name(&self) -> &str {
            self.name
        }

        fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
            Ok(Vec::new())
        }

        fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
            self.received.lock().unwrap().push(payload.to_vec());
            Ok(Vec::new())
        }

        fn close(&mut self, _channel_id: u32) {
            *self.closed.lock().unwrap() = true;
        }
    }

    #[test]
    fn negotiates_caps_v2_when_server_offers_v3_or_v2() {
        let telemetry = Arc::new(SessionTelemetry::new(true, true, true));
        let mut mgr = RdpDvcManager::new(telemetry);

        // DYNVC_CAPS_VERSION3: [0x50, 0x00, 0x03, 0x00, ... 8 bytes priority charges]
        let caps_req_v3 = [0x50, 0x00, 0x03, 0x00, 1, 0, 2, 0, 3, 0, 4, 0];
        let replies = mgr.process(&caps_req_v3).expect("caps v3");
        assert_eq!(replies.len(), 1);
        let svc_encoded =
            ironrdp::svc::client_encode_svc_messages(replies, 1005, 1002).expect("encode");
        // Last 4 bytes of SVC payload hold DYNVC_CAPS_RSP: [0x50, 0x00, 0x02, 0x00]
        assert!(svc_encoded.ends_with(&[0x50, 0x00, 0x02, 0x00]));
    }

    #[test]
    fn routes_audio_and_echoes_and_guards_lossy_alias() {
        let telemetry = Arc::new(SessionTelemetry::new(true, true, true));
        let received = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(Mutex::new(false));
        let mut mgr = RdpDvcManager::new(Arc::clone(&telemetry))
            .with_dynamic_channel(EchoDvc)
            .with_dynamic_channel(TestEchoDvc {
                name: "AUDIO_PLAYBACK_DVC",
                received: Arc::clone(&received),
                closed: Arc::clone(&closed),
            })
            .with_channel_alias("AUDIO_PLAYBACK_LOSSY_DVC", "AUDIO_PLAYBACK_DVC");

        // Primary AUDIO_PLAYBACK_DVC opens on channel 16 -> accepted
        let mut create_primary = vec![DYNVC_CMD_CREATE << 4, 16];
        create_primary.extend_from_slice(b"AUDIO_PLAYBACK_DVC\0");
        assert_eq!(mgr.process(&create_primary).expect("create primary").len(), 2);
        assert!(telemetry.dvc_summary().contains("AUDIO_PLAYBACK_DVC (#16)"));

        // Fallback AUDIO_PLAYBACK_LOSSY_DVC on channel 10 must be rejected while primary is active
        let mut create_lossy = vec![DYNVC_CMD_CREATE << 4, 10];
        create_lossy.extend_from_slice(b"AUDIO_PLAYBACK_LOSSY_DVC\0");
        let lossy_reply = mgr.process(&create_lossy).expect("create lossy");
        let encoded_lossy =
            ironrdp::svc::client_encode_svc_messages(lossy_reply, 1006, 1002).expect("encode");
        // CreationStatus::NO_LISTENER (0xC0000001 LE -> 01 00 00 C0)
        assert!(encoded_lossy.ends_with(&[0x01, 0x00, 0x00, 0xC0]));

        // Data arriving on primary channel 16 still dispatches properly
        let mut first = vec![DYNVC_CMD_DATA_FIRST << 4, 16, 6];
        first.extend_from_slice(&[1, 2, 3]);
        assert!(mgr.process(&first).expect("data first").is_empty());
        let mut next = vec![DYNVC_CMD_DATA << 4, 16];
        next.extend_from_slice(&[4, 5, 6]);
        assert!(mgr.process(&next).expect("data next").is_empty());
        assert_eq!(received.lock().unwrap().as_slice(), &[vec![1, 2, 3, 4, 5, 6]]);

        // ECHO channel echoes payload bytes back verbatim
        let mut create_echo = vec![DYNVC_CMD_CREATE << 4, 9];
        create_echo.extend_from_slice(b"ECHO\0");
        assert_eq!(mgr.process(&create_echo).expect("create echo").len(), 1);
        let mut echo_req = vec![DYNVC_CMD_DATA << 4, 9];
        echo_req.extend_from_slice(b"PING");
        let echo_replies = mgr.process(&echo_req).expect("echo");
        assert_eq!(echo_replies.len(), 1);
        let encoded_echo =
            ironrdp::svc::client_encode_svc_messages(echo_replies, 1006, 1002).expect("encode echo");
        assert!(encoded_echo.ends_with(b"PING"));

        // Close primary audio channel
        let close = [DYNVC_CMD_CLOSE << 4, 16];
        let close_replies = mgr.process(&close).expect("close");
        assert_eq!(close_replies.len(), 1);
        assert!(*closed.lock().unwrap());
    }
}
