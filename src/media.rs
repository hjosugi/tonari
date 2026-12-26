//! GStreamer pipeline descriptions.
//!
//! Latency choices, in pipeline order:
//!
//! - sender: pipewiresrc takes mutter's DMA-BUFs (no valve: a valve sends
//!   RECONFIGURE upstream on every toggle and pipewiresrc answers that by
//!   reconnecting the stream, losing the frame it resends while the screen is
//!   static; pausing drops buffers in a pad probe instead). Use the system
//!   clock: Mutter can pause and replace the PipeWire buffers during monitor
//!   layout changes, stalling a pipeline driven by the stream's clock.
//!   vapostproc converts to NV12
//!   on the GPU; the VA-API encoder uses no B-frames, one reference
//!   frame and a small coded picture buffer, so each frame leaves as soon as
//!   it is encoded and keyframes do not arrive as one long burst; RTP packets
//!   fit a 1280-byte tunnel MTU (WireGuard/Tailscale).
//! - receiver: only wait on a sequence gap. After unrecoverable loss, wait for
//!   a fresh keyframe; the VA-API decoder hands DMA-BUFs to
//!   GTK, and the sink draws a frame as soon as it arrives.

use std::time::{Duration, Instant};

/// Adapt the per-display bitrate, never the size or lifetime of the monitor.
pub struct RateControl {
    ceiling: u32,
    limit: u32,
    adaptive: bool,
    changed: bool,
    current: u32,
    baseline: Option<u32>,
    losses: u8,
    congested: u8,
    stable: u8,
    sampled: Instant,
}

impl RateControl {
    pub fn new(limit: u32) -> Self {
        Self {
            ceiling: limit,
            limit,
            adaptive: true,
            changed: false,
            current: limit,
            baseline: None,
            losses: 0,
            congested: 0,
            stable: 0,
            sampled: Instant::now(),
        }
    }

    pub fn configure(&mut self, max_kbps: u32, adaptive: bool) {
        let limit = if max_kbps == 0 {
            self.ceiling
        } else {
            max_kbps.clamp(500, self.ceiling)
        };
        if self.limit != limit || self.adaptive != adaptive {
            self.limit = limit;
            self.adaptive = adaptive;
            self.changed = true;
        }
    }

    pub fn loss(&mut self) {
        self.losses = self.losses.saturating_add(1);
    }

    // Feedback arrives with the regular one-second ping. A single slow
    // sample is not a reason to change the encoder's rate.
    pub fn sample(&mut self, now: Instant, rtt_ms: Option<u32>) -> Option<u32> {
        if now.duration_since(self.sampled) < Duration::from_millis(800) {
            return None;
        }
        self.sampled = now;
        if std::mem::take(&mut self.changed) {
            self.congested = 0;
            self.stable = 0;
            self.losses = 0;
            self.current = self.limit;
            return Some(self.current);
        }
        if !self.adaptive {
            return None;
        }
        let late = rtt_ms.is_some_and(|ms| {
            let base = self.baseline.get_or_insert(ms);
            *base = ms.min(*base);
            ms > base.saturating_add(30)
        });
        let losses = std::mem::take(&mut self.losses);
        if late || losses >= 3 {
            self.congested += 1;
            self.stable = 0;
        } else {
            self.congested = 0;
            self.stable = if losses == 0 {
                self.stable.saturating_add(1)
            } else {
                0
            };
        }
        let next = if self.congested >= 2 {
            self.congested = 0;
            let floor = (self.limit / 4).max(1500).min(self.limit);
            (self.current * 3 / 4).max(floor)
        } else if self.stable >= 5 {
            self.stable = 0;
            (self.current + self.limit / 10).min(self.limit)
        } else {
            return None;
        };
        if next == self.current {
            return None;
        }
        self.current = next;
        Some(next)
    }
}

pub const RTP_PT: u32 = 96;
pub const RTP_MTU: u32 = 1200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Codec {
    pub name: &'static str,
    pub encoding: &'static str,
    pub encoder: &'static str,
    pub parser: &'static str,
    pub payloader: &'static str,
    pub depayloader: &'static str,
    pub decoder: &'static str,
    pub sw_decoder: &'static str,
}

pub const H264: Codec = Codec {
    name: "h264",
    encoding: "H264",
    encoder: "vah264enc",
    parser: "h264parse",
    payloader: "rtph264pay",
    depayloader: "rtph264depay",
    decoder: "vah264dec",
    sw_decoder: "avdec_h264",
};

pub const H265: Codec = Codec {
    name: "h265",
    encoding: "H265",
    encoder: "vah265enc",
    parser: "h265parse",
    payloader: "rtph265pay",
    depayloader: "rtph265depay",
    decoder: "vah265dec",
    sw_decoder: "avdec_h265",
};

pub fn codec(name: &str) -> Option<Codec> {
    match name {
        "h264" => Some(H264),
        "h265" => Some(H265),
        _ => None,
    }
}

/// Coded picture buffer of about four frames.
pub fn cpb_kbit(bitrate_kbps: u32, fps: f64) -> u32 {
    ((f64::from(bitrate_kbps) * 4.0 / fps.max(1.0)) as u32).max(200)
}

