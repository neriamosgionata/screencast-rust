mod audio;
mod caps_cache;
mod iface;
mod media;
mod nm;
mod picker;
mod portal;
mod rtsp_server;
mod selftest;
mod session;
mod wfd;

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use gstreamer as gst;
use clap::{Args, Parser, Subcommand};
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::audio::AudioRouting;
use crate::wfd::params::Mode;

#[derive(Parser, Debug)]
#[command(
    name = "screenshare",
    version,
    about = "Low-resource Miracast (Wi-Fi Display) screen caster for Fire TV",
    long_about = "Cast this PC's screen and audio to a Fire TV's built-in Display Mirroring mode.\n\
Uses Wi-Fi Direct (P2P), VA-API hardware H.264, AAC audio and RTP/MPEG-TS."
)]
struct Cli {
    /// Enable debug logging
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Option<Commands>,

    #[command(flatten)]
    cast: CastArgs,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Discover Wi-Fi Display sinks (put the Fire TV in Display Mirroring mode first)
    List(ListArgs),
    /// Check runtime dependencies, audio, NetworkManager P2P and portal availability
    Doctor,
    /// Validate the media pipeline offline using synthetic H.264/AAC sources
    Selftest(SelftestArgs),
    /// Validate real screen capture + audio locally (opens the screen-share dialog; no TV needed)
    CaptureSelftest(CaptureSelftestArgs),
}

#[derive(Args, Debug)]
struct ListArgs {
    /// Seconds to search for sinks
    #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(u64).range(1..=60))]
    timeout: u64,
}

#[derive(Args, Debug)]
struct SelftestArgs {
    /// Test duration in seconds
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..=30))]
    seconds: u64,
}

#[derive(Args, Debug)]
struct CaptureSelftestArgs {
    /// Test duration in seconds
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=30))]
    seconds: u64,
}

#[derive(Args, Debug)]
struct CastArgs {
    /// Pick the sink by advertised name or MAC substring (auto-selected if only one WFD sink is found)
    #[arg(long, value_name = "NAME_OR_MAC")]
    sink: Option<String>,

    /// Video resolution/mode: any progressive WFD mode by alias (1080p60, 1080p30, 720p60, 720p30, 480p60, 1440p60, 1600p30, 4k30, 4k60) or exact label (e.g. 1920x1080p60). Omit to choose from the popup (also used to pick the Fire TV when several are found)
    #[arg(long, value_parser = parse_mode)]
    mode: Option<Mode>,

    /// Video bitrate in kbit/s (default: 16000 for 1080p60, 10000 for 1080p30, 7000 for 720p60, 4000 for 720p30, 2000 for 480p60; other modes use a resolution/fps heuristic capped at 20000)
    #[arg(long, value_name = "KBPS", value_parser = clap::value_parser!(u32).range(500..=50000))]
    bitrate: Option<u32>,

    /// Disable audio capture and stream video only
    #[arg(long)]
    no_audio: bool,

    /// Shift audio timestamps by this many milliseconds (positive delays audio; negative advances it)
    #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
    av_offset_ms: i32,

    /// Seconds to wait for the Fire TV to appear in Wi-Fi Direct discovery
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=120))]
    discover_timeout: u64,

    /// Use a synthetic test pattern instead of screen capture (diagnostics; no portal/audio routing)
    #[arg(long, hide = true)]
    test_pattern: bool,
}

fn parse_mode(value: &str) -> std::result::Result<Mode, String> {
    Mode::from_cli(value).ok_or_else(|| {
        format!(
            "invalid mode '{value}' (use an alias like 1080p60, 1440p60, 1600p30, 4k30, 4k60 or an exact label like 1920x1080p60)"
        )
    })
}

