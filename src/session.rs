use std::sync::Arc;
use std::time::{Duration, Instant};

use ironrdp::cliprdr::pdu::ClipboardPdu;
use ironrdp::cliprdr::CliprdrClient;
use ironrdp::connector::connection_activation::ConnectionActivationState;
use ironrdp::core::{decode_cursor, ReadCursor, WriteBuf};
use ironrdp::displaycontrol::pdu::MonitorLayoutEntry;
use ironrdp::graphics::image_processing::PixelFormat;
use ironrdp::pdu::bitmap::Compression;
use ironrdp::pdu::fast_path::{FastPathHeader, FastPathUpdate, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp::pdu::geometry::{InclusiveRectangle, Rectangle as _};
use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use ironrdp::pdu::rdp::capability_sets::{
    CodecId, CODEC_ID_NONE, CODEC_ID_QOI, CODEC_ID_QOIZ, CODEC_ID_REMOTEFX,
};
use ironrdp::pdu::surface_commands::{FrameAction, SurfaceCommand};
use ironrdp::pdu::Action;
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{ActiveStage, ActiveStageOutput};
use ironrdp::svc::{ChannelFlags, SvcMessage, SvcProcessorMessages};
use ironrdp_tokio::{single_sequence_step, FramedRead, FramedWrite};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::clipboard::{ClipAction, ClipboardSharedState};
use crate::connector::ConnectedSession;
use crate::dvc::RdpDvcManager;
use crate::error::Result;
use crate::monitors::{build_display_control_layout, MonitorInfo};
use crate::renderer::{DirtyRect, FramebufferSink};
use crate::telemetry::{session_log, SessionTelemetry};

const MAX_DRAIN_PDUS_PER_WAKE: usize = 64;
const FRAME_MARKER_SAFETY_FLUSH: Duration = Duration::from_millis(16);
const BITMAP_MICRO_BATCH_WINDOW: Duration = Duration::from_millis(4);
const BITMAP_FORCE_FLUSH_PDUS: u32 = 16;

/// Commands sent from the UI/clipboard subsystems into the active RDP session loop.
#[derive(Debug)]
pub enum SessionCommand {
    Input(Vec<FastPathInputEvent>),
    Resize { width: u32, height: u32 },
    SetMonitorLayout(Vec<MonitorInfo>),
    /// Immediately polls and flushes any recent local clipboard change before a remote Ctrl+V.
    SyncClipboardNow,
    /// Gracefully closes the active RDP session immediately.
    Disconnect,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct FastPathHint {
    codec_label: Option<&'static str>,
    saw_frame_begin: bool,
    saw_frame_end: bool,
    surface_has_pixels: bool,
}

/// Peeks a Fast-Path server frame without mutating IronRDP state so the session loop can:
/// 1) report the negotiated graphics codec (`RemoteFX`, `Surface 32-bit`, `RDP6 32-bit`, etc.)
/// 2) coalesce `FrameMarker(Begin..End)` strips cleanly instead of painting mid-frame stripes.
fn inspect_fastpath_frame(frame: &[u8]) -> FastPathHint {
    let mut hint = FastPathHint::default();
    let mut cursor = ReadCursor::new(frame);
    if decode_cursor::<FastPathHeader>(&mut cursor).is_err() {
        return hint;
    }
    let Ok(pdu) = decode_cursor::<FastPathUpdatePdu<'_>>(&mut cursor) else {
        return hint;
    };

    match pdu.update_code {
        UpdateCode::SurfaceCommands => {
            if pdu.fragmentation == Fragmentation::Single {
                if let Ok(FastPathUpdate::SurfaceCommands(cmds)) =
                    FastPathUpdate::decode_with_code(pdu.data, UpdateCode::SurfaceCommands)
                {
                    for cmd in cmds {
                        match cmd {
                            SurfaceCommand::FrameMarker(m) => match m.frame_action {
                                FrameAction::Begin => hint.saw_frame_begin = true,
                                FrameAction::End => hint.saw_frame_end = true,
                            },
                            SurfaceCommand::SetSurfaceBits(bits)
                            | SurfaceCommand::StreamSurfaceBits(bits) => {
                                hint.surface_has_pixels = true;
                                hint.codec_label = surface_codec_label(bits.extended_bitmap_data.codec_id);
                            }
                        }
                    }
                }
            } else if pdu.fragmentation == Fragmentation::First && pdu.data.len() >= 4 {
                let cmd_type = u16::from_le_bytes([pdu.data[0], pdu.data[1]]);
                if cmd_type == 0x0004 {
                    let action = u16::from_le_bytes([pdu.data[2], pdu.data[3]]);
                    if action == 0 {
                        hint.saw_frame_begin = true;
                    }
                } else if (cmd_type == 0x0001 || cmd_type == 0x0006) && pdu.data.len() >= 14 {
                    hint.surface_has_pixels = true;
                    hint.codec_label = surface_codec_label(pdu.data[13]);
                }
            }
        }
        UpdateCode::Bitmap => {
            if pdu.fragmentation == Fragmentation::Single {
                if let Ok(FastPathUpdate::Bitmap(bitmap)) =
                    FastPathUpdate::decode_with_code(pdu.data, UpdateCode::Bitmap)
                {
                    if let Some(first) = bitmap.rectangles.first() {
                        hint.codec_label = Some(if first.compression_flags.contains(Compression::BITMAP_COMPRESSION) {
                            if first.bits_per_pixel == 32 {
                                "RDP6 32-bit"
                            } else {
                                "RLE 16-bit"
                            }
                        } else {
                            "Raw Bitmap"
                        });
                    }
                }
            }
        }
        _ => {}
    }

    hint
}

fn surface_codec_label(codec_id: u8) -> Option<&'static str> {
    match CodecId::from_u8(codec_id) {
        Some(c) if c == CODEC_ID_REMOTEFX => Some("RemoteFX"),
        Some(c) if c == CODEC_ID_NONE => Some("Surface 32-bit"),
        Some(c) if c == CODEC_ID_QOI => Some("QOI"),
        Some(c) if c == CODEC_ID_QOIZ => Some("QOIZ"),
        _ => None,
    }
}

