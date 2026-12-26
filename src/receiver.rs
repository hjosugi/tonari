//! Receiving pipeline: RTP over UDP to decoded frames.

use std::net::UdpSocket;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gtk4::{gio, glib};

use crate::media::{self, Codec};

pub enum ReceiverEvent {
    Repair { first: u32, count: u8 },
    KeyframeNeeded,
    Error(String),
}

#[derive(Default)]
pub struct Counters {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    last_frame_us: AtomicU64,
    last_packet_us: AtomicU64,
    last_request_us: AtomicU64,
    simulated: AtomicU64,
    repaired: AtomicU64,
    fec_recovered: AtomicU64,
    missed: AtomicU64,
    requests: AtomicU64,
    request_enabled: AtomicBool,
    idle_requests: AtomicU64,
}

pub struct Receiver {
    pipeline: gst::Pipeline,
    pub sink: gst::Element,
    pub counters: Arc<Counters>,
    _bus_watch: gst::bus::BusWatchGuard,
    recovery: Option<glib::SourceId>,
    dispatch: glib::JoinHandle<()>,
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
        stream: crate::repair::Stream,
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

        let counters = Arc::new(Counters::default());
        counters
            .request_enabled
            .store(stream.supports_repair(), Ordering::Relaxed);
        let (tx, rx) = async_channel::bounded::<ReceiverEvent>(16);
        let dispatch = glib::spawn_future_local(async move {
            while let Ok(ev) = rx.recv().await {
                on_event(ev);
            }
        });

