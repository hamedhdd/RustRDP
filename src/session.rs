use ironrdp::graphics::image_processing::PixelFormat;
use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{ActiveStage, ActiveStageOutput};
use ironrdp_tokio::FramedWrite;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::connector::ConnectedSession;
use crate::error::Result;
use crate::renderer::{FrameSnapshot, FramebufferSink};

/// Runs the active RDP session loop: decodes incoming server graphics/control PDUs
/// and forwards outgoing client input events.
pub async fn run_active_session(
    connected: ConnectedSession,
    mut input_rx: mpsc::UnboundedReceiver<Vec<FastPathInputEvent>>,
    mut sink: Box<dyn FramebufferSink>,
) -> Result<()> {
    let ConnectedSession { mut framed, result } = connected;

    let width = result.desktop_size.width;
    let height = result.desktop_size.height;
    let mut image = DecodedImage::new(PixelFormat::RgbA32, width, height);
    let mut active_stage = ActiveStage::new(result);

    loop {
        tokio::select! {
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
                if handle_outputs(&mut framed, &image, outputs, sink.as_mut()).await? {
                    break;
                }
            }

            maybe_events = input_rx.recv() => {
                let Some(events) = maybe_events else {
                    info!("input channel closed; shutting down RDP session");
                    let outputs = active_stage.graceful_shutdown()?;
                    let _ = handle_outputs(&mut framed, &image, outputs, sink.as_mut()).await?;
                    break;
                };

                let outputs = active_stage.process_fastpath_input(&mut image, &events)?;
                if handle_outputs(&mut framed, &image, outputs, sink.as_mut()).await? {
                    break;
                }
            }
        }
    }

    Ok(())
}

async fn handle_outputs<S>(
    framed: &mut ironrdp_tokio::Framed<S>,
    image: &DecodedImage,
    outputs: Vec<ActiveStageOutput>,
    sink: &mut dyn FramebufferSink,
) -> Result<bool>
where
    S: FramedWrite + Send + Sync,
{
    let mut graphics_dirty = false;
    let mut should_terminate = false;

    for output in outputs {
        match output {
            ActiveStageOutput::ResponseFrame(frame) => {
                framed.write_all(&frame).await?;
            }
            ActiveStageOutput::GraphicsUpdate(rect) => {
                debug!(?rect, "graphics update");
                graphics_dirty = true;
            }
            ActiveStageOutput::PointerDefault
            | ActiveStageOutput::PointerHidden
            | ActiveStageOutput::PointerPosition { .. }
            | ActiveStageOutput::PointerBitmap(_) => {
                graphics_dirty = true;
            }
            ActiveStageOutput::DeactivateAll(mut connection_activation) => {
                warn!("server requested DeactivateAll (session reactivation not implemented)");
                let _ = &mut connection_activation;
                should_terminate = true;
            }
            ActiveStageOutput::Terminate(reason) => {
                sink.on_terminated(format!("{reason:?}"));
                should_terminate = true;
            }
        }
    }

    if graphics_dirty {
        sink.on_frame(FrameSnapshot {
            width: image.width(),
            height: image.height(),
            rgba: image.data().to_vec(),
        });
    }

    Ok(should_terminate)
}