fn union_rect(
    acc: Option<InclusiveRectangle>,
    next: InclusiveRectangle,
) -> Option<InclusiveRectangle> {
    Some(match acc {
        None => next,
        Some(prev) => InclusiveRectangle {
            left: prev.left.min(next.left),
            top: prev.top.min(next.top),
            right: prev.right.max(next.right),
            bottom: prev.bottom.max(next.bottom),
        },
    })
}

struct FrameBatchState {
    in_frame_marker: bool,
    pending_dirty: Option<InclusiveRectangle>,
    flush_deadline: Option<tokio::time::Instant>,
    sent_initial_full_frame: bool,
    pdus_since_flush: u32,
}

impl FrameBatchState {
    fn new() -> Self {
        Self {
            in_frame_marker: false,
            pending_dirty: None,
            flush_deadline: None,
            sent_initial_full_frame: false,
            pdus_since_flush: 0,
        }
    }

    fn reset_on_reactivation(&mut self) {
        self.in_frame_marker = false;
        self.pending_dirty = None;
        self.flush_deadline = None;
        self.sent_initial_full_frame = false;
        self.pdus_since_flush = 0;
    }

    fn flush_to_sink(&mut self, image: &DecodedImage, sink: &mut dyn FramebufferSink) -> bool {
        self.flush_deadline = None;
        self.pdus_since_flush = 0;

        let Some(rect) = self.pending_dirty.take() else {
            return false;
        };

        let full_w = usize::from(image.width());
        let full_h = usize::from(image.height());
        if full_w == 0 || full_h == 0 {
            return false;
        }
        let x = usize::from(rect.left).min(full_w.saturating_sub(1));
        let y = usize::from(rect.top).min(full_h.saturating_sub(1));
        let right = usize::from(rect.right).min(full_w.saturating_sub(1));
        let bottom = usize::from(rect.bottom).min(full_h.saturating_sub(1));
        let w = right.saturating_sub(x) + 1;
        let h = bottom.saturating_sub(y) + 1;

        let dirty = if !self.sent_initial_full_frame {
            self.sent_initial_full_frame = true;
            None
        } else {
            Some(DirtyRect {
                x,
                y,
                width: w,
                height: h,
            })
        };

        sink.on_region(image.width(), image.height(), image.data(), dirty);
        true
    }
}

