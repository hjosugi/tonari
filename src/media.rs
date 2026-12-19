//! GStreamer pipeline descriptions.
//!
//! Latency choices, in pipeline order:
//!
//! - sender: pipewiresrc takes mutter's DMA-BUFs (no valve: a valve sends
//!   RECONFIGURE upstream on every toggle and pipewiresrc answers that by
//!   reconnecting the stream, losing the frame it resends while the screen is
//!   static; pausing drops buffers in a pad probe instead); vapostproc converts to NV12
//!   on the GPU; the VA-API encoder runs CBR with no B-frames, one reference
//!   frame and a small coded picture buffer, so each frame leaves as soon as
//!   it is encoded and keyframes do not arrive as one long burst; RTP packets
//!   fit a 1280-byte tunnel MTU (WireGuard/Tailscale).
//! - receiver: no jitter buffer; after a loss the depayloader drops data until
//!   the next keyframe and asks for one; the VA-API decoder hands DMA-BUFs to
//!   GTK, and the sink draws a frame as soon as it arrives.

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

#[derive(Debug, Clone, PartialEq)]
pub struct SenderSettings {
    pub codec: Codec,
    pub bitrate_kbps: u32,
    pub fps: f64,
    /// 1 (best quality) to 7 (fastest).
    pub target_usage: u32,
    /// Resend the last frame this often when the screen is static, so a
    /// requested keyframe arrives quickly. 0 disables.
    pub keepalive_ms: u32,
    pub mirror_size: Option<(u32, u32)>,
}

pub fn sender_description(node_id: u32, s: &SenderSettings) -> String {
    let c = s.codec;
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
        "pipewiresrc name=src path={node_id} do-timestamp=true keepalive-time={keepalive} \
         ! queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream \
         ! vapostproc \
         ! video/x-raw(memory:VAMemory),format=NV12{scale} \
         ! {enc} name=enc rate-control=cbr bitrate={bitrate} cpb-size={cpb} b-frames=0 ref-frames=1 \
           key-int-max=1024 target-usage={tu} \
         ! {parse} config-interval=-1 \
         ! {pay} name=pay pt={pt} mtu={mtu} config-interval=-1{pay_extra} \
         ! fakesink name=sink signal-handoffs=true sync=false async=false enable-last-sample=false",
        keepalive = s.keepalive_ms,
        enc = c.encoder,
        bitrate = s.bitrate_kbps,
        cpb = cpb_kbit(s.bitrate_kbps, s.fps),
        tu = s.target_usage,
        parse = c.parser,
        pay = c.payloader,
        pt = RTP_PT,
        mtu = RTP_MTU,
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
    fn sender_is_low_latency() {
        let d = sender_description(
            42,
            &SenderSettings {
                codec: H264,
                bitrate_kbps: 20000,
                fps: 60.0,
                target_usage: 6,
                keepalive_ms: 100,
                mirror_size: None,
            },
        );
        for needle in [
            "path=42",
            "max-size-buffers=1",
            "leaky=downstream",
            "b-frames=0",
            "ref-frames=1",
            "rate-control=cbr",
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
                bitrate_kbps: 10000,
                fps: 60.0,
                target_usage: 6,
                keepalive_ms: 0,
                mirror_size: Some((1280, 720)),
            },
        );
        assert!(
            d.contains("width=1280,height=720")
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
