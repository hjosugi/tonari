//! Receiving pipeline: RTP over UDP to decoded frames.

use std::net::UdpSocket;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gtk4::{gio, glib};

use crate::media::{self, Codec};

pub enum ReceiverEvent {
    KeyframeNeeded,
    Error(String),
}

#[derive(Default)]
pub struct Counters {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    last_frame_us: AtomicU64,
}

pub struct Receiver {
    pipeline: gst::Pipeline,
    pub sink: gst::Element,
    pub counters: Arc<Counters>,
    _bus_watch: gst::bus::BusWatchGuard,
    recovery: Option<glib::SourceId>,
}

pub fn pick_decoder(c: Codec) -> anyhow::Result<&'static str> {
    if gst::ElementFactory::find(c.decoder).is_some() {
        return Ok(c.decoder);
    }
    if gst::ElementFactory::find(c.sw_decoder).is_some() {
        log::warn!(
            "{} is missing; decoding on the CPU with {} (slower)",
            c.decoder,
            c.sw_decoder
        );
        return Ok(c.sw_decoder);
    }
    anyhow::bail!(
        "no decoder for {}: install the GStreamer VA plugin (or gst-libav)",
        c.name
    )
}

impl Receiver {
    /// `sink` is a pipeline fragment whose last element is named "sink".
    pub fn new(
        codec: Codec,
        udp: &UdpSocket,
        video: crate::crypto::Opener,
        sink: &str,
        on_event: impl Fn(ReceiverEvent) + 'static,
    ) -> anyhow::Result<Receiver> {
        let desc = media::receiver_description(codec, pick_decoder(codec)?, sink);
        log::debug!("receiver pipeline: {desc}");
        let pipeline = gst::parse::launch(&desc)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("not a pipeline"))?;
        let src = pipeline
            .by_name("src")
            .ok_or_else(|| anyhow::anyhow!("no src"))?;
        let fd: OwnedFd = udp.try_clone()?.into();
        src.set_property("socket", gio::Socket::from_fd(fd)?);

        // Authenticate before the first RTP parser sees a byte. The UDP
        // source pushes individual buffers; reject any unhandled buffer lists.
        let video = std::sync::Mutex::new(video);
        src.static_pad("src")
            .unwrap()
            .add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                move |_, info| {
                    let Some(gst::PadProbeData::Buffer(buf)) = &mut info.data else {
                        return gst::PadProbeReturn::Drop;
                    };
                    let packet = buf
                        .map_readable()
                        .ok()
                        .and_then(|wire| video.lock().ok()?.open(&wire));
                    let Some(packet) = packet else {
                        return gst::PadProbeReturn::Drop;
                    };
                    let mut clear = gst::Buffer::from_mut_slice(packet);
                    let dst = clear.get_mut().unwrap();
                    dst.set_pts(buf.pts());
                    dst.set_dts(buf.dts());
                    *buf = clear;
                    gst::PadProbeReturn::Ok
                },
            )
            .ok_or_else(|| anyhow::anyhow!("cannot install video authentication"))?;

        // Events from streaming threads hop to the main loop over a channel.
        let (tx, rx) = async_channel::unbounded::<ReceiverEvent>();
        let on_event = std::rc::Rc::new(on_event);
        {
            let on_event = on_event.clone();
            glib::spawn_future_local(async move {
                while let Ok(ev) = rx.recv().await {
                    on_event(ev);
                }
            });
        }
        let ktx = tx.clone();
        src.static_pad("src").unwrap().add_probe(
            gst::PadProbeType::EVENT_UPSTREAM,
            move |_, info| {
                if let Some(gst::PadProbeData::Event(ev)) = &info.data
                    && ev
                        .structure()
                        .is_some_and(|s| s.name() == "GstForceKeyUnit")
                {
                    let _ = ktx.try_send(ReceiverEvent::KeyframeNeeded);
                    return gst::PadProbeReturn::Drop;
                }
                gst::PadProbeReturn::Ok
            },
        );
        let counters = Arc::new(Counters::default());
        let c = counters.clone();
        let depay = pipeline
            .by_name("depay")
            .ok_or_else(|| anyhow::anyhow!("no depay"))?;
        depay
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(gst::PadProbeData::Buffer(buf)) = &info.data {
                    c.bytes.fetch_add(buf.size() as u64, Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            });
        // Only count frames which actually reached the decoder output.
        let c = counters.clone();
        pipeline
            .by_name("dec")
            .and_then(|dec| dec.static_pad("src"))
            .ok_or_else(|| anyhow::anyhow!("no decoder output"))?
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                c.frames.fetch_add(1, Ordering::Relaxed);
                c.last_frame_us
                    .store(glib::monotonic_time() as u64, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        let sink = pipeline
            .by_name("sink")
            .ok_or_else(|| anyhow::anyhow!("no sink"))?;
        let bus_watch = pipeline.bus().unwrap().add_watch_local(move |_, msg| {
            use gst::MessageView;
            match msg.view() {
                MessageView::Error(err) => {
                    let src = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
                    log::error!(
                        "receiver error from {src}: {} ({:?})",
                        err.error(),
                        err.debug()
                    );
                    let _ = tx.try_send(ReceiverEvent::Error(err.error().to_string()));
                }
                MessageView::Warning(w) => log::debug!("receiver warning: {}", w.error()),
                _ => {}
            }
            glib::ControlFlow::Continue
        })?;
        // A lost keyframe (including the first one) can leave the
        // depayloader waiting indefinitely. Even a static screen gets
        // keepalives every 100 ms. Retry without tearing down the session.
        let c = counters.clone();
        let mut last_request = glib::monotonic_time() as u64;
        let recovery = glib::timeout_add_local(Duration::from_millis(100), move || {
            let now = glib::monotonic_time() as u64;
            if needs_refresh(now, c.last_frame_us.load(Ordering::Relaxed), last_request) {
                last_request = now;
                on_event(ReceiverEvent::KeyframeNeeded);
            }
            glib::ControlFlow::Continue
        });
        Ok(Receiver {
            recovery: Some(recovery),
            pipeline,
            sink,
            counters,
            _bus_watch: bus_watch,
        })
    }

    pub fn start(&self) -> anyhow::Result<()> {
        self.pipeline.set_state(gst::State::Playing)?;
        Ok(())
    }

    pub fn take_stats(&self) -> (u64, u64) {
        (
            self.counters.frames.swap(0, Ordering::Relaxed),
            self.counters.bytes.swap(0, Ordering::Relaxed),
        )
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        if let Some(source) = self.recovery.take() {
            source.remove();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn needs_refresh(now: u64, last_frame: u64, last_request: u64) -> bool {
    now.saturating_sub(last_frame.max(last_request)) >= 500_000
}

#[cfg(test)]
mod tests {
    use super::needs_refresh;
    #[test]
    fn refresh_only_after_stall_and_rate_limited() {
        assert!(!needs_refresh(600_000, 200_000, 0));
        assert!(needs_refresh(700_000, 200_000, 0));
        assert!(!needs_refresh(800_000, 200_000, 700_000));
        assert!(needs_refresh(1_200_000, 0, 700_000));
        assert!(!needs_refresh(1_200_000, 1_200_001, 700_000));
    }
}