struct PerfStats {
    window_started: Instant,
    frames_flushed: u32,
    pdus_processed: u32,
    rx_bytes: usize,
    decode_time: Duration,
}

impl PerfStats {
    fn new() -> Self {
        Self {
            window_started: Instant::now(),
            frames_flushed: 0,
            pdus_processed: 0,
            rx_bytes: 0,
            decode_time: Duration::ZERO,
        }
    }

    fn maybe_log(&mut self, telemetry: &SessionTelemetry) {
        let elapsed = self.window_started.elapsed();
        if elapsed < Duration::from_secs(5) {
            return;
        }
        let (egfx_frames, egfx_us) = telemetry.take_egfx_perf_delta();
        let total_frames = u64::from(self.frames_flushed) + egfx_frames;
        if total_frames > 0 {
            let secs = elapsed.as_secs_f64().max(0.001);
            let fps = (total_frames as f64) / secs;
            let kbps = (self.rx_bytes as f64 / 1024.0) / secs;
            let total_decode_ms =
                (self.decode_time.as_secs_f64() * 1000.0) + (egfx_us as f64 / 1000.0);
            let avg_ms = total_decode_ms / (total_frames as f64);
            session_log(&format!(
                "Perf (5s): {fps:.1} fps, {} pdus, {kbps:.0} KB/s, avg_decode={avg_ms:.1}ms, codec={}",
                self.pdus_processed,
                telemetry.graphics_codec()
            ));
        }
        self.window_started = Instant::now();
        self.frames_flushed = 0;
        self.pdus_processed = 0;
        self.rx_bytes = 0;
        self.decode_time = Duration::ZERO;
    }
}

async fn wait_for_flush_deadline(deadline: Option<tokio::time::Instant>) {
    if let Some(d) = deadline {
        tokio::time::sleep_until(d).await;
    }
}

