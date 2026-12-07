use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::Duration;

use ironrdp::core::{impl_as_any, Decode as _, ReadCursor};
use ironrdp::pdu::gcc::ChannelName;
use ironrdp::pdu::{decode_err, PduResult};
use ironrdp::rdpsnd::pdu::{
    AudioFormat, AudioFormatFlags, ClientAudioFormatPdu, ClientAudioOutputPdu, QualityMode,
    QualityModePdu, ServerAudioOutputPdu, TrainingConfirmPdu, Version, WaveConfirmPdu, WaveFormat,
};
use ironrdp::svc::{CompressionCondition, SvcClientProcessor, SvcMessage, SvcProcessor};
use tracing::{debug, info, warn};

/// Filters server-advertised `AudioFormat` entries down to clean uncompressed PCM
/// formats natively playable by Win32 `waveOut`, sorted deterministically with
/// CD/DVD-quality 16-bit stereo (`48 kHz` / `44.1 kHz`) first so format indices
/// stay stable across renegotiation.
pub fn select_supported_pcm_formats(server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
    let mut pcm: Vec<AudioFormat> = Vec::new();
    for af in server_formats {
        if af.format != WaveFormat::PCM {
            continue;
        }
        if !(1..=2).contains(&af.n_channels) {
            continue;
        }
        if !matches!(af.bits_per_sample, 8 | 16 | 24 | 32) {
            continue;
        }
        if !(8_000..=192_000).contains(&af.n_samples_per_sec) {
            continue;
        }
        if af.n_block_align == 0 || af.n_avg_bytes_per_sec == 0 {
            continue;
        }
        if !pcm.contains(af) {
            pcm.push(af.clone());
        }
    }

    pcm.sort_by(|a, b| {
        pcm_preference_score(b)
            .cmp(&pcm_preference_score(a))
            .then_with(|| b.n_samples_per_sec.cmp(&a.n_samples_per_sec))
            .then_with(|| b.n_channels.cmp(&a.n_channels))
    });
    pcm
}

