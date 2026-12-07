use std::any::Any;
use std::collections::VecDeque;
use std::io::Write as _;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use ironrdp::core::{ensure_size, AsAny, Encode, EncodeResult, WriteCursor};
use ironrdp::dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor};
use ironrdp::pdu::gcc::ChannelName;
use ironrdp::pdu::PduResult;
use ironrdp::svc::{CompressionCondition, SvcClientProcessor, SvcEncode, SvcMessage, SvcProcessor};
use tracing::{debug, info, warn};

use crate::storage;
use crate::telemetry::SessionTelemetry;

// [MS-RDPEA] Server/Client Audio Output PDU message types
const SNDC_CLOSE: u8 = 0x01;
const SNDC_WAVE: u8 = 0x02;
const SNDC_SETVOLUME: u8 = 0x03;
const SNDC_SETPITCH: u8 = 0x04;
const SNDC_WAVECONFIRM: u8 = 0x05;
const SNDC_TRAINING: u8 = 0x06;
const SNDC_FORMATS: u8 = 0x07;
const SNDC_CRYPTKEY: u8 = 0x08;
const SNDC_WAVEENCRYPT: u8 = 0x09;
const SNDC_QUALITYMODE: u8 = 0x0C;
const SNDC_WAVE2: u8 = 0x0D;

const WAVE_FORMAT_PCM_TAG: u16 = 0x0001;
const WAVE_FORMAT_ADPCM_TAG: u16 = 0x0002;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
const WAVE_FORMAT_DVI_ADPCM_TAG: u16 = 0x0011;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
const TSSNDCAPS_ALIVE: u32 = 0x0000_0001;
const TSSNDCAPS_VOLUME: u32 = 0x0000_0002;
const DYNAMIC_QUALITY_MODE: u16 = 0x0000;

const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

const MS_ADPCM_ADAPTATION_TABLE: [i32; 16] = [
    230, 230, 230, 230, 307, 409, 512, 614, 768, 614, 512, 409, 307, 230, 230, 230,
];

const MS_ADPCM_DEFAULT_COEFFS: [(i32, i32); 7] = [
    (256, 0),
    (512, -256),
    (0, 0),
    (192, 64),
    (240, 0),
    (460, -208),
    (392, -232),
];

/// Little-endian Windows GUID bytes for `KSDATAFORMAT_SUBTYPE_PCM`
/// (`00000001-0000-0010-8000-00aa00389b71`).
const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B,
    0x71,
];

/// Little-endian Windows GUID bytes for `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`
/// (`00000003-0000-0010-8000-00aa00389b71`).
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B,
    0x71,
];

/// Represents an uncompressed PCM `AUDIO_FORMAT` entry from `[MS-RDPEA] 2.2.2.1.1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmAudioFormat {
    pub format_tag: u16,
    pub n_channels: u16,
    pub n_samples_per_sec: u32,
    pub n_avg_bytes_per_sec: u32,
    pub n_block_align: u16,
    pub bits_per_sample: u16,
    pub extra_data: Vec<u8>,
}

impl PcmAudioFormat {
    fn encode_wire(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.format_tag.to_le_bytes());
        out.extend_from_slice(&self.n_channels.to_le_bytes());
        out.extend_from_slice(&self.n_samples_per_sec.to_le_bytes());
        out.extend_from_slice(&self.n_avg_bytes_per_sec.to_le_bytes());
        out.extend_from_slice(&self.n_block_align.to_le_bytes());
        out.extend_from_slice(&self.bits_per_sample.to_le_bytes());
        let cb_size = u16::try_from(self.extra_data.len()).unwrap_or(0);
        out.extend_from_slice(&cb_size.to_le_bytes());
        if cb_size > 0 {
            out.extend_from_slice(&self.extra_data[..usize::from(cb_size)]);
        }
    }

    fn is_ieee_float(&self) -> bool {
        match self.format_tag {
            WAVE_FORMAT_IEEE_FLOAT_TAG => self.bits_per_sample == 32,
            WAVE_FORMAT_EXTENSIBLE_TAG => {
                self.bits_per_sample == 32
                    && self.extra_data.len() >= 22
                    && self.extra_data[6..22] == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            }
            _ => false,
        }
    }

    fn is_ima_adpcm(&self) -> bool {
        self.format_tag == WAVE_FORMAT_DVI_ADPCM_TAG
            && self.bits_per_sample == 4
            && (1..=2).contains(&self.n_channels)
            && self.n_block_align >= self.n_channels * 4
            && (8_000..=96_000).contains(&self.n_samples_per_sec)
            && self.n_avg_bytes_per_sec > 0
    }

    fn is_ms_adpcm(&self) -> bool {
        self.format_tag == WAVE_FORMAT_ADPCM_TAG
            && self.bits_per_sample == 4
            && (1..=2).contains(&self.n_channels)
            && self.n_block_align >= self.n_channels * 7
            && (8_000..=96_000).contains(&self.n_samples_per_sec)
            && self.n_avg_bytes_per_sec > 0
    }

    fn is_supported_pcm(&self) -> bool {
        let is_pcm_tag = match self.format_tag {
            WAVE_FORMAT_PCM_TAG => true,
            WAVE_FORMAT_IEEE_FLOAT_TAG => self.bits_per_sample == 32,
            WAVE_FORMAT_EXTENSIBLE_TAG => {
                self.extra_data.len() >= 22
                    && (self.extra_data[6..22] == KSDATAFORMAT_SUBTYPE_PCM
                        || (self.bits_per_sample == 32
                            && self.extra_data[6..22] == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT))
            }
            _ => false,
        };
        if !is_pcm_tag {
            return false;
        }
        (1..=2).contains(&self.n_channels)
            && matches!(self.bits_per_sample, 8 | 16 | 24 | 32)
            && (8_000..=192_000).contains(&self.n_samples_per_sec)
            && self.n_block_align > 0
            && self.n_avg_bytes_per_sec > 0
    }

    fn is_supported_audio(&self) -> bool {
        self.is_ima_adpcm() || self.is_ms_adpcm() || self.is_supported_pcm()
    }

    fn codec_label(&self) -> &'static str {
        if self.is_ima_adpcm() {
            "IMA-ADPCM"
        } else if self.is_ms_adpcm() {
            "MS-ADPCM"
        } else if self.is_ieee_float() {
            "Float32"
        } else {
            "PCM"
        }
    }
}

#[inline]
fn decode_ima_nibble(predictor: &mut i32, step_index: &mut i32, nibble: u8) -> i16 {
    let step = IMA_STEP_TABLE[(*step_index).clamp(0, 88) as usize];
    let mut diff = step >> 3;
    if (nibble & 1) != 0 {
        diff += step >> 2;
    }
    if (nibble & 2) != 0 {
        diff += step >> 1;
    }
    if (nibble & 4) != 0 {
        diff += step;
    }
    if (nibble & 8) != 0 {
        *predictor -= diff;
    } else {
        *predictor += diff;
    }
    *predictor = (*predictor).clamp(-32_768, 32_767);
    *step_index = (*step_index + IMA_INDEX_TABLE[usize::from(nibble & 0x0F)]).clamp(0, 88);
    *predictor as i16
}