/// Runs the active RDP session loop: decodes incoming server graphics/control PDUs,
/// handles dynamic display reactivation, processes clipboard messages, and forwards input.
pub async fn run_active_session(
    connected: ConnectedSession,
    mut cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    mut clip_rx: mpsc::UnboundedReceiver<ClipAction>,
    clipboard_state: Option<Arc<ClipboardSharedState>>,
    mut sink: Box<dyn FramebufferSink>,
    telemetry: Arc<SessionTelemetry>,
) -> Result<()> {
    let ConnectedSession {
        mut framed,
        result,
        connect_rtt_ms: _,
    } = connected;

    let width = result.desktop_size.width;
    let height = result.desktop_size.height;
    let mut image = DecodedImage::new(PixelFormat::RgbA32, width, height);
    let mut active_stage = ActiveStage::new(result);
    let mut batch = FrameBatchState::new();
    let mut perf = PerfStats::new();
    let mut pending_writes: Vec<u8> = Vec::new();
    let mut clip_poll = tokio::time::interval(Duration::from_millis(200));
    clip_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;

            // Prioritize local input & control commands for crisp responsiveness
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    info!("command channel closed; shutting down RDP session");
                    let outputs = active_stage.graceful_shutdown()?;
                    let _ = process_outputs(
                        &mut framed,
                        &mut image,
                        outputs,
                        sink.as_mut(),
                        &mut batch,
                        &mut pending_writes,
                        false,
                        false,
                    )
                    .await?;
                    flush_writes(&mut framed, &mut pending_writes).await?;
                    break;
                };

                match cmd {
                    SessionCommand::Disconnect => {
                        info!("disconnect command received; shutting down RDP session");
                        let outputs = active_stage.graceful_shutdown()?;
                        let _ = process_outputs(
                            &mut framed,
                            &mut image,
                            outputs,
                            sink.as_mut(),
                            &mut batch,
                            &mut pending_writes,
                            false,
                            false,
                        )
                        .await?;
                        flush_writes(&mut framed, &mut pending_writes).await?;
                        break;
                    }
                    SessionCommand::Input(mut events) => {
                        let mut disconnect_requested = false;
                        // Coalesce any immediately queued input batches into a single FastPath write
                        while let Ok(next) = cmd_rx.try_recv() {
                            match next {
                                SessionCommand::Input(more) => events.extend(more),
                                SessionCommand::SyncClipboardNow => {
                                    if let Some(ref state) = clipboard_state {
                                        if let Some(formats) = state.poll_local_clipboard_change() {
                                            handle_clipboard_action(
                                                &mut active_stage,
                                                &mut framed,
                                                ClipAction::InitiateCopy(formats),
                                            )
                                            .await?;
                                        }
                                    }
                                }
                                SessionCommand::Resize { width, height } => {
                                    send_resize(&mut active_stage, &mut framed, width, height).await?;
                                }
                                SessionCommand::SetMonitorLayout(_) => {}
                                SessionCommand::Disconnect => {
                                    disconnect_requested = true;
                                    break;
                                }
                            }
                        }
                        if disconnect_requested {
                            info!("disconnect command received; shutting down RDP session");
                            let outputs = active_stage.graceful_shutdown()?;
                            let _ = process_outputs(
                                &mut framed,
                                &mut image,
                                outputs,
                                sink.as_mut(),
                                &mut batch,
                                &mut pending_writes,
                                false,
                                false,
                            )
                            .await?;
                            flush_writes(&mut framed, &mut pending_writes).await?;
                            break;
                        }
                        let outputs = active_stage.process_fastpath_input(&mut image, &events)?;
                        let terminate = process_outputs(
                            &mut framed,
                            &mut image,
                            outputs,
                            sink.as_mut(),
                            &mut batch,
                            &mut pending_writes,
                            false,
                            false,
                        )
                        .await?;
                        flush_writes(&mut framed, &mut pending_writes).await?;
                        batch.flush_to_sink(&image, sink.as_mut());
                        if terminate {
                            break;
                        }
                    }
                    SessionCommand::Resize { width, height } => {
                        send_resize(&mut active_stage, &mut framed, width, height).await?;
                    }
                    SessionCommand::SyncClipboardNow => {
                        if let Some(ref state) = clipboard_state {
                            if let Some(formats) = state.poll_local_clipboard_change() {
                                handle_clipboard_action(
                                    &mut active_stage,
                                    &mut framed,
                                    ClipAction::InitiateCopy(formats),
                                )
                                .await?;
                            }
                        }
                    }
                    SessionCommand::SetMonitorLayout(monitors) => {
                        if let Some(layout) = build_display_control_layout(&monitors) {
                            let encoded_msgs = active_stage
                                .get_svc_processor_mut::<RdpDvcManager>()
                                .and_then(|dvc| dvc.encode_monitor_layout(layout));
                            if let Some(res) = encoded_msgs {
                                match res {
                                    Ok(svc_msgs) => {
                                        let frame = active_stage.process_svc_processor_messages(
                                            SvcProcessorMessages::<RdpDvcManager>::new(svc_msgs),
                                        )?;
                                        info!(count = monitors.len(), "sent multi-monitor layout update");
                                        if !frame.is_empty() {
                                            framed.write_all(&frame).await?;
                                        }
                                    }
                                    Err(err) => {
                                        warn!(error = %err, "failed to encode multi-monitor layout");
                                    }
                                }
                            }
                        }
                    }
                }
            }

            Some(clip_action) = clip_rx.recv() => {
                handle_clipboard_action(&mut active_stage, &mut framed, clip_action).await?;
            }

            _ = clip_poll.tick(), if clipboard_state.is_some() => {
                if let Some(ref state) = clipboard_state {
                    if let Some(formats) = state.poll_local_clipboard_change() {
                        handle_clipboard_action(
                            &mut active_stage,
                            &mut framed,
                            ClipAction::InitiateCopy(formats),
                        )
                        .await?;
                    }
                }
            }

            _ = wait_for_flush_deadline(batch.flush_deadline), if batch.flush_deadline.is_some() => {
                batch.in_frame_marker = false;
                if batch.flush_to_sink(&image, sink.as_mut()) {
                    perf.frames_flushed += 1;
                }
                perf.maybe_log(&telemetry);
            }

            pdu_res = framed.read_pdu() => {
                let (mut action, mut payload) = match pdu_res {
                    Ok(pdu) => pdu,
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::UnexpectedEof {
                            sink.on_terminated("server closed connection (EOF)".to_owned());
                            break;
                        }
                        return Err(e.into());
                    }
                };

                let mut should_terminate = false;
                let mut frame_end_observed = false;
                let mut processed = 0usize;

                loop {
                    let is_fastpath = matches!(action, Action::FastPath);
                    let hint = if is_fastpath {
                        inspect_fastpath_frame(&payload)
                    } else {
                        FastPathHint::default()
                    };

                    if let Some(codec) = hint.codec_label {
                        telemetry.set_graphics_codec(codec);
                    }
                    if hint.saw_frame_begin {
                        batch.in_frame_marker = true;
                        batch.flush_deadline = Some(tokio::time::Instant::now() + FRAME_MARKER_SAFETY_FLUSH);
                    }
                    let ignore_empty_surface = is_fastpath
                        && (hint.saw_frame_begin || hint.saw_frame_end)
                        && !hint.surface_has_pixels;

                    perf.pdus_processed += 1;
                    perf.rx_bytes += payload.len();
                    let decode_started = Instant::now();
                    let outputs = active_stage.process(&mut image, action, &payload)?;
                    perf.decode_time += decode_started.elapsed();
                    if is_fastpath && !hint.saw_frame_begin {
                        let has_frame_ack = outputs.iter().any(|o| matches!(
                            o,
                            ActiveStageOutput::ResponseFrame(f) if !f.is_empty()
                        ));
                        if hint.saw_frame_end || has_frame_ack {
                            frame_end_observed = true;
                        }
                    } else if hint.saw_frame_end {
                        frame_end_observed = true;
                    }

                    if process_outputs(
                        &mut framed,
                        &mut image,
                        outputs,
                        sink.as_mut(),
                        &mut batch,
                        &mut pending_writes,
                        is_fastpath,
                        ignore_empty_surface,
                    )
                    .await?
                    {
                        should_terminate = true;
                        break;
                    }

                    processed += 1;
                    // Flush DVC acks (EGFX FrameAcknowledge, ECHO, RDPSND WaveConfirm) immediately
                    if frame_end_observed
                        || processed >= MAX_DRAIN_PDUS_PER_WAKE
                        || (!is_fastpath && !pending_writes.is_empty())
                    {
                        break;
                    }

                    // Drain any complete PDUs already buffered in TokioFramed without blocking
                    let ready = matches!(
                        ironrdp::pdu::find_size(framed.peek()),
                        Ok(Some(info)) if framed.peek().len() >= info.length
                    );
                    if !ready {
                        break;
                    }
                    match framed.read_pdu().await {
                        Ok((next_action, next_payload)) => {
                            action = next_action;
                            payload = next_payload;
                        }
                        Err(e) => {
                            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                                sink.on_terminated("server closed connection (EOF)".to_owned());
                                should_terminate = true;
                                break;
                            }
                            return Err(e.into());
                        }
                    }
                }

                flush_writes(&mut framed, &mut pending_writes).await?;

                if should_terminate {
                    break;
                }

                if frame_end_observed {
                    batch.in_frame_marker = false;
                    if batch.flush_to_sink(&image, sink.as_mut()) {
                        perf.frames_flushed += 1;
                    }
                } else if !batch.in_frame_marker && batch.pending_dirty.is_some() {
                    if !batch.sent_initial_full_frame || batch.pdus_since_flush >= BITMAP_FORCE_FLUSH_PDUS {
                        if batch.flush_to_sink(&image, sink.as_mut()) {
                            perf.frames_flushed += 1;
                        }
                    } else if batch.flush_deadline.is_none() {
                        batch.flush_deadline = Some(tokio::time::Instant::now() + BITMAP_MICRO_BATCH_WINDOW);
                    }
                }
                perf.maybe_log(&telemetry);
            }
        }
    }

    Ok(())
}