fn pcm_preference_score(af: &AudioFormat) -> u32 {
    let bit_score = match af.bits_per_sample {
        16 => 400,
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
    bit_score + ch_score + rate_score
}

#[derive(Debug)]
enum AudioCommand {
    Play { format: AudioFormat, pcm: Vec<u8> },
    SetVolume { left: u16, right: u16 },
    Close,
}

/// Non-blocking audio player handle sending PCM frames to a dedicated OS playback thread.
#[derive(Debug)]
pub struct AudioPlayer {
    tx: Option<mpsc::Sender<AudioCommand>>,
}

impl AudioPlayer {
    pub fn spawn_native() -> Self {
        #[cfg(windows)]
        {
            let (tx, rx) = mpsc::channel();
            match std::thread::Builder::new()
                .name("rdpsnd-audio".to_owned())
                .spawn(move || windows_audio::run_audio_worker(rx))
            {
                Ok(_) => Self { tx: Some(tx) },
                Err(err) => {
                    warn!(error = %err, "Failed to spawn RDPSND audio playback thread");
                    Self { tx: None }
                }
            }
        }
        #[cfg(not(windows))]
        {
            Self { tx: None }
        }
    }

    #[cfg(test)]
    pub fn silent_for_test() -> Self {
        Self { tx: None }
    }

    pub fn play(&self, format: AudioFormat, pcm: Vec<u8>) {
        if pcm.is_empty() {
            return;
        }
        if let Some(ref tx) = self.tx {
            let _ = tx.send(AudioCommand::Play { format, pcm });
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
        format: AudioFormat,
        in_flight: VecDeque<InFlightBuffer>,
        queued_bytes: usize,
    }

    impl ActiveDevice {
        fn open(format: &AudioFormat, volume: (u16, u16)) -> Option<Self> {
            let wfx = WAVEFORMATEX {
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
            let rc = unsafe {
                waveOutOpen(
                    &mut hwo,
                    WAVE_MAPPER,
                    &wfx,
                    0,
                    0,
                    CALLBACK_NULL,
                )
            };
            if rc != 0 || hwo.is_null() {
                warn!(
                    rc,
                    rate = format.n_samples_per_sec,
                    channels = format.n_channels,
                    bits = format.bits_per_sample,
                    "waveOutOpen failed for RDPSND format"
                );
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

            Some(Self {
                hwo,
                format: format.clone(),
                in_flight: VecDeque::with_capacity(16),
                queued_bytes: 0,
            })
        }

        fn matches_format(&self, fmt: &AudioFormat) -> bool {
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

/// Pure-Rust `RDPSND` Static Virtual Channel processor with native Win32 PCM playback.
///
/// Replaces `ironrdp_rdpsnd::client::Rdpsnd`'s `HashSet`-randomized format negotiation
/// with deterministic PCM format selection, handles both `Wave2` (>= v8) and legacy two-part
/// `WaveInfo` + data streams, and dispatches decoded PCM samples to a non-blocking Win32
/// `waveOut` worker thread.
#[derive(Debug)]
pub struct WinAudioRdpsndChannel {
    player: AudioPlayer,
    negotiated_formats: Vec<AudioFormat>,
    server_version: Option<Version>,
    pending_wave_info: Option<PendingWaveInfo>,
}

impl WinAudioRdpsndChannel {
    pub const NAME: ChannelName = ChannelName::from_static(b"rdpsnd\0\0");

    pub fn new() -> Self {
        Self {
            player: AudioPlayer::spawn_native(),
            negotiated_formats: Vec::new(),
            server_version: None,
            pending_wave_info: None,
        }
    }

    #[cfg(test)]
    pub fn new_for_test() -> Self {
        Self {
            player: AudioPlayer::silent_for_test(),
            negotiated_formats: Vec::new(),
            server_version: None,
            pending_wave_info: None,
        }
    }

    fn format_at(&self, format_no: u16) -> Option<&AudioFormat> {
        self.negotiated_formats
            .get(usize::from(format_no))
            .or_else(|| self.negotiated_formats.first())
    }
}

impl Default for WinAudioRdpsndChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl_as_any!(WinAudioRdpsndChannel);

impl SvcProcessor for WinAudioRdpsndChannel {
    fn channel_name(&self) -> ChannelName {
        Self::NAME
    }

    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::Never
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        // Legacy RDP (< v8) sends SNDC_WAVE (containing the first 4 audio bytes) immediately
        // followed by a raw SNDC_WAVE_DATA packet whose first 4 bytes are zero padding.
        if let Some(info) = self.pending_wave_info.take() {
            let mut pcm = Vec::with_capacity(payload.len());
            pcm.extend_from_slice(&info.first_four);
            if payload.len() > 4 {
                pcm.extend_from_slice(&payload[4..]);
            }
            if let Some(fmt) = self.format_at(info.format_no).cloned() {
                self.player.play(fmt, pcm);
            }
            let confirm = ClientAudioOutputPdu::WaveConfirm(WaveConfirmPdu {
                timestamp: info.timestamp,
                block_no: info.block_no,
            });
            return Ok(vec![SvcMessage::from(confirm)]);
        }

        let pdu =
            ServerAudioOutputPdu::decode(&mut ReadCursor::new(payload)).map_err(|e| decode_err!(e))?;
        debug!(?pdu, "RDPSND server PDU received");

        match pdu {
            ServerAudioOutputPdu::AudioFormat(af) => {
                self.negotiated_formats = select_supported_pcm_formats(&af.formats);
                self.server_version = Some(af.version);

                if let Some(primary) = self.negotiated_formats.first() {
                    info!(
                        formats = self.negotiated_formats.len(),
                        rate = primary.n_samples_per_sec,
                        channels = primary.n_channels,
                        bits = primary.bits_per_sample,
                        version = ?af.version,
                        "Negotiated RDPSND PCM audio formats"
                    );
                } else {
                    warn!(
                        server_formats = af.formats.len(),
                        "Server offered no supported uncompressed PCM audio formats"
                    );
                }

                let client_af = ClientAudioFormatPdu {
                    version: af.version,
                    flags: AudioFormatFlags::ALIVE | AudioFormatFlags::VOLUME,
                    formats: self.negotiated_formats.clone(),
                    volume_left: 0xFFFF,
                    volume_right: 0xFFFF,
                    pitch: 0x0001_0000,
                    dgram_port: 0,
                };
                let mut out = vec![SvcMessage::from(ClientAudioOutputPdu::AudioFormat(client_af))];
                if af.version >= Version::V6 {
                    out.push(SvcMessage::from(ClientAudioOutputPdu::QualityMode(
                        QualityModePdu {
                            quality_mode: QualityMode::High,
                        },
                    )));
                }
                Ok(out)
            }
            ServerAudioOutputPdu::Training(t) => {
                let pack_size = u16::try_from(t.data.len()).unwrap_or(u16::MAX);
                let confirm = ClientAudioOutputPdu::TrainingConfirm(TrainingConfirmPdu {
                    timestamp: t.timestamp,
                    pack_size,
                });
                Ok(vec![SvcMessage::from(confirm)])
            }
            ServerAudioOutputPdu::Wave2(w) => {
                if let Some(fmt) = self.format_at(w.format_no).cloned() {
                    self.player.play(fmt, w.data.into_owned());
                }
                let confirm = ClientAudioOutputPdu::WaveConfirm(WaveConfirmPdu {
                    timestamp: w.timestamp,
                    block_no: w.block_no,
                });
                Ok(vec![SvcMessage::from(confirm)])
            }
            ServerAudioOutputPdu::Wave(w) => {
                if w.data.len() == 4 {
                    self.pending_wave_info = Some(PendingWaveInfo {
                        timestamp: w.timestamp,
                        format_no: w.format_no,
                        block_no: w.block_no,
                        first_four: [w.data[0], w.data[1], w.data[2], w.data[3]],
                    });
                    Ok(vec![])
                } else {
                    if let Some(fmt) = self.format_at(w.format_no).cloned() {
                        self.player.play(fmt, w.data.into_owned());
                    }
                    let confirm = ClientAudioOutputPdu::WaveConfirm(WaveConfirmPdu {
                        timestamp: w.timestamp,
                        block_no: w.block_no,
                    });
                    Ok(vec![SvcMessage::from(confirm)])
                }
            }
            ServerAudioOutputPdu::Volume(v) => {
                self.player.set_volume(v.volume_left, v.volume_right);
                Ok(vec![])
            }
            ServerAudioOutputPdu::Close => {
                self.pending_wave_info = None;
                self.player.close();
                Ok(vec![])
            }
            ServerAudioOutputPdu::Pitch(_)
            | ServerAudioOutputPdu::CryptKey(_)
            | ServerAudioOutputPdu::WaveEncrypt(_) => Ok(vec![]),
        }
    }
}

impl Drop for WinAudioRdpsndChannel {
    fn drop(&mut self) {
        self.player.close();
    }
}

impl SvcClientProcessor for WinAudioRdpsndChannel {}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp::core::{Encode as _, WriteCursor};
    use ironrdp::rdpsnd::pdu::{ServerAudioFormatPdu, TrainingPdu, VolumePdu, Wave2Pdu};
    use std::borrow::Cow;

    fn pcm_fmt(rate: u32, ch: u16, bits: u16) -> AudioFormat {
        let block_align = ch * (bits / 8);
        AudioFormat {
            format: WaveFormat::PCM,
            n_channels: ch,
            n_samples_per_sec: rate,
            n_avg_bytes_per_sec: rate * u32::from(block_align),
            n_block_align: block_align,
            bits_per_sample: bits,
            data: None,
        }
    }

    fn encode_server_pdu(pdu: &ServerAudioOutputPdu<'_>) -> Vec<u8> {
        let mut buf = vec![0u8; pdu.size()];
        let mut cursor = WriteCursor::new(&mut buf);
        pdu.encode(&mut cursor).expect("encode server rdpsnd pdu");
        buf
    }

    #[test]
    fn selects_and_prioritizes_pcm_formats_deterministically() {
        let adpcm = AudioFormat {
            format: WaveFormat::ADPCM,
            n_channels: 2,
            n_samples_per_sec: 44_100,
            n_avg_bytes_per_sec: 44_100,
            n_block_align: 512,
            bits_per_sample: 4,
            data: None,
        };
        let mono_22k = pcm_fmt(22_050, 1, 16);
        let stereo_44k = pcm_fmt(44_100, 2, 16);
        let stereo_48k = pcm_fmt(48_000, 2, 16);

        let selected = select_supported_pcm_formats(&[
            adpcm,
            mono_22k.clone(),
            stereo_44k.clone(),
            stereo_48k.clone(),
            stereo_48k.clone(),
        ]);

        assert_eq!(selected.len(), 3);
        assert_eq!(selected[0], stereo_48k);
        assert_eq!(selected[1], stereo_44k);
        assert_eq!(selected[2], mono_22k);
    }

    #[test]
    fn rdpsnd_channel_negotiates_trains_and_confirms_wave2() {
        let mut chan = WinAudioRdpsndChannel::new_for_test();

        let server_af = ServerAudioOutputPdu::AudioFormat(ServerAudioFormatPdu {
            version: Version::V8,
            formats: vec![pcm_fmt(44_100, 2, 16), pcm_fmt(48_000, 2, 16)],
        });
        let reply = chan
            .process(&encode_server_pdu(&server_af))
            .expect("process server AudioFormat");
        assert_eq!(reply.len(), 2);

        let train = ServerAudioOutputPdu::Training(TrainingPdu {
            timestamp: 123,
            data: vec![0xAA; 16],
        });
        let train_reply = chan
            .process(&encode_server_pdu(&train))
            .expect("process training");
        assert_eq!(train_reply.len(), 1);

        let wave2 = ServerAudioOutputPdu::Wave2(Wave2Pdu {
            timestamp: 456,
            format_no: 0,
            block_no: 7,
            audio_timestamp: 999,
            data: Cow::Borrowed(&[0u8; 64]),
        });
        let wave_reply = chan
            .process(&encode_server_pdu(&wave2))
            .expect("process wave2");
        assert_eq!(wave_reply.len(), 1);

        let vol = ServerAudioOutputPdu::Volume(VolumePdu {
            volume_left: 0x8000,
            volume_right: 0x8000,
        });
        assert!(chan.process(&encode_server_pdu(&vol)).expect("volume").is_empty());
        assert!(chan
            .process(&encode_server_pdu(&ServerAudioOutputPdu::Close))
            .expect("close")
            .is_empty());
    }
}