/// Decodes Microsoft/IMA DVI 4-bit ADPCM blocks (`wFormatTag = 0x0011`) into signed 16-bit LE PCM.
pub fn decode_ima_adpcm_to_i16_pcm(src: &[u8], channels: u16, block_align: u16) -> Vec<u8> {
    let ch = usize::from(channels);
    let blk_align = usize::from(block_align);
    if !(1..=2).contains(&ch) || blk_align < ch * 4 || src.is_empty() {
        return Vec::new();
    }

    let approx_samples = (src.len() / ch) * 2;
    let mut out = Vec::with_capacity(approx_samples * 2);

    for block in src.chunks(blk_align) {
        let header_bytes = ch * 4;
        if block.len() < header_bytes {
            break;
        }
        let mut pred = [0i32; 2];
        let mut idx = [0i32; 2];
        for c in 0..ch {
            let off = c * 4;
            pred[c] = i32::from(i16::from_le_bytes([block[off], block[off + 1]]));
            idx[c] = i32::from(block[off + 2].min(88));
            out.extend_from_slice(&(pred[c] as i16).to_le_bytes());
        }

        let payload = &block[header_bytes..];
        if ch == 1 {
            for &b in payload {
                let s0 = decode_ima_nibble(&mut pred[0], &mut idx[0], b & 0x0F);
                let s1 = decode_ima_nibble(&mut pred[0], &mut idx[0], (b >> 4) & 0x0F);
                out.extend_from_slice(&s0.to_le_bytes());
                out.extend_from_slice(&s1.to_le_bytes());
            }
        } else {
            for pair in payload.chunks_exact(8) {
                let mut left = [0i16; 8];
                let mut right = [0i16; 8];
                for i in 0..4 {
                    let lb = pair[i];
                    left[i * 2] = decode_ima_nibble(&mut pred[0], &mut idx[0], lb & 0x0F);
                    left[i * 2 + 1] = decode_ima_nibble(&mut pred[0], &mut idx[0], (lb >> 4) & 0x0F);

                    let rb = pair[4 + i];
                    right[i * 2] = decode_ima_nibble(&mut pred[1], &mut idx[1], rb & 0x0F);
                    right[i * 2 + 1] = decode_ima_nibble(&mut pred[1], &mut idx[1], (rb >> 4) & 0x0F);
                }
                for i in 0..8 {
                    out.extend_from_slice(&left[i].to_le_bytes());
                    out.extend_from_slice(&right[i].to_le_bytes());
                }
            }
        }
    }

    out
}

fn parse_ms_adpcm_coeffs(extra_data: &[u8]) -> Vec<(i32, i32)> {
    if extra_data.len() >= 4 {
        let num_coef = usize::from(u16::from_le_bytes([extra_data[2], extra_data[3]]));
        if num_coef > 0 && extra_data.len() >= 4 + num_coef * 4 {
            let mut coeffs = Vec::with_capacity(num_coef);
            for i in 0..num_coef {
                let off = 4 + i * 4;
                let c1 = i32::from(i16::from_le_bytes([extra_data[off], extra_data[off + 1]]));
                let c2 = i32::from(i16::from_le_bytes([
                    extra_data[off + 2],
                    extra_data[off + 3],
                ]));
                coeffs.push((c1, c2));
            }
            return coeffs;
        }
    }
    MS_ADPCM_DEFAULT_COEFFS.to_vec()
}

/// Decodes Microsoft 4-bit ADPCM blocks (`wFormatTag = 0x0002`) into signed 16-bit LE PCM.
pub fn decode_ms_adpcm_to_i16_pcm(
    src: &[u8],
    channels: u16,
    block_align: u16,
    extra_data: &[u8],
) -> Vec<u8> {
    let ch = usize::from(channels);
    let blk_align = usize::from(block_align);
    if !(1..=2).contains(&ch) || blk_align < ch * 7 || src.is_empty() {
        return Vec::new();
    }

    let coeffs = parse_ms_adpcm_coeffs(extra_data);
    let approx_samples = (src.len() / ch) * 2;
    let mut out = Vec::with_capacity(approx_samples * 2);

    for block in src.chunks(blk_align) {
        let header_bytes = ch * 7;
        if block.len() < header_bytes {
            break;
        }

        let mut coef = [(256i32, 0i32); 2];
        let mut delta = [0i32; 2];
        let mut samp1 = [0i32; 2];
        let mut samp2 = [0i32; 2];

        for c in 0..ch {
            let pred_idx = usize::from(block[c]);
            coef[c] = coeffs.get(pred_idx).copied().unwrap_or(coeffs[0]);
            let d_off = ch + c * 2;
            let s1_off = ch * 3 + c * 2;
            let s2_off = ch * 5 + c * 2;
            delta[c] = i32::from(i16::from_le_bytes([block[d_off], block[d_off + 1]]));
            samp1[c] = i32::from(i16::from_le_bytes([block[s1_off], block[s1_off + 1]]));
            samp2[c] = i32::from(i16::from_le_bytes([block[s2_off], block[s2_off + 1]]));
        }

        for c in 0..ch {
            out.extend_from_slice(&(samp2[c] as i16).to_le_bytes());
        }
        for c in 0..ch {
            out.extend_from_slice(&(samp1[c] as i16).to_le_bytes());
        }

        let mut nibble_ch = 0usize;
        for &b in &block[header_bytes..] {
            for nibble in [(b >> 4) & 0x0F, b & 0x0F] {
                let c = nibble_ch;
                nibble_ch = (nibble_ch + 1) % ch;
                let signed_err = if nibble >= 8 {
                    i32::from(nibble) - 16
                } else {
                    i32::from(nibble)
                };
                let predictor = ((samp1[c] * coef[c].0) + (samp2[c] * coef[c].1)) >> 8;
                let next_sample = (predictor + signed_err * delta[c]).clamp(-32_768, 32_767);
                samp2[c] = samp1[c];
                samp1[c] = next_sample;
                delta[c] = ((delta[c] * MS_ADPCM_ADAPTATION_TABLE[usize::from(nibble)]) >> 8).max(16);
                out.extend_from_slice(&(next_sample as i16).to_le_bytes());
            }
        }
    }

    out
}

/// Converts little-endian 32-bit IEEE float audio samples to signed 16-bit PCM bytes.
pub fn convert_ieee_f32_to_i16_pcm(src: &[u8]) -> Vec<u8> {
    let sample_count = src.len() / 4;
    let mut out = Vec::with_capacity(sample_count * 2);
    for chunk in src.chunks_exact(4) {
        let f = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let clamped = if f.is_finite() {
            f.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let s16 = (clamped * 32_767.0).round() as i16;
        out.extend_from_slice(&s16.to_le_bytes());
    }
    out
}

/// Filters server-advertised `AUDIO_FORMAT` entries down to compressed ADPCM + uncompressed PCM
/// formats playable by `AudioPlayer` and Win32 `waveOut`, sorted deterministically with
/// low-bitrate IMA/MS-ADPCM prioritized alongside 16-bit PCM fallback so `DYNAMIC_QUALITY_MODE`
/// adapts audio bitrate to network bandwidth.
pub fn select_supported_pcm_formats(server_formats: &[PcmAudioFormat]) -> Vec<PcmAudioFormat> {
    let mut supported: Vec<PcmAudioFormat> = Vec::new();
    for af in server_formats {
        if !af.is_supported_audio() {
            continue;
        }
        if !supported.contains(af) {
            supported.push(af.clone());
        }
    }

    supported.sort_by(|a, b| {
        pcm_preference_score(b)
            .cmp(&pcm_preference_score(a))
            .then_with(|| b.n_samples_per_sec.cmp(&a.n_samples_per_sec))
            .then_with(|| b.n_channels.cmp(&a.n_channels))
    });
    supported
}

fn pcm_preference_score(af: &PcmAudioFormat) -> u32 {
    let tag_score = match af.format_tag {
        WAVE_FORMAT_DVI_ADPCM_TAG => 1400,
        WAVE_FORMAT_ADPCM_TAG => 1300,
        WAVE_FORMAT_PCM_TAG => 1000,
        WAVE_FORMAT_EXTENSIBLE_TAG if !af.is_ieee_float() => 600,
        WAVE_FORMAT_IEEE_FLOAT_TAG => 400,
        _ => 300,
    };
    let bit_score = match af.bits_per_sample {
        16 => 400,
        4 => 400,
        24 => 300,
        32 => 200,
        _ => 100,
    };
    let ch_score = if af.n_channels == 2 { 50 } else { 10 };
    let rate_score = match af.n_samples_per_sec {
        48_000 => 30,
        44_100 => 28,
        96_000 => 22,
        22_050 => 15,
        16_000 => 10,
        _ => 5,
    };
    tag_score + bit_score + ch_score + rate_score
}

/// Wrapper implementing `Encode + SvcEncode + DvcEncode` so pre-encoded MS-RDPEA PDUs
/// can be dispatched identically over static `rdpsnd` and dynamic `AUDIO_PLAYBACK_DVC`.
#[derive(Debug, Clone)]
struct RawRdpsndPdu(Vec<u8>);

impl Encode for RawRdpsndPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RdpsndRawPdu"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl SvcEncode for RawRdpsndPdu {}
impl DvcEncode for RawRdpsndPdu {}

fn audio_log_path() -> Option<std::path::PathBuf> {
    let mut path = storage::profiles_path()?;
    path.set_file_name("audio.log");
    Some(path)
}

fn reset_audio_diag_log() {
    if let Some(path) = audio_log_path() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, "=== RustRDP audio session start ===\n");
    }
}

