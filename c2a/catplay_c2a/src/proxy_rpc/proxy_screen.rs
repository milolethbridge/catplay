use async_trait::async_trait;
use catplay_carplay::{
    carplay_rx::AirPlayReceiverHandleRef,
    rtsp_frame::{RtspError, RtspResult},
    screen::rx::ScreenReceiverSink,
    video::{AvccConfigExtended, EncodedVideoFrame},
};
use catplay_util::AsyncShutdown;
use catplay_util::{mpsc, oneshot};
use log::warn;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::time::timeout;

/// RAII acknowledgement wrapper that decrements the bounded in-flight frame counter on send or drop.
pub struct FrameAck {
    tx: Option<oneshot::Sender<()>>,
    in_flight: Arc<AtomicUsize>,
}

impl FrameAck {
    fn new(tx: oneshot::Sender<()>, in_flight: Arc<AtomicUsize>) -> Self {
        Self {
            tx: Some(tx),
            in_flight,
        }
    }

    pub fn send(mut self, val: ()) -> Result<(), ()> {
        if let Some(tx) = self.tx.take() {
            tx.send(val)
        } else {
            Ok(())
        }
    }
}

impl Drop for FrameAck {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

pub enum ScreenProxyOp {
    IphoneConfig {
        config: AvccConfigExtended,
    },
    IphoneFrame {
        frame: EncodedVideoFrame,
        handle: AirPlayReceiverHandleRef,
        consumed: FrameAck,
    },
    IphoneStreamStart {
        handle: AirPlayReceiverHandleRef,
    },
    IphoneStreamFinish,
}

pub struct ScreenProxy {
    channel: mpsc::UnboundedSender<ScreenProxyOp>,
    handle: AirPlayReceiverHandleRef,
    in_flight: Arc<AtomicUsize>,
    dropped_in_burst: usize,
    last_warn: Option<Instant>,
}

impl ScreenProxy {
    const FRAME_CONSUMED_TIMEOUT: Duration = Duration::from_millis(500);
    const MAX_QUEUED_FRAMES: usize = 8;
    const WARN_INTERVAL: Duration = Duration::from_secs(2);

    pub fn new(handle: AirPlayReceiverHandleRef) -> (Self, mpsc::UnboundedReceiver<ScreenProxyOp>) {
        let channel = mpsc::unbounded();
        (Self::with_channel(handle, channel.0), channel.1)
    }

    pub fn with_channel(handle: AirPlayReceiverHandleRef, tx: mpsc::UnboundedSender<ScreenProxyOp>) -> Self {
        let _ = tx.unbounded_send(ScreenProxyOp::IphoneStreamStart { handle: handle.clone() });
        Self {
            channel: tx,
            handle,
            in_flight: Arc::new(AtomicUsize::new(0)),
            dropped_in_burst: 0,
            last_warn: None,
        }
    }

    fn should_warn(&mut self) -> bool {
        let now = Instant::now();
        match self.last_warn {
            Some(prev) if now.duration_since(prev) < Self::WARN_INTERVAL => false,
            _ => {
                self.last_warn = Some(now);
                true
            }
        }
    }
}

impl Drop for ScreenProxy {
    fn drop(&mut self) {
        let _ = self
            .channel
            .unbounded_send(ScreenProxyOp::IphoneStreamFinish);
    }
}

#[async_trait]
impl ScreenReceiverSink for ScreenProxy {
    async fn init(&mut self) -> RtspResult<()> {
        Ok(())
    }

    async fn set_avcc_config(&mut self, config: AvccConfigExtended) -> RtspResult<()> {
        let _ = self
            .channel
            .unbounded_send(ScreenProxyOp::IphoneConfig { config });
        Ok(())
    }

    async fn process_frame(&mut self, frame: EncodedVideoFrame) -> RtspResult<()> {
        if self.channel.is_closed() {
            return Err(RtspError::Closed);
        }

        // Bound in-flight frames to prevent unbounded RAM growth on 64 MB devices when the head unit stalls.
        let queued = self.in_flight.load(Ordering::Acquire);
        if queued >= Self::MAX_QUEUED_FRAMES {
            self.dropped_in_burst += 1;
            if self.dropped_in_burst == 1 {
                self.handle.request_keyframe();
            }
            if self.should_warn() {
                warn!(
                    "ScreenProxy queue full ({queued}/{}), dropped {} frames during head-unit backpressure",
                    Self::MAX_QUEUED_FRAMES,
                    self.dropped_in_burst
                );
            }
            return Ok(());
        }

        if self.dropped_in_burst > 0 {
            // Request a fresh IDR frame once backpressure clears so the head unit recovers cleanly.
            self.handle.request_keyframe();
            self.dropped_in_burst = 0;
        }

        let os = oneshot::channel();
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        let ack = FrameAck::new(os.0, self.in_flight.clone());

        if self
            .channel
            .unbounded_send(ScreenProxyOp::IphoneFrame {
                frame,
                handle: self.handle.clone(),
                consumed: ack,
            })
            .is_ok()
        {
            match timeout(Self::FRAME_CONSUMED_TIMEOUT, os.1).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    if self.channel.is_closed() {
                        warn!("ScreenProxy frame consumer dropped without ack (channel closed)");
                        return Err(RtspError::Closed);
                    }
                    warn!("ScreenProxy frame dropped without ack; keeping session alive");
                }
                Err(_) => {
                    if self.channel.is_closed() {
                        return Err(RtspError::Closed);
                    }
                    // Head unit temporarily stalled (e.g. reverse camera / OEM menu): do not tear down CarPlay.
                    if self.should_warn() {
                        warn!(
                            "ScreenProxy frame consumer stalled >{:?}; keeping CarPlay video session alive",
                            Self::FRAME_CONSUMED_TIMEOUT
                        );
                    }
                    self.handle.request_keyframe();
                }
            }
        } else {
            return Err(RtspError::Closed);
        }

        Ok(())
    }
}

impl AsyncShutdown for ScreenProxy {}
