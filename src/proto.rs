//! Wire protocol shared by the server and the clients.
//!
//! The control channel is a TLS 1.3 connection carrying newline-delimited JSON
//! objects tagged by `"t"`. Video travels separately as encrypted RTP over UDP. Before
//! the server sends video, the client proves it owns its UDP port by sending
//! "punch" datagrams carrying the nonce from the server's welcome. The punches
//! also keep the client's firewall conntrack entry open while the screen is
//! static.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 2;
pub const DEFAULT_PORT: u16 = 7290;
pub const PUNCH_MAGIC: &[u8] = b"TONARI2 ";
pub const MAX_LINE: usize = 64 * 1024;

/// Additional network filter, independent of mutual TLS. Loopback is deliberately not here: on a
/// shared machine another user could connect to 127.0.0.1 and type into this
/// session. Add it with `--allow 127.0.0.1` for local testing.
pub const DEFAULT_ALLOWED: &[&str] = &["100.64.0.0/10", "fd7a:115c:a1e0::/48"];

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}
impl Side {
    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }
}

/// Half-open logical coordinates, before converting to stream pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn valid(self) -> bool {
        (1..=65536).contains(&self.w)
            && (1..=65536).contains(&self.h)
            && self.x.unsigned_abs() <= 1_000_000
            && self.y.unsigned_abs() <= 1_000_000
    }

    pub fn overlaps(self, b: Self) -> bool {
        self.x < b.x + b.w && b.x < self.x + self.w && self.y < b.y + b.h && b.y < self.y + self.h
    }

    pub fn adjacent_to(self, other: Self) -> Option<Side> {
        if self.y < other.y + other.h && other.y < self.y + self.h {
            if self.x + self.w == other.x {
                return Some(Side::Left);
            }
            if other.x + other.w == self.x {
                return Some(Side::Right);
            }
        }
        if self.x < other.x + other.w && other.x < self.x + self.w {
            if self.y + self.h == other.y {
                return Some(Side::Top);
            }
            if other.y + other.h == self.y {
                return Some(Side::Bottom);
            }
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screen {
    pub connector: String,
    pub area: Rect,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

pub fn valid_connector(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

pub fn valid_screens(screens: &[Screen]) -> bool {
    screens.len() <= 64
        && screens.iter().enumerate().all(|(i, s)| {
            valid_connector(&s.connector)
                && s.area.valid()
                && (1..=65536).contains(&s.width)
                && (1..=65536).contains(&s.height)
                && !screens[..i].iter().any(|t| {
                    t.connector == s.connector
                        || t.area.overlaps(s.area)
                        || (s.primary && t.primary)
                })
        })
}

/// The new virtual output and the physical outputs that accept input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Desktop {
    pub view: Rect,
    pub screens: Vec<Screen>,
}

impl Desktop {
    pub fn valid(&self) -> bool {
        self.view.valid()
            && valid_screens(&self.screens)
            && self.screens.iter().all(|s| !s.area.overlaps(self.view))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "t")]
pub enum Msg {
    // client -> server
    /// Ask for a virtual monitor of `w` x `h` pixels at `hz`. `id` is stable
    /// per client so a reconnect gets its monitor back.
    #[serde(rename = "hello")]
    Hello {
        v: u32,
        w: u32,
        h: u32,
        hz: f64,
        #[serde(default)]
        id: String,
        /// The viewer draws its own pointer. Older senders still embed theirs.
        #[serde(default)]
        hide_cursor: bool,
        #[serde(default)]
        position: Option<Side>,
        /// Exact connector requested for a mirror or the origin of an extension.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monitor: Option<String>,
        #[serde(default)]
        edge: bool,
        #[serde(default)]
        repair: bool,
        #[serde(default)]
        fec: bool,
        #[serde(default)]
        mirror: bool,
        /// The viewer takes folders, and files only when they are pasted.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        on_demand: bool,
    },
    /// Absolute pointer position in stream pixels.
    #[serde(rename = "m")]
    Motion { x: f64, y: f64 },
    /// Position on the explicitly permitted physical monitor during extension.
    #[serde(rename = "primary-motion")]
    PrimaryMotion { x: f64, y: f64 },
    #[serde(rename = "screen-motion")]
    ScreenMotion { monitor: String, x: f64, y: f64 },
    /// Pointer button, evdev code.
    #[serde(rename = "b")]
    Button { b: u32, p: bool },
    /// Key, evdev code.
    #[serde(rename = "k")]
    Key { k: u32, p: bool },
    /// Smooth scroll with mutter's axis flags.
    #[serde(rename = "s")]
    Scroll { dx: f64, dy: f64, f: u32 },
    /// Discrete scroll: axis 0 vertical, 1 horizontal.
    #[serde(rename = "sd")]
    ScrollDiscrete { a: u32, n: i32 },
    #[serde(rename = "kf")]
    Keyframe,
    /// Per-viewer quality limit in kbit/s. Zero selects the server limit.
    #[serde(rename = "video-settings")]
    VideoSettings { max_kbps: u32, adaptive: bool },
    /// Request a short run of sealed video datagrams from this TLS session.
    #[serde(rename = "repair")]
    Repair { first: u32, count: u8 },
    #[serde(rename = "pause")]
    Pause,
    /// Operate the physical display while the local viewer stays minimized.
    #[serde(rename = "input-only")]
    InputOnly,
    #[serde(rename = "resume")]
    Resume,
    #[serde(rename = "ping")]
    Ping {
        id: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        clock: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rtt_ms: Option<u32>,
    },
    /// Remove the virtual monitor now instead of after the grace period.
    #[serde(rename = "bye")]
    Bye,
    // server -> client
    #[serde(rename = "welcome")]
    Welcome {
        v: u32,
        nonce: String,
        udp: u16,
        #[serde(default)]
        allow_mirror: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        screens: Option<Vec<Screen>>,
    },
    #[serde(rename = "ready")]
    Ready {
        codec: String,
        #[serde(default)]
        position: Option<Side>,
        /// Exact connector requested for a mirror or the origin of an extension.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monitor: Option<String>,
        w: u32,
        h: u32,
        #[serde(default)]
        clipboard: bool,
        #[serde(default)]
        files: bool,
        /// The host takes folders, and files only when they are pasted.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        on_demand: bool,
        #[serde(default)]
        cursor: bool,
        #[serde(default)]
        input_only: bool,
        #[serde(default)]
        max_kbps: u32,
        #[serde(default)]
        repair: bool,
        #[serde(default)]
        fec: bool,
        #[serde(default)]
        mirror: bool,
    },
    #[serde(rename = "layout")]
    Layout {
        side: Option<Side>,
        width: u32,
        height: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        desktop: Option<Desktop>,
    },
    #[serde(rename = "screens")]
    Screens { screens: Vec<Screen> },
    #[serde(rename = "clip-focus")]
    ClipboardFocus { active: bool },
    /// Server -> client: something on the host was copied or cut. A paste must
    /// not replace it with the older copy on the client.
    #[serde(rename = "clip-owner")]
    ClipboardOwner {
        /// Nothing took its place: the clipboard was emptied.
        #[serde(default)]
        cleared: bool,
        /// It happened while the viewer did not share this clipboard, so the
        /// viewer cannot tell whether its own copy came before or after.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        away: bool,
        /// Files were copied, and this host does not hand files over.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        refused: bool,
    },
    #[serde(rename = "files")]
    Files { id: u64, op: crate::files::Op },
    #[serde(rename = "clip")]
    Clipboard { chunk: crate::clipboard::Chunk },
    #[serde(rename = "pong")]
    Pong {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clock_us: Option<i64>,
    },
    #[serde(rename = "error")]
    Error { msg: String },
}

#[derive(Debug, PartialEq)]
pub struct ProtocolError(pub String);

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtocolError {}

pub fn encode(msg: &Msg) -> Vec<u8> {
    let mut out = serde_json::to_vec(msg).expect("messages always serialize");
    out.push(b'\n');
    out
}

/// Splits a byte stream into messages. Unknown message types are skipped so
/// newer peers can add messages without breaking older ones.
#[derive(Default)]
pub struct LineReader {
    buf: Vec<u8>,
}

impl LineReader {
    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<Msg>, ProtocolError> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(pos) = self.buf[start..].iter().position(|&b| b == b'\n') {
            if pos > MAX_LINE {
                return Err(ProtocolError("line too long".into()));
            }
            let line = &self.buf[start..start + pos];
            start += pos + 1;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice::<Msg>(line) {
                Ok(msg) => out.push(msg),
                Err(_) => {
                    let value: serde_json::Value = serde_json::from_slice(line)
                        .map_err(|_| ProtocolError("bad json".into()))?;
                    if value.get("t").and_then(|t| t.as_str()).is_none() {
                        return Err(ProtocolError("message without type".into()));
                    }
                    log::debug!("skipping unrecognized message");
                }
            }
        }
        self.buf.drain(..start);
        if self.buf.len() > MAX_LINE {
            return Err(ProtocolError("line too long".into()));
        }
        Ok(out)
    }
}

impl Msg {
    pub fn motion_target(&self) -> Option<&str> {
        match self {
            Self::Motion { .. } => Some(""),
            Self::PrimaryMotion { .. } => Some(":primary"),
            Self::ScreenMotion { monitor, .. } if valid_connector(monitor) => Some(monitor),
            _ => None,
        }
    }
}

/// Collapse runs of consecutive pointer motions into their last one. Motions
/// separated by a click or key keep their order.
pub fn coalesce_motion(mut msgs: Vec<Msg>) -> Vec<Msg> {
    // dedup_by removes the later element. Keep its coordinates in the
    // earlier slot, reusing the reader's buffer even for a single event.
    msgs.dedup_by(|later, earlier| {
        if let Some(target) = later.motion_target()
            && earlier.motion_target() == Some(target)
        {
            std::mem::swap(earlier, later);
            true
        } else {
            false
        }
    });
    msgs
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Network {
    addr: IpAddr,
    prefix: u8,
}

impl std::str::FromStr for Network {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let addr: IpAddr = addr.parse().map_err(|e| format!("{s}: {e}"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p.parse::<u8>().map_err(|e| format!("{s}: {e}"))?,
            None => max,
        };
        if prefix > max {
            return Err(format!("{s}: prefix longer than {max}"));
        }
        Ok(Network { addr, prefix })
    }
}

impl std::fmt::Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

impl Network {
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, unmap(ip)) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - self.prefix)
                };
                u32::from(n) & mask == u32::from(a) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - self.prefix)
                };
                u128::from(n) & mask == u128::from(a) & mask
            }
            _ => false,
        }
    }
}