pub fn append_audio_diag(msg: &str) {
    if let Some(path) = audio_log_path() {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{msg}");
        }
    }
}

#[derive(Debug)]
enum AudioCommand {
    Play { format: PcmAudioFormat, pcm: Vec<u8> },
    SetVolume { left: u16, right: u16 },
    Close,
}

/// Non-blocking audio player handle sending PCM frames to a dedicated OS playback thread.
#[derive(Debug)]
pub struct AudioPlayer {
    tx: Option<mpsc::Sender<AudioCommand>>,
    diag_enabled: bool,
    telemetry: Option<Arc<SessionTelemetry>>,
}

impl AudioPlayer {
    pub fn spawn_native(telemetry: Option<Arc<SessionTelemetry>>) -> Self {
        reset_audio_diag_log();
        #[cfg(windows)]
        {
            let (tx, rx) = mpsc::channel();
            match std::thread::Builder::new()
                .name("rdpsnd-audio".to_owned())
                .spawn(move || windows_audio::run_audio_worker(rx))
            {
                Ok(_) => Self {
                    tx: Some(tx),
                    diag_enabled: true,
                    telemetry,
                },
                Err(err) => {
                    warn!(error = %err, "Failed to spawn RDPSND audio playback thread");
                    append_audio_diag(&format!("spawn thread error: {err}"));
                    Self {
                        tx: None,
                        diag_enabled: true,
                        telemetry,
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            Self {
                tx: None,
                diag_enabled: true,
                telemetry,
            }
        }
    }

    #[cfg(test)]
    pub fn silent_for_test() -> Self {
        Self {
            tx: None,
            diag_enabled: false,
            telemetry: None,
        }
    }

    pub fn play(&self, format: PcmAudioFormat, pcm: Vec<u8>) {
        if pcm.is_empty() {
            return;
        }
        let converted_i16_format = |fmt: &PcmAudioFormat| {
            let block_align = fmt.n_channels * 2;
            PcmAudioFormat {
                format_tag: WAVE_FORMAT_PCM_TAG,
                n_channels: fmt.n_channels,
                n_samples_per_sec: fmt.n_samples_per_sec,
                n_avg_bytes_per_sec: fmt.n_samples_per_sec * u32::from(block_align),
                n_block_align: block_align,
                bits_per_sample: 16,
                extra_data: Vec::new(),
            }
        };
        let (play_format, play_pcm) = if format.is_ima_adpcm() {
            let decoded =
                decode_ima_adpcm_to_i16_pcm(&pcm, format.n_channels, format.n_block_align);
            (converted_i16_format(&format), decoded)
        } else if format.is_ms_adpcm() {
            let decoded = decode_ms_adpcm_to_i16_pcm(
                &pcm,
                format.n_channels,
                format.n_block_align,
                &format.extra_data,
            );
            (converted_i16_format(&format), decoded)
        } else if format.is_ieee_float() {
            (
                converted_i16_format(&format),
                convert_ieee_f32_to_i16_pcm(&pcm),
            )
        } else {
            (format, pcm)
        };
        if play_pcm.is_empty() {
            return;
        }
        if let Some(ref telemetry) = self.telemetry {
            let count = telemetry.record_wave_packet();
            if count == 1 || count.is_multiple_of(500) {
                self.log_milestone(&format!(
                    "wave packet #{count} submitted ({} bytes)",
                    play_pcm.len()
                ));
            }
        }
        if let Some(ref tx) = self.tx {
            let _ = tx.send(AudioCommand::Play {
                format: play_format,
                pcm: play_pcm,
            });
        }
    }

    pub fn set_volume(&self, left: u16, right: u16) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(AudioCommand::SetVolume { left, right });
        }
    }

    pub fn close(&self) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(AudioCommand::Close);
        }
    }

    fn set_telemetry_status(&self, status: impl Into<String>) {
        if let Some(ref telemetry) = self.telemetry {
            telemetry.set_audio_status(status);
        }
    }

    fn log_milestone(&self, line: &str) {
        if self.diag_enabled {
            append_audio_diag(line);
        }
    }
}

#[cfg(windows)]
mod windows_audio {
    use super::*;
    use std::mem::size_of;
    use std::sync::mpsc::RecvTimeoutError;

    use windows_sys::Win32::Media::Audio::{
        waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutSetVolume,
        waveOutUnprepareHeader, waveOutWrite, CALLBACK_NULL, HWAVEOUT, WAVEFORMATEX, WAVEHDR,
        WAVE_FORMAT_PCM, WAVE_MAPPER, WHDR_DONE,
    };

    struct InFlightBuffer {
        hdr: Box<WAVEHDR>,
        pcm: Box<[u8]>,
    }

    struct ActiveDevice {
        hwo: HWAVEOUT,
        format: PcmAudioFormat,
        in_flight: VecDeque<InFlightBuffer>,
        queued_bytes: usize,
    }

