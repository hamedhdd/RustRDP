/// Decoded NV12 frame view returned by `MfH264Decoder::decode_annex_b`.
#[derive(Debug)]
pub struct Nv12FrameRef<'a> {
    pub data: &'a [u8],
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

/// Converts NV12 regions (BT.601 full-swing / RDP AVC420 YCbCr matrix) into a target RGBA32
/// surface buffer at offset `(dest_x, dest_y)`, clamping strictly to surface and decoded frame
/// boundaries.
///
/// Each region tuple `(left, top, right, bottom)` is specified relative to the decoded `dest_w x dest_h`
/// rect. If `regions` is empty, the full `dest_w x dest_h` rect is converted.
/// Returns the written bounding box `(x0, y0, x1, y1)` in surface pixel coordinates, or `None`
/// if nothing was written.
#[allow(clippy::too_many_arguments)]
pub fn blit_nv12_regions_to_rgba(
    nv12: &[u8],
    nv12_width: usize,
    nv12_height: usize,
    nv12_stride: usize,
    surface_rgba: &mut [u8],
    surface_w: usize,
    surface_h: usize,
    dest_x: usize,
    dest_y: usize,
    dest_w: usize,
    dest_h: usize,
    regions: &[(u16, u16, u16, u16)],
) -> Option<(usize, usize, usize, usize)> {
    if nv12_width == 0
        || nv12_height == 0
        || nv12_stride < nv12_width
        || surface_w == 0
        || surface_h == 0
        || dest_x >= surface_w
        || dest_y >= surface_h
    {
        return None;
    }

    let uv_base = nv12_stride.checked_mul(nv12_height)?;
    let uv_rows = nv12_height / 2;
    let needed_nv12 = uv_base.checked_add(nv12_stride.checked_mul(uv_rows)?)?;
    if nv12.len() < needed_nv12 || surface_rgba.len() < surface_w.saturating_mul(surface_h).saturating_mul(4) {
        return None;
    }

    let max_local_w = dest_w.min(nv12_width).min(surface_w.saturating_sub(dest_x));
    let max_local_h = dest_h.min(nv12_height).min(surface_h.saturating_sub(dest_y));
    if max_local_w == 0 || max_local_h == 0 {
        return None;
    }

    let full_fallback = [(0u16, 0u16, max_local_w as u16, max_local_h as u16)];
    let iter_regions: &[(u16, u16, u16, u16)] = if regions.is_empty() {
        &full_fallback
    } else {
        regions
    };

    let mut min_sx = usize::MAX;
    let mut min_sy = usize::MAX;
    let mut max_sx = 0usize;
    let mut max_sy = 0usize;

    for &(rl, rt, rr, rb) in iter_regions {
        let x0 = usize::from(rl).min(max_local_w);
        let y0 = usize::from(rt).min(max_local_h);
        let x1 = usize::from(rr).min(max_local_w);
        let y1 = usize::from(rb).min(max_local_h);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }

        min_sx = min_sx.min(dest_x + x0);
        min_sy = min_sy.min(dest_y + y0);
        max_sx = max_sx.max(dest_x + x1);
        max_sy = max_sy.max(dest_y + y1);

        for ly in y0..y1 {
            let y_row_off = ly * nv12_stride;
            let uv_row_off = uv_base + (ly / 2) * nv12_stride;
            let dst_row_base = ((dest_y + ly) * surface_w + dest_x) * 4;

            for lx in x0..x1 {
                let y_val = i32::from(nv12[y_row_off + lx]);
                let uv_off = uv_row_off + (lx & !1);
                let d = i32::from(nv12[uv_off]) - 128;
                let e = i32::from(nv12[uv_off + 1]) - 128;

                // BT.601 full-range YCbCr -> RGB integer approximation matching RDP AVC420
                let r = (y_val + ((1436 * e) >> 10)).clamp(0, 255) as u8;
                let g = (y_val - ((352 * d + 731 * e) >> 10)).clamp(0, 255) as u8;
                let b = (y_val + ((1815 * d) >> 10)).clamp(0, 255) as u8;

                let p = dst_row_base + lx * 4;
                surface_rgba[p] = r;
                surface_rgba[p + 1] = g;
                surface_rgba[p + 2] = b;
                surface_rgba[p + 3] = 255;
            }
        }
    }

    (min_sx < max_sx && min_sy < max_sy).then_some((min_sx, min_sy, max_sx, max_sy))
}

