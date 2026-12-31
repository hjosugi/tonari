//! Headless client for checking a server: connects, decodes the video
//! without showing it, prints timings and throughput, and can send a short
//! input sequence or save a frame.

use std::cell::RefCell;
use std::net::IpAddr;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;
use gtk4::glib;

use crate::inputmap;
use crate::link::{Hello, Link, LinkEvent};
use crate::media;
use crate::proto::Msg;
use crate::receiver::{Receiver, ReceiverEvent};

#[derive(Clone)]
pub struct ProbeOptions {
    pub mirror: bool,
    pub monitor: Option<String>,
    pub tls: openssl::ssl::SslContext,
    pub port: u16,
    pub size: (u32, u32),
    pub refresh: f64,
    pub seconds: u64,
    pub drop_every: Option<u32>,
    pub snapshot: Option<std::path::PathBuf>,
    pub input_test: bool,
    pub keep: bool,
    /// Read the clock barcode drawn by examples/input-logger --clock.
    pub latency: bool,
}

struct State {
    started: Instant,
    ready_at: Option<Duration>,
    link: Option<Link>,
    receiver: Option<Receiver>,
    frames: u64,
    bytes: u64,
    rtts: Vec<f64>,
    keyframe_requests: u32,
    clock: Arc<Mutex<ClockFrames>>,
    calibration: Option<(f64, i64)>,
    result: Result<(), String>,
}