        let stream = std::sync::Mutex::new(stream);
        let socket = udp.try_clone()?;
        let c = counters.clone();
        let feedback = tx.clone();
        src.static_pad("src")
            .unwrap()
            .add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                move |pad, info| {
                    let Some(gst::PadProbeData::Buffer(buf)) = &mut info.data else {
                        return gst::PadProbeReturn::Drop;
                    };
                    // Nothing reaches the RTP parser until it has been authenticated,
                    // including packets read ahead while filling a sequence gap.
                    let batch = buf.map_readable().ok().and_then(|wire| {
                        let mut stream = stream.lock().ok()?;
                        let result = stream.receive(&wire, &socket, |first, count| {
                            if !c.request_enabled.load(Ordering::Relaxed) {
                                return false;
                            }
                            let sent = feedback
                                .try_send(ReceiverEvent::Repair { first, count })
                                .is_ok();
                            if sent {
                                c.requests.fetch_add(1, Ordering::Relaxed);
                            }
                            sent
                        });
                        if let Some(count) = stream.simulated_drops() {
                            c.simulated.store(count, Ordering::Relaxed);
                        }
                        result
                    });
                    let Some(batch) = batch else {
                        return gst::PadProbeReturn::Drop;
                    };
                    let now = glib::monotonic_time() as u64;
                    c.last_packet_us.store(now, Ordering::Relaxed);
                    if batch.recovered > 0 {
                        c.repaired
                            .fetch_add(batch.recovered.into(), Ordering::Relaxed);
                    }
                    if batch.fec_recovered > 0 {
                        c.fec_recovered
                            .fetch_add(batch.fec_recovered.into(), Ordering::Relaxed);
                    }
                    if batch.missed > 0 {
                        c.missed.fetch_add(batch.missed.into(), Ordering::Relaxed);
                        c.request(&feedback, now, false);
                    }
                    let clear = |packet| {
                        let mut clear = gst::Buffer::from_mut_slice(packet);
                        let dst = clear.get_mut().unwrap();
                        dst.set_pts(buf.pts());
                        dst.set_dts(buf.dts());
                        clear
                    };
                    // udpsrc pushes one buffer at a time. Feed any recovered
                    // prefix to the same downstream pad under the stream lock.
                    if !batch.earlier.is_empty() {
                        let Some(peer) = pad.peer() else {
                            return gst::PadProbeReturn::Drop;
                        };
                        for packet in batch.earlier {
                            if let Err(e) = peer.chain(clear(packet)) {
                                info.flow_res = Err(e);
                                return gst::PadProbeReturn::Handled;
                            }
                        }
                    }
                    *buf = clear(batch.packet);
                    gst::PadProbeReturn::Ok
                },
            )
            .ok_or_else(|| anyhow::anyhow!("cannot install video authentication"))?;

        let c = counters.clone();
        let ktx = tx.clone();
        src.static_pad("src").unwrap().add_probe(
            gst::PadProbeType::EVENT_UPSTREAM,
            move |_, info| {
                if let Some(gst::PadProbeData::Event(ev)) = &info.data
                    && ev
                        .structure()
                        .is_some_and(|s| s.name() == "GstForceKeyUnit")
                {
                    c.request(&ktx, glib::monotonic_time() as u64, false);
                    return gst::PadProbeReturn::Drop;
                }
                gst::PadProbeReturn::Ok
            },
        );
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
        let timer_tx = tx.clone();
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
        // Give a stalled decoder a faster retry while data keeps arriving.
        // Do not keep forcing expensive keyframes on a silent connection.
        let c = counters.clone();
        let start = glib::monotonic_time() as u64;
        let recovery = glib::timeout_add_local(Duration::from_millis(50), move || {
            let now = glib::monotonic_time() as u64;
            let frame = c.last_frame_us.load(Ordering::Relaxed).max(start);
            let packet = c.last_packet_us.load(Ordering::Relaxed);
            let last = c.last_request_us.load(Ordering::Relaxed);
            if needs_refresh(now, frame, packet, last) {
                c.request(&timer_tx, now, true);
            }
            glib::ControlFlow::Continue
        });
        Ok(Receiver {
            dispatch,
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

    pub fn has_recent_frame(&self) -> bool {
        let last = self.counters.last_frame_us.load(Ordering::Relaxed);
        last != 0 && (glib::monotonic_time() as u64).saturating_sub(last) < 250_000
    }

    pub fn enable_repair(&self, enabled: bool) {
        self.counters
            .request_enabled
            .store(enabled, Ordering::Relaxed);
    }

    pub fn packet_counts(&self) -> (u64, u64) {
        let c = &self.counters;
        (
            c.repaired.load(Ordering::Relaxed),
            c.missed.load(Ordering::Relaxed),
        )
    }

    pub fn recovery_stats(&self) -> String {
        let (repaired, missed) = self.packet_counts();
        let c = &self.counters;
        format!(
            "{} repair requests, {} packets recovered ({} via FEC), {} missing, {} timer keyframes, {} simulated drops",
            c.requests.load(Ordering::Relaxed),
            repaired,
            c.fec_recovered.load(Ordering::Relaxed),
            missed,
            c.idle_requests.load(Ordering::Relaxed),
            c.simulated.load(Ordering::Relaxed)
        )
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
        self.dispatch.abort();
        if let Some(source) = self.recovery.take() {
            source.remove();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Counters {
    // Gap, depayloader and watchdog can all report the same lost frame.
    // Match the host's keyframe rate limit across all three producers.
    fn request(&self, tx: &async_channel::Sender<ReceiverEvent>, now: u64, timer: bool) {
        let last = self.last_request_us.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < 150_000 {
            return;
        }
        if self
            .last_request_us
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
            && tx.try_send(ReceiverEvent::KeyframeNeeded).is_ok()
            && timer
        {
            self.idle_requests.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn needs_refresh(now: u64, frame: u64, packet: u64, request: u64) -> bool {
    let interval = if packet > frame && now.saturating_sub(packet) < 150_000 {
        180_000
    } else if request > frame {
        1_000_000
    } else {
        500_000
    };
    now.saturating_sub(frame.max(request)) >= interval
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recover_stuck_decoder_without_flooding_an_idle_peer() {
        assert!(!needs_refresh(600_000, 200_000, 190_000, 0));
        assert!(needs_refresh(700_000, 200_000, 190_000, 0));
        assert!(!needs_refresh(1_200_000, 200_000, 190_000, 700_000));
        assert!(needs_refresh(1_700_000, 200_000, 190_000, 700_000));
        assert!(needs_refresh(400_000, 200_000, 380_000, 0));
        assert!(!needs_refresh(400_000, 200_000, 380_000, 250_000));
        assert!(!needs_refresh(400_000, 400_001, 380_000, 0));
    }

    #[test]
    fn loss_and_decoder_requests_are_coalesced() {
        let counters = Counters::default();
        let (tx, rx) = async_channel::bounded(8);
        for now in [1, 7, 150_000, 150_001, 150_010] {
            counters.request(&tx, now, false);
        }
        assert_eq!(rx.len(), 2);
    }
}