fn init_logging(verbose: bool) {
    let default_filter = if verbose {
        "screenshare=debug,warn"
    } else {
        "screenshare=info,warn"
    };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_filter));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .without_time()
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .try_init();
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();
    init_logging(cli.verbose);

    let result = match cli.command {
        Some(Commands::List(args)) => cmd_list(args.timeout).await,
        Some(Commands::Doctor) => cmd_doctor().await,
        Some(Commands::Selftest(args)) => selftest::run(args.seconds).await,
        Some(Commands::CaptureSelftest(args)) => selftest::run_capture(args.seconds).await,
        None => {
            let opts = session::CastOptions {
                sink: cli.cast.sink,
                mode: cli.cast.mode,
                bitrate_kbps: cli.cast.bitrate,
                audio: !cli.cast.no_audio,
                av_offset_ms: cli.cast.av_offset_ms,
                discover_timeout: cli.cast.discover_timeout,
                test_pattern: cli.cast.test_pattern,
            };
            session::run_cast(opts).await
        }
    };

    if let Err(err) = result {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn peer_display_name(peer: &nm::Peer) -> &str {
    if peer.name.trim().is_empty() {
        "(unnamed WFD peer)"
    } else {
        peer.name.as_str()
    }
}

async fn cmd_list(timeout_secs: u64) -> Result<()> {
    let conn = nm::system_connection()
        .await
        .map_err(|e| anyhow!("cannot connect to NetworkManager system bus: {e}"))?;
    let device = nm::find_p2p_device(&conn)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    nm::start_find(&conn, &device)
        .await
        .map_err(|e| anyhow!("could not start Wi-Fi Direct discovery: {e}"))?;
    info!(
        "searching for Wi-Fi Display sinks for up to {timeout_secs}s (Fire TV must be in Display Mirroring mode)..."
    );

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut seen: BTreeMap<String, nm::Peer> = BTreeMap::new();
    let mut first_seen: Option<Instant> = None;

    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        match nm::list_wfd_peers(&conn, &device).await {
            Ok(peers) => {
            for peer in peers {
                let key = peer.path.as_str().to_string();
                if !seen.contains_key(&key) {
                    println!(
                        "{}\t{}\t[{}]",
                        peer_display_name(&peer),
                        peer.hw_address,
                        peer.role_label()
                    );
                    seen.insert(key, peer);
                    if first_seen.is_none() {
                        first_seen = Some(Instant::now());
                    }
                }
            }
            }
            Err(e) => tracing::debug!("peer poll failed: {e}"),
        }
        if let Some(t0) = first_seen {
            if t0.elapsed() >= Duration::from_millis(1500) {
                break;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }

    if seen.is_empty() {
        bail!(
            "no Wi-Fi Display sink found within {timeout_secs}s. Put the Fire TV in Display Mirroring mode \
             (Settings > Display & Sounds > Enable Display Mirroring), keep that screen open, and try again."
        );
    }
    info!("found {} Wi-Fi Display peer(s)", seen.len());
    Ok(())
}

async fn portal_version() -> Result<u32> {
    let conn = zbus::Connection::session()
        .await
        .map_err(|e| anyhow!("session bus connection failed: {e}"))?;
    let reply = tokio::time::timeout(
        Duration::from_secs(4),
        conn.call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.portal.ScreenCast", "version"),
        ),
    )
    .await
    .map_err(|_| anyhow!("portal query timed out"))?
    .map_err(|e| anyhow!("portal query failed: {e}"))?;
    let value: zbus::OwnedVariant = reply
        .body()
        .deserialize()
        .map_err(|e| anyhow!("unexpected portal reply: {e}"))?;
    u32::try_from(&value).map_err(|e| anyhow!("unexpected portal version type: {e}"))
}

async fn cmd_doctor() -> Result<()> {
    println!("screenshare doctor");
    let mut problems: Vec<String> = Vec::new();

    // GStreamer
    match gst::init() {
        Ok(()) => {
            println!("GStreamer: {} (OK)", gst::version_string());
        }
        Err(e) => {
            println!("GStreamer: FAIL ({e})");
            problems.push("GStreamer initialization failed".to_string());
        }
    }
    for (label, test_pattern, audio) in [
        ("live capture + audio", false, true),
        ("live capture, video only", false, false),
        ("test pattern", true, true),
    ] {
        match media::missing_elements(test_pattern, audio) {
            Ok(missing) if missing.is_empty() => {
                println!("  elements [{label}]: OK");
            }
            Ok(missing) => {
                println!("  elements [{label}]: MISSING {}", missing.join(", "));
                if !test_pattern {
                    problems.push(format!(
                        "missing GStreamer elements for {label}: {}",
                        missing.join(", ")
                    ));
                }
            }
            Err(e) => {
                println!("  elements [{label}]: FAIL ({e})");
                problems.push(format!("GStreamer check failed for {label}"));
            }
        }
    }

    // Audio (pactl / PipeWire pulse)
    match AudioRouting::check().await {
        Ok(()) => println!("Audio (pactl): OK"),
        Err(e) => {
            println!("Audio (pactl): FAIL ({e})");
            problems.push(format!("audio server unavailable: {e}"));
        }
    }

    // NetworkManager P2P
    match nm::system_connection().await {
        Ok(conn) => match nm::find_p2p_device(&conn).await {
            Ok(dev) => {
                println!(
                    "NetworkManager Wi-Fi P2P: OK ({} @ {})",
                    dev.interface, dev.path
                );
            }
            Err(e) => {
                println!("NetworkManager Wi-Fi P2P: FAIL ({e})");
                problems.push(format!("Wi-Fi P2P device unavailable: {e}"));
            }
        },
        Err(e) => {
            println!("NetworkManager: FAIL ({e})");
            problems.push(format!("NetworkManager unavailable: {e}"));
        }
    }

    // Desktop portal
    match portal_version().await {
        Ok(v) => println!("xdg-desktop-portal ScreenCast: OK (version {v})"),
        Err(e) => {
            println!("xdg-desktop-portal ScreenCast: FAIL ({e})");
            problems.push(format!("screen capture portal unavailable: {e}"));
        }
    }

    let p2p_ifaces = iface::p2p_ipv4_interfaces();
    if p2p_ifaces.is_empty() {
        println!("Active P2P group interfaces: none");
    } else {
        let list = p2p_ifaces
            .iter()
            .map(|(name, ip)| format!("{name} ({ip})"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("Active P2P group interfaces: {list}");
    }

    // UFW is the common firewall on Ubuntu; our RTSP server needs inbound TCP 7236
    // on the P2P interface.
    if let Ok(conf) = std::fs::read_to_string("/etc/ufw/ufw.conf") {
        if conf.lines().any(|l| l.trim() == "ENABLED=yes") {
            println!(
                "WARNING: ufw appears enabled; if the Fire TV cannot connect, allow TCP 7236 on the p2p-* interface"
            );
        }
    }

    if problems.is_empty() {
        println!("doctor: all checks passed");
        Ok(())
    } else {
        Err(anyhow!("doctor found {} problem(s): {}", problems.len(), problems.join("; ")))
    }
}
