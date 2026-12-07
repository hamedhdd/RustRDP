use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ironrdp::core::{ensure_size, AsAny, Encode, EncodeResult, ReadCursor, WriteCursor};
use ironrdp::dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor};
use ironrdp::graphics::image_processing::PixelFormat;
use ironrdp::graphics::rdp6::BitmapStreamDecoder;
use ironrdp::graphics::zgfx::Decompressor as ZgfxDecompressor;
use ironrdp::pdu::geometry::InclusiveRectangle;
use ironrdp::pdu::PduResult;
use ironrdp::session::image::DecodedImage;
use ironrdp::session::rfx::DecodingContext as RfxDecodingContext;
use tracing::{debug, info, warn};

use crate::clearcodec::ClearCodecContext;
use crate::h264_mf::{blit_nv12_regions_to_rgba, MfH264Decoder};
use crate::renderer::{DirtyRect, SharedFramebuffer};
use crate::telemetry::{session_log, SessionTelemetry};

// [MS-RDPEGFX] Command IDs (section 2.2.2)
const RDPGFX_CMDID_WIRETOSURFACE_1: u16 = 0x0001;
const RDPGFX_CMDID_WIRETOSURFACE_2: u16 = 0x0002;
const RDPGFX_CMDID_DELETEENCODINGCONTEXT: u16 = 0x0003;
const RDPGFX_CMDID_SOLIDFILL: u16 = 0x0004;
const RDPGFX_CMDID_SURFACETOSURFACE: u16 = 0x0005;
const RDPGFX_CMDID_SURFACETOCACHE: u16 = 0x0006;
const RDPGFX_CMDID_CACHETOSURFACE: u16 = 0x0007;
const RDPGFX_CMDID_EVICTCACHEENTRY: u16 = 0x0008;
const RDPGFX_CMDID_CREATESURFACE: u16 = 0x0009;
const RDPGFX_CMDID_DELETESURFACE: u16 = 0x000A;
const RDPGFX_CMDID_STARTFRAME: u16 = 0x000B;
const RDPGFX_CMDID_ENDFRAME: u16 = 0x000C;
const RDPGFX_CMDID_FRAMEACKNOWLEDGE: u16 = 0x000D;
const RDPGFX_CMDID_RESETGRAPHICS: u16 = 0x000E;
const RDPGFX_CMDID_MAPSURFACETOOUTPUT: u16 = 0x000F;
const RDPGFX_CMDID_CAPSADVERTISE: u16 = 0x0012;
const RDPGFX_CMDID_CAPSCONFIRM: u16 = 0x0013;
const RDPGFX_CMDID_MAPSURFACETOSCALEDOUTPUT: u16 = 0x0017;

// [MS-RDPEGFX] Codec IDs
const RDPGFX_CODECID_UNCOMPRESSED: u16 = 0x0000;
const RDPGFX_CODECID_CAVIDEO: u16 = 0x0003;
const RDPGFX_CODECID_CLEARCODEC: u16 = 0x0008;
const RDPGFX_CODECID_CAPROGRESSIVE: u16 = 0x0009;
const RDPGFX_CODECID_PLANAR: u16 = 0x000A;
const RDPGFX_CODECID_AVC420: u16 = 0x000B;
const RDPGFX_CODECID_ALPHA: u16 = 0x000C;

// [MS-RDPEGFX] Capability versions & flags
const RDPGFX_CAPVERSION_8: u32 = 0x0008_0004;
const RDPGFX_CAPVERSION_81: u32 = 0x0008_0105;
const RDPGFX_CAPS_FLAG_THINCLIENT: u32 = 0x0000_0001;
const RDPGFX_CAPS_FLAG_SMALL_CACHE: u32 = 0x0000_0002;
const RDPGFX_CAPS_FLAG_AVC420_ENABLED: u32 = 0x0000_0010;

const QUEUE_DEPTH_UNAVAILABLE: u32 = 0x0000_0000;

#[derive(Debug, Clone)]
struct RawEgfxPdu(Vec<u8>);

impl Encode for RawEgfxPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RawEgfxPdu"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for RawEgfxPdu {}

#[derive(Debug, Clone, Copy)]
struct Rect16 {
    left: u16,
    top: u16,
    right: u16,
    bottom: u16,
}

impl Rect16 {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 8 {
            return None;
        }
        Some(Self {
            left: u16::from_le_bytes([bytes[0], bytes[1]]),
            top: u16::from_le_bytes([bytes[2], bytes[3]]),
            right: u16::from_le_bytes([bytes[4], bytes[5]]),
            bottom: u16::from_le_bytes([bytes[6], bytes[7]]),
        })
    }

    fn width(self) -> u16 {
        self.right.saturating_sub(self.left)
    }

    fn height(self) -> u16 {
        self.bottom.saturating_sub(self.top)
    }

    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SurfaceMapping {
    origin_x: u32,
    origin_y: u32,
    scaled_w: Option<u32>,
    scaled_h: Option<u32>,
}

struct GfxSurface {
    width: u16,
    height: u16,
    rgba: Vec<u8>,
    dirty: Option<Rect16>,
    mapping: Option<SurfaceMapping>,
    h264: Option<MfH264Decoder>,
    h264_init_failed: bool,
    rfx: Option<(RfxDecodingContext, DecodedImage)>,
}

impl GfxSurface {
    fn new(width: u16, height: u16) -> Self {
        let len = usize::from(width) * usize::from(height) * 4;
        Self {
            width,
            height,
            rgba: vec![0u8; len],
            dirty: None,
            mapping: None,
            h264: None,
            h264_init_failed: false,
            rfx: None,
        }
    }