async fn flush_writes<S>(
    framed: &mut ironrdp_tokio::Framed<S>,
    pending_writes: &mut Vec<u8>,
) -> Result<()>
where
    S: FramedWrite + Send + Sync,
{
    if !pending_writes.is_empty() {
        framed.write_all(pending_writes).await?;
        pending_writes.clear();
    }
    Ok(())
}

async fn send_resize<S>(
    active_stage: &mut ActiveStage,
    framed: &mut ironrdp_tokio::Framed<S>,
    width: u32,
    height: u32,
) -> Result<()>
where
    S: FramedWrite + Send + Sync,
{
    let (adj_w, adj_h) = MonitorLayoutEntry::adjust_display_size(width, height);
    let encoded_msgs = active_stage
        .get_svc_processor_mut::<RdpDvcManager>()
        .and_then(|dvc| dvc.encode_single_primary_monitor(adj_w, adj_h));
    if let Some(res) = encoded_msgs {
        match res {
            Ok(svc_msgs) => {
                let frame = active_stage
                    .process_svc_processor_messages(SvcProcessorMessages::<RdpDvcManager>::new(svc_msgs))?;
                info!(width = adj_w, height = adj_h, "sent dynamic display resize request");
                if !frame.is_empty() {
                    framed.write_all(&frame).await?;
                }
            }
            Err(err) => {
                warn!(error = %err, "failed to encode dynamic resize PDU");
            }
        }
    }
    Ok(())
}

