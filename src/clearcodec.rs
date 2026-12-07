use std::collections::HashMap;

const CLEARCODEC_FLAG_GLYPH_INDEX: u8 = 0x01;
const CLEARCODEC_FLAG_GLYPH_HIT: u8 = 0x02;
const CLEARCODEC_FLAG_CACHE_RESET: u8 = 0x04;

const MAX_GLYPHS: usize = 4000;
const VBAR_CACHE_SLOTS: usize = 32_768;
const SHORT_VBAR_CACHE_SLOTS: usize = 16_384;

/// Stateful `[MS-RDPEGFX] 2.2.4.1` ClearCodec decoder supporting glyph caching,
/// residual RLE runs, horizontal V-bar bands (full + short caches), and raw/RLEX/NSCodec subcodecs.
#[derive(Debug)]
pub struct ClearCodecContext {
    glyph_cache: HashMap<u16, (usize, usize, Vec<u8>)>,
    vbar_cache: Vec<Vec<u8>>,
    short_vbar_cache: Vec<Vec<u8>>,
    vbar_cursor: usize,
    short_vbar_cursor: usize,
    scratch: Vec<u8>,
}

impl Default for ClearCodecContext {
    fn default() -> Self {
        Self::new()
    }
}

impl ClearCodecContext {
    pub fn new() -> Self {
        Self {
            glyph_cache: HashMap::with_capacity(256),
            vbar_cache: vec![Vec::new(); VBAR_CACHE_SLOTS],
            short_vbar_cache: vec![Vec::new(); SHORT_VBAR_CACHE_SLOTS],
            vbar_cursor: 0,
            short_vbar_cursor: 0,
            scratch: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.glyph_cache.clear();
        for slot in &mut self.vbar_cache {
            slot.clear();
        }
        for slot in &mut self.short_vbar_cache {
            slot.clear();
        }
        self.vbar_cursor = 0;
        self.short_vbar_cursor = 0;
    }

    /// Decodes a `CLEARCODEC_BITMAP_STREAM` targeting `(dst_x, dst_y, width, height)` inside an
    /// RGBA32 destination surface with pixel stride `dst_stride_px`.
    #[allow(clippy::too_many_arguments)]
    pub fn decode(
        &mut self,
        data: &[u8],
        width: usize,
        height: usize,
        dst_rgba: &mut [u8],
        dst_stride_px: usize,
        dst_x: usize,
        dst_y: usize,
    ) -> std::result::Result<(), String> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        if dst_x + width > dst_stride_px || dst_rgba.len() < (dst_y + height) * dst_stride_px * 4 {
            return Err("ClearCodec target rectangle exceeds destination surface bounds".to_owned());
        }
        if data.len() < 2 {
            return Err("Truncated ClearCodec stream header".to_owned());
        }

        let glyph_flags = data[0];
        let _seq_number = data[1];
        let mut pos = 2usize;

        if (glyph_flags & CLEARCODEC_FLAG_CACHE_RESET) != 0 {
            self.reset();
        }

        let has_glyph_index = (glyph_flags & CLEARCODEC_FLAG_GLYPH_INDEX) != 0;
        let is_glyph_hit = (glyph_flags & CLEARCODEC_FLAG_GLYPH_HIT) != 0;

        let glyph_index = if has_glyph_index {
            if pos + 2 > data.len() {
                return Err("Truncated ClearCodec glyphIndex".to_owned());
            }
            let idx = u16::from_le_bytes([data[pos], data[pos + 1]]);
            pos += 2;
            Some(idx)
        } else {
            None
        };

        if is_glyph_hit {
            let Some(idx) = glyph_index else {
                return Err("ClearCodec GLYPH_HIT without GLYPH_INDEX".to_owned());
            };
            let Some((gw, gh, cached)) = self.glyph_cache.get(&idx) else {
                return Err(format!("ClearCodec glyph cache miss for index {idx}"));
            };
            blit_rgba_block(
                cached,
                *gw,
                *gh,
                dst_rgba,
                dst_stride_px,
                dst_x,
                dst_y,
                width.min(*gw),
                height.min(*gh),
            );
            return Ok(());
        }

        if pos + 12 > data.len() {
            return Err("Truncated ClearCodec composite payload header".to_owned());
        }
        let residual_len =
            u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let bands_len = u32::from_le_bytes([
            data[pos + 4],
            data[pos + 5],
            data[pos + 6],
            data[pos + 7],
        ]) as usize;
        let subcodecs_len = u32::from_le_bytes([
            data[pos + 8],
            data[pos + 9],
            data[pos + 10],
            data[pos + 11],
        ]) as usize;
        pos += 12;

        let total_layers = residual_len
            .checked_add(bands_len)
            .and_then(|v| v.checked_add(subcodecs_len))
            .ok_or_else(|| "ClearCodec layer byte counts overflow".to_owned())?;
        if pos + total_layers > data.len() {
            return Err(format!(
                "ClearCodec layers truncated: need {}, have {}",
                total_layers,
                data.len().saturating_sub(pos)
            ));
        }

        let residual_slice = &data[pos..pos + residual_len];
        pos += residual_len;
        let bands_slice = &data[pos..pos + bands_len];
        pos += bands_len;
        let subcodecs_slice = &data[pos..pos + subcodecs_len];

        let needed = width * height * 4;
        self.scratch.resize(needed, 0);
        // Seed scratch with existing surface pixels when residual layer is omitted
        if residual_slice.is_empty() {
            copy_surface_to_scratch(
                dst_rgba,
                dst_stride_px,
                dst_x,
                dst_y,
                width,
                height,
                &mut self.scratch,
            );
        } else {
            decode_residual(residual_slice, width, height, &mut self.scratch)?;
        }

        if !bands_slice.is_empty() {
            decode_bands(
                bands_slice,
                width,
                height,
                &mut self.scratch,
                &mut self.vbar_cache,
                &mut self.short_vbar_cache,
                &mut self.vbar_cursor,
                &mut self.short_vbar_cursor,
            )?;
        }

        if !subcodecs_slice.is_empty() {
            decode_subcodecs(subcodecs_slice, width, height, &mut self.scratch)?;
        }

        blit_rgba_block(
            &self.scratch,
            width,
            height,
            dst_rgba,
            dst_stride_px,
            dst_x,
            dst_y,
            width,
            height,
        );

        if let Some(idx) = glyph_index {
            if self.glyph_cache.len() >= MAX_GLYPHS && !self.glyph_cache.contains_key(&idx) {
                if let Some(&evict_key) = self.glyph_cache.keys().next() {
                    self.glyph_cache.remove(&evict_key);
                }
            }
            self.glyph_cache
                .insert(idx, (width, height, self.scratch[..needed].to_vec()));
        }

        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_rgba_block(
    src: &[u8],
    src_w: usize,
    _src_h: usize,
    dst: &mut [u8],
    dst_stride_px: usize,
    dst_x: usize,
    dst_y: usize,
    copy_w: usize,
    copy_h: usize,
) {
    let row_bytes = copy_w * 4;
    for y in 0..copy_h {
        let s_off = y * src_w * 4;
        let d_off = ((dst_y + y) * dst_stride_px + dst_x) * 4;
        if s_off + row_bytes <= src.len() && d_off + row_bytes <= dst.len() {
            dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
        }
    }
}

fn copy_surface_to_scratch(
    src: &[u8],
    src_stride_px: usize,
    src_x: usize,
    src_y: usize,
    w: usize,
    h: usize,
    scratch: &mut [u8],
) {
    let row_bytes = w * 4;
    for y in 0..h {
        let s_off = ((src_y + y) * src_stride_px + src_x) * 4;
        let d_off = y * row_bytes;
        if s_off + row_bytes <= src.len() && d_off + row_bytes <= scratch.len() {
            scratch[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
        }
    }
}

fn read_run_length(src: &[u8], pos: &mut usize) -> std::result::Result<usize, String> {
    if *pos >= src.len() {
        return Err("Truncated ClearCodec runLengthFactor1".to_owned());
    }
    let rl1 = src[*pos];
    *pos += 1;
    if rl1 != 0xFF {
        return Ok(usize::from(rl1));
    }
    if *pos + 2 > src.len() {
        return Err("Truncated ClearCodec runLengthFactor2".to_owned());
    }
    let rl2 = u16::from_le_bytes([src[*pos], src[*pos + 1]]);
    *pos += 2;
    if rl2 != 0xFFFF {
        return Ok(usize::from(rl2));
    }
    if *pos + 4 > src.len() {
        return Err("Truncated ClearCodec runLengthFactor3".to_owned());
    }
    let rl3 = u32::from_le_bytes([src[*pos], src[*pos + 1], src[*pos + 2], src[*pos + 3]]);
    *pos += 4;
    Ok(rl3 as usize)
}

fn decode_residual(
    src: &[u8],
    width: usize,
    height: usize,
    dst_rgba: &mut [u8],
) -> std::result::Result<(), String> {
    let total_px = width * height;
    let mut px_idx = 0usize;
    let mut pos = 0usize;

    while pos < src.len() && px_idx < total_px {
        if pos + 3 > src.len() {
            return Err("Truncated ClearCodec residual BGR sample".to_owned());
        }
        let b = src[pos];
        let g = src[pos + 1];
        let r = src[pos + 2];
        pos += 3;
        let count = read_run_length(src, &mut pos)?;
        let end_px = (px_idx.saturating_add(count)).min(total_px);
        for p in px_idx..end_px {
            let off = p * 4;
            dst_rgba[off] = r;
            dst_rgba[off + 1] = g;
            dst_rgba[off + 2] = b;
            dst_rgba[off + 3] = 255;
        }
        px_idx = end_px;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_bands(
    src: &[u8],
    width: usize,
    height: usize,
    dst_rgba: &mut [u8],
    vbar_cache: &mut [Vec<u8>],
    short_vbar_cache: &mut [Vec<u8>],
    vbar_cursor: &mut usize,
    short_vbar_cursor: &mut usize,
) -> std::result::Result<(), String> {
    let mut pos = 0usize;
    let mut full_col: Vec<u8> = Vec::with_capacity(height * 4);

    while pos + 11 <= src.len() {
        let x_start = usize::from(u16::from_le_bytes([src[pos], src[pos + 1]]));
        let x_end = usize::from(u16::from_le_bytes([src[pos + 2], src[pos + 3]]));
        let y_start = usize::from(u16::from_le_bytes([src[pos + 4], src[pos + 5]]));
        let y_end = usize::from(u16::from_le_bytes([src[pos + 6], src[pos + 7]]));
        let b_bkg = src[pos + 8];
        let g_bkg = src[pos + 9];
        let r_bkg = src[pos + 10];
        pos += 11;

        if x_end < x_start || y_end < y_start || x_end >= width || y_end >= height {
            return Err("Invalid ClearCodec band bounds".to_owned());
        }
        let band_h = y_end - y_start + 1;

        for x in x_start..=x_end {
            if pos + 2 > src.len() {
                return Err("Truncated ClearCodec vBarHeader".to_owned());
            }
            let hdr = u16::from_le_bytes([src[pos], src[pos + 1]]);
            pos += 2;

            full_col.clear();
            if (hdr & 0x8000) != 0 {
                // VBAR_CACHE_HIT
                let idx = usize::from(hdr & 0x7FFF) % VBAR_CACHE_SLOTS;
                let cached = &vbar_cache[idx];
                let expected_bytes = band_h * 4;
                if cached.len() < expected_bytes {
                    full_col.resize(expected_bytes, 0);
                    let copy_n = cached.len().min(expected_bytes);
                    full_col[..copy_n].copy_from_slice(&cached[..copy_n]);
                } else {
                    full_col.extend_from_slice(&cached[..expected_bytes]);
                }
            } else if (hdr & 0xC000) == 0x4000 {
                // SHORT_VBAR_CACHE_HIT
                let idx = usize::from(hdr & 0x3FFF) % SHORT_VBAR_CACHE_SLOTS;
                if pos >= src.len() {
                    return Err("Truncated ClearCodec shortVBarYOn".to_owned());
                }
                let y_on = usize::from(src[pos]).min(band_h);
                pos += 1;

                for _ in 0..y_on {
                    full_col.extend_from_slice(&[r_bkg, g_bkg, b_bkg, 255]);
                }
                let short_px = &short_vbar_cache[idx];
                let short_px_count = (short_px.len() / 4).min(band_h.saturating_sub(y_on));
                full_col.extend_from_slice(&short_px[..short_px_count * 4]);
                for _ in (y_on + short_px_count)..band_h {
                    full_col.extend_from_slice(&[r_bkg, g_bkg, b_bkg, 255]);
                }

                vbar_cache[*vbar_cursor].clone_from(&full_col);
                *vbar_cursor = (*vbar_cursor + 1) % VBAR_CACHE_SLOTS;
            } else {
                // SHORT_VBAR_CACHE_MISS: low byte = shortVBarYOn, bits 8..13 = shortVBarYOff
                let y_on = usize::from(hdr & 0x00FF).min(band_h);
                let y_off = usize::from((hdr >> 8) & 0x003F).clamp(y_on, band_h);
                let pixel_count = y_off - y_on;
                let byte_count = pixel_count * 3;
                if pos + byte_count > src.len() {
                    return Err("Truncated ClearCodec shortVBarPixels".to_owned());
                }

                let short_slot = &mut short_vbar_cache[*short_vbar_cursor];
                short_slot.clear();
                short_slot.reserve(pixel_count * 4);
                for rgb in src[pos..pos + byte_count].chunks_exact(3) {
                    short_slot.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
                }
                pos += byte_count;
                *short_vbar_cursor = (*short_vbar_cursor + 1) % SHORT_VBAR_CACHE_SLOTS;

                for _ in 0..y_on {
                    full_col.extend_from_slice(&[r_bkg, g_bkg, b_bkg, 255]);
                }
                full_col.extend_from_slice(short_slot);
                for _ in y_off..band_h {
                    full_col.extend_from_slice(&[r_bkg, g_bkg, b_bkg, 255]);
                }

                vbar_cache[*vbar_cursor].clone_from(&full_col);
                *vbar_cursor = (*vbar_cursor + 1) % VBAR_CACHE_SLOTS;
            }

            for (row_offset, rgba) in full_col.chunks_exact(4).take(band_h).enumerate() {
                let dst_off = ((y_start + row_offset) * width + x) * 4;
                dst_rgba[dst_off..dst_off + 4].copy_from_slice(rgba);
            }
        }
    }
    Ok(())
}

fn decode_subcodecs(
    src: &[u8],
    width: usize,
    height: usize,
    dst_rgba: &mut [u8],
) -> std::result::Result<(), String> {
    let mut pos = 0usize;
    while pos + 13 <= src.len() {
        let x_start = usize::from(u16::from_le_bytes([src[pos], src[pos + 1]]));
        let y_start = usize::from(u16::from_le_bytes([src[pos + 2], src[pos + 3]]));
        let sub_w = usize::from(u16::from_le_bytes([src[pos + 4], src[pos + 5]]));
        let sub_h = usize::from(u16::from_le_bytes([src[pos + 6], src[pos + 7]]));
        let bmp_len = u32::from_le_bytes([
            src[pos + 8],
            src[pos + 9],
            src[pos + 10],
            src[pos + 11],
        ]) as usize;
        let subcodec_id = src[pos + 12];
        pos += 13;

        if pos + bmp_len > src.len() {
            return Err("Truncated ClearCodec subcodec payload".to_owned());
        }
        let payload = &src[pos..pos + bmp_len];
        pos += bmp_len;

        if x_start + sub_w > width || y_start + sub_h > height {
            return Err("ClearCodec subcodec rect exceeds bitmap bounds".to_owned());
        }
        if sub_w == 0 || sub_h == 0 {
            continue;
        }

        match subcodec_id {
            0 => {
                // Uncompressed BGR24
                let mut i = 0usize;
                for y in 0..sub_h {
                    for x in 0..sub_w {
                        if i + 3 > payload.len() {
                            return Err("Truncated ClearCodec raw subcodec pixels".to_owned());
                        }
                        let off = ((y_start + y) * width + (x_start + x)) * 4;
                        dst_rgba[off] = payload[i + 2];
                        dst_rgba[off + 1] = payload[i + 1];
                        dst_rgba[off + 2] = payload[i];
                        dst_rgba[off + 3] = 255;
                        i += 3;
                    }
                }
            }
            1 => {
                decode_nsc_subcodec(payload, sub_w, sub_h, dst_rgba, width, x_start, y_start)?;
            }
            2 => {
                decode_rlex_subcodec(payload, sub_w, sub_h, dst_rgba, width, x_start, y_start)?;
            }
            _ => {
                return Err(format!("Unsupported ClearCodec subcodec ID {subcodec_id}"));
            }
        }
    }
    Ok(())
}

fn decode_rlex_subcodec(
    src: &[u8],
    sub_w: usize,
    sub_h: usize,
    dst_rgba: &mut [u8],
    dst_stride_px: usize,
    dst_x: usize,
    dst_y: usize,
) -> std::result::Result<(), String> {
    if src.is_empty() {
        return Ok(());
    }
    let palette_count = usize::from(src[0]);
    if palette_count == 0 || src.len() < 1 + palette_count * 3 {
        return Err("Invalid ClearCodec RLEX palette".to_owned());
    }
    let mut palette = Vec::with_capacity(palette_count);
    for i in 0..palette_count {
        let p = 1 + i * 3;
        palette.push([src[p + 2], src[p + 1], src[p], 255]);
    }
    let stop_bits = if palette_count <= 2 {
        1u32
    } else {
        8 - ((palette_count - 1) as u8).leading_zeros()
    };
    let stop_mask = (1u8 << stop_bits.min(7)) - 1;

    let mut pos = 1 + palette_count * 3;
    let total_px = sub_w * sub_h;
    let mut px_idx = 0usize;

    while pos < src.len() && px_idx < total_px {
        let header = src[pos];
        pos += 1;
        let stop_index = usize::from(header & stop_mask);
        let suite_depth = usize::from(header >> stop_bits.min(7));
        let start_index = stop_index.saturating_sub(suite_depth);
        let run_len = read_run_length(src, &mut pos)?;

        let start_color = palette.get(start_index).copied().unwrap_or([0, 0, 0, 255]);
        let run_end = px_idx.saturating_add(run_len).min(total_px);
        while px_idx < run_end {
            let x = px_idx % sub_w;
            let y = px_idx / sub_w;
            let off = ((dst_y + y) * dst_stride_px + (dst_x + x)) * 4;
            dst_rgba[off..off + 4].copy_from_slice(&start_color);
            px_idx += 1;
        }
        for idx in (start_index + 1)..=stop_index {
            if px_idx >= total_px {
                break;
            }
            let color = palette.get(idx).copied().unwrap_or([0, 0, 0, 255]);
            let x = px_idx % sub_w;
            let y = px_idx / sub_w;
            let off = ((dst_y + y) * dst_stride_px + (dst_x + x)) * 4;
            dst_rgba[off..off + 4].copy_from_slice(&color);
            px_idx += 1;
        }
    }
    Ok(())
}

fn decode_nsc_subcodec(
    src: &[u8],
    sub_w: usize,
    sub_h: usize,
    dst_rgba: &mut [u8],
    dst_stride_px: usize,
    dst_x: usize,
    dst_y: usize,
) -> std::result::Result<(), String> {
    // [MS-RDPNSC] 2.2.2 NSCodec Bitmap Stream header (20 bytes)
    if src.len() < 20 {
        return Err("Truncated NSCodec subcodec header".to_owned());
    }
    let y_len = u32::from_le_bytes([src[0], src[1], src[2], src[3]]) as usize;
    let co_len = u32::from_le_bytes([src[4], src[5], src[6], src[7]]) as usize;
    let cg_len = u32::from_le_bytes([src[8], src[9], src[10], src[11]]) as usize;
    let _a_len = u32::from_le_bytes([src[12], src[13], src[14], src[15]]) as usize;
    let color_loss = src[16];
    let chroma_subsampling = src[17];

    let mut pos = 20usize;
    let planes_total = y_len
        .checked_add(co_len)
        .and_then(|v| v.checked_add(cg_len))
        .ok_or_else(|| "NSCodec plane sizes overflow".to_owned())?;
    if pos + planes_total > src.len() {
        return Err("Truncated NSCodec plane data".to_owned());
    }

    let y_raw = &src[pos..pos + y_len];
    pos += y_len;
    let co_raw = &src[pos..pos + co_len];
    pos += co_len;
    let cg_raw = &src[pos..pos + cg_len];

    let (cw, ch) = if chroma_subsampling != 0 {
        (sub_w.div_ceil(2), sub_h.div_ceil(2))
    } else {
        (sub_w, sub_h)
    };
    let rw = if chroma_subsampling != 0 {
        sub_w.div_ceil(2) * 2
    } else {
        sub_w
    };
    let rh = if chroma_subsampling != 0 {
        sub_h.div_ceil(2) * 2
    } else {
        sub_h
    };

    let y_plane = decode_nsc_rle_plane(y_raw, rw * rh)?;
    let co_plane = decode_nsc_rle_plane(co_raw, cw * ch)?;
    let cg_plane = decode_nsc_rle_plane(cg_raw, cw * ch)?;
    let shift = i32::from(color_loss.saturating_sub(1).min(7));

    for py in 0..sub_h {
        for px in 0..sub_w {
            let y_val = i32::from(y_plane[py * rw + px]);
            let (cx, cy) = if chroma_subsampling != 0 {
                (px / 2, py / 2)
            } else {
                (px, py)
            };
            let c_idx = cy * cw + cx;
            let co_val = i32::from(co_plane[c_idx] as i8) << shift;
            let cg_val = i32::from(cg_plane[c_idx] as i8) << shift;

            let r = (y_val + co_val - cg_val).clamp(0, 255) as u8;
            let g = (y_val + cg_val).clamp(0, 255) as u8;
            let b = (y_val - co_val - cg_val).clamp(0, 255) as u8;

            let off = ((dst_y + py) * dst_stride_px + (dst_x + px)) * 4;
            dst_rgba[off] = r;
            dst_rgba[off + 1] = g;
            dst_rgba[off + 2] = b;
            dst_rgba[off + 3] = 255;
        }
    }
    Ok(())
}

fn decode_nsc_rle_plane(src: &[u8], expected_len: usize) -> std::result::Result<Vec<u8>, String> {
    if expected_len == 0 {
        return Ok(Vec::new());
    }
    if src.len() >= expected_len {
        return Ok(src[..expected_len].to_vec());
    }
    let mut out = Vec::with_capacity(expected_len);
    let mut pos = 0usize;
    while pos < src.len() && out.len() < expected_len {
        let value = src[pos];
        pos += 1;
        if pos < src.len() && src[pos] == value {
            pos += 1;
            if pos >= src.len() {
                return Err("Truncated NSCodec RLE run length".to_owned());
            }
            let r1 = src[pos];
            pos += 1;
            let count = if r1 < 0xFF {
                usize::from(r1) + 2
            } else {
                if pos + 4 > src.len() {
                    return Err("Truncated NSCodec RLE extended run length".to_owned());
                }
                let r4 = u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]]);
                pos += 4;
                r4 as usize
            };
            let rem = expected_len - out.len();
            out.resize(out.len() + count.min(rem), value);
        } else {
            out.push(value);
        }
    }
    while out.len() < expected_len {
        out.push(0);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_residual_and_caches_and_replays_glyph() {
        let mut ctx = ClearCodecContext::new();
        // 2x2 rect, GLYPH_INDEX | residual of 4 pixels (BGR = 10, 20, 30 -> RGBA = 30, 20, 10, 255)
        let mut stream = Vec::new();
        stream.push(CLEARCODEC_FLAG_GLYPH_INDEX);
        stream.push(0); // seq
        stream.extend_from_slice(&42_u16.to_le_bytes()); // glyphIndex
        stream.extend_from_slice(&4_u32.to_le_bytes()); // residualByteCount
        stream.extend_from_slice(&0_u32.to_le_bytes()); // bandsByteCount
        stream.extend_from_slice(&0_u32.to_le_bytes()); // subcodecByteCount
        stream.extend_from_slice(&[10, 20, 30, 4]); // 4 pixels

        let mut surface = vec![0u8; 4 * 4 * 4];
        ctx.decode(&stream, 2, 2, &mut surface, 4, 1, 1)
            .expect("decode residual + store glyph");
        let off = (1 * 4 + 1) * 4;
        assert_eq!(&surface[off..off + 4], &[30, 20, 10, 255]);

        // Now replay glyph #42 via GLYPH_HIT at (0, 0)
        let mut hit = Vec::new();
        hit.push(CLEARCODEC_FLAG_GLYPH_INDEX | CLEARCODEC_FLAG_GLYPH_HIT);
        hit.push(1);
        hit.extend_from_slice(&42_u16.to_le_bytes());
        ctx.decode(&hit, 2, 2, &mut surface, 4, 0, 0)
            .expect("glyph hit");
        assert_eq!(&surface[0..4], &[30, 20, 10, 255]);
    }

    #[test]
    fn decodes_raw_subcodec_rect() {
        let mut ctx = ClearCodecContext::new();
        // 2x1 subcodec at (0,0) BGR = (5, 15, 25), (6, 16, 26)
        let mut sub = Vec::new();
        sub.extend_from_slice(&0_u16.to_le_bytes()); // xStart
        sub.extend_from_slice(&0_u16.to_le_bytes()); // yStart
        sub.extend_from_slice(&2_u16.to_le_bytes()); // w
        sub.extend_from_slice(&1_u16.to_le_bytes()); // h
        sub.extend_from_slice(&6_u32.to_le_bytes()); // bitmapByteCount
        sub.push(0); // raw BGR24 subcodec
        sub.extend_from_slice(&[5, 15, 25, 6, 16, 26]);

        let mut stream = vec![0u8, 0u8];
        stream.extend_from_slice(&0_u32.to_le_bytes());
        stream.extend_from_slice(&0_u32.to_le_bytes());
        stream.extend_from_slice(&(sub.len() as u32).to_le_bytes());
        stream.extend_from_slice(&sub);

        let mut surface = vec![0u8; 2 * 1 * 4];
        ctx.decode(&stream, 2, 1, &mut surface, 2, 0, 0)
            .expect("decode raw subcodec");
        assert_eq!(&surface[0..4], &[25, 15, 5, 255]);
        assert_eq!(&surface[4..8], &[26, 16, 6, 255]);
    }
}