    fn mark_dirty(&mut self, rect: Rect16) {
        let cl = Rect16 {
            left: rect.left.min(self.width),
            top: rect.top.min(self.height),
            right: rect.right.min(self.width),
            bottom: rect.bottom.min(self.height),
        };
        if cl.left >= cl.right || cl.top >= cl.bottom {
            return;
        }
        self.dirty = Some(match self.dirty {
            Some(prev) => prev.union(cl),
            None => cl,
        });
    }

    fn ensure_h264(&mut self) -> Option<&mut MfH264Decoder> {
        if self.h264.is_none() && !self.h264_init_failed {
            match MfH264Decoder::new() {
                Ok(dec) => {
                    session_log("EGFX initialized Windows Media Foundation H.264 decoder");
                    self.h264 = Some(dec);
                }
                Err(err) => {
                    warn!(error = %err, "Failed to initialize Media Foundation H.264 decoder");
                    session_log(&format!("EGFX H.264 decoder unavailable: {err}"));
                    self.h264_init_failed = true;
                }
            }
        }
        self.h264.as_mut()
    }

    fn decode_h264_into_rgba(
        &mut self,
        annex_b: &[u8],
        dest_x: usize,
        dest_y: usize,
        dest_w: usize,
        dest_h: usize,
        regions: &[(u16, u16, u16, u16)],
    ) -> Option<(usize, usize, usize, usize)> {
        let _ = self.ensure_h264()?;
        let dec = self.h264.as_mut()?;
        let sw = usize::from(self.width);
        let sh = usize::from(self.height);
        match dec.decode_annex_b(annex_b) {
            Ok(Some(frame)) => blit_nv12_regions_to_rgba(
                frame.data,
                frame.width,
                frame.height,
                frame.stride,
                &mut self.rgba,
                sw,
                sh,
                dest_x,
                dest_y,
                dest_w,
                dest_h,
                regions,
            ),
            Ok(None) => None,
            Err(err) => {
                warn!(error = %err, "MF H.264 decode_annex_b failed");
                None
            }
        }
    }
}

struct CachedBitmap {
    width: u16,
    height: u16,
    rgba: Vec<u8>,
}

/// `[MS-RDPEGFX]` Dynamic Virtual Channel (`Microsoft::Windows::RDS::Graphics`) client processor.
///
/// Negotiates H.264 `AVC420` + `ClearCodec` + `RemoteFX` + `Planar` with `FrameAcknowledge`
/// backpressure so modern Windows 10/11 / Server hosts dynamically adapt quantization and bitrate
/// for smooth, fixed high FPS over bandwidth-constrained links.
pub struct RdpGfxDvc {
    framebuffer: Arc<SharedFramebuffer>,
    notify_redraw: Option<Arc<dyn Fn() + Send + Sync>>,
    telemetry: Arc<SessionTelemetry>,
    avc420_supported: bool,
    zgfx: ZgfxDecompressor,
    decompressed_scratch: Vec<u8>,
    planar: BitmapStreamDecoder,
    planar_scratch: Vec<u8>,
    clearcodec: ClearCodecContext,
    surfaces: HashMap<u16, GfxSurface>,
    cache: HashMap<u16, CachedBitmap>,
    output_width: u16,
    output_height: u16,
    output_rgba: Vec<u8>,
    sent_initial_full_frame: bool,
    total_frames_decoded: u32,
    frame_started: Option<Instant>,
    logged_progressive_warn: bool,
}

impl fmt::Debug for RdpGfxDvc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RdpGfxDvc")
            .field("avc420_supported", &self.avc420_supported)
            .field("surfaces", &self.surfaces.len())
            .field("output_width", &self.output_width)
            .field("output_height", &self.output_height)
            .field("total_frames_decoded", &self.total_frames_decoded)
            .finish()
    }
}

impl RdpGfxDvc {
    pub const CHANNEL_NAME: &'static str = "Microsoft::Windows::RDS::Graphics";

    pub fn new(
        framebuffer: Arc<SharedFramebuffer>,
        notify_redraw: Option<Arc<dyn Fn() + Send + Sync>>,
        telemetry: Arc<SessionTelemetry>,
    ) -> Self {
        let avc420_supported = MfH264Decoder::is_available();
        session_log(&format!(
            "EGFX pipeline created (Media Foundation H.264 AVC420 available={avc420_supported})"
        ));
        Self {
            framebuffer,
            notify_redraw,
            telemetry,
            avc420_supported,
            zgfx: ZgfxDecompressor::new(),
            decompressed_scratch: Vec::with_capacity(64 * 1024),
            planar: BitmapStreamDecoder::default(),
            planar_scratch: Vec::new(),
            clearcodec: ClearCodecContext::new(),
            surfaces: HashMap::new(),
            cache: HashMap::new(),
            output_width: 0,
            output_height: 0,
            output_rgba: Vec::new(),
            sent_initial_full_frame: false,
            total_frames_decoded: 0,
            frame_started: None,
            logged_progressive_warn: false,
        }
    }

