//! tonari: use the screen, keyboard and mouse of one Linux PC as a
//! low-latency wireless monitor and input devices for a GNOME machine.

mod audit;
mod client;
mod clipboard;
mod config;
mod crypto;
mod doctor;
mod fec;
mod files;
mod fips;
mod geometry;
mod inputmap;
mod link;
mod media;
mod mutter;
mod net;
mod power;
mod probe;
mod proto;
mod receiver;
mod repair;
mod server;

use std::net::IpAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::config::Config;
use crate::proto::Network;

pub const APP_ID: &str = "io.github.hjosugi.tonari";

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Require OpenSSL 3 system FIPS policy and provider, fail closed otherwise
    #[arg(long, global = true)]
    fips: bool,
    /// More logging (repeat for debug output)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Share a new virtual monitor per client, or mirror the primary monitor
    Serve {
        /// Share the existing primary screen with paired clients
        #[arg(long)]
        mirror: bool,
        /// Allow paired clients to choose --mirror instead of an extra monitor
        #[arg(long)]
        allow_mirror: bool,
        /// Include non-primary displays in permitted mirrors, placement and edge input
        #[arg(long)]
        allow_displays: bool,
        /// Let a paired viewer position its new monitor beside an active display
        #[arg(long)]
        allow_position: bool,
        /// Allow paired clients to exchange text and PNG images (and files with --files)
        #[arg(long)]
        clipboard: bool,
        /// Permit file transfers with clipboard sharing (including drops into Downloads/tonari)
        #[arg(long)]
        files: bool,
        /// Leave automatic suspend enabled during remote sessions
        #[arg(long)]
        allow_sleep: bool,
        /// Address to listen on
        #[arg(long)]
        listen: Option<IpAddr>,
        #[arg(long)]
        port: Option<u16>,
        /// Also accept clients from this network (CIDR), e.g. 192.168.1.0/24
        /// or 127.0.0.1. Tailscale addresses are always allowed. Repeatable.
        #[arg(long)]
        allow: Vec<Network>,
        /// Maximum video bitrate in kbit/s
        #[arg(long)]
        bitrate: Option<u32>,
        /// Protect groups of RTP packets with parity when supported by the client
        #[arg(long)]
        fec: bool,
        /// Keep a fixed bitrate even when latency or packet loss increases
        #[arg(long)]
        fixed_bitrate: bool,
        /// h264 or h265
        #[arg(long)]
        codec: Option<String>,
        /// VA encoder preset 1..7 (default: 2 on AMD Radeon H.264, 6 otherwise)
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=7))]
        target_usage: Option<u32>,
        /// Bitrate mode (auto prefers VBR on supported Radeon H.264 encoders)
        #[arg(long, value_enum)]
        rate_control: Option<media::RateMode>,
        /// Seconds to keep a monitor after its client drops without saying goodbye
        #[arg(long)]
        grace: Option<u32>,
        /// Most monitors to lend at once
        #[arg(long)]
        max_clients: Option<usize>,
    },
    /// List shared host monitors, without starting a display session
    Displays {
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Lend this screen, keyboard and mouse to HOST
    Connect {
        /// Server host name, IP address or Tailscale name (default: [client] host in the config)
        host: Option<String>,
        /// Request the server's existing primary screen (requires --allow-mirror)
        #[arg(long)]
        mirror: bool,
        #[arg(long)]
        port: Option<u16>,
        /// Index of the local monitor to use
        #[arg(long)]
        monitor: Option<u32>,
        /// Mirror selected host displays, e.g. 1,5 or DP-1@0,HDMI-1@1 (see displays)
        #[arg(long, value_name = "LIST")]
        mirror_monitors: Option<String>,
        /// Host monitor to place the extension beside (number or connector)
        #[arg(long, conflicts_with = "mirror")]
        relative_to: Option<String>,
        /// Place the added screen beside a host display (needs --allow-position)
        #[arg(long, value_enum, conflicts_with = "mirror")]
        position: Option<proto::Side>,
        /// Size of the remote monitor, WIDTHxHEIGHT (default: the local monitor's)
        #[arg(long, value_parser = proto::parse_size)]
        size: Option<(u32, u32)>,
        /// Extended display refresh rate in Hz (1..360, defaults to the local monitor)
        #[arg(long, value_parser = proto::parse_refresh)]
        refresh: Option<f64>,
        /// Viewer bitrate limit in kbit/s (500..500000, 0 uses the server limit)
        #[arg(long, value_parser = parse_max_bitrate)]
        max_bitrate: Option<u32>,
        /// Start in a window instead of fullscreen
        #[arg(long)]
        windowed: bool,
        /// Let the local desktop keep Super, Alt+Tab and other system shortcuts
        #[arg(long)]
        no_grab: bool,
        /// Start in view-only mode (no input, edge switching or clipboard)
        #[arg(long)]
        view_only: bool,
        /// Share the clipboard, and files if the server permits them
        #[arg(long, conflicts_with = "no_clipboard")]
        clipboard: bool,
        /// Turn off clipboard exchange even if configured
        #[arg(long)]
        no_clipboard: bool,
        /// Wait for a manual reconnect after a network failure
        #[arg(long)]
        no_reconnect: bool,
        /// Keep the local pointer visible over the video (same as --cursor both)
        #[arg(long)]
        local_cursor: bool,
        /// Show the host cursor, the immediate local pointer or both
        #[arg(long, value_enum, conflicts_with = "local_cursor")]
        cursor: Option<client::CursorMode>,
        /// Switch input at the chosen screen edge, or use the host display layout
        #[arg(long, default_missing_value="auto", num_args=0..=1, conflicts_with="no_edge")]
        edge: Option<String>,
        /// Disable screen-edge switching for this session
        #[arg(long)]
        no_edge: bool,
        /// Request an extended monitor even when configured for mirror
        #[arg(long, conflicts_with = "mirror")]
        extend: bool,
        /// Show frame rate, bitrate, round trip time and packet recovery
        #[arg(long)]
        stats: bool,
    },
    /// Connect without a window, decode for a while and print timings
    Probe {
        host: Option<String>,
        /// Request a mirror of the server's existing screen (requires --allow-mirror)
        #[arg(long)]
        mirror: bool,
        /// Mirror a specific display from the host list
        #[arg(long)]
        mirror_monitor: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long, value_parser = proto::parse_size, default_value = "1280x720")]
        size: (u32, u32),
        #[arg(long, value_parser = proto::parse_refresh, default_value_t = 60.0)]
        refresh: f64,
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        /// Simulate loss by dropping every Nth incoming video datagram (N >= 2)
        #[arg(long, value_parser = clap::value_parser!(u32).range(2..))]
        drop_every: Option<u32>,
        /// Save the last frame as PNG
        #[arg(long)]
        snapshot: Option<PathBuf>,
        /// Send a short pointer and keyboard sequence (moves the remote pointer
        /// and types "tonari" + Enter)
        #[arg(long)]
        input_test: bool,
        /// Leave without saying goodbye, so the server keeps the monitor for
        /// its grace period
        #[arg(long)]
        keep: bool,
        /// Measure latency from the clock barcode that
        /// `examples/input-logger --clock` draws on the remote monitor
        #[arg(long)]
        latency: bool,
    },
    /// Update this user installation and restart an active server
    Update,
    /// Remove tonari, including its settings, pairing keys and local audit files
    Uninstall {
        /// Preserve settings, pairing keys and state
        #[arg(long)]
        keep_data: bool,
    },
    /// Create or show the local SHA-256 public key fingerprint for pairing
    Identity,
    /// Show or hide a running client window
    Toggle,
    /// Check that this machine has what serve and connect need
    Doctor {
        #[arg(long, default_value = "h264")]
        codec: String,
    },
    /// Install a user service (server) or a desktop entry (client)
    Setup {
        #[arg(value_parser = ["server", "client"])]
        role: String,
    },
}