pub fn run(opts: ProbeOptions, host_ip: IpAddr, client_id: String) -> anyhow::Result<()> {
    gst::init()?;
    let main_loop = glib::MainLoop::new(None, false);
    let state = Rc::new(RefCell::new(State {
        started: Instant::now(),
        ready_at: None,
        link: None,
        receiver: None,
        frames: 0,
        bytes: 0,
        rtts: Vec::new(),
        keyframe_requests: 0,
        clock: Arc::default(),
        calibration: None,
        result: Ok(()),
    }));
    let hello = Hello {
        monitor: opts.monitor.clone(),
        list_only: false,
        clock: opts.latency,
        edge: false,
        hide_cursor: false,
        position: None,
        mirror: opts.mirror,
        width: opts.size.0,
        height: opts.size.1,
        refresh: opts.refresh,
        client_id,
    };
    let st = state.clone();
    let ml = main_loop.clone();
    let o = opts.clone();
    let link = Link::connect(&opts.tls, host_ip, opts.port, hello, move |ev| match ev {
        LinkEvent::Ready {
            repair,
            fec,
            codec,
            width,
            height,
            udp,
            video,
            ..
        } => {
            let mut s = st.borrow_mut();
            s.ready_at = Some(s.started.elapsed());
            println!(
                "ready after {} ms: {width}x{height} {codec}",
                s.ready_at.unwrap().as_millis()
            );
            println!("video FEC: {}", if fec { "on" } else { "off" });
            if let Some(link) = &s.link {
                println!("key exchange: {}", link.key_exchange());
            }
            let Some(codec) = media::codec(&codec) else {
                s.result = Err(format!("unknown codec {codec}"));
                ml.quit();
                return;
            };
            let sink = if o.latency {
                // NV12 in system memory: the first plane is luma, no conversion.
                "video/x-raw,format=NV12 ! appsink name=sink sync=false emit-signals=true max-buffers=2 drop=true"
            } else if o.snapshot.is_some() {
                "videoconvert ! video/x-raw,format=RGBA ! fakesink name=sink sync=false enable-last-sample=true"
            } else {
                "fakesink name=sink sync=false"
            };
            let st2 = Rc::downgrade(&st);
            let mut stream = crate::repair::Stream::new(video, repair, fec);
            if let Some(n) = o.drop_every {
                println!("simulating loss of every {n}th UDP datagram");
                stream.simulate_loss(n);
            }
            let receiver = Receiver::new(codec, &udp, stream, sink, move |ev| {
                let Some(s) = st2.upgrade() else { return };
                match ev {
                    ReceiverEvent::Repair { first, count } => {
                        if let Some(l) = &s.borrow().link {
                            l.send(&Msg::Repair { first, count });
                        }
                    }
                    ReceiverEvent::KeyframeNeeded => {
                        let s = s.borrow();
                        if let Some(l) = &s.link {
                            l.send(&Msg::Keyframe);
                        }
                        drop(s);
                        st2.upgrade().unwrap().borrow_mut().keyframe_requests += 1;
                    }
                    ReceiverEvent::Error(e) => eprintln!("video error: {e}"),
                }
            });
            if o.latency
                && let Ok(r) = &receiver
            {
                watch_clock(&r.sink, s.clock.clone());
            }
            match receiver.and_then(|r| r.start().map(|()| r)) {
                Ok(r) => s.receiver = Some(r),
                Err(e) => {
                    s.result = Err(format!("receiver: {e}"));
                    ml.quit();
                }
            }
            if o.input_test {
                let st3 = Rc::downgrade(&st);
                glib::timeout_add_local_once(Duration::from_millis(500), move || {
                    if let Some(s) = st3.upgrade()
                        && let Some(l) = &s.borrow().link
                    {
                        send_input_test(l, width, height);
                    }
                });
            }
        }
        LinkEvent::RoundTrip(ms, offset) => {
            let mut s = st.borrow_mut();
            s.rtts.push(ms);
            // The shortest exchange has the tightest bound on path asymmetry.
            if let Some(us) = offset
                && s.calibration.is_none_or(|(best, _)| ms < best)
            {
                s.calibration = Some((ms, us));
            }
        }
        LinkEvent::Screens(_)
        | LinkEvent::Layout(..)
        | LinkEvent::Clipboard(_)
        | LinkEvent::Files(..)
        | LinkEvent::ClipboardOwner { .. }
        | LinkEvent::ClipboardUnavailable => (),
        LinkEvent::Closed(reason) => {
            let mut s = st.borrow_mut();
            s.link = None;
            if reason != "goodbye" && reason != "done" && s.result.is_ok() {
                s.result = Err(format!("link closed: {reason}"));
            }
            ml.quit();
        }
    })?;
    state.borrow_mut().link = Some(link);

    // Sample throughput once a second; the first second after ready is
    // reported separately from the steady state.
    let st = state.clone();
    glib::timeout_add_local(Duration::from_secs(1), move || {
        let mut s = st.borrow_mut();
        let rtt = s.link.as_ref().and_then(Link::rtt_ms);
        if let Some((f, b)) = s.receiver.as_ref().map(Receiver::take_stats) {
            s.frames += f;
            s.bytes += b;
            println!(
                "{f:4} frames/s  {:6.2} Mbit/s  rtt {}",
                b as f64 * 8.0 / 1e6,
                rtt.map(|r| format!("{r:.1} ms")).unwrap_or("-".into())
            );
        }
        glib::ControlFlow::Continue
    });

    let st = state.clone();
    let ml = main_loop.clone();
    let keep = opts.keep;
    let snapshot = opts.snapshot.clone();
    glib::timeout_add_local_once(Duration::from_secs(opts.seconds), move || {
        let link = {
            let s = st.borrow();
            if let (Some(path), Some(r)) = (&snapshot, &s.receiver) {
                match save_snapshot(&r.sink, path) {
                    Ok(()) => println!("saved a frame to {}", path.display()),
                    Err(e) => eprintln!("snapshot: {e}"),
                }
            }
            s.link.clone()
        };
        match link {
            Some(l) if keep => l.close("done"),
            Some(l) => l.close_with_bye(),
            None => {}
        }
        // The deadline can run before the last one-second sampler. Account
        // for the remaining frames, including probes lasting just one second.
        let mut state = st.borrow_mut();
        if let Some(receiver) = state.receiver.take() {
            println!("video recovery: {}", receiver.recovery_stats());
            let (frames, bytes) = receiver.take_stats();
            state.frames += frames;
            state.bytes += bytes;
        }
        ml.quit();
    });

    main_loop.run();
    let s = state.borrow();
    let secs = opts.seconds as f64;
    let rtt = if s.rtts.is_empty() {
        "-".to_string()
    } else {
        let mut v = s.rtts.clone();
        v.sort_by(f64::total_cmp);
        format!(
            "median {:.1} ms, p95 {:.1} ms, max {:.1} ms",
            v[v.len() / 2],
            v[(v.len() * 95).div_ceil(100) - 1],
            v[v.len() - 1]
        )
    };
    println!(
        "summary: {} frames, {:.2} Mbit/s average, rtt {rtt}, keyframe requests {}",
        s.frames,
        s.bytes as f64 * 8.0 / 1e6 / secs,
        s.keyframe_requests
    );
    if let Err(e) = &s.result {
        anyhow::bail!("{e}");
    }
    anyhow::ensure!(s.ready_at.is_some(), "the server never became ready");
    anyhow::ensure!(s.frames > 0, "no video arrived");
    if !opts.latency {
        return Ok(());
    }
    let offset = match s.calibration {
        Some((ms, us)) => {
            println!(
                "clock: server minus client {:.3} ms, best rtt {ms:.3} ms",
                us as f64 / 1000.
            );
            us
        }
        None => anyhow::bail!("no clock reply: update the server or increase --seconds"),
    };
    let clock = s.clock.lock().unwrap();
    let mut lat = clock.latencies(offset);
    println!(
        "clock frames: {} unique, {} missing between reads",
        clock.samples.len(),
        clock.missing
    );
    anyhow::ensure!(
        !lat.is_empty(),
        "no usable clock samples: run the matching examples/input-logger --clock on the monitor"
    );
    lat.sort_by(f64::total_cmp);
    let pct = |p: f64| lat[((lat.len() - 1) as f64 * p).round() as usize];
    println!(
        "latency (app draws -> frame decoded here): p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms over {} frames",
        pct(0.5),
        pct(0.95),
        lat[lat.len() - 1],
        lat.len()
    );
    Ok(())
}