    fn build_caps_advertise_pdu(&self) -> Vec<u8> {
        let mut capsets: Vec<(u32, u32)> = Vec::with_capacity(2);
        if self.avc420_supported {
            capsets.push((
                RDPGFX_CAPVERSION_81,
                RDPGFX_CAPS_FLAG_THINCLIENT
                    | RDPGFX_CAPS_FLAG_SMALL_CACHE
                    | RDPGFX_CAPS_FLAG_AVC420_ENABLED,
            ));
        }
        capsets.push((
            RDPGFX_CAPVERSION_8,
            RDPGFX_CAPS_FLAG_THINCLIENT | RDPGFX_CAPS_FLAG_SMALL_CACHE,
        ));

        let total_len = 8 + 2 + capsets.len() * 12;
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&RDPGFX_CMDID_CAPSADVERTISE.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&(total_len as u32).to_le_bytes());
        out.extend_from_slice(&(capsets.len() as u16).to_le_bytes());
        for (version, flags) in capsets {
            out.extend_from_slice(&version.to_le_bytes());
            out.extend_from_slice(&4_u32.to_le_bytes()); // capsDataLength
            out.extend_from_slice(&flags.to_le_bytes());
        }
        out
    }

    fn build_frame_ack_pdu(&self, frame_id: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(20);
        out.extend_from_slice(&RDPGFX_CMDID_FRAMEACKNOWLEDGE.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&20_u32.to_le_bytes());
        out.extend_from_slice(&QUEUE_DEPTH_UNAVAILABLE.to_le_bytes());
        out.extend_from_slice(&frame_id.to_le_bytes());
        out.extend_from_slice(&self.total_frames_decoded.to_le_bytes());
        out
    }

    fn handle_pdu(&mut self, cmd_id: u16, body: &[u8], replies: &mut Vec<DvcMessage>) {
        match cmd_id {
            RDPGFX_CMDID_CAPSCONFIRM => self.handle_caps_confirm(body),
            RDPGFX_CMDID_RESETGRAPHICS => self.handle_reset_graphics(body),
            RDPGFX_CMDID_CREATESURFACE => self.handle_create_surface(body),
            RDPGFX_CMDID_DELETESURFACE => self.handle_delete_surface(body),
            RDPGFX_CMDID_MAPSURFACETOOUTPUT => self.handle_map_surface_to_output(body),
            RDPGFX_CMDID_MAPSURFACETOSCALEDOUTPUT => self.handle_map_surface_scaled(body),
            RDPGFX_CMDID_SOLIDFILL => self.handle_solid_fill(body),
            RDPGFX_CMDID_SURFACETOSURFACE => self.handle_surface_to_surface(body),
            RDPGFX_CMDID_SURFACETOCACHE => self.handle_surface_to_cache(body),
            RDPGFX_CMDID_CACHETOSURFACE => self.handle_cache_to_surface(body),
            RDPGFX_CMDID_EVICTCACHEENTRY => {
                if body.len() >= 2 {
                    let slot = u16::from_le_bytes([body[0], body[1]]);
                    self.cache.remove(&slot);
                }
            }
            RDPGFX_CMDID_WIRETOSURFACE_1 => self.handle_wire_to_surface_1(body),
            RDPGFX_CMDID_WIRETOSURFACE_2 => self.handle_wire_to_surface_2(body),
            RDPGFX_CMDID_DELETEENCODINGCONTEXT => {}
            RDPGFX_CMDID_STARTFRAME => {
                self.frame_started = Some(Instant::now());
            }
            RDPGFX_CMDID_ENDFRAME => {
                self.handle_end_frame(body, replies);
            }
            other => {
                debug!(cmd_id = other, len = body.len(), "Ignoring optional EGFX command");
            }
        }
    }

    fn handle_caps_confirm(&self, body: &[u8]) {
        if body.len() >= 12 {
            let version = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
            let data_len = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            let flags = if data_len >= 4 {
                u32::from_le_bytes([body[8], body[9], body[10], body[11]])
            } else {
                0
            };
            session_log(&format!(
                "EGFX CapsConfirm: version=0x{version:08X} flags=0x{flags:08X}"
            ));
            info!(version, flags, "Server confirmed RDPEGFX capabilities");
        }
    }

    fn handle_reset_graphics(&mut self, body: &[u8]) {
        if body.len() < 12 {
            return;
        }
        let width = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
        let height = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
        let monitor_count = u32::from_le_bytes([body[8], body[9], body[10], body[11]]);

        self.surfaces.clear();
        self.output_width = width.min(u32::from(u16::MAX)) as u16;
        self.output_height = height.min(u32::from(u16::MAX)) as u16;
        let bytes = usize::from(self.output_width) * usize::from(self.output_height) * 4;
        self.output_rgba.clear();
        self.output_rgba.resize(bytes, 0);
        self.sent_initial_full_frame = false;
        session_log(&format!(
            "EGFX ResetGraphics: {}x{}, monitors={monitor_count}",
            self.output_width, self.output_height
        ));
    }

    fn handle_create_surface(&mut self, body: &[u8]) {
        if body.len() < 7 {
            return;
        }
        let surface_id = u16::from_le_bytes([body[0], body[1]]);
        let width = u16::from_le_bytes([body[2], body[3]]);
        let height = u16::from_le_bytes([body[4], body[5]]);
        let _pixel_format = body[6];
        self.surfaces
            .insert(surface_id, GfxSurface::new(width, height));
        debug!(surface_id, width, height, "EGFX CreateSurface");
    }

    fn handle_delete_surface(&mut self, body: &[u8]) {
        if body.len() < 2 {
            return;
        }
        let surface_id = u16::from_le_bytes([body[0], body[1]]);
        self.surfaces.remove(&surface_id);
        debug!(surface_id, "EGFX DeleteSurface");
    }

    fn handle_map_surface_to_output(&mut self, body: &[u8]) {
        if body.len() < 12 {
            return;
        }
        let surface_id = u16::from_le_bytes([body[0], body[1]]);
        let origin_x = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
        let origin_y = u32::from_le_bytes([body[8], body[9], body[10], body[11]]);
        if let Some(surf) = self.surfaces.get_mut(&surface_id) {
            surf.mapping = Some(SurfaceMapping {
                origin_x,
                origin_y,
                scaled_w: None,
                scaled_h: None,
            });
            let w = surf.width;
            let h = surf.height;
            surf.mark_dirty(Rect16 {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            });
        }
    }

    fn handle_map_surface_scaled(&mut self, body: &[u8]) {
        if body.len() < 20 {
            return;
        }
        let surface_id = u16::from_le_bytes([body[0], body[1]]);
        let origin_x = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
        let origin_y = u32::from_le_bytes([body[8], body[9], body[10], body[11]]);
        let scaled_w = u32::from_le_bytes([body[12], body[13], body[14], body[15]]);
        let scaled_h = u32::from_le_bytes([body[16], body[17], body[18], body[19]]);
        if let Some(surf) = self.surfaces.get_mut(&surface_id) {
            surf.mapping = Some(SurfaceMapping {
                origin_x,
                origin_y,
                scaled_w: Some(scaled_w),
                scaled_h: Some(scaled_h),
            });
            let w = surf.width;
            let h = surf.height;
            surf.mark_dirty(Rect16 {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            });
        }
    }

    fn handle_solid_fill(&mut self, body: &[u8]) {
        if body.len() < 8 {
            return;
        }
        let surface_id = u16::from_le_bytes([body[0], body[1]]);
        let pixel = [body[4], body[3], body[2], 255u8]; // B, G, R, X -> R, G, B, 255
        let rect_count = usize::from(u16::from_le_bytes([body[6], body[7]]));

        let Some(surf) = self.surfaces.get_mut(&surface_id) else {
            return;
        };
        let sw = usize::from(surf.width);
        let sh = usize::from(surf.height);
        for i in 0..rect_count {
            let off = 8 + i * 8;
            let Some(rect) = Rect16::parse(body.get(off..).unwrap_or(&[])) else {
                break;
            };
            let x0 = usize::from(rect.left).min(sw);
            let y0 = usize::from(rect.top).min(sh);
            let x1 = usize::from(rect.right).min(sw);
            let y1 = usize::from(rect.bottom).min(sh);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            for y in y0..y1 {
                let row_start = (y * sw + x0) * 4;
                let row_end = (y * sw + x1) * 4;
                for dst_px in surf.rgba[row_start..row_end].chunks_exact_mut(4) {
                    dst_px.copy_from_slice(&pixel);
                }
            }
            surf.mark_dirty(rect);
        }
    }

    fn handle_surface_to_surface(&mut self, body: &[u8]) {
        if body.len() < 14 {
            return;
        }
        let src_id = u16::from_le_bytes([body[0], body[1]]);
        let dst_id = u16::from_le_bytes([body[2], body[3]]);
        let Some(src_rect) = Rect16::parse(&body[4..12]) else {
            return;
        };
        let pts_count = usize::from(u16::from_le_bytes([body[12], body[13]]));

        let Some(src_surf) = self.surfaces.get(&src_id) else {
            return;
        };
        let src_sw = usize::from(src_surf.width);
        let src_sh = usize::from(src_surf.height);
        let sx0 = usize::from(src_rect.left).min(src_sw);
        let sy0 = usize::from(src_rect.top).min(src_sh);
        let sx1 = usize::from(src_rect.right).min(src_sw);
        let sy1 = usize::from(src_rect.bottom).min(src_sh);
        if sx0 >= sx1 || sy0 >= sy1 {
            return;
        }
        let copy_w = sx1 - sx0;
        let copy_h = sy1 - sy0;
        let mut tmp = vec![0u8; copy_w * copy_h * 4];
        for row in 0..copy_h {
            let s_off = ((sy0 + row) * src_sw + sx0) * 4;
            let d_off = row * copy_w * 4;
            tmp[d_off..d_off + copy_w * 4].copy_from_slice(&src_surf.rgba[s_off..s_off + copy_w * 4]);
        }

        let Some(dst_surf) = self.surfaces.get_mut(&dst_id) else {
            return;
        };
        let dst_sw = usize::from(dst_surf.width);
        let dst_sh = usize::from(dst_surf.height);

        for i in 0..pts_count {
            let off = 14 + i * 4;
            if off + 4 > body.len() {
                break;
            }
            let dx = usize::from(u16::from_le_bytes([body[off], body[off + 1]]));
            let dy = usize::from(u16::from_le_bytes([body[off + 2], body[off + 3]]));
            if dx >= dst_sw || dy >= dst_sh {
                continue;
            }
            let rw = copy_w.min(dst_sw - dx);
            let rh = copy_h.min(dst_sh - dy);
            for row in 0..rh {
                let s_off = row * copy_w * 4;
                let d_off = ((dy + row) * dst_sw + dx) * 4;
                dst_surf.rgba[d_off..d_off + rw * 4].copy_from_slice(&tmp[s_off..s_off + rw * 4]);
            }
            dst_surf.mark_dirty(Rect16 {
                left: dx as u16,
                top: dy as u16,
                right: (dx + rw) as u16,
                bottom: (dy + rh) as u16,
            });
        }
    }

    fn handle_surface_to_cache(&mut self, body: &[u8]) {
        if body.len() < 20 {
            return;
        }
        let surface_id = u16::from_le_bytes([body[0], body[1]]);
        let _cache_key = u64::from_le_bytes([
            body[2], body[3], body[4], body[5], body[6], body[7], body[8], body[9],
        ]);
        let cache_slot = u16::from_le_bytes([body[10], body[11]]);
        let Some(rect) = Rect16::parse(&body[12..20]) else {
            return;
        };
        let Some(surf) = self.surfaces.get(&surface_id) else {
            return;
        };
        let sw = usize::from(surf.width);
        let sh = usize::from(surf.height);
        let x0 = usize::from(rect.left).min(sw);
        let y0 = usize::from(rect.top).min(sh);
        let x1 = usize::from(rect.right).min(sw);
        let y1 = usize::from(rect.bottom).min(sh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let w = x1 - x0;
        let h = y1 - y0;
        let mut rgba = vec![0u8; w * h * 4];
        for row in 0..h {
            let s_off = ((y0 + row) * sw + x0) * 4;
            let d_off = row * w * 4;
            rgba[d_off..d_off + w * 4].copy_from_slice(&surf.rgba[s_off..s_off + w * 4]);
        }
        self.cache.insert(
            cache_slot,
            CachedBitmap {
                width: w as u16,
                height: h as u16,
                rgba,
            },
        );
    }

    fn handle_cache_to_surface(&mut self, body: &[u8]) {
        if body.len() < 6 {
            return;
        }
        let cache_slot = u16::from_le_bytes([body[0], body[1]]);
        let surface_id = u16::from_le_bytes([body[2], body[3]]);
        let pts_count = usize::from(u16::from_le_bytes([body[4], body[5]]));
        let Some(cached) = self.cache.get(&cache_slot) else {
            return;
        };
        let Some(dst_surf) = self.surfaces.get_mut(&surface_id) else {
            return;
        };
        let cw = usize::from(cached.width);
        let ch = usize::from(cached.height);
        let dst_sw = usize::from(dst_surf.width);
        let dst_sh = usize::from(dst_surf.height);

        for i in 0..pts_count {
            let off = 6 + i * 4;
            if off + 4 > body.len() {
                break;
            }
            let dx = usize::from(u16::from_le_bytes([body[off], body[off + 1]]));
            let dy = usize::from(u16::from_le_bytes([body[off + 2], body[off + 3]]));
            if dx >= dst_sw || dy >= dst_sh {
                continue;
            }
            let rw = cw.min(dst_sw - dx);
            let rh = ch.min(dst_sh - dy);
            for row in 0..rh {
                let s_off = row * cw * 4;
                let d_off = ((dy + row) * dst_sw + dx) * 4;
                dst_surf.rgba[d_off..d_off + rw * 4].copy_from_slice(&cached.rgba[s_off..s_off + rw * 4]);
            }
            dst_surf.mark_dirty(Rect16 {
                left: dx as u16,
                top: dy as u16,
                right: (dx + rw) as u16,
                bottom: (dy + rh) as u16,
            });
        }
    }

    fn handle_wire_to_surface_1(&mut self, body: &[u8]) {
        // [surfaceId:2][codecId:2][pixelFormat:1][destRect:8][bitmapDataLength:4][bitmapData]
        if body.len() < 17 {
            return;
        }
        let surface_id = u16::from_le_bytes([body[0], body[1]]);
        let codec_id = u16::from_le_bytes([body[2], body[3]]);
        let pixel_format = body[4];
        let Some(dest_rect) = Rect16::parse(&body[5..13]) else {
            return;
        };
        let data_len = u32::from_le_bytes([body[13], body[14], body[15], body[16]]) as usize;
        if 17 + data_len > body.len() {
            warn!(surface_id, codec_id, "Truncated WIRETOSURFACE_1 bitmapData");
            return;
        }
        let bitmap_data = &body[17..17 + data_len];

        let Some(surf) = self.surfaces.get_mut(&surface_id) else {
            return;
        };
        let sw = usize::from(surf.width);
        let sh = usize::from(surf.height);
        let x0 = usize::from(dest_rect.left).min(sw);
        let y0 = usize::from(dest_rect.top).min(sh);
        let rw = usize::from(dest_rect.width()).min(sw.saturating_sub(x0));
        let rh = usize::from(dest_rect.height()).min(sh.saturating_sub(y0));
        if rw == 0 || rh == 0 {
            return;
        }

        match codec_id {
            RDPGFX_CODECID_UNCOMPRESSED => {
                self.telemetry.set_graphics_codec("EGFX · Uncompressed");
                let has_alpha = pixel_format == 0x21;
                for row in 0..rh {
                    let s_off = row * usize::from(dest_rect.width()) * 4;
                    let d_off = ((y0 + row) * sw + x0) * 4;
                    if s_off + rw * 4 > bitmap_data.len() {
                        break;
                    }
                    for (src_px, dst_px) in bitmap_data[s_off..s_off + rw * 4]
                        .chunks_exact(4)
                        .zip(surf.rgba[d_off..d_off + rw * 4].chunks_exact_mut(4))
                    {
                        dst_px[0] = src_px[2];
                        dst_px[1] = src_px[1];
                        dst_px[2] = src_px[0];
                        dst_px[3] = if has_alpha { src_px[3] } else { 255 };
                    }
                }
                surf.mark_dirty(dest_rect);
            }
            RDPGFX_CODECID_CLEARCODEC => {
                self.telemetry.set_graphics_codec("EGFX · ClearCodec");
                if let Err(err) = self.clearcodec.decode(
                    bitmap_data,
                    usize::from(dest_rect.width()),
                    usize::from(dest_rect.height()),
                    &mut surf.rgba,
                    sw,
                    x0,
                    y0,
                ) {
                    warn!(surface_id, error = %err, "ClearCodec decode failed");
                } else {
                    surf.mark_dirty(dest_rect);
                }
            }
            RDPGFX_CODECID_PLANAR => {
                self.telemetry.set_graphics_codec("EGFX · Planar");
                let rect_w = usize::from(dest_rect.width());
                let rect_h = usize::from(dest_rect.height());
                self.planar_scratch.clear();
                self.planar_scratch.resize(rect_w * rect_h * 3, 0);
                if let Err(err) = self.planar.decode_bitmap_stream_to_rgb24(
                    bitmap_data,
                    &mut self.planar_scratch,
                    rect_w,
                    rect_h,
                ) {
                    warn!(surface_id, error = ?err, "EGFX Planar decode failed");
                } else {
                    for row in 0..rh {
                        let s_off = row * rect_w * 3;
                        let d_off = ((y0 + row) * sw + x0) * 4;
                        for (src_px, dst_px) in self.planar_scratch[s_off..s_off + rw * 3]
                            .chunks_exact(3)
                            .zip(surf.rgba[d_off..d_off + rw * 4].chunks_exact_mut(4))
                        {
                            dst_px[0] = src_px[0];
                            dst_px[1] = src_px[1];
                            dst_px[2] = src_px[2];
                            dst_px[3] = 255;
                        }
                    }
                    surf.mark_dirty(dest_rect);
                }
            }
            RDPGFX_CODECID_CAVIDEO => {
                self.telemetry.set_graphics_codec("EGFX · RemoteFX");
                let w_u16 = surf.width;
                let h_u16 = surf.height;
                let rfx_pair = surf.rfx.get_or_insert_with(|| {
                    (
                        RfxDecodingContext::new(),
                        DecodedImage::new(PixelFormat::RgbA32, w_u16, h_u16),
                    )
                });
                let dst_incl = InclusiveRectangle {
                    left: dest_rect.left,
                    top: dest_rect.top,
                    right: dest_rect.right.saturating_sub(1),
                    bottom: dest_rect.bottom.saturating_sub(1),
                };
                let mut cursor = ReadCursor::new(bitmap_data);
                match rfx_pair.0.decode(&mut rfx_pair.1, &dst_incl, &mut cursor) {
                    Ok((_fid, _bbox)) => {
                        let rfx_bytes = rfx_pair.1.data();
                        for row in 0..rh {
                            let off = ((y0 + row) * sw + x0) * 4;
                            if off + rw * 4 <= rfx_bytes.len() && off + rw * 4 <= surf.rgba.len() {
                                surf.rgba[off..off + rw * 4]
                                    .copy_from_slice(&rfx_bytes[off..off + rw * 4]);
                            }
                        }
                        surf.mark_dirty(dest_rect);
                    }
                    Err(err) => {
                        warn!(surface_id, error = %err, "EGFX CAVIDEO (RFX) decode failed");
                    }
                }
            }
            RDPGFX_CODECID_AVC420 => {
                self.telemetry.set_graphics_codec("EGFX · H.264 AVC420");
                Self::decode_avc420(surf, dest_rect, x0, y0, rw, rh, bitmap_data);
            }
            RDPGFX_CODECID_ALPHA => {
                // Opaque desktop surface rendering: alpha metadata update safely ignored
            }
            other => {
                debug!(codec_id = other, surface_id, "Ignoring unsupported EGFX codec");
            }
        }
    }

    fn decode_avc420(
        surf: &mut GfxSurface,
        dest_rect: Rect16,
        x0: usize,
        y0: usize,
        rw: usize,
        rh: usize,
        bitmap_data: &[u8],
    ) {
        if bitmap_data.len() < 4 {
            return;
        }
        let num_regions = u32::from_le_bytes([
            bitmap_data[0],
            bitmap_data[1],
            bitmap_data[2],
            bitmap_data[3],
        ]) as usize;
        // 8 bytes RECT16 + 2 bytes QUANT_QUALITY per region = 10 bytes per region
        let Some(meta_bytes) = num_regions.checked_mul(10) else {
            return;
        };
        let Some(bitstream_off) = 4usize.checked_add(meta_bytes) else {
            return;
        };
        if bitstream_off > bitmap_data.len() {
            warn!(num_regions, len = bitmap_data.len(), "Truncated AVC420 metablock");
            return;
        }

        let mut regions = Vec::with_capacity(num_regions.min(256));
        for i in 0..num_regions {
            let off = 4 + i * 8;
            if let Some(r) = Rect16::parse(&bitmap_data[off..off + 8]) {
                regions.push((r.left, r.top, r.right, r.bottom));
            }
        }
        let annex_b = &bitmap_data[bitstream_off..];
        let decoded_nv12 = surf.decode_h264_into_rgba(annex_b, x0, y0, rw, rh, &regions);

        if let Some((bx0, by0, bx1, by1)) = decoded_nv12 {
            surf.mark_dirty(Rect16 {
                left: bx0 as u16,
                top: by0 as u16,
                right: bx1 as u16,
                bottom: by1 as u16,
            });
        } else {
            surf.mark_dirty(dest_rect);
        }
    }

    fn handle_wire_to_surface_2(&mut self, body: &[u8]) {
        if body.len() >= 9 {
            let codec_id = u16::from_le_bytes([body[2], body[3]]);
            if !self.logged_progressive_warn {
                self.logged_progressive_warn = true;
                let label = if codec_id == RDPGFX_CODECID_CAPROGRESSIVE {
                    "CAPROGRESSIVE"
                } else {
                    "OTHER"
                };
                session_log(&format!(
                    "EGFX WARNING: received WireToSurface2 (codec={label} 0x{codec_id:04X}) despite thinclient/AVC caps"
                ));
                warn!(codec_id, "Received unexpected WIRETOSURFACE_2 PDU");
            }
        }
    }

    fn handle_end_frame(&mut self, body: &[u8], replies: &mut Vec<DvcMessage>) {
        if body.len() < 4 {
            return;
        }
        let frame_id = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
        self.total_frames_decoded = self.total_frames_decoded.wrapping_add(1);

        let elapsed = self
            .frame_started
            .take()
            .map(|t| t.elapsed())
            .unwrap_or(Duration::ZERO);
        self.telemetry.record_egfx_frame(elapsed);

        let mut presented = false;

        // Zero-copy fast path: single dirty mapped surface covering full output unscaled at (0,0)
        if self.output_width > 0 && self.output_height > 0 {
            let single_full = self.surfaces.values().find(|s| {
                s.mapping.is_some_and(|m| {
                    m.origin_x == 0
                        && m.origin_y == 0
                        && m.scaled_w.is_none()
                        && m.scaled_h.is_none()
                        && s.width == self.output_width
                        && s.height == self.output_height
                }) && s.dirty.is_some()
            });

            if let Some(surf) = single_full {
                let d = surf.dirty.expect("checked Some");
                let dirty_arg = if !self.sent_initial_full_frame {
                    self.sent_initial_full_frame = true;
                    None
                } else {
                    Some(DirtyRect {
                        x: usize::from(d.left),
                        y: usize::from(d.top),
                        width: usize::from(d.width()),
                        height: usize::from(d.height()),
                    })
                };
                if self.framebuffer.write_region(
                    surf.width,
                    surf.height,
                    &surf.rgba,
                    dirty_arg,
                ) {
                    if let Some(ref notify) = self.notify_redraw {
                        notify();
                    }
                }
                for s in self.surfaces.values_mut() {
                    s.dirty = None;
                }
                presented = true;
            }
        }

        if !presented && self.output_width > 0 && self.output_height > 0 {
            let out_w = usize::from(self.output_width);
            let out_h = usize::from(self.output_height);
            let mut merged: Option<DirtyRect> = None;

            for surf in self.surfaces.values_mut() {
                let (Some(d), Some(map)) = (surf.dirty.take(), surf.mapping) else {
                    continue;
                };
                let sw = usize::from(surf.width);
                let sh = usize::from(surf.height);
                let ox = map.origin_x as usize;
                let oy = map.origin_y as usize;
                if ox >= out_w || oy >= out_h || sw == 0 || sh == 0 {
                    continue;
                }

                if map.scaled_w.is_none() && map.scaled_h.is_none() {
                    let x0 = usize::from(d.left).min(sw);
                    let y0 = usize::from(d.top).min(sh);
                    let x1 = usize::from(d.right).min(sw);
                    let y1 = usize::from(d.bottom).min(sh);
                    let cw = (x1 - x0).min(out_w.saturating_sub(ox + x0));
                    let ch = (y1 - y0).min(out_h.saturating_sub(oy + y0));
                    if cw == 0 || ch == 0 {
                        continue;
                    }
                    for row in 0..ch {
                        let s_off = ((y0 + row) * sw + x0) * 4;
                        let d_off = ((oy + y0 + row) * out_w + (ox + x0)) * 4;
                        self.output_rgba[d_off..d_off + cw * 4]
                            .copy_from_slice(&surf.rgba[s_off..s_off + cw * 4]);
                    }
                    let dr = DirtyRect {
                        x: ox + x0,
                        y: oy + y0,
                        width: cw,
                        height: ch,
                    };
                    merged = Some(match merged {
                        Some(prev) => prev.union(dr),
                        None => dr,
                    });
                } else {
                    let tw = (map.scaled_w.unwrap_or(u32::from(surf.width)) as usize)
                        .min(out_w - ox);
                    let th = (map.scaled_h.unwrap_or(u32::from(surf.height)) as usize)
                        .min(out_h - oy);
                    if tw == 0 || th == 0 {
                        continue;
                    }
                    for dy in 0..th {
                        let sy = (dy * sh) / th;
                        for dx in 0..tw {
                            let sx = (dx * sw) / tw;
                            let s_off = (sy * sw + sx) * 4;
                            let d_off = ((oy + dy) * out_w + (ox + dx)) * 4;
                            self.output_rgba[d_off..d_off + 4]
                                .copy_from_slice(&surf.rgba[s_off..s_off + 4]);
                        }
                    }
                    let dr = DirtyRect {
                        x: ox,
                        y: oy,
                        width: tw,
                        height: th,
                    };
                    merged = Some(match merged {
                        Some(prev) => prev.union(dr),
                        None => dr,
                    });
                }
            }

            if let Some(dr) = merged {
                let dirty_arg = if !self.sent_initial_full_frame {
                    self.sent_initial_full_frame = true;
                    None
                } else {
                    Some(dr)
                };
                if self.framebuffer.write_region(
                    self.output_width,
                    self.output_height,
                    &self.output_rgba,
                    dirty_arg,
                ) {
                    if let Some(ref notify) = self.notify_redraw {
                        notify();
                    }
                }
            }
        }

        replies.push(Box::new(RawEgfxPdu(self.build_frame_ack_pdu(frame_id))) as DvcMessage);
    }
}