fn main() {
    let cli = Cli::parse();
    let level = match cli.verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or(format!("tonari={level},warn")),
    )
    .format_target(false)
    .init();
    if let Err(e) = run(cli.command, cli.fips) {
        eprintln!("tonari: {e:#}");
        std::process::exit(1);
    }
}

fn parse_max_bitrate(text: &str) -> Result<u32, String> {
    text.trim()
        .parse::<u32>()
        .ok()
        .filter(|&n| n == 0 || (500..=500_000).contains(&n))
        .ok_or_else(|| "bitrate must be 0 or 500 to 500000 kbit/s".into())
}

fn host_from(arg: Option<String>, cfg: &Config) -> anyhow::Result<String> {
    arg.or_else(|| cfg.get("client", "host").map(str::to_string))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no host given; pass one or set [client] host in {}",
                Config::path().display()
            )
        })
}

fn run(command: Command, require_fips: bool) -> anyhow::Result<()> {
    // Maintenance must work even when a config or provider is broken.
    if matches!(command, Command::Update | Command::Uninstall { .. }) {
        let exe = std::env::current_exe()?;
        let dir = exe
            .parent()
            .ok_or_else(|| anyhow::anyhow!("no binary directory"))?;
        let home =
            PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("missing HOME"))?);
        let expected = std::env::var_os("TONARI_BIN_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/bin"));
        anyhow::ensure!(
            expected.join("tonari").canonicalize().ok().as_ref() == Some(&exe) && dir == expected,
            "use install.sh or set TONARI_BIN_DIR to the directory of your user installation"
        );
        let mut sh = std::process::Command::new("sh");
        sh.arg("-c");
        if let Command::Uninstall { keep_data } = command {
            sh.arg(include_str!("../uninstall.sh")).arg("uninstall.sh");
            if keep_data {
                sh.arg("--keep-data");
            }
        } else {
            sh.arg(include_str!("../install.sh"))
                .args(["install.sh", "update"]);
        }
        anyhow::ensure!(sh.status()?.success(), "maintenance failed");
        return Ok(());
    }
    let cfg = Config::load()?;
    let required = require_fips || cfg.get_parsed("security", "fips")?.unwrap_or(false);
    fips::check(required, matches!(command, Command::Doctor { .. }))?;
    match command {
        Command::Serve {
            mirror,
            allow_mirror,
            allow_displays,
            allow_position,
            clipboard,
            files,
            allow_sleep,
            listen,
            port,
            allow,
            bitrate,
            fixed_bitrate,
            fec,
            codec,
            target_usage,
            rate_control,
            grace,
            max_clients,
        } => {
            let codec_name = codec
                .or_else(|| cfg.get("server", "codec").map(str::to_string))
                .unwrap_or("h264".into());
            let codec = media::codec(&codec_name)
                .ok_or_else(|| anyhow::anyhow!("unknown codec {codec_name}"))?;
            let mut networks: Vec<Network> = proto::DEFAULT_ALLOWED
                .iter()
                .map(|s| s.parse().unwrap())
                .collect();
            for n in cfg.get_list("server", "allow") {
                networks.push(
                    n.parse()
                        .map_err(|e| anyhow::anyhow!("[server] allow: {e}"))?,
                );
            }
            networks.extend(allow);
            let rate_mode = match rate_control {
                Some(mode) => mode,
                None => <media::RateMode as clap::ValueEnum>::from_str(
                    cfg.get("server", "rate_control").unwrap_or("auto"),
                    false,
                )
                .map_err(|_| anyhow::anyhow!("[server] rate_control must be auto, cbr or vbr"))?,
            };
            let adaptive_bitrate = !fixed_bitrate
                && cfg
                    .get_parsed("server", "adaptive_bitrate")?
                    .unwrap_or(true);
            gstreamer::init()?;
            let encoder = media::EncoderSettings::detect(
                codec,
                target_usage.or(cfg.get_parsed("server", "target_usage")?),
                rate_mode,
                adaptive_bitrate,
            )?;
            let opts = server::ServeOptions {
                fec: fec || cfg.get_parsed("server", "fec")?.unwrap_or(false),
                keep_awake: !allow_sleep && cfg.get_parsed("server", "keep_awake")?.unwrap_or(true),
                allow_displays: allow_displays
                    || cfg.get_parsed("server", "allow_displays")?.unwrap_or(false),
                allow_mirror: allow_mirror
                    || cfg.get_parsed("server", "allow_mirror")?.unwrap_or(false),
                allow_position: allow_position
                    || cfg.get_parsed("server", "allow_position")?.unwrap_or(false),
                mirror: mirror || cfg.get_parsed("server", "mirror")?.unwrap_or(false),
                files: files || cfg.get_parsed("server", "files")?.unwrap_or(false),
                clipboard: clipboard || cfg.get_parsed("server", "clipboard")?.unwrap_or(false),
                audit: audit::Audit::new(cfg.get("server", "audit"))?,
                tls: crypto::server_context(&cfg)?,
                listen: listen
                    .or(cfg.get_parsed("server", "listen")?)
                    .unwrap_or(IpAddr::from([0, 0, 0, 0])),
                port: port
                    .or(cfg.get_parsed("server", "port")?)
                    .unwrap_or(proto::DEFAULT_PORT),
                allow: networks,
                codec,
                adaptive_bitrate,
                bitrate_kbps: bitrate
                    .or(cfg.get_parsed("server", "bitrate")?)
                    .unwrap_or(20_000)
                    .clamp(500, 500_000),
                encoder,
                grace_secs: grace.or(cfg.get_parsed("server", "grace")?).unwrap_or(20),
                max_clients: max_clients
                    .or(cfg.get_parsed("server", "max_clients")?)
                    .unwrap_or(4)
                    .max(1),
            };
            server::run(opts)
        }
        Command::Displays { host, port } => {
            let host = host_from(host, &cfg)?;
            link::list(
                &crypto::client_context(&cfg, &host)?,
                net::resolve_host(&host)?,
                port.or(cfg.get_parsed("client", "port")?)
                    .unwrap_or(proto::DEFAULT_PORT),
            )
        }
        Command::Connect {
            host,
            mirror,
            port,
            monitor,
            mirror_monitors,
            relative_to,
            position,
            size,
            refresh,
            max_bitrate,
            windowed,
            no_grab,
            view_only,
            clipboard,
            no_clipboard,
            no_reconnect,
            local_cursor,
            cursor,
            edge,
            no_edge,
            extend,
            stats,
        } => {
            let host = host_from(host, &cfg)?;
            let ip = net::resolve_host(&host)?;
            let port = port
                .or(cfg.get_parsed("client", "port")?)
                .unwrap_or(proto::DEFAULT_PORT);
            let cfg = cfg.with_view(&host, port)?;
            let cursor = cursor.or(local_cursor.then_some(client::CursorMode::Both));
            let cursor_mode = if let Some(mode) = cursor {
                mode
            } else if let Some(mode) = cfg.get("client", "cursor") {
                <client::CursorMode as clap::ValueEnum>::from_str(mode, false)
                    .map_err(|_| anyhow::anyhow!("[client] cursor must be remote, local or both"))?
            } else if cfg.get_parsed("client", "local_cursor")?.unwrap_or(false) {
                client::CursorMode::Both
            } else {
                client::CursorMode::Remote
            };
            let refresh_rate = match refresh {
                Some(hz) => Some(hz),
                None => cfg
                    .get("client", "refresh")
                    .filter(|v| *v != "auto")
                    .map(proto::parse_refresh)
                    .transpose()
                    .map_err(|e| anyhow::anyhow!(e))?,
            };
            let requested_size = size;
            let size = match size {
                Some(s) => Some(s),
                None => cfg
                    .get("client", "size")
                    .filter(|v| *v != "auto")
                    .map(proto::parse_size)
                    .transpose()
                    .map_err(|e| anyhow::anyhow!(e))?,
            };
            let edge_position = edge
                .as_deref()
                .or_else(|| cfg.get("client", "edge_position"))
                .unwrap_or("auto");
            let side = if edge_position == "auto" {
                None
            } else {
                Some(
                    <proto::Side as clap::ValueEnum>::from_str(edge_position, false).map_err(
                        |_| {
                            anyhow::anyhow!(
                                "edge position must be auto, left, right, top or bottom"
                            )
                        },
                    )?,
                )
            };
            let extend = extend || position.is_some() || relative_to.is_some();
            let use_mirror = !extend
                && (mirror
                    || mirror_monitors.is_some()
                    || cfg.get_parsed("client", "mirror")?.unwrap_or(false));
            let selection = client::Selection::parse(mirror_monitors.as_deref().or_else(|| {
                if extend {
                    None
                } else {
                    cfg.get("client", "mirror_monitors")
                }
            }))?;
            let relative_to = relative_to.map(|s| client::selector(&s)).transpose()?;
            let opts = client::ConnectOptions {
                selection: selection.clone(),
                relative_to: relative_to
                    .clone()
                    .or_else(|| cfg.get("client", "relative_to").map(str::to_owned))
                    .filter(|s| s != "primary"),
                position: match position {
                    Some(side) => Some(side),
                    None => cfg
                        .get("client", "position")
                        .filter(|v| *v != "auto")
                        .map(|v| <proto::Side as clap::ValueEnum>::from_str(v, false))
                        .transpose()
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "[client] position must be auto, left, right, top or bottom"
                            )
                        })?,
                },
                repair: cfg.get_parsed("client", "repair")?.unwrap_or(true),
                adaptive: cfg
                    .get_parsed("client", "adaptive_bitrate")?
                    .unwrap_or(true),
                max_kbps: match max_bitrate
                    .or(cfg.get_parsed("client", "max_bitrate")?)
                    .unwrap_or(0u32)
                {
                    0 => 0,
                    n => n.clamp(500, 500_000),
                },
                side,
                view_only: view_only || cfg.get_parsed("client", "view_only")?.unwrap_or(false),
                protect_corners: cfg.get_parsed("client", "protect_corners")?.unwrap_or(true),
                edge: !no_edge
                    && (edge.is_some()
                        || cfg.get_parsed("client", "edge_switch")?.unwrap_or(false)),
                mirror: use_mirror,
                clipboard: !no_clipboard
                    && (clipboard || cfg.get_parsed("client", "clipboard")?.unwrap_or(false)),
                reconnect: !no_reconnect && cfg.get_parsed("client", "reconnect")?.unwrap_or(true),
                cursor: cursor_mode,
                tls: crypto::client_context(&cfg, &host)?,
                host,
                port,
                monitor: monitor
                    .or(cfg.get_parsed("client", "monitor")?)
                    .unwrap_or(0),
                size,
                refresh: refresh_rate,
                windowed: windowed || cfg.get_parsed("client", "windowed")?.unwrap_or(false),
                grab_shortcuts: !no_grab
                    && cfg.get_parsed("client", "grab_shortcuts")?.unwrap_or(true),
                stats: stats || cfg.get_parsed("client", "stats")?.unwrap_or(false),
            };
            let update = client::ViewUpdate {
                selection: (extend || mirror_monitors.is_some()).then_some(selection),
                relative_to,
                monitor,
                position,
                size: requested_size,
                refresh,
                max_kbps: max_bitrate,
                cursor,
                edge: (edge.is_some() || no_edge).then_some(!no_edge),
                side: edge.is_some().then_some(side).flatten(),
                stats,
                windowed,
                no_grab,
            };
            client::run(
                opts,
                ip,
                config::client_id()?,
                update,
                mirror || extend || mirror_monitors.is_some(),
            )
        }
        Command::Probe {
            mirror_monitor,
            host,
            mirror,
            port,
            size,
            refresh,
            seconds,
            drop_every,
            snapshot,
            input_test,
            keep,
            latency,
        } => {
            let host = host_from(host, &cfg)?;
            let ip = net::resolve_host(&host)?;
            println!("probing {host} ({ip})");
            let opts = probe::ProbeOptions {
                mirror: mirror || mirror_monitor.is_some(),
                monitor: mirror_monitor,
                tls: crypto::client_context(&cfg, &host)?,
                port: port
                    .or(cfg.get_parsed("client", "port")?)
                    .unwrap_or(proto::DEFAULT_PORT),
                size,
                refresh,
                seconds: seconds.max(1),
                drop_every,
                snapshot,
                input_test,
                keep,
                latency,
            };
            // A separate id so probing never takes over the window's monitor.
            probe::run(opts, ip, format!("{}-probe", config::client_id()?))
        }
        Command::Update | Command::Uninstall { .. } => unreachable!(),
        Command::Identity => {
            println!("{}", crypto::identity()?);
            Ok(())
        }
        Command::Toggle => client::toggle_running(),
        Command::Doctor { codec } => {
            let codec =
                media::codec(&codec).ok_or_else(|| anyhow::anyhow!("unknown codec {codec}"))?;
            doctor::run(codec)?;
            Ok(())
        }
        Command::Setup { role } => doctor::setup(&role),
    }
}