/// Strip the IPv4-mapped IPv6 prefix so addresses compare equal.
pub fn unmap(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

pub fn is_allowed(ip: IpAddr, networks: &[Network]) -> bool {
    networks.iter().any(|n| n.contains(ip))
}

pub fn punch_payload(nonce: &str, proof: &[u8]) -> Vec<u8> {
    let mut out = PUNCH_MAGIC.to_vec();
    out.extend_from_slice(nonce.as_bytes());
    out.extend_from_slice(proof);
    out
}

pub fn parse_punch(data: &[u8]) -> Option<(&str, &[u8])> {
    let (nonce, proof) = data.strip_prefix(PUNCH_MAGIC)?.split_at_checked(32)?;
    Some((std::str::from_utf8(nonce).ok()?, proof))
}

pub fn parse_refresh(text: &str) -> Result<f64, String> {
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|hz| (1.0..=360.0).contains(hz))
        .ok_or_else(|| "refresh rate must be 1 to 360 Hz".into())
}

pub fn parse_size(text: &str) -> Result<(u32, u32), String> {
    let (w, h) = text
        .to_ascii_lowercase()
        .split_once('x')
        .map(|(w, h)| (w.to_string(), h.to_string()))
        .ok_or_else(|| format!("{text}: expected WIDTHxHEIGHT"))?;
    let w: u32 = w.trim().parse().map_err(|e| format!("{text}: {e}"))?;
    let h: u32 = h.trim().parse().map_err(|e| format!("{text}: {e}"))?;
    if !(64..=8192).contains(&w) || !(64..=8192).contains(&h) {
        return Err(format!("{text}: size out of range"));
    }
    Ok((w, h))
}