    impl ActiveDevice {
        fn open(format: &PcmAudioFormat, volume: (u16, u16)) -> Option<Self> {
            let wfx = WAVEFORMATEX {
                // Always open winmm with standard WAVE_FORMAT_PCM even if negotiated
                // wire format was WAVE_FORMAT_EXTENSIBLE with KSDATAFORMAT_SUBTYPE_PCM.
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: format.n_channels,
                nSamplesPerSec: format.n_samples_per_sec,
                nAvgBytesPerSec: format.n_avg_bytes_per_sec,
                nBlockAlign: format.n_block_align,
                wBitsPerSample: format.bits_per_sample,
                cbSize: 0,
            };

            let mut hwo: HWAVEOUT = std::ptr::null_mut();
            // SAFETY: `wfx` is a valid stack `WAVEFORMATEX` read synchronously during `waveOutOpen`.
            let rc = unsafe { waveOutOpen(&mut hwo, WAVE_MAPPER, &wfx, 0, 0, CALLBACK_NULL) };
            if rc != 0 || hwo.is_null() {
                warn!(
                    rc,
                    rate = format.n_samples_per_sec,
                    channels = format.n_channels,
                    bits = format.bits_per_sample,
                    "waveOutOpen failed for RDPSND format"
                );
                append_audio_diag(&format!(
                    "waveOutOpen failed rc={rc} rate={} ch={} bits={}",
                    format.n_samples_per_sec, format.n_channels, format.bits_per_sample
                ));
                return None;
            }

            let packed_vol = (u32::from(volume.1) << 16) | u32::from(volume.0);
            // SAFETY: `hwo` is a valid open `HWAVEOUT` handle.
            unsafe {
                let _ = waveOutSetVolume(hwo, packed_vol);
            }

            info!(
                rate = format.n_samples_per_sec,
                channels = format.n_channels,
                bits = format.bits_per_sample,
                "Opened Windows waveOut device for remote audio playback"
            );
            append_audio_diag(&format!(
                "waveOutOpen OK rate={} ch={} bits={}",
                format.n_samples_per_sec, format.n_channels, format.bits_per_sample
            ));

            Some(Self {
                hwo,
                format: format.clone(),
                in_flight: VecDeque::with_capacity(16),
                queued_bytes: 0,
            })
        }

        fn matches_format(&self, fmt: &PcmAudioFormat) -> bool {
            self.format.n_channels == fmt.n_channels
                && self.format.n_samples_per_sec == fmt.n_samples_per_sec
                && self.format.bits_per_sample == fmt.bits_per_sample
                && self.format.n_block_align == fmt.n_block_align
        }

        fn reclaim_done(&mut self) {
            while let Some(front) = self.in_flight.front() {
                if (front.hdr.dwFlags & WHDR_DONE) == 0 {
                    break;
                }
                if let Some(mut buf) = self.in_flight.pop_front() {
                    // SAFETY: `buf.hdr` is heap-allocated and no longer owned by the audio driver
                    // because `WHDR_DONE` is set; unpreparing before dropping `buf` prevents any UAF.
                    unsafe {
                        let _ = waveOutUnprepareHeader(
                            self.hwo,
                            buf.hdr.as_mut(),
                            size_of::<WAVEHDR>() as u32,
                        );
                    }
                    self.queued_bytes = self.queued_bytes.saturating_sub(buf.pcm.len());
                }
            }
        }

        fn reset_and_drain(&mut self) {
            // SAFETY: `waveOutReset` stops playback immediately and marks all queued headers `WHDR_DONE`.
            unsafe {
                let _ = waveOutReset(self.hwo);
            }
            while let Some(mut buf) = self.in_flight.pop_front() {
                // SAFETY: `waveOutReset` marked every header done, so unpreparing and dropping is safe.
                unsafe {
                    let _ = waveOutUnprepareHeader(
                        self.hwo,
                        buf.hdr.as_mut(),
                        size_of::<WAVEHDR>() as u32,
                    );
                }
            }
            self.queued_bytes = 0;
        }

        fn submit(&mut self, pcm: Vec<u8>) {
            self.reclaim_done();

            // Anti-drift cap: keep buffered remote audio within ~500ms so audio never lags behind video.
            let max_queue = ((self.format.n_avg_bytes_per_sec as usize) / 2).max(32_768);
            if self.queued_bytes.saturating_add(pcm.len()) > max_queue && self.in_flight.len() >= 12
            {
                self.reset_and_drain();
            }

            let mut pcm_box = pcm.into_boxed_slice();
            let len = match u32::try_from(pcm_box.len()) {
                Ok(n) if n > 0 => n,
                _ => return,
            };
            let mut hdr = Box::new(WAVEHDR {
                lpData: pcm_box.as_mut_ptr(),
                dwBufferLength: len,
                dwBytesRecorded: 0,
                dwUser: 0,
                dwFlags: 0,
                dwLoops: 0,
                lpNext: std::ptr::null_mut(),
                reserved: 0,
            });

            // SAFETY: `hdr` and `pcm_box` live inside `InFlightBuffer` on the heap until
            // `waveOutUnprepareHeader` succeeds after `WHDR_DONE` or `waveOutReset`.
            unsafe {
                let prep =
                    waveOutPrepareHeader(self.hwo, hdr.as_mut(), size_of::<WAVEHDR>() as u32);
                if prep != 0 {
                    warn!(prep, "waveOutPrepareHeader failed");
                    return;
                }
                let wr = waveOutWrite(self.hwo, hdr.as_mut(), size_of::<WAVEHDR>() as u32);
                if wr != 0 {
                    warn!(wr, "waveOutWrite failed");
                    let _ =
                        waveOutUnprepareHeader(self.hwo, hdr.as_mut(), size_of::<WAVEHDR>() as u32);
                    return;
                }
            }

            self.queued_bytes += pcm_box.len();
            self.in_flight.push_back(InFlightBuffer { hdr, pcm: pcm_box });
        }

        fn set_volume(&self, volume: (u16, u16)) {
            let packed = (u32::from(volume.1) << 16) | u32::from(volume.0);
            // SAFETY: `self.hwo` is a valid open `HWAVEOUT`.
            unsafe {
                let _ = waveOutSetVolume(self.hwo, packed);
            }
        }

        fn close(mut self) {
            self.reset_and_drain();
            // SAFETY: all buffers are unprepared/drained; `waveOutClose` releases the device handle.
            unsafe {
                let _ = waveOutClose(self.hwo);
            }
        }
    }