#[derive(Debug, Copy, Clone, clap::ValueEnum)]
pub enum RateMode {
    Auto,
    Cbr,
    Vbr,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct EncoderSettings {
    pub target_usage: u32,
    pub vbr: bool,
}

impl EncoderSettings {
    pub fn detect(
        codec: Codec,
        usage: Option<u32>,
        mode: RateMode,
        adaptive: bool,
    ) -> anyhow::Result<Self> {
        use gstreamer::{ElementFactory, glib::EnumClass, prelude::*};
        let factory = ElementFactory::find(codec.encoder)
            .ok_or_else(|| anyhow::anyhow!("missing encoder {}", codec.encoder))?;
        let encoder = factory.create().build()?;
        // The VA plugin registers rate-control values per device. A plugin
        // version check alone cannot tell us whether VBR is supported.
        let vbr = encoder.find_property("target-percentage").is_some()
            && encoder
                .find_property("rate-control")
                .and_then(|p| EnumClass::with_type(p.value_type()))
                .is_some_and(|e| e.value_by_nick("vbr").is_some());
        Self::select(codec, factory.longname(), usage, mode, adaptive, vbr)
    }

    fn select(
        codec: Codec,
        name: &str,
        usage: Option<u32>,
        mode: RateMode,
        adaptive: bool,
        supports_vbr: bool,
    ) -> anyhow::Result<Self> {
        // On the Radeon H.264 encoder, preset 2 is substantially faster than
        // 6 at 1080p. Avoid padding small desktop updates to the CBR target.
        let radeon = codec == H264 && name.contains("AMD Radeon");
        let vbr = match mode {
            RateMode::Auto => radeon && adaptive && supports_vbr,
            RateMode::Cbr => false,
            RateMode::Vbr => {
                anyhow::ensure!(
                    supports_vbr,
                    "{name} does not support VBR with target-percentage"
                );
                true
            }
        };
        Ok(Self {
            target_usage: usage.unwrap_or(if radeon { 2 } else { 6 }).clamp(1, 7),
            vbr,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SenderSettings {
    pub fec: bool,
    pub codec: Codec,
    pub bitrate_kbps: u32,
    pub fps: f64,
    pub encoder: EncoderSettings,
    /// Resend the last frame this often when the screen is static, so a
    /// requested keyframe arrives quickly. 0 disables.
    pub keepalive_ms: u32,
    pub mirror_size: Option<(u32, u32)>,
}

pub fn sender_description(node_id: u32, s: &SenderSettings) -> String {
    let c = s.codec;
    let rate = if s.encoder.vbr {
        "vbr target-percentage=100"
    } else {
        "cbr"
    };
    let scale = s
        .mirror_size
        .map(|(w, h)| format!(",width={w},height={h},pixel-aspect-ratio=1/1"))
        .unwrap_or_default();
    let pay_extra = if c.name == "h264" {
        " aggregate-mode=zero-latency"
    } else {
        ""
    };
    format!(
        "pipewiresrc name=src path={node_id} provide-clock=false do-timestamp=true keepalive-time={keepalive} \
         ! queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream \
         ! vapostproc \
         ! video/x-raw(memory:VAMemory),format=NV12{scale} \
         ! {enc} name=enc rate-control={rate} bitrate={bitrate} cpb-size={cpb} b-frames=0 ref-frames=1 \
           key-int-max=1024 target-usage={tu} \
         ! {parse} config-interval=-1 \
         ! {pay} name=pay pt={pt} mtu={mtu} config-interval=-1{pay_extra} \
         ! fakesink name=sink signal-handoffs=true sync=false async=false enable-last-sample=false",
        keepalive = s.keepalive_ms,
        enc = c.encoder,
        bitrate = s.bitrate_kbps,
        cpb = cpb_kbit(s.bitrate_kbps, s.fps),
        tu = s.encoder.target_usage,
        parse = c.parser,
        pay = c.payloader,
        pt = RTP_PT,
        mtu = if s.fec { crate::fec::MTU } else { RTP_MTU },
    )
}

pub fn rtp_caps(c: Codec) -> String {
    format!(
        "application/x-rtp,media=video,clock-rate=90000,encoding-name={},payload={RTP_PT}",
        c.encoding
    )
}

pub fn receiver_description(c: Codec, decoder: &str, sink: &str) -> String {
    let convert = if decoder.starts_with("va") {
        ""
    } else {
        "! videoconvert "
    };
    format!(
        "udpsrc name=src caps=\"{caps}\" \
         ! {depay} name=depay request-keyframe=true wait-for-keyframe=true \
         ! {parse} \
         ! {decoder} name=dec max-errors=-1 \
         {convert}! {sink}",
        caps = rtp_caps(c),
        depay = c.depayloader,
        parse = c.parser,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_needs_sustained_pressure_and_recovers_gradually() {
        let mut rate = RateControl::new(10000);
        let start = rate.sampled;
        let at = |sec| start + Duration::from_secs(sec);
        for (sec, rtt) in [(1, 5), (2, 130), (3, 7), (4, 90)] {
            assert_eq!(rate.sample(at(sec), Some(rtt)), None);
        }
        assert_eq!(rate.sample(at(4), Some(140)), None);
        assert_eq!(rate.sample(at(5), Some(70)), Some(7500));
        for sec in 6..10 {
            assert_eq!(rate.sample(at(sec), Some(6)), None);
        }
        assert_eq!(rate.sample(at(10), Some(6)), Some(8500));
        for sec in 11..40 {
            for _ in 0..3 {
                rate.loss();
            }
            rate.sample(at(sec), None);
        }
        assert_eq!(rate.current, 2500);
        for sec in 40..120 {
            rate.sample(at(sec), Some(7));
        }
        assert_eq!(rate.current, 10000);
    }

    #[test]
    fn live_settings_cannot_exceed_the_server_limit() {
        let mut rate = RateControl::new(8000);
        let start = rate.sampled;
        rate.configure(5000, false);
        for sec in 1..6 {
            for _ in 0..5 {
                rate.loss();
            }
            rate.sample(start + Duration::from_secs(sec), Some(100));
            assert_eq!(rate.current, 5000);
        }
        rate.configure(u32::MAX, true);
        assert_eq!(
            rate.sample(start + Duration::from_secs(6), None),
            Some(8000)
        );
        rate.configure(1, true);
        assert_eq!(rate.sample(start + Duration::from_secs(7), None), Some(500));
        rate.configure(0, true);
        assert_eq!(
            rate.sample(start + Duration::from_secs(8), None),
            Some(8000)
        );
    }

    #[test]
    fn encoder_defaults_follow_the_device_and_respect_overrides() {
        use RateMode::*;
        let amd = "VA-API H.264 Encoder in AMD Radeon Graphics";
        let select = |name, user, mode, adaptive, vbr| {
            EncoderSettings::select(H264, name, user, mode, adaptive, vbr).unwrap()
        };
        let fast = select(amd, None, Auto, true, true);
        assert_eq!(fast.target_usage, 2);
        assert!(fast.vbr);
        assert!(!select(amd, None, Auto, true, false).vbr);
        assert!(!select(amd, None, Auto, false, true).vbr);
        assert_eq!(
            select(amd, Some(5), Cbr, true, true),
            EncoderSettings {
                target_usage: 5,
                vbr: false
            }
        );
        let original = EncoderSettings {
            target_usage: 6,
            vbr: false,
        };
        assert_eq!(select("Intel", None, Auto, true, true), original);
        assert_eq!(
            EncoderSettings::select(H265, amd, None, Auto, true, true).unwrap(),
            original
        );
        assert!(select("Intel", None, Vbr, true, true).vbr);
        assert!(EncoderSettings::select(H264, amd, None, Vbr, true, false).is_err());
    }

    #[test]
    fn sender_is_low_latency() {
        let d = sender_description(
            42,
            &SenderSettings {
                codec: H264,
                fec: false,
                bitrate_kbps: 20000,
                fps: 60.0,
                encoder: EncoderSettings {
                    target_usage: 6,
                    vbr: false,
                },
                keepalive_ms: 100,
                mirror_size: None,
            },
        );
        for needle in [
            "path=42",
            "provide-clock=false",
            "max-size-buffers=1",
            "leaky=downstream",
            "b-frames=0",
            "ref-frames=1",
            "rate-control=cbr",
            "target-usage=6",
            "bitrate=20000",
            "cpb-size=1333",
            "aggregate-mode=zero-latency",
            "mtu=1200",
            "sync=false",
            "keepalive-time=100",
        ] {
            assert!(d.contains(needle), "{needle} missing from {d}");
        }
        let d = sender_description(
            1,
            &SenderSettings {
                codec: H265,
                fec: true,
                bitrate_kbps: 10000,
                fps: 60.0,
                encoder: EncoderSettings {
                    target_usage: 2,
                    vbr: true,
                },
                keepalive_ms: 0,
                mirror_size: Some((1280, 720)),
            },
        );
        assert!(
            d.contains("width=1280,height=720")
                && d.contains("rate-control=vbr target-percentage=100")
                && d.contains("target-usage=2")
                && d.contains("mtu=1189")
                && d.contains("vah265enc")
                && d.contains("rtph265pay")
                && !d.contains("aggregate-mode")
        );
    }

    #[test]
    fn receiver() {
        let d = receiver_description(H264, "vah264dec", "fakesink");
        assert!(d.contains("encoding-name=H264") && d.contains("wait-for-keyframe=true"));
        assert!(!d.contains("videoconvert"));
        let d = receiver_description(H264, "avdec_h264", "fakesink");
        assert!(d.contains("! videoconvert ! fakesink"));
    }

    #[test]
    fn cpb() {
        assert_eq!(cpb_kbit(20000, 60.0), 1333);
        assert_eq!(cpb_kbit(1000, 60.0), 200);
        assert_eq!(codec("h265"), Some(H265));
        assert_eq!(codec("av1"), None);
    }
}