/// Check a hello and return the monitor mode to create. Sizes are rounded
/// down to even numbers because the encoders need them.
pub fn validate_hello(v: u32, w: u32, h: u32, hz: f64) -> Result<(u32, u32, f64), ProtocolError> {
    if v != PROTOCOL_VERSION {
        return Err(ProtocolError(format!(
            "protocol version {v} is not {PROTOCOL_VERSION}"
        )));
    }
    if !(64..=8192).contains(&w) || !(64..=8192).contains(&h) {
        return Err(ProtocolError(format!("size out of range: {w}x{h}")));
    }
    if !(1.0..=360.0).contains(&hz) {
        return Err(ProtocolError(format!("refresh rate out of range: {hz}")));
    }
    Ok((w & !1, h & !1, hz))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_tags() {
        let msgs = [
            Msg::Hello {
                v: 1,
                w: 1920,
                h: 1080,
                hz: 60.0,
                id: "abc".into(),
                hide_cursor: true,
                position: Some(Side::Right),
                monitor: Some("DP-1".into()),
                edge: true,
                repair: true,
                fec: true,
                mirror: true,
                on_demand: true,
            },
            Msg::Motion { x: 1.5, y: 2.0 },
            Msg::Button { b: 272, p: true },
            Msg::Key { k: 30, p: false },
            Msg::Scroll {
                dx: 0.0,
                dy: 10.0,
                f: 2,
            },
            Msg::ScrollDiscrete { a: 0, n: -1 },
            Msg::Keyframe,
            Msg::Repair {
                first: 38,
                count: 2,
            },
            Msg::VideoSettings {
                max_kbps: 8000,
                adaptive: true,
            },
            Msg::InputOnly,
            Msg::Pause,
            Msg::Bye,
            Msg::ClipboardOwner {
                cleared: true,
                away: false,
                refused: false,
            },
            Msg::ClipboardOwner {
                cleared: false,
                away: true,
                refused: true,
            },
            Msg::Ready {
                codec: "h264".into(),
                position: None,
                monitor: None,
                clipboard: true,
                files: true,
                on_demand: true,
                cursor: true,
                input_only: true,
                max_kbps: 10_000,
                repair: true,
                fec: true,
                mirror: true,
                w: 1920,
                h: 1080,
            },
        ];
        let mut reader = LineReader::default();
        let mut wire = Vec::new();
        for m in &msgs {
            wire.extend(encode(m));
        }
        assert_eq!(reader.feed(&wire).unwrap(), msgs.to_vec());
        assert_eq!(
            String::from_utf8(encode(&Msg::Keyframe)).unwrap(),
            "{\"t\":\"kf\"}\n"
        );
        assert_eq!(
            String::from_utf8(encode(&Msg::Motion { x: 1.0, y: 2.0 })).unwrap(),
            "{\"t\":\"m\",\"x\":1.0,\"y\":2.0}\n"
        );
    }

    #[test]
    fn reader_handles_split_lines_and_unknown_types() {
        let mut r = LineReader::default();
        assert!(r.feed(b"{\"t\":\"pi").unwrap().is_empty());
        assert_eq!(
            r.feed(b"ng\",\"id\":3}\n\n{\"t\":\"future\",\"x\":1}\n")
                .unwrap(),
            vec![Msg::Ping {
                id: 3,
                clock: false,
                rtt_ms: None
            }]
        );
        assert_eq!(
            r.feed(b"{\"t\":\"pong\",\"id\":3}\n").unwrap(),
            vec![Msg::Pong {
                id: 3,
                clock_us: None
            }]
        );
        assert!(r.feed(b"[1,2]\n").is_err());
        let mut r = LineReader::default();
        assert!(r.feed(&vec![b'a'; MAX_LINE + 1]).is_err());
    }

    #[test]
    fn complete_and_fragmented_overlong_lines_fail_without_echoing_contents() {
        let mut r = LineReader::default();
        r.feed(&vec![b'a'; MAX_LINE]).unwrap();
        assert_eq!(r.feed(b"x\n").unwrap_err().0, "line too long");
        let mut r = LineReader::default();
        assert_eq!(r.feed(b"private input\n").unwrap_err().0, "bad json");
    }

    #[test]
    fn hello_without_id_is_accepted() {
        let mut r = LineReader::default();
        let got = r
            .feed(b"{\"t\":\"hello\",\"v\":1,\"w\":800,\"h\":600,\"hz\":60}\n")
            .unwrap();
        assert_eq!(
            got,
            vec![Msg::Hello {
                v: 1,
                w: 800,
                h: 600,
                hz: 60.0,
                id: String::new(),
                hide_cursor: false,
                position: None,
                monitor: None,
                edge: false,
                repair: false,
                fec: false,
                mirror: false,
                on_demand: false,
            }]
        );
        // Older hosts send the owner notice without the flag.
        assert_eq!(
            r.feed(b"{\"t\":\"clip-owner\"}\n").unwrap(),
            vec![Msg::ClipboardOwner {
                cleared: false,
                away: false,
                refused: false
            }]
        );
    }

    #[test]
    fn coalesce_keeps_order_around_clicks() {
        let m = |x: f64| Msg::Motion { x, y: 0.0 };
        let b = Msg::Button { b: 272, p: true };
        let got = coalesce_motion(vec![m(1.0), m(2.0), b.clone(), m(3.0), m(4.0), m(5.0)]);
        assert_eq!(got, vec![m(2.0), b, m(5.0)]);
        let p = |x| Msg::PrimaryMotion { x, y: 0.0 };
        assert_eq!(
            coalesce_motion(vec![m(1.), p(2.), p(3.), m(4.)]),
            vec![m(1.), p(3.), m(4.)]
        );
    }

    #[test]
    fn coalescing_reuses_storage_without_dropping_repeated_keys() {
        let key = Msg::Key { k: 25, p: true };
        let msgs = vec![
            key.clone(),
            key.clone(),
            Msg::Motion { x: 1., y: 2. },
            Msg::Motion { x: 3., y: 4. },
        ];
        let buf = msgs.as_ptr();
        let got = coalesce_motion(msgs);
        assert_eq!(got.as_ptr(), buf);
        assert_eq!(got, vec![key.clone(), key, Msg::Motion { x: 3., y: 4. }]);
    }

    #[test]
    fn separate_motion_streams_for_every_monitor() {
        let at = |s: &str, x: f64| Msg::ScreenMotion {
            monitor: s.into(),
            x,
            y: 1.,
        };
        assert_eq!(
            coalesce_motion(vec![
                at("DP-1", 1.),
                at("DP-1", 2.),
                at("DP-2", 3.),
                at("DP-1", 4.)
            ]),
            vec![at("DP-1", 2.), at("DP-2", 3.), at("DP-1", 4.)]
        );
    }

    #[test]
    fn old_layout_and_invalid_desktops() {
        let mut reader = LineReader::default();
        let got = reader
            .feed(b"{\"t\":\"layout\",\"side\":\"left\",\"width\":800,\"height\":600}\n")
            .unwrap();
        assert_eq!(
            got,
            vec![Msg::Layout {
                side: Some(Side::Left),
                width: 800,
                height: 600,
                desktop: None
            }]
        );
        let view = Rect {
            x: 0,
            y: 0,
            w: 800,
            h: 600,
        };
        let screen = Screen {
            connector: "DP-1".into(),
            area: Rect { x: -800, ..view },
            width: 1600,
            height: 1200,
            primary: true,
        };
        let mut d = Desktop {
            view,
            screens: vec![screen.clone()],
        };
        assert!(d.valid());
        d.screens[0].area.x = -799;
        assert!(!d.valid());
        d.screens[0].area.x = i32::MAX;
        assert!(!d.valid());
        d.screens[0].area.x = -800;
        d.screens.push(screen);
        assert!(!d.valid());
    }

    #[test]
    fn networks() {
        let nets: Vec<Network> = DEFAULT_ALLOWED.iter().map(|s| s.parse().unwrap()).collect();
        assert!(is_allowed("100.103.235.28".parse().unwrap(), &nets));
        assert!(!is_allowed("127.0.0.1".parse().unwrap(), &nets));
        assert!(is_allowed("::ffff:100.64.0.1".parse().unwrap(), &nets));
        assert!(is_allowed("fd7a:115c:a1e0::1".parse().unwrap(), &nets));
        assert!(!is_allowed("192.168.3.70".parse().unwrap(), &nets));
        assert!(!is_allowed("100.128.0.1".parse().unwrap(), &nets));
        let lan: Network = "192.168.3.0/24".parse().unwrap();
        assert!(lan.contains("192.168.3.70".parse().unwrap()));
        assert!("10.0.0.0/33".parse::<Network>().is_err());
        assert!(
            "0.0.0.0/0"
                .parse::<Network>()
                .unwrap()
                .contains("8.8.8.8".parse().unwrap())
        );
    }

    #[test]
    fn punch() {
        let nonce = "a".repeat(32);
        let p = punch_payload(&nonce, b"test");
        assert_eq!(parse_punch(&p), Some((nonce.as_str(), b"test".as_slice())));
        assert_eq!(parse_punch(b"hello"), None);
    }

    #[test]
    fn sizes_and_hello() {
        assert_eq!(parse_refresh("59.94").unwrap(), 59.94);
        for hz in ["", "NaN", "inf", "-5", "0", "360.01"] {
            assert!(parse_refresh(hz).is_err());
        }
        assert_eq!(parse_size("1920x1080").unwrap(), (1920, 1080));
        assert_eq!(parse_size("2560X1440").unwrap(), (2560, 1440));
        assert!(parse_size("10x10").is_err());
        assert!(parse_size("wide").is_err());
        assert_eq!(
            validate_hello(PROTOCOL_VERSION, 1921, 1081, 60.0).unwrap(),
            (1920, 1080, 60.0)
        );
        assert!(validate_hello(1, 1920, 1080, 60.0).is_err());
        assert!(validate_hello(PROTOCOL_VERSION, 1920, 1080, 0.0).is_err());
    }
}