    pub fn run_audio_worker(rx: mpsc::Receiver<AudioCommand>) {
        let mut device: Option<ActiveDevice> = None;
        let mut volume = (0xFFFF_u16, 0xFFFF_u16);

        loop {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(cmd) => match cmd {
                    AudioCommand::Play { format, pcm } => {
                        let need_reopen = device
                            .as_ref()
                            .is_none_or(|d| !d.matches_format(&format));
                        if need_reopen {
                            if let Some(old) = device.take() {
                                old.close();
                            }
                            device = ActiveDevice::open(&format, volume);
                        }
                        if let Some(dev) = device.as_mut() {
                            dev.submit(pcm);
                        }
                    }
                    AudioCommand::SetVolume { left, right } => {
                        volume = (left, right);
                        if let Some(dev) = device.as_ref() {
                            dev.set_volume(volume);
                        }
                    }
                    AudioCommand::Close => {
                        if let Some(old) = device.take() {
                            old.close();
                        }
                    }
                },
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(dev) = device.as_mut() {
                        dev.reclaim_done();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    if let Some(old) = device.take() {
                        old.close();
                    }
                    break;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingWaveInfo {
    timestamp: u16,
    format_no: u16,
    block_no: u8,
    first_four: [u8; 4],
}

/// Self-contained MS-RDPEA state machine shared between static `rdpsnd` and dynamic
/// `AUDIO_PLAYBACK_DVC` transports.
#[derive(Debug)]
pub struct RdpsndEngine {
    transport_name: &'static str,
    player: Arc<AudioPlayer>,
    negotiated_formats: Vec<PcmAudioFormat>,
    pending_wave: Option<PendingWaveInfo>,
    logged_first_wave: bool,
    last_active_format_no: Option<u16>,
}

impl RdpsndEngine {
    pub fn new(transport_name: &'static str, player: Arc<AudioPlayer>) -> Self {
        Self {
            transport_name,
            player,
            negotiated_formats: Vec::new(),
            pending_wave: None,
            logged_first_wave: false,
            last_active_format_no: None,
        }
    }

    fn short_transport_label(&self) -> &'static str {
        if self.transport_name.starts_with("DVC:") {
            "DVC"
        } else {
            "SVC"
        }
    }

    fn update_active_codec_telemetry(&mut self, format_no: u16, fmt: &PcmAudioFormat) {
        if self.last_active_format_no == Some(format_no) {
            return;
        }
        self.last_active_format_no = Some(format_no);
        let short_transport = self.short_transport_label();
        let khz = fmt.n_samples_per_sec / 1000;
        let codec = fmt.codec_label();
        self.player
            .set_telemetry_status(format!("Active · {short_transport} {codec} {khz} kHz"));
    }

    fn format_at(&self, format_no: u16) -> Option<&PcmAudioFormat> {
        self.negotiated_formats
            .get(usize::from(format_no))
            .or_else(|| self.negotiated_formats.first())
    }

    pub fn close(&mut self) {
        self.pending_wave = None;
        self.player.close();
    }

    pub fn process_bytes(&mut self, payload: &[u8]) -> Vec<Vec<u8>> {
        // Legacy MS-RDPEA (< v8) sends SNDC_WAVE (16-byte WaveInfo containing first 4 sample bytes)
        // followed immediately by a continuation packet whose first 4 bytes are zero padding.
        if let Some(info) = self.pending_wave.take() {
            let mut pcm = Vec::with_capacity(payload.len());
            pcm.extend_from_slice(&info.first_four);
            if payload.len() > 4 {
                pcm.extend_from_slice(&payload[4..]);
            }
            if !self.logged_first_wave {
                self.logged_first_wave = true;
                self.player.log_milestone(&format!(
                    "[{}] first legacy Wave chunk received ({} bytes, fmt #{})",
                    self.transport_name,
                    pcm.len(),
                    info.format_no
                ));
            }
            if let Some(fmt) = self.format_at(info.format_no).cloned() {
                self.update_active_codec_telemetry(info.format_no, &fmt);
                self.player.play(fmt, pcm);
            }
            return vec![encode_wave_confirm(info.timestamp, info.block_no)];
        }

        if payload.len() < 4 {
            return Vec::new();
        }
        let msg_type = payload[0];
        let body_size = u16::from_le_bytes([payload[2], payload[3]]);

        match msg_type {
            SNDC_FORMATS => self.handle_formats(payload),
            SNDC_TRAINING => self.handle_training(payload),
            SNDC_WAVE2 => self.handle_wave2(payload),
            SNDC_WAVE => self.handle_wave(payload, body_size),
            SNDC_SETVOLUME => {
                if payload.len() >= 8 {
                    let left = u16::from_le_bytes([payload[4], payload[5]]);
                    let right = u16::from_le_bytes([payload[6], payload[7]]);
                    self.player.set_volume(left, right);
                }
                Vec::new()
            }
            SNDC_CLOSE => {
                self.player
                    .log_milestone(&format!("[{}] SNDC_CLOSE received", self.transport_name));
                self.close();
                Vec::new()
            }
            SNDC_SETPITCH | SNDC_CRYPTKEY | SNDC_WAVEENCRYPT => Vec::new(),
            other => {
                debug!(
                    transport = self.transport_name,
                    msg_type = other,
                    body_size,
                    "Ignoring unsupported optional RDPSND PDU"
                );
                Vec::new()
            }
        }
    }

    fn handle_formats(&mut self, payload: &[u8]) -> Vec<Vec<u8>> {
        // 4-byte SNDPROLOG + 20-byte SERVER_AUDIO_VERSION_AND_FORMATS fixed header = 24 bytes
        if payload.len() < 24 {
            return Vec::new();
        }

        let n_formats = u16::from_le_bytes([payload[18], payload[19]]);
        let server_version = u16::from_le_bytes([payload[21], payload[22]]);

        let mut parsed = Vec::with_capacity(usize::from(n_formats));
        let mut off = 24usize;
        for _ in 0..n_formats {
            if off + 18 > payload.len() {
                break;
            }
            let format_tag = u16::from_le_bytes([payload[off], payload[off + 1]]);
            let n_channels = u16::from_le_bytes([payload[off + 2], payload[off + 3]]);
            let n_samples_per_sec = u32::from_le_bytes([
                payload[off + 4],
                payload[off + 5],
                payload[off + 6],
                payload[off + 7],
            ]);
            let n_avg_bytes_per_sec = u32::from_le_bytes([
                payload[off + 8],
                payload[off + 9],
                payload[off + 10],
                payload[off + 11],
            ]);
            let n_block_align = u16::from_le_bytes([payload[off + 12], payload[off + 13]]);
            let bits_per_sample = u16::from_le_bytes([payload[off + 14], payload[off + 15]]);
            let cb_size = usize::from(u16::from_le_bytes([payload[off + 16], payload[off + 17]]));
            off += 18;
            if off + cb_size > payload.len() {
                break;
            }
            let extra_data = payload[off..off + cb_size].to_vec();
            off += cb_size;
            parsed.push(PcmAudioFormat {
                format_tag,
                n_channels,
                n_samples_per_sec,
                n_avg_bytes_per_sec,
                n_block_align,
                bits_per_sample,
                extra_data,
            });
        }

        self.negotiated_formats = select_supported_pcm_formats(&parsed);
        self.last_active_format_no = None;
        let client_version = server_version.clamp(2, 8);

        let offered_summary: Vec<String> = parsed
            .iter()
            .take(24)
            .map(|af| {
                format!(
                    "0x{:04X}/{}Hz/{}ch/{}b",
                    af.format_tag, af.n_samples_per_sec, af.n_channels, af.bits_per_sample
                )
            })
            .collect();
        self.player.log_milestone(&format!(
            "[{}] offered tags ({}): [{}]",
            self.transport_name,
            parsed.len(),
            offered_summary.join(", ")
        ));

        if let Some(primary) = self.negotiated_formats.first() {
            let short_transport = self.short_transport_label();
            let khz = primary.n_samples_per_sec / 1000;
            let codec = primary.codec_label();
            self.player.set_telemetry_status(format!(
                "Active · {short_transport} {codec} {khz} kHz"
            ));
            info!(
                transport = self.transport_name,
                server_version,
                client_version,
                offered = parsed.len(),
                selected = self.negotiated_formats.len(),
                primary_codec = codec,
                rate = primary.n_samples_per_sec,
                channels = primary.n_channels,
                bits = primary.bits_per_sample,
                "Negotiated dynamic RDPSND audio formats"
            );
            self.player.log_milestone(&format!(
                "[{}] formats OK: server_v={server_version} client_v={client_version} offered={} selected={} primary={codec} {}Hz/{}ch/{}bit",
                self.transport_name,
                parsed.len(),
                self.negotiated_formats.len(),
                primary.n_samples_per_sec,
                primary.n_channels,
                primary.bits_per_sample
            ));
        } else {
            self.player
                .set_telemetry_status("No compatible audio format");
            warn!(
                transport = self.transport_name,
                server_formats = parsed.len(),
                "Server offered no supported audio formats"
            );
            self.player.log_milestone(&format!(
                "[{}] formats WARNING: offered={} selected=0",
                self.transport_name,
                parsed.len()
            ));
        }

        let formats_pdu = encode_client_formats(client_version, &self.negotiated_formats);
        let mut out = vec![formats_pdu];
        if server_version >= 6 {
            out.push(encode_quality_mode(DYNAMIC_QUALITY_MODE));
        }
        out
    }

    fn handle_training(&self, payload: &[u8]) -> Vec<Vec<u8>> {
        if payload.len() < 8 {
            return Vec::new();
        }
        let timestamp = u16::from_le_bytes([payload[4], payload[5]]);
        let pack_size = u16::from_le_bytes([payload[6], payload[7]]);
        self.player.log_milestone(&format!(
            "[{}] SNDC_TRAINING ts={timestamp} raw_wPackSize={pack_size}",
            self.transport_name
        ));
        vec![encode_training_confirm(timestamp, pack_size)]
    }

    fn handle_wave2(&mut self, payload: &[u8]) -> Vec<Vec<u8>> {
        // 4-byte SNDPROLOG + 12-byte SNDWAVE2 header = 16 bytes
        if payload.len() < 16 {
            return Vec::new();
        }
        let timestamp = u16::from_le_bytes([payload[4], payload[5]]);
        let format_no = u16::from_le_bytes([payload[6], payload[7]]);
        let block_no = payload[8];
        let pcm = &payload[16..];

        if !self.logged_first_wave {
            self.logged_first_wave = true;
            self.player.log_milestone(&format!(
                "[{}] first SNDC_WAVE2 received ({} bytes, fmt #{format_no})",
                self.transport_name,
                pcm.len()
            ));
        }
        if let Some(fmt) = self.format_at(format_no).cloned() {
            self.update_active_codec_telemetry(format_no, &fmt);
            self.player.play(fmt, pcm.to_vec());
        }
        vec![encode_wave_confirm(timestamp, block_no)]
    }

    fn handle_wave(&mut self, payload: &[u8], _body_size: u16) -> Vec<Vec<u8>> {
        // 4-byte SNDPROLOG + 12-byte WaveInfo = 16 bytes
        if payload.len() < 16 {
            return Vec::new();
        }
        let timestamp = u16::from_le_bytes([payload[4], payload[5]]);
        let format_no = u16::from_le_bytes([payload[6], payload[7]]);
        let block_no = payload[8];
        let first_four = [payload[12], payload[13], payload[14], payload[15]];

        if payload.len() == 16 {
            // Standard split two-packet SNDC_WAVE: wait for continuation packet next
            self.pending_wave = Some(PendingWaveInfo {
                timestamp,
                format_no,
                block_no,
                first_four,
            });
            return Vec::new();
        }

        // Combined single-buffer fallback if continuation bytes arrived inline
        let mut pcm = Vec::with_capacity(payload.len().saturating_sub(16));
        pcm.extend_from_slice(&first_four);
        if payload.len() > 20 {
            pcm.extend_from_slice(&payload[20..]);
        }
        if !self.logged_first_wave {
            self.logged_first_wave = true;
            self.player.log_milestone(&format!(
                "[{}] first inline SNDC_WAVE received ({} bytes, fmt #{format_no})",
                self.transport_name,
                pcm.len()
            ));
        }
        if let Some(fmt) = self.format_at(format_no).cloned() {
            self.update_active_codec_telemetry(format_no, &fmt);
            self.player.play(fmt, pcm);
        }
        vec![encode_wave_confirm(timestamp, block_no)]
    }
}

fn wrap_sndprolog(msg_type: u8, body: &[u8]) -> Vec<u8> {
    let body_size = u16::try_from(body.len()).unwrap_or(u16::MAX);
    let mut out = Vec::with_capacity(4 + body.len());
    out.push(msg_type);
    out.push(0); // bPad
    out.extend_from_slice(&body_size.to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn encode_client_formats(version: u16, formats: &[PcmAudioFormat]) -> Vec<u8> {
    let mut body = Vec::with_capacity(20 + formats.len() * 18);
    body.extend_from_slice(&(TSSNDCAPS_ALIVE | TSSNDCAPS_VOLUME).to_le_bytes()); // dwFlags
    body.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes()); // dwVolume (left=0xFFFF, right=0xFFFF)
    body.extend_from_slice(&0x0001_0000_u32.to_le_bytes()); // dwPitch
    body.extend_from_slice(&0_u16.to_le_bytes()); // wDGramPort (TCP only)
    let count = u16::try_from(formats.len()).unwrap_or(0);
    body.extend_from_slice(&count.to_le_bytes()); // wNumberOfFormats
    body.push(0); // cLastBlockConfirmed
    body.extend_from_slice(&version.to_le_bytes()); // wVersion
    body.push(0); // bPad
    for fmt in formats.iter().take(usize::from(count)) {
        fmt.encode_wire(&mut body);
    }
    wrap_sndprolog(SNDC_FORMATS, &body)
}

fn encode_quality_mode(mode: u16) -> Vec<u8> {
    let mut body = [0u8; 4];
    body[0..2].copy_from_slice(&mode.to_le_bytes());
    wrap_sndprolog(SNDC_QUALITYMODE, &body)
}

fn encode_training_confirm(timestamp: u16, pack_size: u16) -> Vec<u8> {
    let mut body = [0u8; 4];
    body[0..2].copy_from_slice(&timestamp.to_le_bytes());
    body[2..4].copy_from_slice(&pack_size.to_le_bytes());
    wrap_sndprolog(SNDC_TRAINING, &body)
}

fn encode_wave_confirm(timestamp: u16, block_no: u8) -> Vec<u8> {
    let mut body = [0u8; 4];
    body[0..2].copy_from_slice(&timestamp.to_le_bytes());
    body[2] = block_no;
    wrap_sndprolog(SNDC_WAVECONFIRM, &body)
}

/// Static Virtual Channel (`rdpsnd`) RDPSND handler for Windows remote audio playback.
#[derive(Debug)]
pub struct WinAudioRdpsndChannel {
    engine: RdpsndEngine,
}

impl WinAudioRdpsndChannel {
    pub const NAME: ChannelName = ChannelName::from_static(b"rdpsnd\0\0");

    pub fn with_player(player: Arc<AudioPlayer>) -> Self {
        Self {
            engine: RdpsndEngine::new("SVC:rdpsnd", player),
        }
    }

    #[cfg(test)]
    pub fn new_for_test() -> Self {
        Self::with_player(Arc::new(AudioPlayer::silent_for_test()))
    }
}

impl AsAny for WinAudioRdpsndChannel {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl SvcProcessor for WinAudioRdpsndChannel {
    fn channel_name(&self) -> ChannelName {
        Self::NAME
    }

    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::Never
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let replies = self
            .engine
            .process_bytes(payload)
            .into_iter()
            .map(|b| SvcMessage::from(RawRdpsndPdu(b)))
            .collect();
        Ok(replies)
    }
}

impl SvcClientProcessor for WinAudioRdpsndChannel {}

impl Drop for WinAudioRdpsndChannel {
    fn drop(&mut self) {
        self.engine.close();
    }
}

/// Dynamic Virtual Channel (`AUDIO_PLAYBACK_DVC`) RDPSND handler preferred by modern
/// Windows 10/11 and Server 2016+ hosts over `DRDYNVC`.
#[derive(Debug)]
pub struct WinAudioPlaybackDvc {
    engine: RdpsndEngine,
}

impl WinAudioPlaybackDvc {
    pub const CHANNEL_NAME: &'static str = "AUDIO_PLAYBACK_DVC";

    pub fn with_player(player: Arc<AudioPlayer>) -> Self {
        Self {
            engine: RdpsndEngine::new("DVC:AUDIO_PLAYBACK", player),
        }
    }
}

impl AsAny for WinAudioPlaybackDvc {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl DvcProcessor for WinAudioPlaybackDvc {
    fn channel_name(&self) -> &str {
        Self::CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        info!(channel_id, "AUDIO_PLAYBACK_DVC dynamic channel opened");
        self.engine.player.log_milestone(&format!(
            "[DVC:AUDIO_PLAYBACK] opened channel_id={channel_id}"
        ));
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let replies = self
            .engine
            .process_bytes(payload)
            .into_iter()
            .map(|b| Box::new(RawRdpsndPdu(b)) as DvcMessage)
            .collect();
        Ok(replies)
    }

    fn close(&mut self, _channel_id: u32) {
        self.engine.close();
    }
}

impl DvcClientProcessor for WinAudioPlaybackDvc {}

impl Drop for WinAudioPlaybackDvc {
    fn drop(&mut self) {
        self.engine.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm_fmt(rate: u32, ch: u16, bits: u16) -> PcmAudioFormat {
        let block_align = ch * (bits / 8);
        PcmAudioFormat {
            format_tag: WAVE_FORMAT_PCM_TAG,
            n_channels: ch,
            n_samples_per_sec: rate,
            n_avg_bytes_per_sec: rate * u32::from(block_align),
            n_block_align: block_align,
            bits_per_sample: bits,
            extra_data: Vec::new(),
        }
    }

    fn build_server_formats_pdu(version: u16, formats: &[PcmAudioFormat]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&0_u32.to_le_bytes()); // dwFlags
        body.extend_from_slice(&0_u32.to_le_bytes()); // dwVolume
        body.extend_from_slice(&0_u32.to_le_bytes()); // dwPitch
        body.extend_from_slice(&0_u16.to_le_bytes()); // wDGramPort
        body.extend_from_slice(&(formats.len() as u16).to_le_bytes()); // wNumberOfFormats
        body.push(0); // cLastBlockConfirmed
        body.extend_from_slice(&version.to_le_bytes()); // wVersion
        body.push(0); // bPad
        for fmt in formats {
            fmt.encode_wire(&mut body);
        }
        wrap_sndprolog(SNDC_FORMATS, &body)
    }

    #[test]
    fn selects_and_prioritizes_adpcm_and_pcm_formats_deterministically() {
        let unsupported_mp3 = PcmAudioFormat {
            format_tag: 0x0055,
            n_channels: 2,
            n_samples_per_sec: 44_100,
            n_avg_bytes_per_sec: 16_000,
            n_block_align: 1,
            bits_per_sample: 0,
            extra_data: Vec::new(),
        };
        let ima_adpcm = PcmAudioFormat {
            format_tag: WAVE_FORMAT_DVI_ADPCM_TAG,
            n_channels: 2,
            n_samples_per_sec: 44_100,
            n_avg_bytes_per_sec: 44_100,
            n_block_align: 512,
            bits_per_sample: 4,
            extra_data: Vec::new(),
        };
        let ms_adpcm = PcmAudioFormat {
            format_tag: WAVE_FORMAT_ADPCM_TAG,
            n_channels: 2,
            n_samples_per_sec: 44_100,
            n_avg_bytes_per_sec: 44_100,
            n_block_align: 512,
            bits_per_sample: 4,
            extra_data: Vec::new(),
        };
        let mut extensible_extra = vec![0u8; 22];
        extensible_extra[6..22].copy_from_slice(&KSDATAFORMAT_SUBTYPE_PCM);
        let extensible_48k = PcmAudioFormat {
            format_tag: WAVE_FORMAT_EXTENSIBLE_TAG,
            n_channels: 2,
            n_samples_per_sec: 48_000,
            n_avg_bytes_per_sec: 192_000,
            n_block_align: 4,
            bits_per_sample: 16,
            extra_data: extensible_extra,
        };
        let mono_22k = pcm_fmt(22_050, 1, 16);
        let stereo_44k = pcm_fmt(44_100, 2, 16);
        let stereo_48k = pcm_fmt(48_000, 2, 16);

        let selected = select_supported_pcm_formats(&[
            unsupported_mp3,
            ms_adpcm.clone(),
            ima_adpcm.clone(),
            extensible_48k.clone(),
            mono_22k.clone(),
            stereo_44k.clone(),
            stereo_48k.clone(),
            stereo_48k.clone(),
        ]);

        assert_eq!(selected.len(), 6);
        assert_eq!(selected[0], ima_adpcm);
        assert_eq!(selected[1], ms_adpcm);
        assert_eq!(selected[2], stereo_48k);
        assert_eq!(selected[3], stereo_44k);
        assert_eq!(selected[4], mono_22k);
        assert_eq!(selected[5], extensible_48k);
    }

    #[test]
    fn rdpsnd_engine_echoes_exact_training_pack_size_and_handles_v9_and_wave2() {
        let mut engine = RdpsndEngine::new("test", Arc::new(AudioPlayer::silent_for_test()));

        // Server advertises wVersion = 9 (which ironrdp-rdpsnd used to reject)
        let server_af = build_server_formats_pdu(9, &[pcm_fmt(44_100, 2, 16), pcm_fmt(48_000, 2, 16)]);
        let replies = engine.process_bytes(&server_af);
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0][0], SNDC_FORMATS);
        // Client wVersion clamped to 8 and ALIVE|VOLUME flags set
        assert_eq!(u16::from_le_bytes([replies[0][21], replies[0][22]]), 8);
        assert_eq!(
            u32::from_le_bytes([replies[0][4], replies[0][5], replies[0][6], replies[0][7]]),
            TSSNDCAPS_ALIVE | TSSNDCAPS_VOLUME
        );
        // Second reply is DYNAMIC_QUALITY_MODE (0x0000) SNDQUALITYMODE
        assert_eq!(replies[1], vec![SNDC_QUALITYMODE, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00]);

        // Server sends SNDC_TRAINING with raw wPackSize = 1024 and 1016 dummy bytes
        let mut train_body = Vec::with_capacity(1020);
        train_body.extend_from_slice(&0x1234_u16.to_le_bytes());
        train_body.extend_from_slice(&1024_u16.to_le_bytes());
        train_body.resize(1020, 0xAB);
        let train_pdu = wrap_sndprolog(SNDC_TRAINING, &train_body);
        let train_reply = engine.process_bytes(&train_pdu);
        assert_eq!(train_reply.len(), 1);
        assert_eq!(train_reply[0][0], SNDC_TRAINING);
        assert_eq!(u16::from_le_bytes([train_reply[0][4], train_reply[0][5]]), 0x1234);
        assert_eq!(u16::from_le_bytes([train_reply[0][6], train_reply[0][7]]), 1024);

        // Server sends SNDC_WAVE2
        let mut wave2_body = Vec::with_capacity(76);
        wave2_body.extend_from_slice(&0x0456_u16.to_le_bytes()); // wTimeStamp
        wave2_body.extend_from_slice(&0_u16.to_le_bytes()); // wFormatNo
        wave2_body.push(7); // cBlockNo
        wave2_body.extend_from_slice(&[0u8; 3]); // bPad
        wave2_body.extend_from_slice(&999_u32.to_le_bytes()); // dwAudioTimestamp
        wave2_body.resize(76, 0x00);
        let wave_reply = engine.process_bytes(&wrap_sndprolog(SNDC_WAVE2, &wave2_body));
        assert_eq!(wave_reply.len(), 1);
        assert_eq!(wave_reply[0][0], SNDC_WAVECONFIRM);
        assert_eq!(u16::from_le_bytes([wave_reply[0][4], wave_reply[0][5]]), 0x0456);
        assert_eq!(wave_reply[0][6], 7);
    }

    #[test]
    fn rdpsnd_engine_handles_two_packet_legacy_sndc_wave() {
        let mut chan = WinAudioRdpsndChannel::new_for_test();
        let af = build_server_formats_pdu(6, &[pcm_fmt(48_000, 2, 16)]);
        assert_eq!(chan.process(&af).expect("formats").len(), 2);

        // Packet 1: 16-byte SNDC_WAVE (WaveInfo with first 4 audio bytes [1,2,3,4])
        let mut wave_info = [0u8; 16];
        wave_info[0] = SNDC_WAVE;
        wave_info[2..4].copy_from_slice(&12_u16.to_le_bytes());
        wave_info[4..6].copy_from_slice(&0x0077_u16.to_le_bytes()); // timestamp
        wave_info[6..8].copy_from_slice(&0_u16.to_le_bytes()); // format_no
        wave_info[8] = 19; // block_no
        wave_info[12..16].copy_from_slice(&[1, 2, 3, 4]);
        assert!(chan.process(&wave_info).expect("wave info").is_empty());

        // Packet 2: raw continuation chunk (4 zero padding bytes + remaining samples)
        let cont = [0u8, 0, 0, 0, 5, 6, 7, 8];
        let reply = chan.process(&cont).expect("wave continuation");
        assert_eq!(reply.len(), 1);
    }

    #[test]
    fn converts_ieee_float_samples_to_i16_pcm_and_prioritizes_plain_pcm() {
        let mut float_bytes = Vec::new();
        float_bytes.extend_from_slice(&0.0_f32.to_le_bytes());
        float_bytes.extend_from_slice(&1.0_f32.to_le_bytes());
        float_bytes.extend_from_slice(&(-1.0_f32).to_le_bytes());
        float_bytes.extend_from_slice(&f32::NAN.to_le_bytes());
        let pcm16 = convert_ieee_f32_to_i16_pcm(&float_bytes);
        assert_eq!(pcm16.len(), 8);
        assert_eq!(i16::from_le_bytes([pcm16[0], pcm16[1]]), 0);
        assert_eq!(i16::from_le_bytes([pcm16[2], pcm16[3]]), 32_767);
        assert_eq!(i16::from_le_bytes([pcm16[4], pcm16[5]]), -32_767);
        assert_eq!(i16::from_le_bytes([pcm16[6], pcm16[7]]), 0);

        let ieee_48k = PcmAudioFormat {
            format_tag: WAVE_FORMAT_IEEE_FLOAT_TAG,
            n_channels: 2,
            n_samples_per_sec: 48_000,
            n_avg_bytes_per_sec: 384_000,
            n_block_align: 8,
            bits_per_sample: 32,
            extra_data: Vec::new(),
        };
        let pcm_48k = pcm_fmt(48_000, 2, 16);
        let selected = select_supported_pcm_formats(&[ieee_48k.clone(), pcm_48k.clone()]);
        assert_eq!(selected, vec![pcm_48k, ieee_48k]);
    }

    #[test]
    fn decodes_ima_adpcm_mono_and_stereo_blocks() {
        // Mono block: 4-byte header (pred=100, idx=0, pad=0) + 1 byte (2 nibbles: 0x10 -> low=0, high=1)
        let mut mono_blk = Vec::new();
        mono_blk.extend_from_slice(&100_i16.to_le_bytes());
        mono_blk.push(0); // step index 0 (step = 7)
        mono_blk.push(0);
        mono_blk.push(0x10); // low=0 (+step>>3 = 0), high=1 (+step>>3 + step>>2 = 0 + 1 = 1)
        let decoded_mono = decode_ima_adpcm_to_i16_pcm(&mono_blk, 1, 5);
        assert_eq!(decoded_mono.len(), 6);
        assert_eq!(i16::from_le_bytes([decoded_mono[0], decoded_mono[1]]), 100);
        assert_eq!(i16::from_le_bytes([decoded_mono[2], decoded_mono[3]]), 100);
        assert_eq!(i16::from_le_bytes([decoded_mono[4], decoded_mono[5]]), 101);

        // Stereo block: 8-byte header + 8 bytes (4 L + 4 R = 18 stereo sample pairs total)
        let mut stereo_blk = Vec::new();
        stereo_blk.extend_from_slice(&500_i16.to_le_bytes()); // L initial
        stereo_blk.extend_from_slice(&[0, 0]);
        stereo_blk.extend_from_slice(&(-500_i16).to_le_bytes()); // R initial
        stereo_blk.extend_from_slice(&[0, 0]);
        stereo_blk.extend_from_slice(&[0u8; 4]); // 8 zero nibbles L
        stereo_blk.extend_from_slice(&[0x88u8; 4]); // 8 negative-zero nibbles R
        let decoded_stereo = decode_ima_adpcm_to_i16_pcm(&stereo_blk, 2, 16);
        assert_eq!(decoded_stereo.len(), 9 * 4);
        assert_eq!(i16::from_le_bytes([decoded_stereo[0], decoded_stereo[1]]), 500);
        assert_eq!(i16::from_le_bytes([decoded_stereo[2], decoded_stereo[3]]), -500);
    }

    #[test]
    fn decodes_ms_adpcm_mono_and_stereo_blocks() {
        // Mono block: header 7 bytes (pred=0 => coeff (256, 0), delta=16, samp1=200, samp2=100) + 1 byte (2 nibbles: +1, -1 = 0x1F)
        let mut mono_blk = Vec::new();
        mono_blk.push(0); // pred_idx = 0
        mono_blk.extend_from_slice(&16_i16.to_le_bytes()); // delta
        mono_blk.extend_from_slice(&200_i16.to_le_bytes()); // samp1
        mono_blk.extend_from_slice(&100_i16.to_le_bytes()); // samp2
        mono_blk.push(0x1F); // hi=+1 (+16), lo=-1 (-16)
        let decoded_mono = decode_ms_adpcm_to_i16_pcm(&mono_blk, 1, 8, &[]);
        assert_eq!(decoded_mono.len(), 8);
        assert_eq!(i16::from_le_bytes([decoded_mono[0], decoded_mono[1]]), 100); // samp2
        assert_eq!(i16::from_le_bytes([decoded_mono[2], decoded_mono[3]]), 200); // samp1
        assert_eq!(i16::from_le_bytes([decoded_mono[4], decoded_mono[5]]), 216); // 200 + 1*16

        // Stereo block: header 14 bytes + 1 byte (hi=0 L, lo=0 R) -> 3 stereo pairs (12 bytes)
        let mut stereo_blk = Vec::new();
        stereo_blk.extend_from_slice(&[0, 0]); // bPredictor[2]
        stereo_blk.extend_from_slice(&16_i16.to_le_bytes()); // delta L
        stereo_blk.extend_from_slice(&16_i16.to_le_bytes()); // delta R
        stereo_blk.extend_from_slice(&300_i16.to_le_bytes()); // samp1 L
        stereo_blk.extend_from_slice(&400_i16.to_le_bytes()); // samp1 R
        stereo_blk.extend_from_slice(&100_i16.to_le_bytes()); // samp2 L
        stereo_blk.extend_from_slice(&200_i16.to_le_bytes()); // samp2 R
        stereo_blk.push(0x00);
        let decoded_stereo = decode_ms_adpcm_to_i16_pcm(&stereo_blk, 2, 15, &[]);
        assert_eq!(decoded_stereo.len(), 12);
        assert_eq!(i16::from_le_bytes([decoded_stereo[0], decoded_stereo[1]]), 100);
        assert_eq!(i16::from_le_bytes([decoded_stereo[2], decoded_stereo[3]]), 200);
        assert_eq!(i16::from_le_bytes([decoded_stereo[4], decoded_stereo[5]]), 300);
        assert_eq!(i16::from_le_bytes([decoded_stereo[6], decoded_stereo[7]]), 400);
    }
}