/// Move around, click, type "tonari" and press Enter.
fn send_input_test(link: &Link, w: u32, h: u32) {
    let (cx, cy) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
    for i in 0..=20 {
        let t = f64::from(i) / 20.0 * std::f64::consts::TAU;
        link.send(&Msg::Motion {
            x: cx + t.cos() * 100.0,
            y: cy + t.sin() * 100.0,
        });
    }
    link.send(&Msg::Motion { x: cx, y: cy });
    link.send(&Msg::Button {
        b: inputmap::BTN_LEFT,
        p: true,
    });
    link.send(&Msg::Button {
        b: inputmap::BTN_LEFT,
        p: false,
    });
    // t o n a r i, Enter (evdev codes)
    for k in [20u32, 24, 49, 30, 19, 23, 28] {
        link.send(&Msg::Key { k, p: true });
        link.send(&Msg::Key { k, p: false });
    }
    link.send(&Msg::ScrollDiscrete {
        a: inputmap::AXIS_VERTICAL,
        n: 1,
    });
    println!("sent the input test sequence");
}

#[derive(Default)]
struct ClockFrames {
    last: Option<u32>,
    missing: u64,
    samples: Vec<(i64, u32)>,
}

impl ClockFrames {
    fn record(&mut self, now_us: i64, (stamp, seq): (u32, u32)) {
        if let Some(prev) = self.last {
            let step = seq.wrapping_sub(prev) as i32;
            if step <= 0 {
                return; // keepalive or an older frame
            }
            self.missing += (step - 1) as u64;
        }
        self.last = Some(seq);
        self.samples.push((now_us, stamp));
    }

    // Apply the same calibration even to frames decoded before the first reply.
    fn latencies(&self, offset_us: i64) -> Vec<f64> {
        self.samples
            .iter()
            .filter_map(|&(us, stamp)| {
                let now = us.checked_add(offset_us)? / 1000;
                let age = (now as u32).wrapping_sub(stamp) as i32;
                (age.unsigned_abs() < 10_000).then_some(f64::from(age))
            })
            .collect()
    }
}