async fn handle_clipboard_action<S>(
    active_stage: &mut ActiveStage,
    framed: &mut ironrdp_tokio::Framed<S>,
    action: ClipAction,
) -> Result<()>
where
    S: FramedWrite + Send + Sync,
{
    let svc_messages = {
        let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() else {
            return Ok(());
        };

        match action {
            ClipAction::InitiateCopy(formats) => cliprdr.initiate_copy(&formats),
            ClipAction::FormatData(response) => cliprdr.submit_format_data(response),
            ClipAction::InitiatePaste(format) => cliprdr.initiate_paste(format),
            ClipAction::FileContentsResponse(response) => cliprdr.submit_file_contents(response),
            ClipAction::FileContentsRequest(request) => {
                let pdu = ClipboardPdu::FileContentsRequest(request);
                let msg = SvcMessage::from(pdu).with_flags(ChannelFlags::SHOW_PROTOCOL);
                Ok(SvcProcessorMessages::<CliprdrClient>::new(vec![msg]))
            }
        }
    };

    match svc_messages {
        Ok(messages) => {
            let frame = active_stage.process_svc_processor_messages(messages)?;
            if !frame.is_empty() {
                framed.write_all(&frame).await?;
            }
        }
        Err(err) => {
            warn!(error = %err, "failed to encode CLIPRDR message");
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn process_outputs<S>(
    framed: &mut ironrdp_tokio::Framed<S>,
    image: &mut DecodedImage,
    outputs: Vec<ActiveStageOutput>,
    sink: &mut dyn FramebufferSink,
    batch: &mut FrameBatchState,
    pending_writes: &mut Vec<u8>,
    _is_fastpath: bool,
    ignore_empty_surface: bool,
) -> Result<bool>
where
    S: FramedRead + FramedWrite + Send + Sync,
{
    let mut should_terminate = false;

    for output in outputs {
        match output {
            ActiveStageOutput::ResponseFrame(frame) => {
                if !frame.is_empty() {
                    pending_writes.extend_from_slice(&frame);
                }
            }
            ActiveStageOutput::GraphicsUpdate(rect) => {
                debug!(?rect, "graphics update");
                if ignore_empty_surface && rect == InclusiveRectangle::empty() {
                    continue;
                }
                batch.pending_dirty = union_rect(batch.pending_dirty.take(), rect);
                batch.pdus_since_flush = batch.pdus_since_flush.saturating_add(1);
            }
            ActiveStageOutput::PointerDefault
            | ActiveStageOutput::PointerHidden
            | ActiveStageOutput::PointerPosition { .. }
            | ActiveStageOutput::PointerBitmap(_) => {
                // Local PC cursor is used directly; ignore server pointer software updates.
            }
            ActiveStageOutput::DeactivateAll(mut connection_activation) => {
                info!("server initiated deactivation-reactivation (e.g. resolution change)");
                flush_writes(framed, pending_writes).await?;
                let mut buf = WriteBuf::new();
                loop {
                    single_sequence_step(framed, &mut *connection_activation, &mut buf).await?;
                    if let ConnectionActivationState::Finalized { desktop_size, .. } =
                        connection_activation.state
                    {
                        info!(
                            width = desktop_size.width,
                            height = desktop_size.height,
                            "reactivated session with updated desktop size"
                        );
                        *image = DecodedImage::new(
                            PixelFormat::RgbA32,
                            desktop_size.width,
                            desktop_size.height,
                        );
                        batch.reset_on_reactivation();
                        break;
                    }
                }
            }
            ActiveStageOutput::Terminate(reason) => {
                flush_writes(framed, pending_writes).await?;
                sink.on_terminated(format!("{reason:?}"));
                batch.pending_dirty = None;
                batch.flush_deadline = None;
                should_terminate = true;
            }
        }
    }

    Ok(should_terminate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp::core::{encode_vec, Encode as _};
    use ironrdp::pdu::fast_path::{EncryptionFlags, FastPathUpdate};
    use ironrdp::pdu::geometry::ExclusiveRectangle;
    use ironrdp::pdu::surface_commands::{
        ExtendedBitmapDataPdu, FrameMarkerPdu, SurfaceBitsPdu, SurfaceCommand,
    };

    #[test]
    fn inspects_fastpath_frame_markers_and_remotefx_codec() {
        let begin_update = FastPathUpdate::SurfaceCommands(vec![SurfaceCommand::FrameMarker(
            FrameMarkerPdu {
                frame_action: FrameAction::Begin,
                frame_id: Some(42),
            },
        )]);
        let begin_payload = encode_vec(&begin_update).expect("encode begin");
        let begin_fp_pdu = FastPathUpdatePdu {
            fragmentation: Fragmentation::Single,
            update_code: UpdateCode::SurfaceCommands,
            compression_flags: None,
            compression_type: None,
            data: &begin_payload,
        };
        let mut raw_begin = encode_vec(&FastPathHeader::new(
            EncryptionFlags::empty(),
            begin_fp_pdu.size(),
        ))
        .expect("hdr");
        raw_begin.extend_from_slice(&encode_vec(&begin_fp_pdu).expect("pdu"));

        let begin_hint = inspect_fastpath_frame(&raw_begin);
        assert!(begin_hint.saw_frame_begin);
        assert!(!begin_hint.saw_frame_end);
        assert!(!begin_hint.surface_has_pixels);

        let rfx_update = FastPathUpdate::SurfaceCommands(vec![
            SurfaceCommand::StreamSurfaceBits(SurfaceBitsPdu {
                destination: ExclusiveRectangle {
                    left: 0,
                    top: 0,
                    right: 64,
                    bottom: 64,
                },
                extended_bitmap_data: ExtendedBitmapDataPdu {
                    bpp: 32,
                    codec_id: 3, // CODEC_ID_REMOTEFX
                    width: 64,
                    height: 64,
                    header: None,
                    data: &[0xDE, 0xAD, 0xBE, 0xEF],
                },
            }),
            SurfaceCommand::FrameMarker(FrameMarkerPdu {
                frame_action: FrameAction::End,
                frame_id: Some(42),
            }),
        ]);
        let rfx_payload = encode_vec(&rfx_update).expect("encode rfx");
        let rfx_fp_pdu = FastPathUpdatePdu {
            fragmentation: Fragmentation::Single,
            update_code: UpdateCode::SurfaceCommands,
            compression_flags: None,
            compression_type: None,
            data: &rfx_payload,
        };
        let mut raw_rfx = encode_vec(&FastPathHeader::new(
            EncryptionFlags::empty(),
            rfx_fp_pdu.size(),
        ))
        .expect("hdr");
        raw_rfx.extend_from_slice(&encode_vec(&rfx_fp_pdu).expect("pdu"));

        let rfx_hint = inspect_fastpath_frame(&raw_rfx);
        assert_eq!(rfx_hint.codec_label, Some("RemoteFX"));
        assert!(rfx_hint.surface_has_pixels);
        assert!(rfx_hint.saw_frame_end);
    }

    #[test]
    fn merges_dirty_rectangles_to_bounding_union() {
        let a = InclusiveRectangle {
            left: 10,
            top: 20,
            right: 50,
            bottom: 60,
        };
        let b = InclusiveRectangle {
            left: 5,
            top: 30,
            right: 80,
            bottom: 40,
        };
        let merged = union_rect(union_rect(None, a), b).expect("merged");
        assert_eq!(
            merged,
            InclusiveRectangle {
                left: 5,
                top: 20,
                right: 80,
                bottom: 60,
            }
        );
    }
}
