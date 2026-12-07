use std::sync::Arc;
use std::time::Duration;

use ironrdp::cliprdr::pdu::ClipboardPdu;
use ironrdp::cliprdr::CliprdrClient;
use ironrdp::connector::connection_activation::ConnectionActivationState;
use ironrdp::core::WriteBuf;
use ironrdp::displaycontrol::client::DisplayControlClient;
use ironrdp::displaycontrol::pdu::{DisplayControlPdu, MonitorLayoutEntry};
use ironrdp::dvc::{encode_dvc_messages, DvcMessage};
use ironrdp::graphics::image_processing::PixelFormat;
use ironrdp::pdu::geometry::InclusiveRectangle;
use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{ActiveStage, ActiveStageOutput};
use ironrdp::svc::{ChannelFlags, SvcMessage, SvcProcessorMessages};
use ironrdp_tokio::{single_sequence_step, FramedRead, FramedWrite};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::clipboard::{ClipAction, ClipboardSharedState};
use crate::connector::ConnectedSession;
use crate::error::Result;
use crate::monitors::{build_display_control_layout, MonitorInfo};
use crate::renderer::{DirtyRect, FramebufferSink};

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

/// Runs the active RDP session loop: decodes incoming server graphics/control PDUs,
/// handles dynamic display reactivation, processes clipboard messages, and forwards input.
pub async fn run_active_session(
    connected: ConnectedSession,
    mut cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    mut clip_rx: mpsc::UnboundedReceiver<ClipAction>,
    clipboard_state: Option<Arc<ClipboardSharedState>>,
    mut sink: Box<dyn FramebufferSink>,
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
    let mut sent_initial_full_frame = false;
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
                    let _ = handle_outputs(
                        &mut framed,
                        &mut image,
                        outputs,
                        sink.as_mut(),
                        &mut sent_initial_full_frame,
                    )
                    .await?;
                    break;
                };

                match cmd {
                    SessionCommand::Disconnect => {
                        info!("disconnect command received; shutting down RDP session");
                        let outputs = active_stage.graceful_shutdown()?;
                        let _ = handle_outputs(
                            &mut framed,
                            &mut image,
                            outputs,
                            sink.as_mut(),
                            &mut sent_initial_full_frame,
                        )
                        .await?;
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
                                    let (adj_w, adj_h) =
                                        MonitorLayoutEntry::adjust_display_size(width, height);
                                    if let Some(Ok(frame)) =
                                        active_stage.encode_resize(adj_w, adj_h, None, None)
                                    {
                                        framed.write_all(&frame).await?;
                                    }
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
                            let _ = handle_outputs(
                                &mut framed,
                                &mut image,
                                outputs,
                                sink.as_mut(),
                                &mut sent_initial_full_frame,
                            )
                            .await?;
                            break;
                        }
                        let outputs = active_stage.process_fastpath_input(&mut image, &events)?;
                        if handle_outputs(
                            &mut framed,
                            &mut image,
                            outputs,
                            sink.as_mut(),
                            &mut sent_initial_full_frame,
                        )
                        .await?
                        {
                            break;
                        }
                    }
                    SessionCommand::Resize { width, height } => {
                        let (adj_w, adj_h) = MonitorLayoutEntry::adjust_display_size(width, height);
                        if let Some(res) = active_stage.encode_resize(adj_w, adj_h, None, None) {
                            match res {
                                Ok(frame) => {
                                    info!(width = adj_w, height = adj_h, "sent dynamic display resize request");
                                    framed.write_all(&frame).await?;
                                }
                                Err(err) => {
                                    warn!(error = %err, "failed to encode dynamic resize PDU");
                                }
                            }
                        }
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
                            let channel_id = active_stage
                                .get_dvc::<DisplayControlClient>()
                                .and_then(|dvc| dvc.channel_id());
                            if let Some(channel_id) = channel_id {
                                let pdu: DisplayControlPdu = layout.into();
                                match encode_dvc_messages(
                                    channel_id,
                                    vec![Box::new(pdu) as DvcMessage],
                                    ChannelFlags::empty(),
                                ) {
                                    Ok(svc_msgs) => {
                                        let frame = active_stage.encode_dvc_messages(svc_msgs)?;
                                        info!(count = monitors.len(), "sent multi-monitor layout update");
                                        framed.write_all(&frame).await?;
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

            pdu_res = framed.read_pdu() => {
                let (action, payload) = match pdu_res {
                    Ok(pdu) => pdu,
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::UnexpectedEof {
                            sink.on_terminated("server closed connection (EOF)".to_owned());
                            break;
                        }
                        return Err(e.into());
                    }
                };

                let outputs = active_stage.process(&mut image, action, &payload)?;
                if handle_outputs(
                    &mut framed,
                    &mut image,
                    outputs,
                    sink.as_mut(),
                    &mut sent_initial_full_frame,
                )
                .await?
                {
                    break;
                }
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

async fn handle_outputs<S>(
    framed: &mut ironrdp_tokio::Framed<S>,
    image: &mut DecodedImage,
    outputs: Vec<ActiveStageOutput>,
    sink: &mut dyn FramebufferSink,
    sent_initial_full_frame: &mut bool,
) -> Result<bool>
where
    S: FramedRead + FramedWrite + Send + Sync,
{
    let mut dirty_bounds: Option<InclusiveRectangle> = None;
    let mut should_terminate = false;

    for output in outputs {
        match output {
            ActiveStageOutput::ResponseFrame(frame) => {
                framed.write_all(&frame).await?;
            }
            ActiveStageOutput::GraphicsUpdate(rect) => {
                debug!(?rect, "graphics update");
                dirty_bounds = Some(match dirty_bounds {
                    None => rect,
                    Some(prev) => InclusiveRectangle {
                        left: prev.left.min(rect.left),
                        top: prev.top.min(rect.top),
                        right: prev.right.max(rect.right),
                        bottom: prev.bottom.max(rect.bottom),
                    },
                });
            }
            ActiveStageOutput::PointerDefault
            | ActiveStageOutput::PointerHidden
            | ActiveStageOutput::PointerPosition { .. }
            | ActiveStageOutput::PointerBitmap(_) => {
                // Local PC cursor is used directly; ignore server pointer software updates.
            }
            ActiveStageOutput::DeactivateAll(mut connection_activation) => {
                info!("server initiated deactivation-reactivation (e.g. resolution change)");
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
                        *sent_initial_full_frame = false;
                        break;
                    }
                }
            }
            ActiveStageOutput::Terminate(reason) => {
                sink.on_terminated(format!("{reason:?}"));
                should_terminate = true;
            }
        }
    }

    if let Some(rect) = dirty_bounds {
        let full_w = usize::from(image.width());
        let full_h = usize::from(image.height());
        let x = usize::from(rect.left).min(full_w.saturating_sub(1));
        let y = usize::from(rect.top).min(full_h.saturating_sub(1));
        let right = usize::from(rect.right).min(full_w.saturating_sub(1));
        let bottom = usize::from(rect.bottom).min(full_h.saturating_sub(1));
        let w = right.saturating_sub(x) + 1;
        let h = bottom.saturating_sub(y) + 1;

        let dirty = if !*sent_initial_full_frame {
            *sent_initial_full_frame = true;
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
    }

    Ok(should_terminate)
}