impl AsAny for RdpGfxDvc {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl DvcProcessor for RdpGfxDvc {
    fn channel_name(&self) -> &str {
        Self::CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        session_log(&format!(
            "EGFX channel '{}' opened (id={channel_id}), sending CapsAdvertise",
            Self::CHANNEL_NAME
        ));
        info!(channel_id, "EGFX channel opened; advertising capabilities");
        let caps = self.build_caps_advertise_pdu();
        Ok(vec![Box::new(RawEgfxPdu(caps)) as DvcMessage])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.decompressed_scratch.clear();
        if let Err(err) = self.zgfx.decompress(payload, &mut self.decompressed_scratch) {
            warn!(error = ?err, len = payload.len(), "EGFX ZGFX decompression failed");
            session_log(&format!("EGFX ZGFX decompression error: {err:?}"));
            return Ok(Vec::new());
        }

        let buf = std::mem::take(&mut self.decompressed_scratch);
        let mut replies = Vec::new();
        let mut off = 0usize;

        while off + 8 <= buf.len() {
            let cmd_id = u16::from_le_bytes([buf[off], buf[off + 1]]);
            let _flags = u16::from_le_bytes([buf[off + 2], buf[off + 3]]);
            let pdu_len = u32::from_le_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]) as usize;
            if pdu_len < 8 || off + pdu_len > buf.len() {
                warn!(cmd_id, pdu_len, remaining = buf.len() - off, "Invalid EGFX PDU length");
                break;
            }
            let body = &buf[off + 8..off + pdu_len];
            self.handle_pdu(cmd_id, body, &mut replies);
            off += pdu_len;
        }