#[cfg(windows)]
mod win_mf {
    use std::mem::ManuallyDrop;

    use windows::core::{Interface, GUID, VARIANT};
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::Media::MediaFoundation::{
        ICodecAPI, IMFMediaBuffer, IMFSample, IMFTransform, MFCreateMediaType,
        MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFShutdown, MFStartup,
        MFVideoFormat_H264, MFVideoFormat_NV12, CODECAPI_AVLowLatencyMode, MFSTARTUP_NOSOCKET,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
        MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        MF_VERSION,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };

    use super::Nv12FrameRef;

    /// In-box Windows Microsoft H264 Video Decoder MFT (`{62CE7E72-4C71-4D20-B15D-452831A87D9D}`).
    const CLSID_CMSH264_DECODER_MFT: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);

    pub struct MfH264Decoder {
        mft: ManuallyDrop<IMFTransform>,
        width: usize,
        height: usize,
        stride: usize,
        mft_provides_output: bool,
        min_output_buf: u32,
        nv12_buf: Vec<u8>,
        mf_started: bool,
        com_initialized: bool,
    }

    // SAFETY: `MfH264Decoder` is owned solely by the single-threaded Tokio RDP session task (`LocalSet`)
    // that runs inside `RdpGfxDvc` and is never shared concurrently across threads without `&mut self`.
    unsafe impl Send for MfH264Decoder {}

    impl MfH264Decoder {
        pub fn is_available() -> bool {
            Self::new().is_ok()
        }

        pub fn new() -> std::result::Result<Self, String> {
            // SAFETY: Initialize COM MTA best-effort on this worker thread; if the caller thread
            // already uses STA (`RPC_E_CHANGED_MODE`), COM is already initialized and usable.
            let co_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let com_initialized = co_hr == S_OK || co_hr == S_FALSE;
            if co_hr != S_OK && co_hr != S_FALSE && co_hr != RPC_E_CHANGED_MODE {
                return Err(format!("CoInitializeEx failed: {co_hr:?}"));
            }

            let mut com_guard = ComGuard(com_initialized);

            // SAFETY: Valid MF_VERSION constant with MFSTARTUP_NOSOCKET (no WinSock dependency).
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
                .map_err(|e| format!("MFStartup failed: {e}"))?;
            let mut mf_guard = MfGuard(true);

            // SAFETY: `CLSID_CMSH264_DECODER_MFT` is the standard system H.264 decoder MFT.
            let mft: IMFTransform = unsafe {
                CoCreateInstance(&CLSID_CMSH264_DECODER_MFT, None, CLSCTX_INPROC_SERVER)
            }
            .map_err(|e| format!("CoCreateInstance(CMSH264DecoderMFT) failed: {e}"))?;

            // Enable low-latency decoding (`VT_UI4 = 1`, never `VT_BOOL`, per Windows CodecAPI docs)
            // so the MFT yields each RDP AVC420 frame immediately without B-frame buffering delay.
            if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                let val = VARIANT::from(1u32);
                // SAFETY: `val` is a valid `VT_UI4` VARIANT owned for the synchronous `SetValue` call.
                unsafe {
                    let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &val);
                }
            }
            // SAFETY: Querying MFT attributes and setting `MF_LOW_LATENCY` is best-effort.
            unsafe {
                if let Ok(attrs) = mft.GetAttributes() {
                    let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                }
            }

            // Configure H.264 Annex-B input type
            // SAFETY: Valid MediaFoundation calls with locally created `IMFMediaType`.
            let in_type = unsafe { MFCreateMediaType() }
                .map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
            // SAFETY: Setting standard video H.264 GUID attributes on `in_type`.
            unsafe {
                in_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| format!("SetGUID(MAJOR_TYPE) failed: {e}"))?;
                in_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                    .map_err(|e| format!("SetGUID(H264) failed: {e}"))?;
                mft.SetInputType(0, &in_type, 0)
                    .map_err(|e| format!("MFT SetInputType(H264) failed: {e}"))?;
            }

            let mut decoder = Self {
                mft: ManuallyDrop::new(mft),
                width: 0,
                height: 0,
                stride: 0,
                mft_provides_output: false,
                min_output_buf: 0,
                nv12_buf: Vec::new(),
                mf_started: true,
                com_initialized,
            };
            mf_guard.0 = false;
            com_guard.0 = false;

            decoder.configure_nv12_output_type()?;

            // SAFETY: Valid MFT streaming control notifications for stream setup.
            unsafe {
                decoder
                    .mft
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                    .map_err(|e| format!("MFT BEGIN_STREAMING failed: {e}"))?;
                decoder
                    .mft
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                    .map_err(|e| format!("MFT START_OF_STREAM failed: {e}"))?;
            }

            Ok(decoder)
        }

        fn configure_nv12_output_type(&mut self) -> std::result::Result<(), String> {
            let mut idx = 0u32;
            loop {
                // SAFETY: Enumerates output media types from stream 0 until `MFVideoFormat_NV12`.
                let candidate = match unsafe { self.mft.GetOutputAvailableType(0, idx) } {
                    Ok(mt) => mt,
                    Err(e) => {
                        return Err(format!(
                            "CMSH264DecoderMFT offered no NV12 output type (idx={idx}): {e}"
                        ));
                    }
                };
                // SAFETY: Reading `MF_MT_SUBTYPE` GUID from enumerated `IMFMediaType`.
                if let Ok(sub) = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) } {
                    if sub == MFVideoFormat_NV12 {
                        // SAFETY: Setting valid NV12 output media type and reading stream metadata.
                        unsafe {
                            self.mft
                                .SetOutputType(0, &candidate, 0)
                                .map_err(|e| format!("MFT SetOutputType(NV12) failed: {e}"))?;
                        }
                        self.refresh_output_geometry(&candidate);
                        return Ok(());
                    }
                }
                idx = idx.saturating_add(1);
            }
        }

        fn refresh_output_geometry(&mut self, mt: &windows::Win32::Media::MediaFoundation::IMFMediaType) {
            // SAFETY: Reading frame size and stride attributes from configured output `IMFMediaType`.
            let frame_size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
            let w = (frame_size >> 32) as usize;
            let h = (frame_size & 0xFFFF_FFFF) as usize;
            if w > 0 && h > 0 {
                self.width = w;
                self.height = h;
            }
            // SAFETY: Reading optional default stride attribute (stored as `i32` bits in a `u32`).
            let raw_stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.unwrap_or(0);
            let signed_stride = (raw_stride as i32).unsigned_abs() as usize;
            self.stride = signed_stride.max(self.width);

            // SAFETY: Querying output buffer ownership flags & minimum allocation size for stream 0.
            if let Ok(info) = unsafe { self.mft.GetOutputStreamInfo(0) } {
                let provides_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
                self.mft_provides_output = (info.dwFlags & provides_mask) != 0;
                self.min_output_buf = info.cbSize;
            }
        }

        pub fn decode_annex_b(
            &mut self,
            annex_b: &[u8],
        ) -> std::result::Result<Option<Nv12FrameRef<'_>>, String> {
            if annex_b.is_empty() {
                return Ok(None);
            }

            let len_u32 =
                u32::try_from(annex_b.len()).map_err(|_| "H.264 access unit exceeds u32".to_owned())?;
            // SAFETY: Allocate MF input sample & copy Annex-B NAL bytes while buffer is locked.
            let sample = unsafe {
                let sample =
                    MFCreateSample().map_err(|e| format!("MFCreateSample failed: {e}"))?;
                let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(len_u32)
                    .map_err(|e| format!("MFCreateMemoryBuffer failed: {e}"))?;
                let mut ptr = std::ptr::null_mut();
                buffer
                    .Lock(&mut ptr, None, None)
                    .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
                std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
                buffer
                    .Unlock()
                    .map_err(|e| format!("IMFMediaBuffer::Unlock failed: {e}"))?;
                buffer
                    .SetCurrentLength(len_u32)
                    .map_err(|e| format!("IMFMediaBuffer::SetCurrentLength failed: {e}"))?;
                sample
                    .AddBuffer(&buffer)
                    .map_err(|e| format!("IMFSample::AddBuffer failed: {e}"))?;
                sample
            };

            // SAFETY: Submit H.264 sample to input stream 0; drain pending output first on `MF_E_NOTACCEPTING`.
            let input_res = unsafe { self.mft.ProcessInput(0, &sample, 0) };
            if let Err(err) = input_res {
                if err.code() == MF_E_NOTACCEPTING {
                    let _ = self.drain_outputs()?;
                    // SAFETY: Retry once after draining output queue.
                    unsafe { self.mft.ProcessInput(0, &sample, 0) }
                        .map_err(|e| format!("ProcessInput retry failed: {e}"))?;
                } else {
                    return Err(format!("MFT ProcessInput failed: {err}"));
                }
            }

            let got_frame = self.drain_outputs()?;
            if got_frame && self.width > 0 && self.height > 0 {
                Ok(Some(Nv12FrameRef {
                    data: &self.nv12_buf,
                    width: self.width,
                    height: self.height,
                    stride: self.stride.max(self.width),
                }))
            } else {
                Ok(None)
            }
        }

        fn drain_outputs(&mut self) -> std::result::Result<bool, String> {
            let mut got_frame = false;

            loop {
                let preallocated = if self.mft_provides_output {
                    None
                } else {
                    let cap = self.min_output_buf.max((self.stride.max(1) * self.height.max(1) * 3 / 2) as u32).max(1024);
                    // SAFETY: Allocate caller-owned sample + buffer for `ProcessOutput`.
                    let sample = unsafe {
                        let s = MFCreateSample()
                            .map_err(|e| format!("MFCreateSample(out) failed: {e}"))?;
                        let b = MFCreateMemoryBuffer(cap)
                            .map_err(|e| format!("MFCreateMemoryBuffer(out) failed: {e}"))?;
                        s.AddBuffer(&b)
                            .map_err(|e| format!("AddBuffer(out) failed: {e}"))?;
                        s
                    };
                    Some(sample)
                };

                let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(preallocated),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                };
                let mut status = 0u32;

                // SAFETY: `out_buf` is valid for one output stream (`dwStreamID = 0`).
                let res = unsafe {
                    self.mft
                        .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
                };

                // SAFETY: Always reclaim `ManuallyDrop` fields on every exit path to avoid COM leaks.
                let produced_sample: Option<IMFSample> =
                    unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
                let _events = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };

                match res {
                    Ok(()) => {
                        if let Some(sample) = produced_sample {
                            self.copy_sample_to_nv12(&sample)?;
                            got_frame = true;
                        }
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.configure_nv12_output_type()?;
                        continue;
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        break;
                    }
                    Err(err) => {
                        return Err(format!("MFT ProcessOutput failed: {err}"));
                    }
                }
            }

            Ok(got_frame)
        }

        fn copy_sample_to_nv12(&mut self, sample: &IMFSample) -> std::result::Result<(), String> {
            // SAFETY: Convert sample buffers to a contiguous NV12 memory buffer and lock for read.
            unsafe {
                let buf = sample
                    .ConvertToContiguousBuffer()
                    .map_err(|e| format!("ConvertToContiguousBuffer failed: {e}"))?;
                let mut ptr = std::ptr::null_mut();
                let mut cur_len = 0u32;
                buf.Lock(&mut ptr, None, Some(&mut cur_len))
                    .map_err(|e| format!("output IMFMediaBuffer::Lock failed: {e}"))?;
                if !ptr.is_null() && cur_len > 0 {
                    let src = std::slice::from_raw_parts(ptr, cur_len as usize);
                    self.nv12_buf.clear();
                    self.nv12_buf.extend_from_slice(src);
                }
                let _ = buf.Unlock();
            }
            if self.width > 0 && self.height > 0 {
                let min_stride = (self.nv12_buf.len() * 2) / (self.height * 3).max(1);
                if min_stride >= self.width && self.stride < self.width {
                    self.stride = min_stride;
                }
            }
            Ok(())
        }
    }

    impl Drop for MfH264Decoder {
        fn drop(&mut self) {
            // SAFETY: End stream AND release `IMFTransform` BEFORE calling `MFShutdown`/`CoUninitialize`
            // so the MFT's COM Release never runs after Media Foundation or COM has torn down.
            unsafe {
                let _ = self
                    .mft
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                ManuallyDrop::drop(&mut self.mft);
            }
            if self.mf_started {
                // SAFETY: Matches successful `MFStartup` in `new()`.
                unsafe {
                    let _ = MFShutdown();
                }
            }
            if self.com_initialized {
                // SAFETY: Matches `CoInitializeEx` returning `S_OK`/`S_FALSE` in `new()`.
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: Cleanup guard if `new()` returns early after `CoInitializeEx`.
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct MfGuard(bool);
    impl Drop for MfGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: Cleanup guard if `new()` returns early after `MFStartup`.
                unsafe {
                    let _ = MFShutdown();
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod win_mf {
    use super::Nv12FrameRef;

    pub struct MfH264Decoder;

    impl MfH264Decoder {
        pub fn is_available() -> bool {
            false
        }

        pub fn new() -> std::result::Result<Self, String> {
            Err("Windows Media Foundation H.264 decoder is only available on Windows".to_owned())
        }

        pub fn decode_annex_b(
            &mut self,
            _annex_b: &[u8],
        ) -> std::result::Result<Option<Nv12FrameRef<'_>>, String> {
            Err("Windows Media Foundation H.264 decoder is only available on Windows".to_owned())
        }
    }
}

pub use win_mf::MfH264Decoder;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_nv12_regions_to_rgba_and_clamps_bounds() {
        // 4x4 NV12 frame (stride 4): Y plane = 16 bytes, UV plane = 8 bytes (2x2 chroma pairs)
        let mut nv12 = vec![0u8; 4 * 4 + 4 * 2];
        // Make top-left 2x2 white (Y=255, U=128, V=128) and top-right 2x2 black (Y=0, U=128, V=128)
        for y in 0..4 {
            for x in 0..4 {
                nv12[y * 4 + x] = if x < 2 && y < 2 { 255 } else { 0 };
            }
        }
        for pair in nv12[16..].chunks_exact_mut(2) {
            pair[0] = 128;
            pair[1] = 128;
        }

        let mut surface = vec![42u8; 6 * 6 * 4];
        // Request region extending past dest_w/surface_w to ensure clamping without panic
        let updated = blit_nv12_regions_to_rgba(
            &nv12,
            4,
            4,
            4,
            &mut surface,
            6,
            6,
            1,
            1,
            4,
            4,
            &[(0, 0, 10, 10)],
        )
        .expect("updated bbox");

        assert_eq!(updated, (1, 1, 5, 5));
        // Surface pixel (1,1) -> local (0,0) = white
        let white_off = (1 * 6 + 1) * 4;
        assert_eq!(&surface[white_off..white_off + 4], &[255, 255, 255, 255]);
        // Surface pixel (3,1) -> local (2,0) = black
        let black_off = (1 * 6 + 3) * 4;
        assert_eq!(&surface[black_off..black_off + 4], &[0, 0, 0, 255]);
        // Surface pixel (0,0) outside dest_x/dest_y untouched
        assert_eq!(surface[0], 42);
    }

    #[cfg(windows)]
    #[test]
    fn creates_windows_media_foundation_h264_decoder() {
        let dec = MfH264Decoder::new().expect("CMSH264DecoderMFT initializes cleanly on Windows");
        assert!(MfH264Decoder::is_available());
        drop(dec);
    }
}