fn watch_clock(sink: &gst::Element, out: Arc<Mutex<ClockFrames>>) {
    sink.connect("new-sample", false, move |values| {
        let sink = values[0].get::<gst::Element>().ok()?;
        let sample = sink.emit_by_name::<Option<gst::Sample>>("pull-sample", &[])?;
        let now_us = glib::monotonic_time();
        if let (Some(caps), Some(buf)) = (sample.caps(), sample.buffer())
            && let Ok(info) = gst_video::VideoInfo::from_caps(caps)
            && let Ok(map) = buf.map_readable()
            && let Some(stamp) = read_clock(
                map.as_slice(),
                info.width() as usize,
                info.stride()[0] as usize,
                info.height() as usize,
            )
        {
            out.lock().unwrap().record(now_us, stamp);
        }
        Some(gst::FlowReturn::Ok.to_value())
    });
}

/// Sample the centres of the three rows painted by input-logger.
fn read_clock(y: &[u8], width: usize, stride: usize, height: usize) -> Option<(u32, u32)> {
    if width < 160 || height < 3 * width / 40 {
        return None;
    }
    let mut words = [0u32; 3];
    for (row, word) in words.iter_mut().enumerate() {
        let line = (2 * row + 1) * width / 80;
        for bit in 0..32 {
            let x = (2 * bit + 1) * width / 80;
            let luma = *y.get(line * stride + x)?;
            if (80..176).contains(&luma) {
                return None;
            }
            *word = *word << 1 | u32::from(luma >= 128);
        }
    }
    let [ms, seq, check] = words;
    (check == ms ^ seq ^ 0xa55a_f00f).then_some((ms, seq))
}

fn save_snapshot(sink: &gst::Element, path: &std::path::Path) -> anyhow::Result<()> {
    let sample = sink
        .property::<Option<gst::Sample>>("last-sample")
        .ok_or_else(|| anyhow::anyhow!("no frame yet"))?;
    let png = gst_video::convert_sample(
        &sample,
        &gst::Caps::builder("image/png").build(),
        Some(gst::ClockTime::from_seconds(5)),
    )?;
    let buf = png.buffer().ok_or_else(|| anyhow::anyhow!("empty png"))?;
    let map = buf.map_readable()?;
    std::fs::write(path, map.as_slice())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::read_clock;

    #[test]
    fn clock_barcode() {
        let (w, h) = (400usize, 40usize);
        let block = w / 40;
        let mut y = vec![128u8; w * h];
        let value: u32 = 0xA5C3_0F01;
        for (i, word) in [value, 42, value ^ 42 ^ 0xa55a_f00f]
            .into_iter()
            .enumerate()
        {
            for bit in 0..32 {
                let on = word >> (31 - bit) & 1 == 1;
                for row in i * block..(i + 1) * block {
                    for x in bit * block..(bit + 1) * block {
                        y[row * w + x] = if on { 235 } else { 16 };
                    }
                }
            }
        }
        assert_eq!(read_clock(&y, w, w, h), Some((value, 42)));
        y[block / 2 * w + block / 2] ^= 255;
        assert_eq!(read_clock(&y, w, w, h), None);
        assert_eq!(read_clock(&vec![128u8; w * h], w, w, h), None);
    }

    #[test]
    fn clock_offset_wrap_duplicates_and_skipped_draws() {
        let mut frames = super::ClockFrames::default();
        frames.record(1_003_000, (u32::MAX - 6, u32::MAX));
        frames.record(1_004_000, (u32::MAX - 6, u32::MAX));
        frames.record(1_031_000, (16, 1));
        assert_eq!(frames.missing, 1);
        assert_eq!(frames.latencies(-1_000_000), [10., 15.]);
        assert!(frames.latencies(10_000_000).is_empty());
    }
}