        self.decompressed_scratch = buf;
        Ok(replies)
    }

    fn close(&mut self, channel_id: u32) {
        self.surfaces.clear();
        self.cache.clear();
        session_log(&format!("EGFX channel closed (id={channel_id})"));
    }
}

impl DvcClientProcessor for RdpGfxDvc {}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap_pdu(cmd_id: u16, body: &[u8]) -> Vec<u8> {
        let len = (8 + body.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&cmd_id.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    fn wrap_zgfx_single_uncompressed(raw: &[u8]) -> Vec<u8> {
        // ZGFX segmented descriptor SINGLE (0xE0), flags 0x04 (uncompressed / PACKET_COMPRESSED=0)
        let mut out = Vec::with_capacity(2 + raw.len());
        out.push(0xE0);
        out.push(0x04);
        out.extend_from_slice(raw);
        out
    }

    #[test]
    fn encodes_caps_advertise_and_frame_ack_correctly() {
        let fb = SharedFramebuffer::new();
        let telemetry = Arc::new(SessionTelemetry::new(true, true, true));
        let mut dvc = RdpGfxDvc::new(fb, None, telemetry);
        let start = dvc.start(5).expect("start caps");
        assert_eq!(start.len(), 1);
        let encoded_caps = ironrdp::core::encode_vec(start[0].as_ref()).expect("encode caps");
        assert_eq!(
            u16::from_le_bytes([encoded_caps[0], encoded_caps[1]]),
            RDPGFX_CMDID_CAPSADVERTISE
        );
        let ack = dvc.build_frame_ack_pdu(99);
        assert_eq!(ack.len(), 20);
        assert_eq!(
            u16::from_le_bytes([ack[0], ack[1]]),
            RDPGFX_CMDID_FRAMEACKNOWLEDGE
        );
        assert_eq!(u32::from_le_bytes([ack[4], ack[5], ack[6], ack[7]]), 20);
        assert_eq!(u32::from_le_bytes([ack[12], ack[13], ack[14], ack[15]]), 99);
    }

    #[test]
    fn renders_egfx_surface_solid_fill_and_acks_frame() {
        let fb = SharedFramebuffer::new();
        let telemetry = Arc::new(SessionTelemetry::new(true, true, true));
        let mut dvc = RdpGfxDvc::new(Arc::clone(&fb), None, telemetry);

        let mut stream = Vec::new();
        // ResetGraphics 4x4
        let mut rg = Vec::new();
        rg.extend_from_slice(&4_u32.to_le_bytes());
        rg.extend_from_slice(&4_u32.to_le_bytes());
        rg.extend_from_slice(&0_u32.to_le_bytes());
        stream.extend_from_slice(&wrap_pdu(RDPGFX_CMDID_RESETGRAPHICS, &rg));

        // CreateSurface id=1, 4x4, XRGB
        let mut cs = Vec::new();
        cs.extend_from_slice(&1_u16.to_le_bytes());
        cs.extend_from_slice(&4_u16.to_le_bytes());
        cs.extend_from_slice(&4_u16.to_le_bytes());
        cs.push(0x20);
        stream.extend_from_slice(&wrap_pdu(RDPGFX_CMDID_CREATESURFACE, &cs));

        // MapSurfaceToOutput id=1 @ (0,0)
        let mut map = Vec::new();
        map.extend_from_slice(&1_u16.to_le_bytes());
        map.extend_from_slice(&0_u16.to_le_bytes());
        map.extend_from_slice(&0_u32.to_le_bytes());
        map.extend_from_slice(&0_u32.to_le_bytes());
        stream.extend_from_slice(&wrap_pdu(RDPGFX_CMDID_MAPSURFACETOOUTPUT, &map));

        // StartFrame frameId=7
        let mut sf = Vec::new();
        sf.extend_from_slice(&100_u32.to_le_bytes());
        sf.extend_from_slice(&7_u32.to_le_bytes());
        stream.extend_from_slice(&wrap_pdu(RDPGFX_CMDID_STARTFRAME, &sf));

        // SolidFill RGB(200, 100, 50) -> BGRX wire [50, 100, 200, 0]
        let mut fill = Vec::new();
        fill.extend_from_slice(&1_u16.to_le_bytes());
        fill.extend_from_slice(&[50, 100, 200, 0]);
        fill.extend_from_slice(&1_u16.to_le_bytes());
        fill.extend_from_slice(&0_u16.to_le_bytes());
        fill.extend_from_slice(&0_u16.to_le_bytes());
        fill.extend_from_slice(&4_u16.to_le_bytes());
        fill.extend_from_slice(&4_u16.to_le_bytes());
        stream.extend_from_slice(&wrap_pdu(RDPGFX_CMDID_SOLIDFILL, &fill));

        // EndFrame frameId=7
        stream.extend_from_slice(&wrap_pdu(RDPGFX_CMDID_ENDFRAME, &7_u32.to_le_bytes()));

        let zgfx_pkt = wrap_zgfx_single_uncompressed(&stream);
        let replies = dvc.process(5, &zgfx_pkt).expect("process synthetic stream");
        assert_eq!(replies.len(), 1);

        let ack = ironrdp::core::encode_vec(replies[0].as_ref()).expect("encode ack");
        assert_eq!(
            u16::from_le_bytes([ack[0], ack[1]]),
            RDPGFX_CMDID_FRAMEACKNOWLEDGE
        );
        assert_eq!(u32::from_le_bytes([ack[12], ack[13], ack[14], ack[15]]), 7);
        assert_eq!(u32::from_le_bytes([ack[16], ack[17], ack[18], ack[19]]), 1);
        assert!(fb.has_pending_update());
        assert_eq!(fb.dimensions(), (4, 4));
    }
}
